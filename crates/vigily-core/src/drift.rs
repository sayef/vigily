//! Drift: is an evaluation suite's newest run worse than its baseline (behaviour drift), and have
//! the inputs it saw moved (data drift)?
//!
//! A **suite** is the eval runs that share an experiment, a target reference and a dataset name:
//! the same thing measured again and again, usually by a schedule. Each run's aggregate scores are
//! metrics named `eval/<score>`; its per-item scores are records. Each run is compared with its
//! **baseline**: pinned runs, or the last `window` finished runs before it that did not drift
//! themselves on that score.
//!
//! **Behaviour drift**, per score: items that match by id and content are paired, each item's score
//! now against its own mean over the baseline runs.
//!
//! - test: for pass/fail scores, McNemar's test (exact mid-p when every pair is two verdicts, else
//!   its z against each item's baseline pass rate); for other scores, Wilcoxon signed-rank on the
//!   differences with zeros kept by Pratt's method; Mann–Whitney U when fewer than 10 items match;
//! - effect: the mean difference with a 95 % bootstrap interval, the rank-biserial correlation, and
//!   the minimum detectable effect (80 % power at `alpha`);
//! - multiplicity: Benjamini–Hochberg across the run's scores, or Holm across its gate scores;
//! - decision: drift when the run is worse, the change is at least the score's minimum effect,
//!   `p < alpha` (0.01) and the adjusted p is below `q` (0.10; `alpha` for gates). A run that did not
//!   drift but could not have detected a change of the minimum effect is `insufficient`;
//! - direction and pass threshold: declared by the evaluator, else guessed from the score's name;
//! - regressions: items that passed in the last baseline run and fail now;
//! - segments: with `segment_by` (the run's, or the engine's `[drift] segment_by`), each score is
//!   also compared within each value of those item metadata keys that has at least 20 matched
//!   items, corrected by Benjamini–Hochberg across every segment and score of the run. A segment
//!   that drifts makes its score drift, so a regression in one language is not diluted by the
//!   others.
//!
//! **Data drift** compares one run's sampled input features with the baseline runs' pooled samples:
//! numeric features by PSI (stable below 0.1, moderate to 0.2, drift above) on up to 10 quantile
//! bins of the baseline, categorical features by Jensen–Shannon divergence (stable below 0.05,
//! moderate to 0.1, drift above) after grouping categories under 1 % on both sides. A level above
//! stable also needs the reference test (Kolmogorov–Smirnov or chi-squared) to stay significant
//! after Benjamini–Hochberg across the run's features, and, above 1 000 values per side, a normed
//! Wasserstein distance of at least 0.1. Fewer than 100 values on one side is `insufficient`.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;

use crate::catalog::{RunEntry, Snapshot};
use crate::error::Result;
use crate::evals::{self, Baseline, BaselineMode, EvalResult, FeatureSample};
use crate::model::RunStatus;
use crate::records::RecordStore;
use crate::stats::{self, ZeroMethod};

pub use vigily_api::drift::{
    BehaviourDrift, Bin, DriftConfig, FeatureDrift, Flip, Level, ScoreMeta, SegmentDrift, Suite,
    SuiteRun, TestResult, MIN_SEGMENT,
};

/// The reserved parameter under which the SDK records what an eval run evaluated.
pub const EVAL_META: &str = "__eval__";
/// Aggregate scores are metrics named `eval/<score>`.
pub const SCORE_PREFIX: &str = "eval/";

pub const PSI_MODERATE: f64 = 0.1;
pub const PSI_DRIFT: f64 = 0.2;
pub const JS_MODERATE: f64 = 0.05;
pub const JS_DRIFT: f64 = 0.1;
/// Values a feature needs on each side before its level can rise above stable.
pub const MIN_VALUES: usize = 100;
/// Categories below this share in both samples are grouped as [`OTHER`].
pub const RARE_SHARE: f64 = 0.01;
/// The label of grouped rare categories.
pub const OTHER: &str = "(other)";
/// Above this many values on each side, a numeric shift must also reach [`WASSERSTEIN_MIN`].
pub const WASSERSTEIN_N: usize = 1000;
/// The normed Wasserstein distance (in baseline standard deviations) below which a numeric shift
/// does not count; Evidently's default drift threshold for large samples.
pub const WASSERSTEIN_MIN: f64 = 0.1;
/// A data-drift alert is critical when at least this share of the compared features drift (and at
/// least two of them).
pub const CRITICAL_SHARE: f64 = 0.3;
/// Fewer items compared, or fewer informative pairs behind a large enough change, leave a
/// comparison `insufficient`: with 5 non-zero pairs a signed-rank test cannot reach p < 0.06.
pub const MIN_INFORMATIVE: usize = 6;
/// The power at which the minimum detectable effect is reported.
pub const POWER: f64 = 0.8;

fn eval_meta(e: &RunEntry) -> &Value {
    e.params.get(EVAL_META).unwrap_or(&Value::Null)
}

fn schedule_of(e: &RunEntry) -> Option<String> {
    e.params
        .get(crate::model::RUN_META)
        .and_then(|m| m.get("schedule"))
        .and_then(|s| s.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// The item metadata keys an eval run asks its scores to be compared by (`__eval__.segment_by`).
pub(crate) fn run_segment_by(e: &RunEntry) -> Vec<String> {
    eval_meta(e)
        .get("segment_by")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|k| !k.is_empty())
        .map(str::to_string)
        .collect()
}

/// Adds `keys` to every suite's `segment_by` (the engine's `[drift] segment_by`).
pub fn add_segments(suites: &mut [Suite], keys: &[String]) {
    for s in suites {
        for k in keys {
            if !s.segment_by.contains(k) {
                s.segment_by.push(k.clone());
            }
        }
    }
}

/// What the evaluators of an eval run declare about their scores, by score name.
pub(crate) fn score_meta(e: &RunEntry) -> BTreeMap<String, ScoreMeta> {
    let number = |v: &Value, k: &str| {
        v.get(k)
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite() && *x >= 0.0)
    };
    eval_meta(e)
        .get("evaluators")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let name = v.get("name")?.as_str()?;
            let m = ScoreMeta {
                higher_is_better: v.get("higher_is_better").and_then(Value::as_bool),
                pass_threshold: v
                    .get("pass_threshold")
                    .and_then(Value::as_f64)
                    .filter(|x| x.is_finite()),
                min_effect: number(v, "min_effect"),
                min_effect_rel: number(v, "min_effect_rel"),
                gate: v.get("gate").and_then(Value::as_bool).unwrap_or(false),
            };
            (!m.is_empty()).then(|| (name.to_string(), m))
        })
        .collect()
}

/// The suite key of an eval run.
pub fn suite_key(experiment: Option<&str>, target: &Value, dataset: Option<&str>) -> String {
    let s = format!(
        "{}\u{0}{}\u{0}{}",
        experiment.unwrap_or(""),
        evals::canonical_json(target),
        dataset.unwrap_or("")
    );
    evals::hash_hex(s.as_bytes())[..12].to_string()
}

/// Groups the eval runs of a snapshot into suites, newest activity first. A suite's score metadata
/// comes from its newest run's evaluators.
pub fn suites(snap: &Snapshot) -> Vec<Suite> {
    let mut map: BTreeMap<String, Suite> = BTreeMap::new();
    let mut newest_meta: HashMap<String, i64> = HashMap::new();
    for e in &snap.runs {
        if e.kind() != "eval" || e.run.archived {
            continue;
        }
        let meta = eval_meta(e);
        let dataset = meta
            .get("dataset")
            .and_then(|d| d.get("name"))
            .and_then(Value::as_str);
        let target = e.target();
        let key = suite_key(e.run.experiment.as_deref(), &target, dataset);
        let schedule = schedule_of(e);
        let s = map.entry(key.clone()).or_insert_with(|| Suite {
            key: key.clone(),
            experiment: e.run.experiment.clone(),
            target: target.clone(),
            dataset: dataset.map(str::to_string),
            schedule: None,
            runs: vec![],
            scores: vec![],
            score_meta: BTreeMap::new(),
            segment_by: vec![],
        });
        if schedule.is_some() {
            s.schedule = schedule.clone();
        }
        if newest_meta.get(&key).is_none_or(|t| *t <= e.run.created_at) {
            newest_meta.insert(key, e.run.created_at);
            s.score_meta = score_meta(e);
            s.segment_by = run_segment_by(e);
        }
        let scores: BTreeMap<String, f64> = e
            .series
            .iter()
            .filter_map(|x| {
                let name = x.series.name.strip_prefix(SCORE_PREFIX)?;
                Some((name.to_string(), x.summary.last?))
            })
            .collect();
        for k in scores.keys() {
            if !s.scores.contains(k) {
                s.scores.push(k.clone());
            }
        }
        s.runs.push(SuiteRun {
            run_id: e.run.id.clone(),
            name: e.run.display_name(),
            created_at: e.run.created_at,
            status: e.run.status,
            dataset_version: meta
                .get("dataset")
                .and_then(|d| d.get("version"))
                .and_then(Value::as_u64),
            schedule,
            scores,
        });
    }
    let mut out: Vec<Suite> = map.into_values().collect();
    for s in &mut out {
        s.runs.sort_by_key(|r| r.created_at);
        s.scores.sort();
    }
    out.sort_by_key(|s| std::cmp::Reverse(s.runs.last().map_or(0, |r| r.created_at)));
    out
}

/// The runs a run is compared with: the pinned runs, or the last `window` finished runs before it
/// that are not in `drifted`.
pub fn baseline_runs<'a>(
    suite: &'a Suite,
    run_id: &str,
    b: &Baseline,
    drifted: &HashSet<String>,
) -> Vec<&'a SuiteRun> {
    let done = |r: &&SuiteRun| r.status == RunStatus::Finished && r.run_id != run_id;
    match b.mode {
        BaselineMode::Pinned => suite
            .runs
            .iter()
            .filter(|r| b.runs.contains(&r.run_id))
            .filter(done)
            .collect(),
        BaselineMode::Rolling => {
            let pos = suite
                .runs
                .iter()
                .position(|r| r.run_id == run_id)
                .unwrap_or(suite.runs.len());
            let mut v: Vec<&SuiteRun> = suite.runs[..pos]
                .iter()
                .filter(done)
                .filter(|r| !drifted.contains(&r.run_id))
                .collect();
            let skip = v.len().saturating_sub(b.window);
            v.drain(..skip);
            v
        }
    }
}

/// One item's score in one run: value, pass verdict and the item's content hash.
#[derive(Clone, Debug)]
pub(crate) struct ItemScore {
    value: f64,
    passed: Option<bool>,
    hash: String,
}

/// Per-item scores of one run, by item id.
pub(crate) type ItemScores = HashMap<String, ItemScore>;

/// Items matched across runs must have the same id and the same content.
const MIN_PAIRS: usize = 10;

pub(crate) fn item_scores(results: &[EvalResult], score: &str) -> ItemScores {
    results
        .iter()
        .filter_map(|r| {
            let s = r.scores.iter().find(|s| s.name == score)?;
            let v = s.value.or(s.passed.map(|p| if p { 1.0 } else { 0.0 }))?;
            v.is_finite().then(|| {
                (
                    r.item_id.clone(),
                    ItemScore {
                        value: v,
                        passed: s.passed,
                        hash: r.item_hash.clone(),
                    },
                )
            })
        })
        .collect()
}

fn passed(v: &ItemScore, higher: bool, threshold: f64) -> bool {
    v.passed.unwrap_or(if higher {
        v.value >= threshold
    } else {
        v.value < threshold
    })
}

/// Each item's mean score over the baseline runs, by (id, content hash), in id order.
fn baseline_means<'a>(base: &'a [(&str, &ItemScores)]) -> BTreeMap<(&'a str, &'a str), f64> {
    let mut acc: BTreeMap<(&str, &str), (f64, usize)> = BTreeMap::new();
    for (_, m) in base {
        for (id, v) in m.iter() {
            let e = acc.entry((id.as_str(), v.hash.as_str())).or_default();
            e.0 += v.value;
            e.1 += 1;
        }
    }
    acc.into_iter()
        .map(|(k, (s, n))| (k, s / n as f64))
        .collect()
}

/// Whether higher values of a score are better, and where that came from: the evaluator's
/// declaration (`evaluator`), else the score's name (`name`, see [`lower_is_better`]).
pub fn direction(score: &str, meta: &ScoreMeta) -> (bool, &'static str) {
    match meta.higher_is_better {
        Some(h) => (h, "evaluator"),
        None => (!lower_is_better(score), "name"),
    }
}

/// The smallest change of a score that counts: the evaluator's `min_effect`, its `min_effect_rel`
/// times the baseline mean (the larger of the two when both are set), else `cfg.min_effect`.
pub fn min_effect(meta: &ScoreMeta, cfg: &DriftConfig, baseline_mean: f64) -> f64 {
    let rel = meta
        .min_effect_rel
        .map(|r| r * baseline_mean.abs())
        .filter(|x| x.is_finite());
    match (meta.min_effect, rel) {
        (Some(a), Some(r)) => a.max(r),
        (Some(a), None) => a,
        (None, Some(r)) => r,
        (None, None) => cfg.min_effect,
    }
}

/// A verdict before the run's scores are corrected for each other, with the number of pairs that
/// carry information (non-zero or discordant pairs; items per side when unpaired).
pub(crate) struct Draft {
    pub(crate) d: BehaviourDrift,
    pub(crate) informative: usize,
}

/// Compares one run's per-item scores with its baseline runs'.
///
/// Items present in both (same id and content) are paired: each item's score now against its own
/// mean over the baseline runs. Repeated baseline runs of the same items are not independent
/// samples, so they are averaged per item rather than pooled. Pass/fail scores (every value 0 or 1)
/// are tested by McNemar's test: its exact mid-p when every pair is two verdicts, else its z on the
/// differences from each item's baseline pass rate ([`stats::mcnemar_z`]). Other scores are tested
/// by a Wilcoxon signed-rank test on the differences, with zeros kept by Pratt's method. The
/// bootstrap interval resamples items. With fewer than [`MIN_PAIRS`] matched items (a changed
/// dataset), the run's scores are compared with the baseline's per-item means by a Mann–Whitney U
/// test instead. Whether the run drifted is decided by [`decide`], across the run's scores.
pub(crate) fn compare(
    score: &str,
    run_id: &str,
    current: &ItemScores,
    base: &[(&str, &ItemScores)],
    cfg: &DriftConfig,
    meta: &ScoreMeta,
) -> Option<Draft> {
    let (higher, direction_from) = direction(score, meta);
    let threshold = meta.pass_threshold.unwrap_or(0.5);
    if current.is_empty() || base.iter().all(|(_, m)| m.is_empty()) {
        return None;
    }
    let means = baseline_means(base);
    let mut ids: Vec<&String> = current.keys().collect();
    ids.sort();
    let pairs: Vec<(f64, f64)> = ids
        .iter()
        .filter_map(|id| {
            let c = &current[*id];
            means
                .get(&(id.as_str(), c.hash.as_str()))
                .map(|b| (c.value, *b))
        })
        .collect();
    let paired = pairs.len() >= MIN_PAIRS;
    // Pass/fail scores: every value 0 or 1, in this run and in each baseline run. A signed-rank
    // test does not suit them against a baseline of several runs: the differences from an item's
    // baseline pass rate are skewed (many small gains, few whole losses), so ranks follow the count
    // of small changes rather than the mean.
    let binary = |v: f64| v == 0.0 || v == 1.0;
    let pass_fail = current.values().all(|v| binary(v.value))
        && base
            .iter()
            .all(|(_, m)| m.values().all(|v| binary(v.value)));
    let verdict_pairs = pairs.iter().all(|(c, b)| binary(*c) && binary(*b));
    let (cm, bm, delta, test, ci, n_current, n_baseline);
    let (effect_size, mde, informative);
    if paired {
        let diffs: Vec<f64> = pairs.iter().map(|(c, b)| c - b).collect();
        let cur: Vec<f64> = pairs.iter().map(|p| p.0).collect();
        let bas: Vec<f64> = pairs.iter().map(|p| p.1).collect();
        if pass_fail && verdict_pairs {
            // Every pair is two verdicts: McNemar's exact mid-p on the items that flipped.
            let down = pairs.iter().filter(|(c, b)| *b == 1.0 && *c == 0.0).count();
            let up = pairs.iter().filter(|(c, b)| *b == 0.0 && *c == 1.0).count();
            test = stats::mcnemar(down, up).map(|m| TestResult {
                name: "mcnemar mid-p".into(),
                statistic: down.min(up) as f64,
                z: (up as f64 - down as f64) / ((up + down) as f64).sqrt() + 0.0,
                p: m.p_mid,
                n: Some(up + down),
            });
            informative = up + down;
        } else if pass_fail {
            // Baseline pass rates: McNemar's z on the differences.
            let t = stats::mcnemar_z(&diffs);
            test = t.map(|t| TestResult {
                name: "mcnemar z".into(),
                statistic: t.statistic,
                z: t.z,
                p: t.p,
                n: Some(t.n),
            });
            informative = t.map_or(0, |t| t.n);
        } else {
            let t = stats::wilcoxon_signed_rank_with(&diffs, ZeroMethod::Pratt);
            test = t.map(|t| TestResult {
                name: "wilcoxon signed-rank".into(),
                statistic: t.statistic,
                z: t.z,
                p: t.p,
                n: Some(t.n),
            });
            informative = t.map_or(0, |t| t.n);
        }
        // Signed like the delta: the share of change that went up for pass/fail scores, the
        // rank-biserial correlation for the others.
        effect_size = if pass_fail {
            stats::signed_share(&diffs)
        } else {
            stats::rank_biserial_paired(&diffs)
        };
        mde = stats::mde(stats::std_dev(&diffs), diffs.len(), cfg.alpha, POWER);
        cm = stats::mean(&cur);
        bm = stats::mean(&bas);
        delta = stats::mean(&diffs);
        ci = stats::bootstrap_mean(&diffs, 1000, 0x6b69_7465);
        n_current = pairs.len();
        n_baseline = pairs.len();
    } else {
        let cur: Vec<f64> = ids.iter().map(|id| current[*id].value).collect();
        let bas: Vec<f64> = means.values().copied().collect();
        test = stats::mann_whitney(&cur, &bas).map(|t| TestResult {
            name: "mann-whitney u".into(),
            statistic: t.u,
            z: t.z,
            p: t.p,
            n: None,
        });
        effect_size = stats::rank_biserial(&cur, &bas);
        mde = stats::mde_two_sample(
            stats::std_dev(&cur),
            cur.len(),
            stats::std_dev(&bas),
            bas.len(),
            cfg.alpha,
            POWER,
        );
        informative = cur.len().min(bas.len());
        cm = stats::mean(&cur);
        bm = stats::mean(&bas);
        delta = cm - bm;
        ci = stats::bootstrap_mean_diff(&cur, &bas, 1000, 0x6b69_7465);
        n_current = cur.len();
        n_baseline = bas.len();
    }
    let worse = if higher { delta < 0.0 } else { delta > 0.0 };
    let (mut regressions, mut fixed) = (Vec::new(), Vec::new());
    let previous = base.last();
    if let Some((_, prev)) = previous {
        for id in &ids {
            let a = &current[*id];
            let Some(b) = prev.get(*id).filter(|b| b.hash == a.hash) else {
                continue;
            };
            let flip = Flip {
                item_id: (*id).clone(),
                before: Some(b.value),
                after: Some(a.value),
            };
            match (passed(b, higher, threshold), passed(a, higher, threshold)) {
                (true, false) => regressions.push(flip),
                (false, true) => fixed.push(flip),
                _ => {}
            }
        }
    }
    let base_values: Vec<f64> = means.values().copied().collect();
    Some(Draft {
        d: BehaviourDrift {
            score: score.to_string(),
            run_id: run_id.to_string(),
            baseline_runs: base.iter().map(|(r, _)| r.to_string()).collect(),
            higher_is_better: higher,
            paired,
            n_current,
            n_baseline,
            current_mean: cm,
            baseline_mean: bm,
            baseline_std: stats::std_dev(&base_values),
            delta,
            ci,
            p_adjusted: test.as_ref().map(|t| t.p),
            test,
            adjustment: None,
            effect_size,
            mde,
            min_effect: Some(min_effect(meta, cfg, bm)),
            insufficient: false,
            note: None,
            direction_from: Some(direction_from.into()),
            gate: meta.gate,
            worse,
            drifted: false,
            previous_run: previous.map(|(r, _)| r.to_string()),
            regressions,
            fixed,
            segments: Vec::new(),
        },
        informative,
    })
}

/// Each item's value of each segment key, by item id: from the item metadata of the dataset
/// versions the results were scored on. Numbers and booleans become their text; other values
/// leave the item out of that key's segments.
pub(crate) type ItemSegments = HashMap<String, BTreeMap<String, String>>;

pub(crate) async fn item_segments(
    rs: &dyn RecordStore,
    results: &[EvalResult],
    keys: &[String],
) -> Result<ItemSegments> {
    let mut out = ItemSegments::new();
    if keys.is_empty() {
        return Ok(out);
    }
    let versions: std::collections::BTreeSet<(&str, u32)> = results
        .iter()
        .map(|r| (r.dataset.as_str(), r.dataset_version))
        .collect();
    for (name, version) in versions {
        let Ok(v) = evals::dataset_version(rs, name, Some(version)).await else {
            continue;
        };
        for item in evals::dataset_items(rs, &v).await? {
            let values: BTreeMap<String, String> = keys
                .iter()
                .filter_map(|k| {
                    let text = match item.metadata.get(k)? {
                        Value::String(s) => s.clone(),
                        x @ (Value::Number(_) | Value::Bool(_)) => x.to_string(),
                        _ => return None,
                    };
                    Some((k.clone(), text))
                })
                .collect();
            if !values.is_empty() {
                out.insert(item.id, values);
            }
        }
    }
    Ok(out)
}

/// One score's drafts within each segment with at least [`MIN_SEGMENT`] matched items: (key,
/// value, draft). Only paired comparisons count; a segment is never compared unpaired.
#[allow(clippy::too_many_arguments)] // the arguments of `compare`, and the segments
pub(crate) fn segment_drafts(
    score: &str,
    run_id: &str,
    current: &ItemScores,
    base: &[(&str, &ItemScores)],
    cfg: &DriftConfig,
    meta: &ScoreMeta,
    segments: &ItemSegments,
    keys: &[String],
) -> Vec<(String, String, Draft)> {
    let mut out = Vec::new();
    for key in keys {
        let values: std::collections::BTreeSet<&String> = current
            .keys()
            .filter_map(|id| segments.get(id)?.get(key))
            .collect();
        for value in values {
            let keep = |id: &String| segments.get(id).and_then(|m| m.get(key)) == Some(value);
            let cur: ItemScores = current
                .iter()
                .filter(|(id, _)| keep(id))
                .map(|(id, v)| (id.clone(), v.clone()))
                .collect();
            let filtered: Vec<ItemScores> = base
                .iter()
                .map(|(_, m)| {
                    m.iter()
                        .filter(|(id, _)| keep(id))
                        .map(|(id, v)| (id.clone(), v.clone()))
                        .collect()
                })
                .collect();
            let b: Vec<(&str, &ItemScores)> = base
                .iter()
                .zip(&filtered)
                .map(|((r, _), m)| (*r, m))
                .collect();
            if let Some(d) = compare(score, run_id, &cur, &b, cfg, meta) {
                if d.d.paired && d.d.n_current >= MIN_SEGMENT {
                    out.push((key.clone(), value.clone(), d));
                }
            }
        }
    }
    out
}

/// Corrects segment drafts across every segment and score of a run (Benjamini–Hochberg) and
/// decides each like a score: worse, at least its minimum effect, `p < alpha` and the adjusted p
/// below `q`.
fn decide_segments(drafts: Vec<(String, String, Draft)>, cfg: &DriftConfig) -> Vec<SegmentDrift> {
    let p: Vec<f64> = drafts
        .iter()
        .map(|(_, _, d)| d.d.test.as_ref().map_or(f64::NAN, |t| t.p))
        .collect();
    let adjusted = stats::adjust_bh(&p);
    drafts
        .into_iter()
        .zip(adjusted)
        .map(|((key, value, Draft { d, .. }), adj)| {
            let adj = adj.is_finite().then_some(adj);
            let min = d.min_effect.unwrap_or(cfg.min_effect);
            let drifted = d.worse
                && d.delta.abs() >= min
                && d.test.as_ref().is_some_and(|t| t.p < cfg.alpha)
                && adj.is_some_and(|a| a < cfg.q);
            SegmentDrift {
                key,
                value,
                score: d.score,
                n: d.n_current,
                current_mean: d.current_mean,
                baseline_mean: d.baseline_mean,
                delta: d.delta,
                test: d.test,
                p_adjusted: adj,
                effect_size: d.effect_size,
                worse: d.worse,
                drifted,
            }
        })
        .collect()
}

/// Corrects the p-values of one run's scores for each other and decides each verdict.
///
/// Gate scores are corrected by Holm's method among themselves and must stay below `alpha`; the
/// others by Benjamini–Hochberg and must stay below `q`. Either way a score's own p-value must be
/// below `alpha`, so a run with one score is judged exactly as before. A score that did not drift
/// is `insufficient` when too few items were compared, when too few of them changed for a large
/// enough change to be tested, or when its minimum detectable effect exceeds its minimum effect.
fn decide(drafts: Vec<Draft>, cfg: &DriftConfig) -> Vec<BehaviourDrift> {
    let mut drafts = drafts;
    for gate in [false, true] {
        let idx: Vec<usize> = (0..drafts.len())
            .filter(|i| drafts[*i].d.gate == gate && drafts[*i].d.test.is_some())
            .collect();
        let p: Vec<f64> = idx
            .iter()
            .filter_map(|i| drafts[*i].d.test.as_ref().map(|t| t.p))
            .collect();
        let adjusted = if gate {
            stats::adjust_holm(&p)
        } else {
            stats::adjust_bh(&p)
        };
        for (k, i) in idx.iter().enumerate() {
            let d = &mut drafts[*i].d;
            d.p_adjusted = Some(adjusted[k]);
            if idx.len() > 1 {
                d.adjustment = Some(if gate { "holm" } else { "benjamini-hochberg" }.into());
            }
        }
    }
    drafts
        .into_iter()
        .map(|Draft { mut d, informative }| {
            let min = d.min_effect.unwrap_or(cfg.min_effect);
            let level = if d.gate { cfg.alpha } else { cfg.q };
            let large = d.delta.abs() >= min;
            d.drifted = d.worse
                && large
                && d.test.as_ref().is_some_and(|t| t.p < cfg.alpha)
                && d.p_adjusted.is_some_and(|p| p < level);
            if !d.drifted {
                let n = d.n_current.min(d.n_baseline);
                d.note = if n < MIN_INFORMATIVE {
                    Some(format!(
                        "only {n} items compared; at least {MIN_INFORMATIVE} are needed"
                    ))
                } else if d.worse && large && informative < MIN_INFORMATIVE {
                    Some(format!(
                        "only {informative} items changed; a test needs at least {MIN_INFORMATIVE}"
                    ))
                } else {
                    d.mde.filter(|m| *m > min).map(|m| {
                        format!(
                            "could not detect a change smaller than {} with {n} items",
                            label_num(m)
                        )
                    })
                };
                d.insufficient = d.note.is_some();
            }
            d
        })
        .collect()
}

/// Per-score behaviour verdicts of every finished run of a suite, oldest first.
pub type BehaviourHistory = Vec<(String, BTreeMap<String, BehaviourDrift>)>;

/// Behaviour drift of every score for every finished run of a suite, oldest first. A rolling
/// baseline leaves out runs that drifted themselves on that score, so a lasting regression keeps
/// being reported until a new baseline is pinned instead of becoming the new normal after `window`
/// runs.
pub async fn behaviour_suite(
    rs: &dyn RecordStore,
    suite: &Suite,
    baseline: &Baseline,
    cfg: DriftConfig,
) -> Result<BehaviourHistory> {
    let finished: Vec<&SuiteRun> = suite
        .runs
        .iter()
        .filter(|r| r.status == RunStatus::Finished)
        .collect();
    let ids: Vec<&str> = finished.iter().map(|r| r.run_id.as_str()).collect();
    let mut all = evals::results_of_runs(rs, &ids).await?;
    let mut scores: HashMap<&str, HashMap<&str, ItemScores>> = HashMap::new();
    let mut segments: HashMap<&str, ItemSegments> = HashMap::new();
    for r in &finished {
        let res = all.remove(&r.run_id).unwrap_or_default();
        if !suite.segment_by.is_empty() {
            segments.insert(
                r.run_id.as_str(),
                item_segments(rs, &res, &suite.segment_by).await?,
            );
        }
        let by_score = suite
            .scores
            .iter()
            .map(|s| (s.as_str(), item_scores(&res, s)))
            .collect();
        scores.insert(r.run_id.as_str(), by_score);
    }
    let none = ScoreMeta::default();
    let mut drifted: HashMap<&str, HashSet<String>> = HashMap::new();
    let mut out = Vec::new();
    for r in &finished {
        let mut drafts = Vec::new();
        let mut seg_drafts = Vec::new();
        for score in &suite.scores {
            let excluded = drifted.entry(score.as_str()).or_default();
            let base: Vec<(&str, &ItemScores)> =
                baseline_runs(suite, &r.run_id, baseline, excluded)
                    .iter()
                    .filter_map(|b| {
                        let m = scores.get(b.run_id.as_str())?.get(score.as_str())?;
                        Some((b.run_id.as_str(), m))
                    })
                    .collect();
            let current = &scores[r.run_id.as_str()][score.as_str()];
            let meta = suite.score_meta.get(score).unwrap_or(&none);
            drafts.extend(compare(score, &r.run_id, current, &base, &cfg, meta));
            if let Some(seg) = segments.get(r.run_id.as_str()) {
                seg_drafts.extend(segment_drafts(
                    score,
                    &r.run_id,
                    current,
                    &base,
                    &cfg,
                    meta,
                    seg,
                    &suite.segment_by,
                ));
            }
        }
        let mut verdicts = decide(drafts, &cfg);
        for sd in decide_segments(seg_drafts, &cfg) {
            if let Some(d) = verdicts.iter_mut().find(|d| d.score == sd.score) {
                if sd.drifted && !d.drifted {
                    d.drifted = true;
                    d.insufficient = false;
                    d.note = Some(format!(
                        "drifted in segment {}={} ({} items)",
                        sd.key, sd.value, sd.n
                    ));
                }
                d.segments.push(sd);
            }
        }
        for d in verdicts.iter().filter(|d| d.drifted) {
            drifted
                .entry(suite_score(suite, &d.score))
                .or_default()
                .insert(r.run_id.clone());
        }
        out.push((
            r.run_id.clone(),
            verdicts.into_iter().map(|d| (d.score.clone(), d)).collect(),
        ));
    }
    Ok(out)
}

/// The suite's own copy of a score name, so it can key a map that outlives the verdict.
fn suite_score<'a>(suite: &'a Suite, score: &str) -> &'a str {
    suite
        .scores
        .iter()
        .find(|s| *s == score)
        .map_or("", String::as_str)
}

/// Behaviour drift of `score` for every finished run of a suite, oldest first (see
/// [`behaviour_suite`]; the run's other scores take part in the correction).
pub async fn behaviour_history(
    rs: &dyn RecordStore,
    suite: &Suite,
    score: &str,
    baseline: &Baseline,
    cfg: DriftConfig,
) -> Result<Vec<(String, Option<BehaviourDrift>)>> {
    Ok(behaviour_suite(rs, suite, baseline, cfg)
        .await?
        .into_iter()
        .map(|(r, mut m)| (r, m.remove(score)))
        .collect())
}

/// Behaviour drift of `score` for one run. `None` when either side has no items.
pub async fn behaviour_drift(
    rs: &dyn RecordStore,
    suite: &Suite,
    run_id: &str,
    score: &str,
    baseline: &Baseline,
    cfg: DriftConfig,
) -> Result<Option<BehaviourDrift>> {
    Ok(behaviour_history(rs, suite, score, baseline, cfg)
        .await?
        .into_iter()
        .find(|(r, _)| r == run_id)
        .and_then(|(_, d)| d))
}

/// How many runs in a row, ending with `run_id`, drifted on `score`.
pub fn behaviour_streak(history: &BehaviourHistory, run_id: &str, score: &str) -> u32 {
    let Some(end) = history.iter().position(|(r, _)| r == run_id) else {
        return 0;
    };
    history[..=end]
        .iter()
        .rev()
        .take_while(|(_, m)| m.get(score).is_some_and(|d| d.drifted))
        .count() as u32
}

/// How many runs in a row, ending with `run_id`, drifted on `feature`.
pub fn data_streak(history: &DataHistory, run_id: &str, feature: &str) -> u32 {
    let Some(end) = history.iter().position(|(r, _, _)| r == run_id) else {
        return 0;
    };
    history[..=end]
        .iter()
        .rev()
        .take_while(|(_, _, f)| {
            f.iter()
                .any(|x| x.feature == feature && x.level == Level::Drift)
        })
        .count() as u32
}

/// Scores where lower is better: latencies, errors, costs, losses. A guess from the name, used
/// when the evaluator does not declare `higher_is_better`.
pub fn lower_is_better(score: &str) -> bool {
    let s = score.to_lowercase();
    [
        "latency",
        "error",
        "loss",
        "cost",
        "toxicity",
        "hallucination",
        "time",
    ]
    .iter()
    .any(|w| s.contains(w))
}

fn label_num(v: f64) -> String {
    let a = v.abs();
    if a != 0.0 && (a < 1e-3 || a >= 1e6) {
        format!("{v:.2e}")
    } else if (v - v.round()).abs() < 1e-9 {
        format!("{v:.0}")
    } else {
        format!("{v:.3}")
    }
}

/// Fewer than [`MIN_VALUES`] on one side: the note, else `None`.
fn too_few(n_baseline: usize, n_current: usize) -> Option<String> {
    (n_baseline < MIN_VALUES || n_current < MIN_VALUES).then(|| {
        format!(
            "fewer than {MIN_VALUES} values on one side ({n_current} in this run, {n_baseline} in the baseline)"
        )
    })
}

/// Groups the categories whose share is below [`RARE_SHARE`] in both count tables into [`OTHER`].
fn group_rare(
    a: &BTreeMap<String, f64>,
    b: &BTreeMap<String, f64>,
) -> (BTreeMap<String, f64>, BTreeMap<String, f64>) {
    let (na, nb): (f64, f64) = (a.values().sum(), b.values().sum());
    let share = |m: &BTreeMap<String, f64>, n: f64, k: &String| {
        if n > 0.0 {
            m.get(k).unwrap_or(&0.0) / n
        } else {
            0.0
        }
    };
    let rare: HashSet<&String> = a
        .keys()
        .chain(b.keys())
        .filter(|k| share(a, na, k) < RARE_SHARE && share(b, nb, k) < RARE_SHARE)
        .collect();
    let group = |m: &BTreeMap<String, f64>| {
        let mut out = BTreeMap::new();
        for (k, v) in m {
            let key = if rare.contains(k) { OTHER } else { k.as_str() };
            *out.entry(key.to_string()).or_insert(0.0) += v;
        }
        out
    };
    (group(a), group(b))
}

/// Compares one run's sample of a feature with the pooled samples of its baseline runs. The level
/// here comes from the effect size, the sample sizes and (above 1 000 values per side) the normed
/// Wasserstein distance; [`adjust_features`] then requires the reference test to stay significant
/// across the run's features.
pub fn feature_drift(baseline: &[&FeatureSample], current: &FeatureSample) -> FeatureDrift {
    let numeric = current.is_numeric() && baseline.iter().all(|b| b.is_numeric());
    if numeric {
        let b: Vec<f64> = baseline
            .iter()
            .flat_map(|s| s.numbers())
            .filter(|x| x.is_finite())
            .collect();
        let c: Vec<f64> = current
            .numbers()
            .into_iter()
            .filter(|x| x.is_finite())
            .collect();
        if b.is_empty() || c.is_empty() {
            return FeatureDrift {
                feature: current.feature.clone(),
                kind: "numeric".into(),
                n_baseline: b.len(),
                n_current: c.len(),
                psi: None,
                ks: None,
                js: None,
                chi_squared: None,
                wasserstein: None,
                p_adjusted: None,
                // A feature that lost all its finite values has changed; a baseline without any
                // cannot be compared with.
                level: if c.is_empty() && !b.is_empty() {
                    Level::Drift
                } else {
                    Level::Stable
                },
                insufficient: false,
                note: Some(
                    if c.is_empty() {
                        "no finite values in this run"
                    } else {
                        "no finite values in the baseline"
                    }
                    .into(),
                ),
                bins: vec![],
            };
        }
        // About 20 values per bin in the smaller sample, at most 10 bins: PSI's expected value
        // under no change grows with the number of bins and shrinks with the sample sizes.
        let bins_n = (b.len().min(c.len()) / 20).clamp(2, 10);
        let edges = stats::quantile_edges(&b, bins_n);
        let (bs, cs) = (stats::bin_shares(&b, &edges), stats::bin_shares(&c, &edges));
        let psi = Some(stats::psi_of_shares(&bs, &cs));
        let bins = (0..bs.len())
            .map(|i| Bin {
                label: match (i.checked_sub(1).map(|j| edges[j]), edges.get(i)) {
                    (None, Some(hi)) => format!("≤ {}", label_num(*hi)),
                    (Some(lo), Some(hi)) => format!("{}–{}", label_num(lo), label_num(*hi)),
                    (Some(lo), None) => format!("> {}", label_num(lo)),
                    (None, None) => "all".into(),
                },
                baseline: bs[i],
                current: cs[i],
            })
            .collect();
        let mut level = match psi {
            Some(p) if p >= PSI_DRIFT => Level::Drift,
            Some(p) if p >= PSI_MODERATE => Level::Moderate,
            _ => Level::Stable,
        };
        let wasserstein = (b.len() > WASSERSTEIN_N && c.len() > WASSERSTEIN_N)
            .then(|| {
                stats::wasserstein(&b, &c).map(|w| w / stats::std_dev_population(&b).max(1e-3))
            })
            .flatten();
        let mut note = None;
        if let Some(w) = wasserstein.filter(|w| *w < WASSERSTEIN_MIN && level != Level::Stable) {
            level = Level::Stable;
            note = Some(format!(
                "moved by {} baseline standard deviations (normed Wasserstein), below {WASSERSTEIN_MIN}",
                label_num(w)
            ));
        }
        let insufficient = too_few(b.len(), c.len());
        if insufficient.is_some() {
            level = Level::Stable;
        }
        FeatureDrift {
            feature: current.feature.clone(),
            kind: "numeric".into(),
            n_baseline: b.len(),
            n_current: c.len(),
            psi,
            ks: stats::ks(&b, &c),
            js: None,
            chi_squared: None,
            wasserstein,
            p_adjusted: None,
            level,
            insufficient: insufficient.is_some(),
            note: insufficient.or(note),
            bins,
        }
    } else {
        let b: Vec<String> = baseline.iter().flat_map(|s| s.strings()).collect();
        let c = current.strings();
        let (bc, cc) = group_rare(&stats::counts(&b), &stats::counts(&c));
        let js = stats::js_divergence(&bc, &cc);
        let (nb, nc) = (b.len().max(1) as f64, c.len().max(1) as f64);
        let mut cats: Vec<(&String, f64)> = bc
            .keys()
            .chain(cc.keys())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter(|k| *k != OTHER)
            .map(|k| {
                (
                    k,
                    bc.get(k).unwrap_or(&0.0) / nb + cc.get(k).unwrap_or(&0.0) / nc,
                )
            })
            .collect();
        cats.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(b.0)));
        let grouped = bc.contains_key(OTHER) || cc.contains_key(OTHER);
        let mut bins: Vec<Bin> = cats
            .iter()
            .take(12)
            .map(|(k, _)| Bin {
                label: (*k).clone(),
                baseline: bc.get(*k).unwrap_or(&0.0) / nb,
                current: cc.get(*k).unwrap_or(&0.0) / nc,
            })
            .collect();
        if cats.len() > 12 || grouped {
            let (sb, sc) = bins
                .iter()
                .fold((0.0, 0.0), |a, x| (a.0 + x.baseline, a.1 + x.current));
            bins.push(Bin {
                label: OTHER.into(),
                baseline: (1.0 - sb).max(0.0),
                current: (1.0 - sc).max(0.0),
            });
        }
        let mut level = match js {
            Some(j) if j >= JS_DRIFT => Level::Drift,
            Some(j) if j >= JS_MODERATE => Level::Moderate,
            _ => Level::Stable,
        };
        let insufficient = too_few(b.len(), c.len());
        if insufficient.is_some() {
            level = Level::Stable;
        }
        FeatureDrift {
            feature: current.feature.clone(),
            kind: "categorical".into(),
            n_baseline: b.len(),
            n_current: c.len(),
            psi: None,
            ks: None,
            js,
            chi_squared: stats::chi_squared(&bc, &cc),
            wasserstein: None,
            p_adjusted: None,
            level,
            insufficient: insufficient.is_some(),
            note: insufficient,
            bins,
        }
    }
}

/// Corrects the reference tests of one run's features for each other (Benjamini–Hochberg) and
/// lowers to stable every shift whose adjusted p-value is not below `q`: with few values, a large
/// PSI or Jensen–Shannon divergence can arise by chance.
pub fn adjust_features(features: &mut [FeatureDrift], q: f64) {
    let p: Vec<f64> = features
        .iter()
        .map(|f| {
            f.ks.map(|k| k.p)
                .or(f.chi_squared.map(|c| c.p))
                .unwrap_or(f64::NAN)
        })
        .collect();
    let adjusted = stats::adjust_bh(&p);
    for (f, a) in features.iter_mut().zip(adjusted) {
        if !a.is_finite() {
            continue;
        }
        f.p_adjusted = Some(a);
        if f.level != Level::Stable && a >= q {
            f.level = Level::Stable;
            f.note = Some(format!(
                "a shift this size is within chance at these sample sizes (adjusted p = {})",
                label_num(a)
            ));
        }
    }
}

/// Data-drift verdicts of every finished run of a suite, oldest first, with the baseline runs used.
pub type DataHistory = Vec<(String, Vec<String>, Vec<FeatureDrift>)>;

/// Data drift of every feature for every finished run of a suite, oldest first, with the baseline
/// runs used. As for behaviour, a rolling baseline leaves out runs whose inputs drifted.
pub async fn data_history(
    rs: &dyn RecordStore,
    suite: &Suite,
    baseline: &Baseline,
    cfg: DriftConfig,
) -> Result<DataHistory> {
    let finished: Vec<&SuiteRun> = suite
        .runs
        .iter()
        .filter(|r| r.status == RunStatus::Finished)
        .collect();
    let ids: Vec<&str> = finished.iter().map(|r| r.run_id.as_str()).collect();
    let mut all = evals::features_of_runs(rs, &ids).await?;
    let mut samples: HashMap<String, Vec<FeatureSample>> = HashMap::new();
    for r in &finished {
        samples.insert(r.run_id.clone(), all.remove(&r.run_id).unwrap_or_default());
    }
    let mut drifted: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for r in &finished {
        let base_runs: Vec<String> = baseline_runs(suite, &r.run_id, baseline, &drifted)
            .iter()
            .map(|b| b.run_id.clone())
            .collect();
        let mut by_feature: HashMap<&str, Vec<&FeatureSample>> = HashMap::new();
        for b in &base_runs {
            for f in samples.get(b).into_iter().flatten() {
                by_feature.entry(f.feature.as_str()).or_default().push(f);
            }
        }
        let mut verdicts: Vec<FeatureDrift> = samples[&r.run_id]
            .iter()
            .filter_map(|c| Some(feature_drift(by_feature.get(c.feature.as_str())?, c)))
            .collect();
        adjust_features(&mut verdicts, cfg.q);
        if verdicts.iter().any(|f| f.level == Level::Drift) {
            drifted.insert(r.run_id.clone());
        }
        out.push((r.run_id.clone(), base_runs, verdicts));
    }
    Ok(out)
}

/// Data drift of every feature `run_id` logged, and the baseline runs it was compared with.
pub async fn data_drift(
    rs: &dyn RecordStore,
    suite: &Suite,
    run_id: &str,
    baseline: &Baseline,
    cfg: DriftConfig,
) -> Result<(Vec<String>, Vec<FeatureDrift>)> {
    Ok(data_history(rs, suite, baseline, cfg)
        .await?
        .into_iter()
        .find(|(r, _, _)| r == run_id)
        .map(|(_, b, f)| (b, f))
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evals::{put_results, Score};
    use crate::records::MemoryRecords;
    use serde_json::json;

    fn run(id: &str, t: i64) -> SuiteRun {
        SuiteRun {
            run_id: id.into(),
            name: id.into(),
            created_at: t,
            status: RunStatus::Finished,
            dataset_version: Some(1),
            schedule: None,
            scores: BTreeMap::new(),
        }
    }

    async fn results_with(rs: &MemoryRecords, run: &str, pass_rate: f64, n: usize) {
        let fails = ((1.0 - pass_rate) * n as f64).round() as usize;
        let rows = (0..n)
            .map(|i| EvalResult {
                run_id: run.into(),
                item_id: format!("i{i:03}"),
                item_hash: "h".into(),
                dataset: "d".into(),
                dataset_version: 1,
                output: json!("x"),
                error: None,
                latency_ms: None,
                // The last `fails` items fail.
                scores: vec![Score {
                    name: "exact_match".into(),
                    value: None,
                    passed: Some(i < n - fails),
                    reason: None,
                    evaluator: "exact_match".into(),
                    evaluator_version: "1".into(),
                }],
                created_at: 0,
                trace_id: None,
            })
            .collect();
        put_results(rs, rows).await.unwrap();
    }

    #[tokio::test]
    async fn detects_a_drop_and_lists_regressions() {
        let rs = MemoryRecords::new();
        let mut runs = Vec::new();
        for d in 0..8 {
            let id = format!("r{d}");
            let rate = if d < 7 { 0.9 } else { 0.7 };
            results_with(&rs, &id, rate, 300).await;
            runs.push(run(&id, d));
        }
        let suite = Suite {
            key: "k".into(),
            experiment: None,
            target: Value::Null,
            dataset: Some("d".into()),
            schedule: None,
            runs,
            scores: vec!["exact_match".into()],
            score_meta: BTreeMap::new(),
            segment_by: vec![],
        };
        let b = Baseline::default();
        let d = behaviour_drift(&rs, &suite, "r7", "exact_match", &b, DriftConfig::default())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(d.baseline_runs.len(), 7);
        assert!((d.delta + 0.2).abs() < 1e-9);
        assert!(d.drifted && d.worse && !d.insufficient);
        assert_eq!(d.regressions.len(), 60);
        // 60 items went from pass to fail and none the other way.
        let t = d.test.as_ref().unwrap();
        assert_eq!((t.name.as_str(), t.n), ("mcnemar mid-p", Some(60)));
        assert_eq!(d.effect_size, Some(-1.0));
        assert_eq!(d.p_adjusted, Some(t.p), "one score: nothing to correct for");
        assert!(d.adjustment.is_none());
        assert_eq!(d.direction_from.as_deref(), Some("name"));
        assert_eq!(d.previous_run.as_deref(), Some("r6"));
        // A stable run does not drift.
        let s = behaviour_drift(&rs, &suite, "r6", "exact_match", &b, DriftConfig::default())
            .await
            .unwrap()
            .unwrap();
        assert!(!s.drifted);
        // Pinned baseline.
        let pinned = Baseline {
            mode: BaselineMode::Pinned,
            runs: vec!["r0".into()],
            ..Default::default()
        };
        assert_eq!(
            baseline_runs(&suite, "r7", &pinned, &HashSet::new()).len(),
            1
        );
        // A lasting drop keeps drifting: the drifted run stays out of the rolling baseline.
        results_with(&rs, "r8", 0.7, 300).await;
        let mut suite = suite;
        suite.runs.push(run("r8", 8));
        let d = behaviour_drift(&rs, &suite, "r8", "exact_match", &b, DriftConfig::default())
            .await
            .unwrap()
            .unwrap();
        assert!(d.drifted);
        assert!(!d.baseline_runs.contains(&"r7".to_string()));
        // No baseline for the first run.
        assert!(
            behaviour_drift(&rs, &suite, "r0", "exact_match", &b, DriftConfig::default())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn pairs_items_and_falls_back_when_content_changed() {
        let rs = MemoryRecords::new();
        let mut runs = Vec::new();
        for d in 0..4 {
            let id = format!("r{d}");
            results_with(&rs, &id, if d < 3 { 0.9 } else { 0.7 }, 200).await;
            runs.push(run(&id, d));
        }
        let suite = Suite {
            key: "k".into(),
            experiment: None,
            target: Value::Null,
            dataset: Some("d".into()),
            schedule: None,
            runs,
            scores: vec!["exact_match".into()],
            score_meta: BTreeMap::new(),
            segment_by: vec![],
        };
        let d = behaviour_drift(
            &rs,
            &suite,
            "r3",
            "exact_match",
            &Baseline::default(),
            DriftConfig::default(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(d.paired && d.drifted);
        assert_eq!(d.test.unwrap().name, "mcnemar mid-p", "pass/fail scores");
        assert_eq!(
            (d.n_current, d.n_baseline),
            (200, 200),
            "items, not items times runs"
        );
        // The same ids with new content do not pair: the unpaired fallback is used.
        let mut changed = evals::results(&rs, "r3").await.unwrap();
        for r in &mut changed {
            r.item_hash = "new".into();
        }
        put_results(&rs, changed).await.unwrap();
        let d = behaviour_drift(
            &rs,
            &suite,
            "r3",
            "exact_match",
            &Baseline::default(),
            DriftConfig::default(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!d.paired);
        assert_eq!(d.test.unwrap().name, "mann-whitney u");
        assert!(
            d.regressions.is_empty(),
            "changed items are not regressions"
        );
    }

    #[test]
    fn feature_drift_levels() {
        let mk = |vals: Vec<Value>| FeatureSample {
            run_id: "r".into(),
            feature: "f".into(),
            values: vals,
        };
        let base = mk((0..1000).map(|i| json!((i % 100) as f64)).collect());
        let same = mk((0..1000).map(|i| json!((i % 100) as f64)).collect());
        let moved = mk((0..1000).map(|i| json!((i % 100) as f64 + 40.0)).collect());
        assert_eq!(feature_drift(&[&base], &same).level, Level::Stable);
        let d = feature_drift(&[&base], &moved);
        assert_eq!((d.level, d.kind), (Level::Drift, "numeric".to_string()));
        assert_eq!(d.bins.len(), 10);
        let langs = |s: &str| {
            let one: Vec<Value> = s.chars().map(|c| json!(c.to_string())).collect();
            mk(one.iter().cycle().take(one.len() * 50).cloned().collect())
        };
        let d = feature_drift(&[&langs("eeeedf")], &langs("eddddf"));
        assert_eq!((d.level, d.kind), (Level::Drift, "categorical".to_string()));
        assert!(d.chi_squared.unwrap().p < 0.001);
        // NaN and infinities are stored as JSON null: a feature that lost every finite value.
        let all_nan = mk(vec![Value::Null; 3]);
        let d = feature_drift(&[&base], &all_nan);
        assert_eq!(
            (d.level, d.note.as_deref()),
            (Level::Drift, Some("no finite values in this run"))
        );
    }

    #[test]
    fn score_direction() {
        assert!(lower_is_better("latency_ms"));
        assert!(!lower_is_better("exact_match"));
    }

    fn draft(score: &str, p: f64, delta: f64, gate: bool) -> Draft {
        Draft {
            d: BehaviourDrift {
                score: score.into(),
                run_id: "r".into(),
                baseline_runs: vec!["b".into()],
                higher_is_better: true,
                paired: true,
                n_current: 400,
                n_baseline: 400,
                current_mean: 0.8 + delta,
                baseline_mean: 0.8,
                baseline_std: 0.0,
                delta,
                ci: None,
                test: Some(TestResult {
                    name: "wilcoxon signed-rank".into(),
                    statistic: 0.0,
                    z: -3.0,
                    p,
                    n: Some(200),
                }),
                p_adjusted: Some(p),
                adjustment: None,
                effect_size: Some(-0.5),
                mde: Some(0.01),
                min_effect: Some(0.02),
                insufficient: false,
                note: None,
                direction_from: Some("name".into()),
                gate,
                worse: delta < 0.0,
                drifted: false,
                previous_run: None,
                regressions: vec![],
                fixed: vec![],
                segments: vec![],
            },
            informative: 200,
        }
    }

    #[test]
    fn scores_of_a_run_are_corrected_together() {
        let cfg = DriftConfig::default();
        // Alone, p = 0.009 with a drop of 0.05 is drift.
        let one = decide(vec![draft("a", 0.009, -0.05, false)], &cfg);
        assert!(one[0].drifted && one[0].adjustment.is_none());
        // Among 40 scores where nothing else moved, Benjamini-Hochberg gives 40 × 0.009 = 0.36.
        let mut many = vec![draft("a", 0.009, -0.05, false)];
        many.extend((0..39).map(|i| draft(&format!("s{i}"), 0.9, 0.0, false)));
        let many = decide(many, &cfg);
        assert!(!many[0].drifted);
        assert!((many[0].p_adjusted.unwrap() - 0.36).abs() < 1e-12);
        assert_eq!(many[0].adjustment.as_deref(), Some("benjamini-hochberg"));
        // A strong signal survives the correction.
        let mut strong = vec![draft("a", 1e-6, -0.05, false)];
        strong.extend((0..39).map(|i| draft(&format!("s{i}"), 0.9, 0.0, false)));
        assert!(decide(strong, &cfg)[0].drifted);
        // Gates are corrected among themselves by Holm and must stay below alpha: 2 × 0.006 = 0.012.
        let gates = decide(
            vec![draft("g1", 0.006, -0.05, true), draft("g2", 0.5, 0.0, true)],
            &cfg,
        );
        assert!(!gates[0].drifted);
        assert_eq!(gates[0].adjustment.as_deref(), Some("holm"));
        // The same p-values on ordinary scores: 0.012 is below q = 0.10.
        let plain = decide(
            vec![draft("a", 0.006, -0.05, false), draft("b", 0.5, 0.0, false)],
            &cfg,
        );
        assert!(plain[0].drifted);
        // A score's own p-value must still be below alpha.
        assert!(!decide(vec![draft("a", 0.02, -0.05, false)], &cfg)[0].drifted);
    }

    #[test]
    fn too_little_evidence_is_insufficient() {
        let cfg = DriftConfig::default();
        let mut d = draft("a", 0.3, -0.01, false);
        d.d.mde = Some(0.05);
        let v = decide(vec![d], &cfg);
        assert!(!v[0].drifted && v[0].insufficient);
        assert_eq!(
            v[0].note.as_deref(),
            Some("could not detect a change smaller than 0.050 with 400 items")
        );
        // A large drop carried by 4 changed items cannot be tested.
        let mut d = draft("a", 0.06, -0.05, false);
        d.informative = 4;
        let v = decide(vec![d], &cfg);
        assert!(
            v[0].insufficient
                && v[0]
                    .note
                    .as_deref()
                    .unwrap()
                    .contains("only 4 items changed")
        );
        // Enough power and no change: no drift, and not insufficient.
        let v = decide(vec![draft("a", 0.8, 0.001, false)], &cfg);
        assert!(!v[0].drifted && !v[0].insufficient);
        // A drift is never insufficient.
        let mut d = draft("a", 1e-5, -0.2, false);
        d.d.mde = Some(0.5);
        let v = decide(vec![d], &cfg);
        assert!(v[0].drifted && !v[0].insufficient);
    }

    /// Continuous per-item scores: `value(item, run)`.
    async fn scored(
        rs: &MemoryRecords,
        run: &str,
        score: &str,
        n: usize,
        value: impl Fn(usize) -> f64,
    ) {
        let rows = (0..n)
            .map(|i| EvalResult {
                run_id: run.into(),
                item_id: format!("i{i:03}"),
                item_hash: "h".into(),
                dataset: "d".into(),
                dataset_version: 1,
                output: json!("x"),
                error: None,
                latency_ms: None,
                scores: vec![Score {
                    name: score.into(),
                    value: Some(value(i)),
                    passed: None,
                    reason: None,
                    evaluator: "custom".into(),
                    evaluator_version: "1".into(),
                }],
                created_at: 0,
                trace_id: None,
            })
            .collect();
        put_results(rs, rows).await.unwrap();
    }

    #[tokio::test]
    async fn evaluators_declare_direction_and_relative_effects() {
        let rs = MemoryRecords::new();
        let mut runs = Vec::new();
        // "uptime" contains "time": the name alone would call it lower-is-better.
        for d in 0..5 {
            let id = format!("r{d}");
            let drop = if d == 4 { 3.0 } else { 0.0 };
            scored(&rs, &id, "uptime", 200, |i| {
                95.0 + (i % 7) as f64 * 0.5 - drop + d as f64 * 0.01
            })
            .await;
            runs.push(run(&id, d));
        }
        let mut suite = Suite {
            key: "k".into(),
            experiment: None,
            target: Value::Null,
            dataset: Some("d".into()),
            schedule: None,
            runs,
            scores: vec!["uptime".into()],
            score_meta: BTreeMap::new(),
            segment_by: vec![],
        };
        let b = Baseline::default();
        let cfg = DriftConfig::default();
        let guessed = behaviour_drift(&rs, &suite, "r4", "uptime", &b, cfg)
            .await
            .unwrap()
            .unwrap();
        assert!(!guessed.higher_is_better && !guessed.worse && !guessed.drifted);
        assert_eq!(guessed.test.as_ref().unwrap().name, "wilcoxon signed-rank");
        suite.score_meta.insert(
            "uptime".into(),
            ScoreMeta {
                higher_is_better: Some(true),
                min_effect_rel: Some(0.02),
                ..Default::default()
            },
        );
        let declared = behaviour_drift(&rs, &suite, "r4", "uptime", &b, cfg)
            .await
            .unwrap()
            .unwrap();
        assert!(declared.higher_is_better && declared.worse && declared.drifted);
        assert_eq!(declared.direction_from.as_deref(), Some("evaluator"));
        // 2 % of a baseline mean near 96.5.
        assert!((declared.min_effect.unwrap() - 0.02 * declared.baseline_mean).abs() < 1e-9);
        assert!(declared.effect_size.unwrap() < -0.9);
        // A 3 % relative minimum makes the same drop of about 3.1 % still count; 4 % does not.
        suite.score_meta.get_mut("uptime").unwrap().min_effect_rel = Some(0.04);
        let strict = behaviour_drift(&rs, &suite, "r4", "uptime", &b, cfg)
            .await
            .unwrap()
            .unwrap();
        assert!(strict.worse && !strict.drifted);
    }

    #[test]
    fn min_effect_prefers_declared_values() {
        let cfg = DriftConfig::default();
        let m = |a: Option<f64>, r: Option<f64>| ScoreMeta {
            min_effect: a,
            min_effect_rel: r,
            ..Default::default()
        };
        assert_eq!(min_effect(&m(None, None), &cfg, 200.0), 0.02);
        assert_eq!(min_effect(&m(Some(0.1), None), &cfg, 200.0), 0.1);
        assert_eq!(min_effect(&m(None, Some(0.05)), &cfg, -200.0), 10.0);
        assert_eq!(min_effect(&m(Some(12.0), Some(0.05)), &cfg, 200.0), 12.0);
    }

    #[tokio::test]
    async fn streaks_count_drifted_runs_in_a_row() {
        let rs = MemoryRecords::new();
        let mut runs = Vec::new();
        for d in 0..10 {
            let id = format!("r{d}");
            results_with(&rs, &id, if d < 7 { 0.9 } else { 0.7 }, 300).await;
            runs.push(run(&id, d));
        }
        let suite = Suite {
            key: "k".into(),
            experiment: None,
            target: Value::Null,
            dataset: Some("d".into()),
            schedule: None,
            runs,
            scores: vec!["exact_match".into()],
            score_meta: BTreeMap::new(),
            segment_by: vec![],
        };
        let h = behaviour_suite(&rs, &suite, &Baseline::default(), DriftConfig::default())
            .await
            .unwrap();
        assert_eq!(behaviour_streak(&h, "r6", "exact_match"), 0);
        assert_eq!(behaviour_streak(&h, "r7", "exact_match"), 1);
        assert_eq!(behaviour_streak(&h, "r9", "exact_match"), 3);
        assert_eq!(behaviour_streak(&h, "missing", "exact_match"), 0);
    }

    #[test]
    fn feature_drift_needs_enough_values_and_significance() {
        let mk = |vals: Vec<Value>| FeatureSample {
            run_id: "r".into(),
            feature: "f".into(),
            values: vals,
        };
        // 40 values a side: a large PSI, but too few values to tell.
        let small_base = mk((0..40).map(|i| json!(i as f64)).collect());
        let small_moved = mk((0..40).map(|i| json!(i as f64 + 20.0)).collect());
        let d = feature_drift(&[&small_base], &small_moved);
        assert!(d.psi.unwrap() > PSI_DRIFT);
        assert_eq!((d.level, d.insufficient), (Level::Stable, true));
        assert!(d.note.unwrap().starts_with("fewer than 100 values"));
        // 150 values a side drawn from the same 3 levels: the bins land on ties and PSI moves, but
        // the shift is within chance once the run's features are corrected together.
        let base = mk((0..150).map(|i| json!((i % 3) as f64)).collect());
        let same = mk((0..150).map(|i| json!(((i + 1) % 3) as f64)).collect());
        let mut f = vec![feature_drift(&[&base], &same)];
        adjust_features(&mut f, 0.10);
        assert_eq!(f[0].level, Level::Stable);
        assert!(f[0].p_adjusted.unwrap() > 0.10);
        // Above 1 000 values a side, a shift of 0.02 standard deviations does not count.
        let wide = mk((0..2000).map(|i| json!((i % 1000) as f64)).collect());
        let nudged = mk((0..2000).map(|i| json!((i % 1000) as f64 + 6.0)).collect());
        let d = feature_drift(&[&wide], &nudged);
        assert!(d.wasserstein.unwrap() < WASSERSTEIN_MIN);
        assert_eq!(d.level, Level::Stable);
        // Rare categories are grouped; a common one moving still drifts.
        let mut b: Vec<Value> = (0..1000)
            .map(|i| json!(if i % 2 == 0 { "en" } else { "de" }))
            .collect();
        b.extend((0..5).map(|i| json!(format!("rare{i}"))));
        let mut c: Vec<Value> = (0..1000)
            .map(|i| json!(if i % 20 == 0 { "en" } else { "de" }))
            .collect();
        c.extend((0..5).map(|i| json!(format!("other{i}"))));
        let mut f = vec![feature_drift(&[&mk(b)], &mk(c))];
        adjust_features(&mut f, 0.10);
        assert_eq!(f[0].level, Level::Drift);
        assert!(f[0].bins.iter().any(|b| b.label == OTHER));
        assert_eq!(f[0].chi_squared.unwrap().df, 2.0, "en, de and (other)");
    }
}
