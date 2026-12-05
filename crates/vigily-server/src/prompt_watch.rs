//! Prompt drift in the engine: the verdicts computed when a version is created or a watched label
//! moves, and the `prompt_drift` alerts they send (see [`vigily_core::prompt_drift`]).
//!
//! A change is checked against up to three versions: the previous one, the version each watched
//! label points at, and the cumulative baseline. When the highest static level among them reaches
//! the prompt's `alert_level` (`moderate` by default), one alert goes out for that pair: a warning
//! for `moderate`, critical for `major`. Its dedupe key `prompt/{name}/{from}->{to}/static` keeps a
//! label moved back and forth from sending the same alert twice. Template text never goes into an
//! alert; receivers fetch the diff with a token.

use std::collections::BTreeSet;

use vigily_api::evals::{Alert, AlertKind, Severity};
use vigily_api::prompts::{PromptQuery, PromptVersion};
use vigily_core::prompt_drift::{
    self, DriftLevel, DriftSummary, PromptAlert, PromptDrift, VersionPair, CUMULATIVE_LABEL,
    PAIR_CUMULATIVE, PAIR_PREVIOUS,
};
use vigily_core::prompts::{self, Change};
use vigily_core::{now_micros, RunStatus};

use crate::AppState;

/// The explanation lines an alert carries.
pub const ALERT_LINES: usize = 3;

/// Versions of prompt `name` with at least one finished eval run in a prompt suite.
pub fn evaluated(state: &AppState, name: &str) -> BTreeSet<u32> {
    prompts::links(&state.catalog.snapshot(), &[], name, None)
        .suites
        .iter()
        .flat_map(|s| s.runs.iter())
        .filter(|r| r.status == RunStatus::Finished)
        .map(|r| r.version)
        .collect()
}

async fn version(state: &AppState, name: &str, v: u32) -> vigily_core::Result<PromptVersion> {
    prompts::resolve(
        &*state.records,
        name,
        &PromptQuery {
            version: Some(v),
            label: None,
        },
    )
    .await
}

/// How an alert title names the version compared with: `production v7`, `v7`, `v5 (cumulative)`.
pub fn against(d: &PromptDrift) -> String {
    match d.pair.as_str() {
        PAIR_PREVIOUS => format!("v{}", d.from),
        PAIR_CUMULATIVE => format!("v{} (cumulative)", d.from),
        p => match p.strip_prefix("label:") {
            Some(l) => format!("{l} v{}", d.from),
            None => format!("v{}", d.from),
        },
    }
}

/// The static alert of a verdict.
pub fn static_alert(d: &PromptDrift) -> Alert {
    Alert {
        id: String::new(),
        kind: AlertKind::PromptDrift,
        severity: if d.level >= DriftLevel::Major {
            Severity::Critical
        } else {
            Severity::Warning
        },
        title: format!(
            "{} v{}: {} change against {}",
            d.name,
            d.to,
            d.level.as_str(),
            against(d)
        ),
        detail: d.summary.clone(),
        suite: None,
        run_id: None,
        schedule: None,
        created_at: 0,
        acknowledged_at: None,
        dedupe: format!("prompt/{}/{}->{}/static", d.name, d.from, d.to),
        delivered: None,
        deliveries: None,
        experiment: None,
        suite_name: None,
        consecutive: None,
        prompt: Some(d.name.clone()),
        prompt_versions: Some(VersionPair {
            from: d.from,
            to: d.to,
        }),
        prompt_drift: Some(PromptAlert {
            pair: d.pair.clone(),
            level: Some(d.level),
            behaviour: d.behaviour,
            summary: d.summary.clone(),
            explanation: d.explanation.iter().take(ALERT_LINES).cloned().collect(),
        }),
    }
}

/// Checks the versions a change created or moved a watched label to, stores the verdicts and the
/// prompt's summary, and raises the static alert. Returns the verdicts. Failures are logged: a
/// push never fails because its drift could not be checked.
pub async fn on_change(state: &AppState, c: &Change) -> Vec<PromptDrift> {
    match check(state, c).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(prompt = %c.prompt.name, error = %e, "prompt drift check failed");
            Vec::new()
        }
    }
}

async fn check(state: &AppState, c: &Change) -> vigily_core::Result<Vec<PromptDrift>> {
    let rs = &*state.records;
    let name = &c.prompt.name;
    let settings = prompt_drift::settings(rs).await?;
    let eff = settings.effective(name);
    let triggers = prompt_drift::triggers(&c.events, &eff.watched_labels);
    if triggers.is_empty() {
        return Ok(Vec::new());
    }
    let events = prompts::events(rs, name).await?;
    let evaluated = evaluated(state, name);
    let then = now_micros() - i64::from(eff.cumulative_days) * 86_400_000_000;
    let production_then = prompt_drift::label_at(&events, CUMULATIVE_LABEL, then);
    let mut out = Vec::new();
    for t in triggers {
        let pairs = prompt_drift::pairs(
            &c.prompt,
            &t,
            &eff.watched_labels,
            &evaluated,
            production_then,
        );
        if pairs.is_empty() {
            continue;
        }
        let to = version(state, name, t.to).await?;
        let mut verdicts = Vec::new();
        for (pair, from, _) in pairs {
            let from = version(state, name, from).await?;
            verdicts
                .push(prompt_drift::compare_cached(rs, &from, &to, &pair, &eff.thresholds).await?);
        }
        // The highest level; on a tie, the first pair (labels, then previous, then cumulative).
        let top = verdicts
            .iter()
            .fold(None::<&PromptDrift>, |best, d| match best {
                Some(b) if b.level >= d.level => Some(b),
                _ => Some(d),
            })
            .cloned()
            .expect("at least one pair");
        prompt_drift::put_summary(rs, name, &DriftSummary::from(&top)).await?;
        if top.level >= eff.alert_level && top.level > DriftLevel::Unchanged {
            crate::monitor::notify(state, static_alert(&top)).await;
        }
        out.extend(verdicts);
    }
    Ok(out)
}
