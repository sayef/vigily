//! Prompt drift in the engine: the verdicts computed when a version is created or a watched label
//! moves, and the `prompt_drift` alerts they send (see [`vigily_core::prompt_drift`]).
//!
//! A change is checked against up to three versions: the previous one, the version each watched
//! label points at, and the cumulative baseline. When the highest static level among them reaches
//! the prompt's `alert_level` (`moderate` by default), one alert goes out for that pair: a warning
//! for `moderate`, critical for `major`. Its dedupe key `prompt/{name}/{from}->{to}/static` keeps a
//! label moved back and forth from sending the same alert twice. Template text never goes into an
//! alert; receivers fetch the diff with a token.
//!
//! With an embeddings provider configured, each pair also gets the semantic check
//! ([`crate::embeddings`]), whose level counts like the static checks' levels.
//!
//! **Linked schedules.** A prompt's linked schedules (its settings' `schedules`, and every
//! configured schedule whose `prompt` names it) start once per version, with
//! `VIGILY_PROMPT=name@N`, when version N is created or a watched label moves to it. The first
//! version has no earlier version to compare and starts nothing (`first_version`). A schedule that
//! is busy (a run, or the retry delay between attempts, is in progress) gets the version in its
//! pending slot for the prompt instead (`pending`); it starts when the run ends, or at the next
//! monitor tick after a restart. Each slot holds one version: a later change takes it, and the
//! version it held becomes `superseded`. So pushes and label moves queue at most one run per
//! linked schedule and prompt, however fast they come. [`vigily_core::prompt_linked`] keeps the
//! records and the slots.
//!
//! While the runs go or wait, the static alert is held (`prp/{name}/{from}-{to}`); the monitor
//! drops it when the behavioural verdict on the version arrives first, and sends it once the runs
//! ended without one (or after a day). A version superseded in every schedule will not be
//! evaluated, so its held alert goes out at the next tick, with a line that names the version that
//! took its place.
//!
//! **Behaviour.** Each monitor tick compares the versions evaluated in a prompt suite (see
//! [`vigily_core::prompt_behaviour`]): each against the evaluated version before it, and the
//! newest against a watched label's version. A `regressed` score, or segment, sends a
//! `prompt_drift` alert, critical when |Δ| is at least twice its minimum effect, deduplicated as
//! `prompt/{name}/{from}->{to}/behaviour/{score}` (`{score}@{key}={value}` for a segment).
//! `improved`, `no_change` and `insufficient` alert only when listed in `notify_on`.
//!
//! **Production evidence.** Each tick also looks at the moves of watched labels in the last
//! `2 × trace_window_days` days (see [`vigily_core::prompt_traces`]). When no eval run compares
//! the two versions, the scores of production traces (sent to vigily or imported from Langfuse)
//! before and after the move give the behavioural verdict, marked observational; its alerts are
//! deduplicated like those of prompt suites. The output descriptors of the same windows are
//! compared in every case, and a descriptor that drifted sends one warning,
//! `prompt/{name}/{from}->{to}/outputs`. A move is checked again when its evidence grows or its
//! window closes.
//!
//! **Slow drift.** The same tick runs a CUSUM on each prompt suite's per-run means across versions
//! (see [`vigily_core::trend`]), against its first `window` runs. An alarm at the suite's newest
//! run sends a `behaviour_drift` alert with `trend: true`, the prompt and the versions at the
//! change point and at the alarm. A prompt suite whose runs are exactly an evaluation suite's is
//! left to the suite's own check, so one drift sends one alert.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use vigily_api::evals::{Alert, AlertKind, ScheduleRunStatus, Severity};
use vigily_api::prompts::{
    LinkedSchedule, LinkedState, LinkedVersion, PromptQuery, PromptRef, PromptSuite, PromptVersion,
    PromptsQuery,
};
use vigily_core::drift::Level;
use vigily_core::prompt_drift::{
    self, BehaviourSource, BehaviourVerdict, DriftCheck, DriftLevel, DriftSummary,
    EffectiveSettings, PromptAlert, PromptDrift, VersionPair, CUMULATIVE_LABEL, PAIR_CUMULATIVE,
    PAIR_PREVIOUS, PROMPT_ENV,
};
use vigily_core::prompt_linked::{self, Pending};
use vigily_core::prompts::{self, Change};
use vigily_core::{
    evals, now_micros, prompt_behaviour, prompt_evidence, prompt_traces, RecordStore, RunStatus,
};

use crate::config::ScheduleConfig;
use crate::AppState;

/// How long a static alert waits for linked schedules at most.
pub const HOLD: i64 = 24 * 3_600_000_000;

fn esc(name: &str) -> String {
    name.replace('/', "%2F")
}

/// A static alert held while linked schedules run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Held {
    pub alert: Alert,
    /// The version the alert is about.
    pub to: u32,
    /// (schedule, schedule run id) started for it when the alert was held. The version's linked
    /// record, when it has one, is read instead: it also knows the runs that were pending.
    pub runs: Vec<(String, String)>,
    /// UTC microseconds after which it is sent whatever happened.
    pub due: i64,
}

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
        trend: None,
        change_point: None,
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
    // Runs logged just before the push count as evaluated.
    state.catalog.refresh().await?;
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
            // No earlier version to compare: the linked schedules start from the next one, and
            // the record says so, so it does not read as a skip.
            first_version(state, name, t.to, &eff).await?;
            continue;
        }
        let to = version(state, name, t.to).await?;
        let mut verdicts = Vec::new();
        for (pair, from, _) in pairs {
            let from = version(state, name, from).await?;
            let d = prompt_drift::compare_cached(rs, &from, &to, &pair, &eff.thresholds).await?;
            verdicts.push(
                crate::embeddings::apply(state, d, &from, &to, &eff, &settings.embeddings).await,
            );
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
        let linked = start_linked(state, name, t.to, &eff).await?;
        if top.level >= eff.alert_level && top.level > DriftLevel::Unchanged {
            let alert = static_alert(&top);
            let waits = linked.as_ref().is_some_and(|l| {
                l.schedules
                    .iter()
                    .any(|x| matches!(x.state, LinkedState::Started | LinkedState::Pending))
            });
            if behaviour_known(rs, name, t.to).await? {
                // The evaluations already spoke: a static alert would only repeat less.
                tracing::info!(prompt = %name, version = t.to, "static prompt alert suppressed");
            } else if !waits {
                crate::monitor::notify(state, alert).await;
            } else {
                hold(
                    rs,
                    &Held {
                        alert,
                        to: t.to,
                        runs: linked.as_ref().map(started_runs).unwrap_or_default(),
                        due: now_micros() + HOLD,
                    },
                    top.from,
                )
                .await?;
            }
        }
        out.extend(verdicts);
    }
    Ok(out)
}

/// The schedules linked to prompt `name`: those its settings name and those whose configuration
/// names it, each once, in configuration order.
pub fn linked_schedules(
    state: &AppState,
    name: &str,
    eff: &EffectiveSettings,
) -> Vec<ScheduleConfig> {
    state
        .config
        .schedule
        .iter()
        .filter(|c| c.prompt.as_deref() == Some(name) || eff.schedules.contains(&c.name))
        .cloned()
        .collect()
}

/// The (schedule, run id) pairs started for a version.
fn started_runs(l: &LinkedVersion) -> Vec<(String, String)> {
    l.schedules
        .iter()
        .filter_map(|x| Some((x.schedule.clone(), x.run.clone()?)))
        .collect()
}

/// Records that version `to` is the first: nothing to compare, nothing started. Only for prompts
/// with linked schedules, and only once.
async fn first_version(
    state: &AppState,
    name: &str,
    to: u32,
    eff: &EffectiveSettings,
) -> vigily_core::Result<()> {
    if linked_schedules(state, name, eff).is_empty() {
        return Ok(());
    }
    let rs = &*state.records;
    let _one = state.linked_lock.lock().await;
    if prompt_linked::get(rs, name, to).await?.is_some() {
        return Ok(());
    }
    let mut l = LinkedVersion {
        state: LinkedState::FirstVersion,
        at: now_micros(),
        schedules: Vec::new(),
        superseded_by: None,
        note: String::new(),
    };
    prompt_linked::summarize(&mut l);
    tracing::info!(prompt = %name, version = to, "linked schedules not started: no earlier version to compare");
    prompt_linked::save(rs, name, &[(to, &l)], &[], Vec::new()).await
}

/// Starts the linked schedules once for version `to`, with `VIGILY_PROMPT=name@to`. A schedule
/// that is busy gets the version in its pending slot instead; the version that held the slot
/// becomes superseded. A version seen before keeps its record, except that schedules it was
/// superseded in are tried again (a watched label moved to it). Returns the version's record, or
/// none when no schedule is linked.
async fn start_linked(
    state: &AppState,
    name: &str,
    to: u32,
    eff: &EffectiveSettings,
) -> vigily_core::Result<Option<LinkedVersion>> {
    let linked = linked_schedules(state, name, eff);
    let Some(arc) = state.arc().filter(|_| !linked.is_empty()) else {
        return Ok(None);
    };
    let rs = &*state.records;
    let _one = state.linked_lock.lock().await;
    let now = now_micros();
    let existing = prompt_linked::get(rs, name, to).await?;
    let mut record = match existing {
        Some(l)
            if !l
                .schedules
                .iter()
                .any(|x| x.state == LinkedState::Superseded) =>
        {
            // Seen before: the same runs hold its alerts.
            return Ok(Some(l));
        }
        Some(l) => l,
        None => LinkedVersion {
            state: LinkedState::NotStarted,
            at: now,
            schedules: Vec::new(),
            superseded_by: None,
            note: String::new(),
        },
    };
    let fresh = record.schedules.is_empty();
    let mut others: BTreeMap<u32, LinkedVersion> = BTreeMap::new();
    let (mut slots, mut remove) = (Vec::new(), Vec::new());
    for mut cfg in linked {
        let i = match record.schedules.iter().position(|x| x.schedule == cfg.name) {
            Some(i) if record.schedules[i].state == LinkedState::Superseded => i,
            Some(_) => continue,
            None if fresh => {
                record.schedules.push(LinkedSchedule {
                    schedule: cfg.name.clone(),
                    state: LinkedState::NotStarted,
                    run: None,
                    superseded_by: None,
                    at: now,
                });
                record.schedules.len() - 1
            }
            None => continue,
        };
        let entry = &mut record.schedules[i];
        entry.at = now;
        entry.superseded_by = None;
        if !cfg.enabled {
            entry.state = LinkedState::NotStarted;
            tracing::info!(schedule = %cfg.name, prompt = %name, version = to, "linked schedule disabled");
            continue;
        }
        // A version already waiting for this schedule gives up its place to this one.
        let slot_key = prompt_linked::slot_key(&cfg.name, name);
        if let Some(old) = rs
            .get(&slot_key)
            .await?
            .and_then(|v| serde_json::from_value::<Pending>(v).ok())
            .filter(|p| p.version != to)
        {
            if let std::collections::btree_map::Entry::Vacant(e) = others.entry(old.version) {
                if let Some(l) = prompt_linked::get(rs, name, old.version).await? {
                    e.insert(l);
                }
            }
            if let Some(o) = others.get_mut(&old.version) {
                for x in o
                    .schedules
                    .iter_mut()
                    .filter(|x| x.schedule == cfg.name && x.state == LinkedState::Pending)
                {
                    x.state = LinkedState::Superseded;
                    x.superseded_by = Some(to);
                    x.at = now;
                }
                prompt_linked::summarize(o);
            }
            tracing::info!(schedule = %cfg.name, prompt = %name, version = old.version, by = to, "pending linked run superseded");
            remove.push(slot_key.clone());
        }
        if crate::scheduler::is_busy(state, &cfg.name).await? {
            entry.state = LinkedState::Pending;
            slots.push(Pending {
                schedule: cfg.name.clone(),
                prompt: name.to_string(),
                version: to,
                at: now,
            });
            remove.retain(|k| k != &slot_key);
            tracing::info!(schedule = %cfg.name, prompt = %name, version = to, "linked schedule busy: version pending");
            continue;
        }
        cfg.env
            .insert(PROMPT_ENV.to_string(), format!("{name}@{to}"));
        let run = crate::scheduler::start_now(arc.clone(), cfg.clone()).await;
        entry.state = LinkedState::Started;
        entry.run = Some(run.id);
    }
    prompt_linked::summarize(&mut record);
    let mut versions: Vec<(u32, &LinkedVersion)> = others.iter().map(|(v, l)| (*v, l)).collect();
    versions.push((to, &record));
    let slots: Vec<&Pending> = slots.iter().collect();
    prompt_linked::save(rs, name, &versions, &slots, remove).await?;
    Ok(Some(record))
}

/// Starts the versions waiting in pending slots whose schedule is free now: when a schedule run
/// ends, and on every monitor tick (which covers slots left by an engine that stopped). A slot
/// whose prompt version is gone, or whose schedule is disabled or no longer configured, is
/// dropped and its version marked `not_started`. Failures are logged. (Boxed: a run it starts
/// calls it again when it ends.)
pub fn start_pending(
    state: &AppState,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
    Box::pin(async move {
        if let Err(e) = try_start_pending(state).await {
            tracing::warn!(error = %e, "starting pending linked schedules failed");
        }
    })
}

async fn try_start_pending(state: &AppState) -> vigily_core::Result<()> {
    let rs = &*state.records;
    let Some(arc) = state.arc() else {
        return Ok(());
    };
    let _one = state.linked_lock.lock().await;
    for p in prompt_linked::slots(rs).await? {
        let key = prompt_linked::slot_key(&p.schedule, &p.prompt);
        if crate::scheduler::is_busy(state, &p.schedule).await? {
            continue;
        }
        let mut record = prompt_linked::get(rs, &p.prompt, p.version).await?;
        let cfg = state
            .config
            .schedule
            .iter()
            .find(|c| c.name == p.schedule && c.enabled)
            .cloned();
        let exists = version(state, &p.prompt, p.version).await.is_ok();
        let now = now_micros();
        let entry = record.as_mut().and_then(|l| {
            l.schedules
                .iter_mut()
                .find(|x| x.schedule == p.schedule && x.state == LinkedState::Pending)
        });
        match (cfg, exists, entry) {
            (Some(mut cfg), true, Some(entry)) => {
                cfg.env.insert(
                    PROMPT_ENV.to_string(),
                    format!("{}@{}", p.prompt, p.version),
                );
                let run = crate::scheduler::start_now(arc.clone(), cfg).await;
                tracing::info!(schedule = %p.schedule, prompt = %p.prompt, version = p.version, "pending linked schedule started");
                entry.state = LinkedState::Started;
                entry.run = Some(run.id);
                entry.at = now;
            }
            (_, _, Some(entry)) => {
                entry.state = LinkedState::NotStarted;
                entry.at = now;
            }
            // The record no longer waits on this slot (or is gone): only the slot goes.
            (_, _, None) => {}
        }
        let rows: Vec<(u32, &LinkedVersion)> = match record.as_mut() {
            Some(l) => {
                prompt_linked::summarize(l);
                vec![(p.version, &*l)]
            }
            None => Vec::new(),
        };
        prompt_linked::save(rs, &p.prompt, &rows, &[], vec![key]).await?;
    }
    Ok(())
}

/// Whether any verdict on version `to` carries behavioural evidence.
async fn behaviour_known(rs: &dyn RecordStore, name: &str, to: u32) -> vigily_core::Result<bool> {
    Ok(prompt_drift::all_cached(rs, name)
        .await?
        .iter()
        .any(|d| d.to == to && d.behaviour.is_some()))
}

async fn hold(rs: &dyn RecordStore, h: &Held, from: u32) -> vigily_core::Result<()> {
    let name = h.alert.prompt.clone().unwrap_or_default();
    let key = format!("prp/{}/{from:010}-{:010}", esc(&name), h.to);
    let v = serde_json::to_value(h).map_err(|e| vigily_core::Error::Storage(e.to_string()))?;
    rs.put(vec![(key, v)]).await?;
    rs.flush().await
}

/// The alerts of a verdict's behavioural evidence (see the module documentation).
pub fn behaviour_alerts(d: &PromptDrift, notify_on: &[BehaviourVerdict]) -> Vec<Alert> {
    let wanted = |v: BehaviourVerdict| v == BehaviourVerdict::Regressed || notify_on.contains(&v);
    let mut out = Vec::new();
    let mut alert =
        |what: String, key: String, verdict: BehaviourVerdict, critical: bool, line: String| {
            let mut a = static_alert(d);
            a.severity = if critical && verdict == BehaviourVerdict::Regressed {
                Severity::Critical
            } else {
                Severity::Warning
            };
            a.title = format!("{} v{}: {what} against {}", d.name, d.to, against(d));
            a.detail = line;
            a.dedupe = format!("prompt/{}/{}->{}/behaviour/{key}", d.name, d.from, d.to);
            if let Some(p) = a.prompt_drift.as_mut() {
                p.behaviour = Some(verdict);
            }
            out.push(a);
        };
    for c in &d.checks {
        let DriftCheck::Behaviour(b) = c else {
            continue;
        };
        let traces = b.source == BehaviourSource::Traces;
        for x in b.scores.iter().filter(|x| wanted(x.verdict)) {
            let verb = match x.verdict {
                BehaviourVerdict::Regressed => format!("{} fell", x.score),
                BehaviourVerdict::Improved => format!("{} rose", x.score),
                BehaviourVerdict::NoChange => format!("{} held", x.score),
                BehaviourVerdict::Insufficient => format!("{} could not be judged", x.score),
            };
            let line = match x.verdict {
                BehaviourVerdict::Insufficient => {
                    format!("{}: {}.", x.score, x.note.clone().unwrap_or_default())
                }
                _ if traces => format!(
                    "{} went from {:.3} to {:.3} on {} scored production traces after the move \
                     (p {} adjusted, r = {:.2}). {}",
                    x.score,
                    x.from,
                    x.to,
                    x.n,
                    x.p_adjusted
                        .map_or_else(|| "n/a".into(), prompt_drift::p_text),
                    x.rank_biserial.unwrap_or(0.0),
                    prompt_traces::OBSERVATIONAL
                ),
                _ => format!(
                    "{} went from {:.3} to {:.3} on {} matched items (p {} adjusted, r = {:.2}); \
                     {} items that passed before fail now.",
                    x.score,
                    x.from,
                    x.to,
                    x.n,
                    x.p_adjusted
                        .map_or_else(|| "n/a".into(), prompt_drift::p_text),
                    x.rank_biserial.unwrap_or(0.0),
                    x.regressions
                ),
            };
            alert(
                verb,
                x.score.clone(),
                x.verdict,
                x.delta.abs() >= 2.0 * x.min_effect,
                line,
            );
        }
        for g in b.segments.iter().filter(|g| wanted(g.verdict)) {
            let min = b
                .scores
                .iter()
                .find(|x| x.score == g.score)
                .map_or(f64::INFINITY, |x| x.min_effect);
            let verb = if g.delta < 0.0 { "fell" } else { "rose" };
            let line = format!(
                "For {}={}, {} went from {:.3} to {:.3} on {} matched items (p {} adjusted).",
                g.key,
                g.value,
                g.score,
                g.from,
                g.to,
                g.n,
                g.p_adjusted
                    .map_or_else(|| "n/a".into(), prompt_drift::p_text),
            );
            alert(
                format!("{} {verb} for {}={}", g.score, g.key, g.value),
                format!("{}@{}={}", g.score, g.key, g.value),
                g.verdict,
                g.delta.abs() >= 2.0 * min,
                line,
            );
        }
    }
    out
}

/// The alert of a verdict's output descriptors, when one of them drifted.
pub fn outputs_alert(d: &PromptDrift) -> Option<Alert> {
    let o = d.checks.iter().find_map(|c| match c {
        DriftCheck::Outputs(o) if o.level == Level::Drift => Some(o),
        _ => None,
    })?;
    let mut a = static_alert(d);
    a.severity = Severity::Warning;
    let names: Vec<&str> = o
        .features
        .iter()
        .filter(|f| f.level == Level::Drift)
        .map(|f| f.feature.as_str())
        .collect();
    a.title = format!(
        "{} v{}: outputs shifted against {} ({})",
        d.name,
        d.to,
        against(d),
        names.join(", ")
    );
    let lines: Vec<&String> = d
        .explanation
        .iter()
        .filter(|l| l.starts_with("Outputs: "))
        .collect();
    a.detail = format!(
        "{} {} outputs before the move, {} after.",
        lines
            .iter()
            .map(|l| l.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        o.windows.n_from,
        o.windows.n_to
    );
    a.dedupe = format!("prompt/{}/{}->{}/outputs", d.name, d.from, d.to);
    Some(a)
}

/// One monitor tick for prompts: behavioural verdicts of newly evaluated versions, production
/// evidence around label moves, then held static alerts. Returns the number of new alerts;
/// failures are logged.
pub async fn tick(state: &AppState, seen: &Mutex<HashMap<String, String>>) -> usize {
    let mut raised = 0;
    start_pending(state).await;
    match behaviour_tick(state, seen).await {
        Ok(n) => raised += n,
        Err(e) => tracing::warn!(error = %e, "prompt behaviour check failed"),
    }
    match traces_tick(state, seen).await {
        Ok(n) => raised += n,
        Err(e) => tracing::warn!(error = %e, "prompt production evidence check failed"),
    }
    match held_tick(state).await {
        Ok(n) => raised += n,
        Err(e) => tracing::warn!(error = %e, "held prompt alerts check failed"),
    }
    raised
}

async fn behaviour_tick(
    state: &AppState,
    seen: &Mutex<HashMap<String, String>>,
) -> vigily_core::Result<usize> {
    let rs = &*state.records;
    let snap = state.catalog.snapshot();
    let settings = prompt_drift::settings(rs).await?;
    let cfg = crate::monitor::drift_config(state);
    let mut raised = 0;
    for p in prompts::prompts(rs, &PromptsQuery::default()).await? {
        let sig = prompt_behaviour::signature(&snap, &p.name);
        if sig.is_empty() || seen.lock().get(&p.name) == Some(&sig) {
            continue;
        }
        let eff = settings.effective(&p.name);
        let label_versions: Vec<u32> = eff
            .watched_labels
            .iter()
            .filter_map(|l| p.labels.get(l).copied())
            .collect();
        let mut newest: Option<PromptDrift> = None;
        for (from, to) in prompt_behaviour::evaluated_pairs(&snap, &p.name, &label_versions) {
            if to > p.latest_version || from > p.latest_version {
                continue;
            }
            let checks =
                prompt_behaviour::behaviour(rs, &snap, &p.name, from, to, &cfg, eff.window).await?;
            if checks.is_empty() {
                continue;
            }
            let (a, b) = (
                version(state, &p.name, from).await?,
                version(state, &p.name, to).await?,
            );
            let pair = prompt_drift::pair_name(&p, from, to, &eff.watched_labels);
            let d = prompt_drift::compare_cached(rs, &a, &b, &pair, &eff.thresholds).await?;
            let d = prompt_drift::with_behaviour(d, checks);
            prompt_drift::store(rs, &d).await?;
            for alert in behaviour_alerts(&d, &eff.notify_on) {
                raised += crate::monitor::notify(state, alert).await as usize;
            }
            if newest.as_ref().is_none_or(|n| d.to >= n.to) {
                newest = Some(d);
            }
        }
        if let Some(d) = newest {
            let current = prompt_drift::summary(rs, &p.name).await?;
            if current.is_none_or(|c| d.to >= c.to) {
                prompt_drift::put_summary(rs, &p.name, &DriftSummary::from(&d)).await?;
            }
        }
        let (n, complete) = trend_alerts(state, &snap, &p.name, &cfg, eff.window).await;
        raised += n;
        // A run whose results are still arriving is looked at again on the next tick.
        if complete {
            seen.lock().insert(p.name.clone(), sig);
        }
    }
    Ok(raised)
}

/// Compares the versions around recent moves of watched labels on production evidence (see the
/// module documentation).
async fn traces_tick(
    state: &AppState,
    seen: &Mutex<HashMap<String, String>>,
) -> vigily_core::Result<usize> {
    let rs = &*state.records;
    let settings = prompt_drift::settings(rs).await?;
    let cfg = crate::monitor::drift_config(state);
    let now = now_micros();
    let mut raised = 0;
    for p in prompts::prompts(rs, &PromptsQuery::default()).await? {
        let eff = settings.effective(&p.name);
        let days = eff.trace_window_days.max(1);
        let horizon = now - 2 * i64::from(days) * 86_400_000_000;
        let events = prompts::events(rs, &p.name).await?;
        let moves: Vec<prompt_traces::Move> =
            prompt_traces::label_moves(&events, &eff.watched_labels)
                .into_iter()
                .filter(|m| {
                    m.at >= horizon && m.from <= p.latest_version && m.to <= p.latest_version
                })
                .collect();
        if moves.is_empty() {
            continue;
        }
        // Checked again only when the evidence grew or a window closed.
        let mut sig = format!("{}/{}|", eff.min_traces, days);
        for m in &moves {
            let w = prompt_traces::windows(m, days, now);
            let count = |v: u32| PromptRef {
                name: p.name.clone(),
                version: v,
            };
            sig.push_str(&format!(
                "{}:{}>{}@{}:{}:{}:{};",
                m.label,
                m.from,
                m.to,
                m.at,
                w.complete,
                prompt_evidence::version_count(rs, &count(m.from)).await?,
                prompt_evidence::version_count(rs, &count(m.to)).await?
            ));
        }
        let key = format!("traces:{}", p.name);
        if seen.lock().get(&key) == Some(&sig) {
            continue;
        }
        let mut newest: Option<PromptDrift> = None;
        for m in &moves {
            let (a, b) = (
                version(state, &p.name, m.from).await?,
                version(state, &p.name, m.to).await?,
            );
            let pair = prompt_drift::label_pair(&m.label);
            let d = prompt_drift::compare_cached(rs, &a, &b, &pair, &eff.thresholds).await?;
            // Eval runs speak for the pair when they compared it; traces add the outputs.
            let behaviour = if prompt_drift::has_eval_evidence(&d) {
                None
            } else {
                prompt_traces::behaviour(rs, &p.name, m, &cfg, days, eff.min_traces, now).await?
            };
            let outputs = prompt_traces::outputs(rs, &p.name, m, cfg.q, days, now).await?;
            if behaviour.is_none() && outputs.is_none() {
                continue;
            }
            let d = prompt_drift::with_traces(d, behaviour, outputs);
            prompt_drift::store(rs, &d).await?;
            for alert in behaviour_alerts(&d, &eff.notify_on) {
                raised += crate::monitor::notify(state, alert).await as usize;
            }
            if let Some(alert) = outputs_alert(&d) {
                raised += crate::monitor::notify(state, alert).await as usize;
            }
            if d.behaviour.is_some() && newest.as_ref().is_none_or(|n| d.to >= n.to) {
                newest = Some(d);
            }
        }
        if let Some(d) = newest {
            let current = prompt_drift::summary(rs, &p.name).await?;
            if current.is_none_or(|c| d.to >= c.to) {
                prompt_drift::put_summary(rs, &p.name, &DriftSummary::from(&d)).await?;
            }
        }
        seen.lock().insert(key, sig);
    }
    Ok(raised)
}
/// The prompt suites of `name` that are not also an evaluation suite with the same runs (those
/// get their trend alerts from the suite).
pub fn own_prompt_suites(snap: &vigily_core::Snapshot, name: &str) -> Vec<PromptSuite> {
    let suites: Vec<BTreeSet<String>> = vigily_core::drift::suites(snap)
        .into_iter()
        .map(|s| {
            s.runs
                .into_iter()
                .filter(|r| r.status == RunStatus::Finished)
                .map(|r| r.run_id)
                .collect()
        })
        .collect();
    prompts::links(snap, &[], name, None)
        .suites
        .into_iter()
        .filter(|p| {
            let runs: BTreeSet<String> = p
                .runs
                .iter()
                .filter(|r| r.status == RunStatus::Finished)
                .map(|r| r.run_id.clone())
                .collect();
            !suites.contains(&runs)
        })
        .collect()
}

/// Slow-drift alerts of the prompt suites of `name`: a CUSUM alarm at a suite's newest finished
/// run sends a `behaviour_drift` alert with `trend: true`, the prompt and the versions at the
/// change point and the alarm, once per change (`trend/prompt/{suite}/{score}/{change run}`).
/// Answers the alerts raised, and whether every suite's newest run had its results.
async fn trend_alerts(
    state: &AppState,
    snap: &vigily_core::Snapshot,
    name: &str,
    cfg: &vigily_core::drift::DriftConfig,
    window: usize,
) -> (usize, bool) {
    let mut raised = 0;
    let mut complete = true;
    for ps in own_prompt_suites(snap, name) {
        let Some(newest) = ps
            .runs
            .iter()
            .rev()
            .find(|r| r.status == RunStatus::Finished)
        else {
            continue;
        };
        // Results may still be arriving; the tick sees the run again when they have.
        let has_results = state
            .records
            .keys(&format!("res/{}/", newest.run_id))
            .await
            .is_ok_and(|k| !k.is_empty());
        if !has_results {
            complete = false;
            continue;
        }
        for (score, t) in vigily_core::trend::prompt_suite_trends(snap, &ps, cfg, window) {
            for shift in t.shifts.iter().filter(|x| x.alarm_run == newest.run_id) {
                let change_name = ps
                    .runs
                    .iter()
                    .find(|r| r.run_id == shift.change_run)
                    .map_or_else(|| shift.change_run.clone(), |r| r.name.clone());
                let on = match (&ps.dataset, &ps.experiment) {
                    (Some(d), _) => format!("{name} ({d})"),
                    (None, Some(e)) => format!("{name} ({e})"),
                    _ => name.to_string(),
                };
                let mut alert = crate::monitor::trend_alert(&t, shift, &on, &change_name);
                alert.suite = Some(ps.key.clone());
                alert.experiment = ps.experiment.clone();
                alert.prompt = Some(name.to_string());
                if let (Some(from), Some(to)) = (shift.from_version, shift.to_version) {
                    alert.prompt_versions = Some(VersionPair { from, to });
                    alert.title = format!("{} (v{from} → v{to})", alert.title);
                }
                alert.dedupe = format!("trend/prompt/{}/{score}/{}", ps.key, shift.change_run);
                raised += crate::monitor::notify(state, alert).await as usize;
            }
        }
    }
    (raised, complete)
}

async fn held_tick(state: &AppState) -> vigily_core::Result<usize> {
    let rs = &*state.records;
    let mut raised = 0;
    for (key, v) in rs.scan("prp/").await? {
        let Ok(h) = serde_json::from_value::<Held>(v) else {
            rs.delete(vec![key]).await?;
            continue;
        };
        let name = h.alert.prompt.clone().unwrap_or_default();
        if behaviour_known(rs, &name, h.to).await? {
            tracing::info!(prompt = %name, version = h.to, "held static prompt alert suppressed by the evaluation");
            rs.delete(vec![key]).await?;
            continue;
        }
        let record = prompt_linked::get(rs, &name, h.to).await?;
        let runs = record.as_ref().map_or_else(|| h.runs.clone(), started_runs);
        let mut ended = !record
            .as_ref()
            .is_some_and(|l| l.schedules.iter().any(|x| x.state == LinkedState::Pending));
        for (schedule, id) in &runs {
            let runs = evals::schedule_runs(rs, schedule).await?;
            if runs
                .iter()
                .any(|r| &r.id == id && r.status == ScheduleRunStatus::Running)
            {
                ended = false;
            }
        }
        if ended || now_micros() >= h.due {
            let mut alert = h.alert.clone();
            for x in record.iter().flat_map(|l| &l.schedules) {
                if let (LinkedState::Superseded, Some(by)) = (x.state, x.superseded_by) {
                    alert.detail = format!(
                        "{} v{} was not evaluated: v{by} took its place while {} was running.",
                        alert.detail.trim_end(),
                        h.to,
                        x.schedule
                    );
                }
            }
            raised += crate::monitor::notify(state, alert).await as usize;
            rs.delete(vec![key]).await?;
        }
    }
    rs.flush().await?;
    Ok(raised)
}
