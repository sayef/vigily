//! Two prompt versions compared on production evidence: the scores and the output descriptors of
//! traces (sent to vigily or imported) that used each version, in the windows before and after a
//! watched label moved from one to the other.
//!
//! **Scores** (behavioural evidence from traces). When a watched label moves from version A to B
//! at time t, the traces of A that started in the `trace_window_days` before t (7 by default) are
//! compared with the traces of B that started in the `trace_window_days` after t (and before the
//! label's next move). The window before is not cut at the label's previous move: imported labels
//! are recorded when the connector first saw them, after traffic it backfilled. A trace's scores of one name
//! are averaged, so each trace counts once. The two windows hold different traces, so per score:
//!
//! - test: Mann–Whitney U, one-sided in the direction the score moved; effect size: the
//!   rank-biserial correlation; power: the two-sample minimum detectable effect at α = 0.05 and
//!   80 % power;
//! - multiplicity: Benjamini–Hochberg at q across the scores;
//! - decision: as for prompt suites ([`crate::prompt_behaviour`]), and `insufficient` while a
//!   window holds fewer than `min_traces` (50) scored traces.
//!
//! The verdict is observational: the traffic of the two windows may differ (the day of the week,
//! a campaign, the users), and its explanation says so. The engine uses it only for pairs that no
//! eval run compares.
//!
//! **Outputs.** The same windows' output descriptors ([`crate::descriptors`]) are compared as
//! data-drift features ([`crate::drift::feature_drift`]): PSI and Kolmogorov–Smirnov for counts
//! (`output_tokens`, `tool_calls`), Jensen–Shannon and chi-squared for shares (`refusal`,
//! `json_valid`, `schema_valid`, as yes or no) and `tool_mix`, at least 100 outputs a side,
//! Benjamini–Hochberg across the descriptors.

use std::collections::BTreeMap;

use serde_json::Value;
use vigily_api::evals::FeatureSample;
use vigily_api::prompt_drift::{
    BehaviourCheck, BehaviourSource, BehaviourVerdict, OutputsCheck, PromptOutputs, ScoreChange,
    ScoreMean, TraceWindows, VersionOutputs, TRACES_SUITE,
};
use vigily_api::prompts::{PromptAction, PromptEvent, PromptRef};

use crate::drift::{self, BehaviourDrift, Draft, DriftConfig, Level, ScoreMeta, TestResult};
use crate::error::Result;
use crate::prompt_behaviour::{judge, MDE_ALPHA};
use crate::prompt_evidence::{version_outputs, version_scores};
use crate::records::RecordStore;
use crate::stats;

/// Microseconds in a day.
const DAY: i64 = 86_400_000_000;

/// The caveat every verdict from traces carries.
pub const OBSERVATIONAL: &str =
    "Observational: production traffic may differ between the windows before and after the move.";

/// A watched label's move from one version to another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Move {
    pub label: String,
    pub from: u32,
    pub to: u32,
    /// UTC microseconds.
    pub at: i64,
    /// The label's next move or removal, if any.
    pub until: Option<i64>,
}

/// The moves of the watched labels, oldest first: each event that pointed a label at another
/// version than before.
pub fn label_moves(events: &[PromptEvent], watched: &[String]) -> Vec<Move> {
    let mut out = Vec::new();
    for label in watched {
        let mut evs: Vec<&PromptEvent> = events
            .iter()
            .filter(|e| {
                e.label.as_deref() == Some(label.as_str())
                    && matches!(e.action, PromptAction::Labelled | PromptAction::Unlabelled)
            })
            .collect();
        evs.sort_by_key(|e| e.at);
        for (i, e) in evs.iter().enumerate() {
            let Some(from) = e.previous else { continue };
            if e.action != PromptAction::Labelled || from == e.version {
                continue;
            }
            out.push(Move {
                label: label.clone(),
                from,
                to: e.version,
                at: e.at,
                until: evs.get(i + 1).map(|n| n.at),
            });
        }
    }
    out.sort_by_key(|m| m.at);
    out
}

/// The windows of a move at `now`: `[from_start, at)` and `[at, to_end)`.
pub fn windows(m: &Move, days: u32, now: i64) -> TraceWindows {
    let span = i64::from(days.max(1)) * DAY;
    let from_start = m.at - span;
    let close = (m.at + span).min(m.until.unwrap_or(i64::MAX));
    TraceWindows {
        label: m.label.clone(),
        moved_at: m.at,
        from_start,
        to_end: close.min(now),
        complete: now >= close,
        n_from: 0,
        n_to: 0,
    }
}

/// Each trace's mean of each score in `[start, end)`, by score name.
fn per_trace(
    scores: &[crate::prompt_evidence::IndexedScore],
    start: i64,
    end: i64,
) -> BTreeMap<String, Vec<f64>> {
    let mut acc: BTreeMap<(&str, &str), (f64, usize)> = BTreeMap::new();
    for s in scores
        .iter()
        .filter(|s| s.trace_at >= start && s.trace_at < end && s.value.is_finite())
    {
        let e = acc.entry((s.name.as_str(), s.trace.as_str())).or_default();
        e.0 += s.value;
        e.1 += 1;
    }
    let mut out: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for ((name, _), (sum, n)) in acc {
        out.entry(name.to_string())
            .or_default()
            .push(sum / n as f64);
    }
    out
}

/// The unpaired comparison of one score: Mann–Whitney U, as the drift checks do it for runs
/// whose items do not match.
fn draft(score: &str, cur: &[f64], bas: &[f64], cfg: &DriftConfig) -> Draft {
    let (higher, direction_from) = drift::direction(score, &ScoreMeta::default());
    let test = stats::mann_whitney(cur, bas).map(|t| TestResult {
        name: "mann-whitney u".into(),
        statistic: t.u,
        z: t.z,
        p: t.p,
        n: None,
    });
    let (cm, bm) = (stats::mean(cur), stats::mean(bas));
    let delta = cm - bm;
    Draft {
        d: BehaviourDrift {
            score: score.to_string(),
            run_id: String::new(),
            baseline_runs: Vec::new(),
            higher_is_better: higher,
            paired: false,
            n_current: cur.len(),
            n_baseline: bas.len(),
            current_mean: cm,
            baseline_mean: bm,
            baseline_std: stats::std_dev(bas),
            delta,
            ci: stats::bootstrap_mean_diff(cur, bas, 1000, 0x6b69_7465),
            p_adjusted: test.as_ref().map(|t| t.p),
            test,
            adjustment: None,
            effect_size: stats::rank_biserial(cur, bas),
            mde: stats::mde_two_sample(
                stats::std_dev(cur),
                cur.len(),
                stats::std_dev(bas),
                bas.len(),
                MDE_ALPHA,
                drift::POWER,
            ),
            min_effect: Some(cfg.min_effect),
            insufficient: false,
            note: None,
            direction_from: Some(direction_from.into()),
            gate: false,
            worse: if higher { delta < 0.0 } else { delta > 0.0 },
            drifted: false,
            previous_run: None,
            regressions: Vec::new(),
            fixed: Vec::new(),
            segments: Vec::new(),
        },
        informative: cur.len().min(bas.len()),
    }
}

/// The behavioural verdict of move `m` from production scores, or `None` when neither window
/// has a numeric or boolean score that the other has too.
pub async fn behaviour(
    rs: &dyn RecordStore,
    name: &str,
    m: &Move,
    cfg: &DriftConfig,
    days: u32,
    min_traces: usize,
    now: i64,
) -> Result<Option<BehaviourCheck>> {
    let mut w = windows(m, days, now);
    let reference = |v: u32| PromptRef {
        name: name.to_string(),
        version: v,
    };
    let before = per_trace(
        &version_scores(rs, &reference(m.from)).await?,
        w.from_start,
        m.at,
    );
    let after = per_trace(&version_scores(rs, &reference(m.to)).await?, m.at, w.to_end);
    let names: Vec<&String> = after.keys().filter(|k| before.contains_key(*k)).collect();
    if names.is_empty() {
        return Ok(None);
    }
    w.n_from = names.iter().map(|k| before[*k].len()).max().unwrap_or(0);
    w.n_to = names.iter().map(|k| after[*k].len()).max().unwrap_or(0);
    // Scores with enough traces on both sides are tested and corrected together.
    let mut tested = Vec::new();
    let mut scores: Vec<Option<ScoreChange>> = Vec::new();
    for k in &names {
        let (a, b) = (&before[*k], &after[*k]);
        if a.len() < min_traces || b.len() < min_traces {
            let (higher, _) = drift::direction(k, &ScoreMeta::default());
            let (fm, tm) = (stats::mean(a), stats::mean(b));
            scores.push(Some(ScoreChange {
                score: (*k).clone(),
                verdict: BehaviourVerdict::Insufficient,
                from: fm,
                to: tm,
                delta: tm - fm,
                n: b.len(),
                higher_is_better: higher,
                test: None,
                p: None,
                p_adjusted: None,
                rank_biserial: None,
                mde: None,
                min_effect: cfg.min_effect,
                regressions: 0,
                fixed: 0,
                note: Some(format!(
                    "{} scored traces before the move and {} after; the comparison needs \
                     {min_traces} on each side",
                    a.len(),
                    b.len()
                )),
            }));
            continue;
        }
        tested.push(draft(k, b, a, cfg));
        scores.push(None);
    }
    let refs: Vec<&Draft> = tested.iter().collect();
    let mut judged = judge(&refs, cfg.q, cfg.min_effect).into_iter();
    let mut drafts = tested.iter();
    let scores: Vec<ScoreChange> = scores
        .into_iter()
        .map(|s| {
            s.unwrap_or_else(|| {
                let d = &drafts.next().expect("one draft per tested score").d;
                let j = judged.next().expect("one judgement per draft");
                ScoreChange {
                    score: d.score.clone(),
                    verdict: j.verdict,
                    from: d.baseline_mean,
                    to: d.current_mean,
                    delta: d.delta,
                    n: d.n_current,
                    higher_is_better: d.higher_is_better,
                    test: d.test.as_ref().map(|t| t.name.clone()),
                    p: j.p,
                    p_adjusted: j.p_adjusted,
                    rank_biserial: d.effect_size,
                    mde: d.mde,
                    min_effect: d.min_effect.unwrap_or(cfg.min_effect),
                    regressions: 0,
                    fixed: 0,
                    note: j.note.map(|n| n.replace(" items", " scored traces")),
                }
            })
        })
        .collect();
    let verdict = crate::prompt_drift::combine(scores.iter().map(|s| s.verdict))
        .unwrap_or(BehaviourVerdict::Insufficient);
    Ok(Some(BehaviourCheck {
        verdict,
        suite: TRACES_SUITE.into(),
        experiment: None,
        dataset: None,
        from_runs: Vec::new(),
        to_run: String::new(),
        scores,
        segments: Vec::new(),
        source: BehaviourSource::Traces,
        windows: Some(w),
    }))
}

/// The output-descriptor comparison of move `m`, or `None` when a window has no outputs.
pub async fn outputs(
    rs: &dyn RecordStore,
    name: &str,
    m: &Move,
    q: f64,
    days: u32,
    now: i64,
) -> Result<Option<OutputsCheck>> {
    let mut w = windows(m, days, now);
    let reference = |v: u32| PromptRef {
        name: name.to_string(),
        version: v,
    };
    let sample = |rows: Vec<crate::prompt_evidence::IndexedOutput>, start: i64, end: i64| {
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|o| o.at >= start && o.at < end)
            .collect();
        let mut by: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
        for o in &rows {
            for k in crate::descriptors::DESCRIPTORS {
                if let Some(v) = o.d.get(k) {
                    // Shares (refusals, valid JSON) compare as categories: a rate's change is a
                    // Jensen–Shannon divergence and a chi-squared test, not quantile bins.
                    let v = match (crate::descriptors::is_share(k), v.as_f64()) {
                        (true, Some(x)) => {
                            Value::String(if x >= 0.5 { "yes" } else { "no" }.into())
                        }
                        _ => v.clone(),
                    };
                    by.entry(k).or_default().push(v);
                }
            }
        }
        (rows.len(), by)
    };
    let (n_from, before) = sample(
        version_outputs(rs, &reference(m.from)).await?,
        w.from_start,
        m.at,
    );
    let (n_to, after) = sample(version_outputs(rs, &reference(m.to)).await?, m.at, w.to_end);
    if n_from == 0 || n_to == 0 {
        return Ok(None);
    }
    w.n_from = n_from;
    w.n_to = n_to;
    let mut features = Vec::new();
    for k in crate::descriptors::DESCRIPTORS {
        let (Some(a), Some(b)) = (before.get(k), after.get(k)) else {
            continue;
        };
        let base = FeatureSample {
            run_id: String::new(),
            feature: k.to_string(),
            values: a.clone(),
        };
        let cur = FeatureSample {
            run_id: String::new(),
            feature: k.to_string(),
            values: b.clone(),
        };
        features.push(drift::feature_drift(&[&base], &cur));
    }
    if features.is_empty() {
        return Ok(None);
    }
    drift::adjust_features(&mut features, q);
    let level = features
        .iter()
        .map(|f| f.level)
        .max_by_key(|l| match l {
            Level::Stable => 0,
            Level::Moderate => 1,
            Level::Drift => 2,
        })
        .unwrap_or(Level::Stable);
    Ok(Some(OutputsCheck {
        level,
        windows: w,
        features,
    }))
}

/// Each version's production outputs and scores over the `days` before `now`, newest version
/// first; versions without any are left out.
pub async fn summary(
    rs: &dyn RecordStore,
    name: &str,
    versions: &[u32],
    days: u32,
    now: i64,
) -> Result<PromptOutputs> {
    let since = now - i64::from(days) * DAY;
    let mut out = Vec::new();
    let mut versions = versions.to_vec();
    versions.sort_unstable_by(|a, b| b.cmp(a));
    for v in versions {
        let p = PromptRef {
            name: name.to_string(),
            version: v,
        };
        let outs: Vec<_> = version_outputs(rs, &p)
            .await?
            .into_iter()
            .filter(|o| o.at >= since)
            .collect();
        let scores = per_trace(&version_scores(rs, &p).await?, since, i64::MAX);
        if outs.is_empty() && scores.is_empty() {
            continue;
        }
        let mut sums: BTreeMap<String, (f64, usize)> = BTreeMap::new();
        for o in &outs {
            for (k, x) in &o.d {
                if let Some(x) = x.as_f64() {
                    let e = sums.entry(k.clone()).or_default();
                    e.0 += x;
                    e.1 += 1;
                }
            }
        }
        out.push(VersionOutputs {
            version: v,
            outputs: outs.len(),
            descriptors: sums
                .into_iter()
                .map(|(k, (s, n))| (k, s / n as f64))
                .collect(),
            scores: scores
                .into_iter()
                .map(|(k, xs)| {
                    (
                        k,
                        ScoreMean {
                            mean: stats::mean(&xs),
                            n: xs.len(),
                        },
                    )
                })
                .collect(),
            first_at: outs.iter().map(|o| o.at).min(),
            last_at: outs.iter().map(|o| o.at).max(),
        });
    }
    Ok(PromptOutputs {
        name: name.to_string(),
        days,
        versions: out,
    })
}
