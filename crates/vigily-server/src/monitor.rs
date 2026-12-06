//! Drift monitoring and alerts.
//!
//! Every 30 seconds the server takes the newest finished run of each evaluation suite and checks it
//! against the suite's baseline: behaviour drift per score, data drift per logged feature (see
//! [`vigily_core::drift`]). A detected drift raises an alert once (alerts are de-duplicated by
//! suite, run and score or feature), carrying how many runs in a row drifted on the same score or
//! feature, so routing rules can wait for a drift to persist. Failed schedules raise alerts too
//! (see [`crate::scheduler`]).
//!
//! **Slow drift.** The same check runs a CUSUM on each score's per-run means (see
//! [`vigily_core::trend`]). When the newest run takes it across its limit, and that run's own test
//! ran (its results arrived) without finding drift on the score, a `behaviour_drift` alert with `trend: true` and the
//! estimated `change_point` goes out once per change (dedupe `trend/{suite}/{score}/{change run}`),
//! critical when the shift is at least twice the score's minimum effect.
//!
//! The same tick checks prompts ([`crate::prompt_watch::tick`]): the behaviour of prompt versions
//! evaluated in a prompt suite, and static prompt alerts held while linked schedules run.
//!
//! Each new alert is routed to notification channels by the routing rules ([`crate::rules`]) and
//! delivered by [`crate::delivery`]. A configured `alerts.webhook` is one of those channels.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use vigily_api::evals::ChangePoint;
use vigily_core::drift::{self, DriftConfig, Level};
use vigily_core::evals::{self, Alert, AlertKind, Severity};
use vigily_core::trend;
use vigily_core::RunStatus;

use crate::AppState;

pub const CHECK_EVERY: Duration = Duration::from_secs(30);

/// Stores an alert (once per dedupe key) and queues it for its channels. Returns true when the
/// alert is new.
pub async fn notify(state: &AppState, alert: Alert) -> bool {
    let stored = match evals::raise_alert(&*state.records, alert).await {
        Ok(Some(a)) => a,
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!(error = %e, "could not store an alert");
            return false;
        }
    };
    tracing::warn!(title = %stored.title, "alert");
    // Queued for the channels the routing rules name; the delivery worker sends them.
    crate::rules::dispatch(state, &stored).await;
    true
}

/// The result count each suite's newest run had when it was last checked. A run is checked again
/// when its count changes (its results were still being written) and after a failed check.
#[derive(Default)]
pub struct Checked(
    Mutex<std::collections::HashMap<String, usize>>,
    /// Each prompt's finished eval runs when its behaviour was last checked.
    pub(crate) Mutex<std::collections::HashMap<String, String>>,
);

/// Starts the periodic drift check.
pub fn start(state: Arc<AppState>) {
    tokio::spawn(async move {
        let checked = Checked::default();
        loop {
            if let Err(e) = check(&state, &checked).await {
                tracing::warn!(error = %e, "drift check failed");
            }
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

fn fmt(v: f64) -> String {
    format!("{v:.3}")
}

/// Checks the newest finished run of every suite whose results changed since its last check.
/// Returns the number of new alerts. An error in one suite is logged and leaves the others unaffected.
pub async fn check(state: &AppState, checked: &Checked) -> vigily_core::Result<usize> {
    state.records.refresh().await?;
    let snap = state.catalog.snapshot();
    let cfg = drift_config(state);
    let mut raised = 0;
    for suite in suites_of(state, &snap) {
        match check_suite(state, &suite, checked, cfg).await {
            Ok(n) => raised += n,
            Err(e) => {
                tracing::warn!(suite = %suite.key, error = %e, "drift check of a suite failed")
            }
        }
    }
    raised += crate::prompt_watch::tick(state, &checked.1).await;
    Ok(raised)
}

async fn check_suite(
    state: &AppState,
    suite: &drift::Suite,
    checked: &Checked,
    cfg: DriftConfig,
) -> vigily_core::Result<usize> {
    let Some(run) = suite
        .runs
        .iter()
        .rev()
        .find(|r| r.status == RunStatus::Finished)
    else {
        return Ok(0);
    };
    let key = format!("{}/{}", suite.key, run.run_id);
    let count = state
        .records
        .keys(&format!("res/{}/", run.run_id))
        .await?
        .len()
        + state
            .records
            .keys(&format!("feat/{}/", run.run_id))
            .await?
            .len();
    if checked.0.lock().get(&key) == Some(&count) {
        return Ok(0);
    }
    let mut raised = 0;
    let baseline = evals::baseline(&*state.records, &suite.key).await?;
    let label = suite_label(suite);
    let behaviour = drift::behaviour_suite(&*state.records, suite, &baseline, cfg).await?;
    let verdicts = behaviour
        .iter()
        .find(|(r, _)| *r == run.run_id)
        .map(|(_, v)| {
            v.values()
                .filter(|d| d.drifted)
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for d in verdicts {
        let score = &d.score;
        let streak = drift::behaviour_streak(&behaviour, &run.run_id, score);
        let test = d.test.as_ref().map_or_else(String::new, |t| {
            let adjusted = match (&d.adjustment, d.p_adjusted) {
                (Some(_), Some(a)) => format!(", {a:.2e} adjusted for the run's other scores"),
                _ => String::new(),
            };
            format!(", {} test p = {:.2e}{adjusted}", t.name, t.p)
        });
        let effect = d
            .effect_size
            .map_or_else(String::new, |r| format!(", effect size r = {r:.2}"));
        let min = d.min_effect.unwrap_or(cfg.min_effect);
        let in_a_row = if streak > 1 {
            format!(" {streak} runs in a row have drifted on {score}.")
        } else {
            String::new()
        };
        let segments: String = d
            .segments
            .iter()
            .filter(|x| x.drifted)
            .map(|x| {
                format!(
                    " For {}={}, {score} is {} against {} on {} items.",
                    x.key,
                    x.value,
                    fmt(x.current_mean),
                    fmt(x.baseline_mean),
                    x.n
                )
            })
            .collect();
        raised += notify(
            state,
            Alert {
                id: String::new(),
                kind: AlertKind::BehaviourDrift,
                severity: if d.delta.abs() >= 2.0 * min { Severity::Critical } else { Severity::Warning },
                title: format!("{score} dropped on {label}"),
                detail: format!(
                    "{score} is {} against {} on the same {} items over {} baseline runs (difference {}{test}{effect}). {} items that passed in the last baseline run fail now.{segments}{in_a_row}",
                    fmt(d.current_mean),
                    fmt(d.baseline_mean),
                    d.n_current,
                    d.baseline_runs.len(),
                    fmt(d.delta),
                    d.regressions.len()
                ),
                suite: Some(suite.key.clone()),
                run_id: Some(run.run_id.clone()),
                schedule: suite.schedule.clone(),
                created_at: 0,
                acknowledged_at: None,
                dedupe: format!("behaviour/{}/{}/{score}", suite.key, run.run_id),
                delivered: None,
                deliveries: None,
                experiment: suite.experiment.clone(),
                suite_name: Some(label.clone()),
                consecutive: Some(streak),
                prompt: None,
                prompt_versions: None,
                prompt_drift: None,
                trend: None,
                change_point: None,
            },
        )
        .await as usize;
    }
    // The run's own verdict per score: `true` when it drifted.
    let judged: std::collections::HashMap<String, bool> = behaviour
        .iter()
        .find(|(r, _)| *r == run.run_id)
        .map(|(_, v)| v.values().map(|d| (d.score.clone(), d.drifted)).collect())
        .unwrap_or_default();
    for (score, t) in trend::suite_trends(suite, &baseline, &cfg) {
        // Only after the run's own test ran (its results may still be arriving), and found
        // nothing: a drop it found has its own alert.
        if judged.get(&score) != Some(&false) {
            continue;
        }
        for shift in t.shifts.iter().filter(|x| x.alarm_run == run.run_id) {
            let change_name = suite
                .runs
                .iter()
                .find(|r| r.run_id == shift.change_run)
                .map_or_else(|| shift.change_run.clone(), |r| r.name.clone());
            let mut alert = trend_alert(&t, shift, &label, &change_name);
            alert.suite = Some(suite.key.clone());
            alert.run_id = Some(run.run_id.clone());
            alert.schedule = suite.schedule.clone();
            alert.experiment = suite.experiment.clone();
            alert.dedupe = format!("trend/{}/{score}/{}", suite.key, shift.change_run);
            raised += notify(state, alert).await as usize;
        }
    }
    let data = drift::data_history(&*state.records, suite, &baseline, cfg).await?;
    let features: &[drift::FeatureDrift] = data
        .iter()
        .find(|(r, _, _)| *r == run.run_id)
        .map_or(&[], |(_, _, f)| f.as_slice());
    let compared = features.iter().filter(|f| !f.insufficient).count();
    let drifting = features.iter().filter(|f| f.level == Level::Drift).count();
    // Many features moving together is a changed input population, not a noisy feature: at least
    // `CRITICAL_SHARE` of the features compared, and at least two of them.
    let widespread = drifting >= 2 && drifting as f64 >= drift::CRITICAL_SHARE * compared as f64;
    for f in features {
        if f.level != Level::Drift {
            continue;
        }
        let measure = match (f.psi, f.js, &f.note) {
            (Some(p), _, _) => format!("PSI {p:.2} (drift above {})", drift::PSI_DRIFT),
            (_, Some(j), _) => format!(
                "Jensen–Shannon divergence {j:.2} (drift above {})",
                drift::JS_DRIFT
            ),
            (_, _, Some(n)) => n.clone(),
            _ => String::new(),
        };
        let share = if widespread {
            format!(" {drifting} of the {compared} features compared drifted in this run.")
        } else {
            String::new()
        };
        raised += notify(
            state,
            Alert {
                id: String::new(),
                kind: AlertKind::DataDrift,
                severity: if widespread {
                    Severity::Critical
                } else {
                    Severity::Warning
                },
                title: format!("Input feature {} shifted on {label}", f.feature),
                detail: format!(
                    "The distribution of {} moved against the baseline runs: {measure}.{share}",
                    f.feature
                ),
                suite: Some(suite.key.clone()),
                run_id: Some(run.run_id.clone()),
                schedule: suite.schedule.clone(),
                created_at: 0,
                acknowledged_at: None,
                dedupe: format!("data/{}/{}/{}", suite.key, run.run_id, f.feature),
                delivered: None,
                deliveries: None,
                experiment: suite.experiment.clone(),
                suite_name: Some(label.clone()),
                consecutive: Some(drift::data_streak(&data, &run.run_id, &f.feature)),
                prompt: None,
                prompt_versions: None,
                prompt_drift: None,
                trend: None,
                change_point: None,
            },
        )
        .await as usize;
    }
    checked.0.lock().insert(key, count);
    Ok(raised)
}

/// The alert of a slow drift: a `behaviour_drift` with `trend: true` and the change point. The
/// caller sets the suite, run, schedule, experiment and dedupe key. `on` names the suite (or the
/// prompt), `change_name` the run at the change point.
pub fn trend_alert(
    t: &trend::ScoreTrend,
    s: &trend::TrendShift,
    on: &str,
    change_name: &str,
) -> Alert {
    let score = &t.score;
    let min = t.min_effect.unwrap_or(0.0);
    let moving = if t.higher_is_better {
        "falling"
    } else {
        "rising"
    };
    let reference = if t.reference == "pinned" {
        "the pinned runs"
    } else {
        "its first runs"
    };
    Alert {
        id: String::new(),
        kind: AlertKind::BehaviourDrift,
        severity: if min > 0.0 && s.delta.abs() >= 2.0 * min {
            Severity::Critical
        } else {
            Severity::Warning
        },
        title: format!("{score} {moving} slowly on {on}"),
        detail: format!(
            "{score} averaged {} over the {} runs since {change_name} ({}), against {} for {reference} \
             (difference {}). No single run's test counted it as drift. The cumulative sum toward \
             worse reached {:.1} standard deviations, above its limit of {:.0} (σ = {}, allowance {} \
             = half the minimum effect {}). Pin a new baseline once the change is understood.",
            fmt(s.mean),
            s.runs,
            crate::evals_api::utc(s.change_at),
            fmt(s.target),
            fmt(s.delta),
            s.statistic,
            s.limit,
            fmt(s.sigma),
            fmt(min * trend::TREND_ALLOWANCE),
            fmt(min),
        ),
        suite: None,
        run_id: Some(s.alarm_run.clone()),
        schedule: None,
        created_at: 0,
        acknowledged_at: None,
        dedupe: String::new(),
        delivered: None,
        deliveries: None,
        experiment: None,
        suite_name: Some(on.to_string()),
        consecutive: Some(s.runs),
        prompt: None,
        prompt_versions: None,
        prompt_drift: None,
        trend: Some(true),
        change_point: Some(ChangePoint {
            run_id: s.change_run.clone(),
            created_at: s.change_at,
            version: s.from_version,
        }),
    }
}

/// The drift thresholds of the configuration.
pub fn drift_config(state: &AppState) -> DriftConfig {
    DriftConfig {
        alpha: state.config.drift.alpha,
        min_effect: state.config.drift.min_effect,
        q: state.config.drift.q,
    }
}

/// The suites of the catalog, with the engine's `[drift] segment_by`.
pub fn suites(state: &AppState) -> Vec<drift::Suite> {
    suites_of(state, &state.catalog.snapshot())
}

fn suites_of(state: &AppState, snap: &vigily_core::Snapshot) -> Vec<drift::Suite> {
    let mut s = drift::suites(snap);
    drift::add_segments(&mut s, &state.config.drift.segment_by);
    s
}

/// A suite's name for people: the target's model, name or reference, else all its values, else
/// the experiment.
pub fn suite_label(s: &drift::Suite) -> String {
    match &s.target {
        serde_json::Value::Object(m) if !m.is_empty() => ["model", "name", "ref"]
            .iter()
            .find_map(|k| m.get(*k).and_then(|v| v.as_str()).map(str::to_string))
            .unwrap_or_else(|| {
                m.values()
                    .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
                    .collect::<Vec<_>>()
                    .join(", ")
            }),
        _ => s.experiment.clone().unwrap_or_else(|| s.key.clone()),
    }
}
