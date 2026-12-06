//! Suites and drift: the eval runs that measure the same thing, and the behaviour- and data-drift
//! verdicts computed over them.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::RunStatus;

/// The CUSUM's decision interval, in baseline standard deviations.
pub const TREND_LIMIT: f64 = 5.0;
/// The CUSUM's allowance as a share of the score's minimum effect: k = 0.5 × minimum effect.
pub const TREND_ALLOWANCE: f64 = 0.5;
/// The baseline standard deviation is at least this share of the minimum effect, so a nearly
/// constant baseline does not turn one small dip into an alarm.
pub const TREND_SIGMA_FLOOR: f64 = 0.25;
/// Baseline runs a trend needs before it watches.
pub const TREND_MIN_BASELINE: usize = 3;

/// The CUSUM toward worse after one run, in baseline standard deviations.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrendPoint {
    pub run_id: String,
    pub statistic: f64,
}

/// A slow drift: where it began and where the CUSUM crossed its limit. Both are chart markers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrendShift {
    /// The first run after the estimated change point.
    pub change_run: String,
    /// UTC microseconds.
    pub change_at: i64,
    /// The run at which the CUSUM crossed its limit.
    pub alarm_run: String,
    /// UTC microseconds.
    pub alarm_at: i64,
    /// Runs from the change point to the alarm, both included.
    pub runs: u32,
    /// The baseline mean the series was compared with.
    pub target: f64,
    /// The baseline standard deviation (after its floor).
    pub sigma: f64,
    /// The mean of the runs from the change point to the alarm.
    pub mean: f64,
    /// `mean` − `target`.
    pub delta: f64,
    /// The CUSUM at the alarm, in standard deviations.
    pub statistic: f64,
    /// The limit it crossed, in standard deviations.
    pub limit: f64,
    /// Prompt suites: the version evaluated at the change point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_version: Option<u32>,
    /// Prompt suites: the version evaluated at the alarm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_version: Option<u32>,
}

/// Slow drift of one score: a one-sided CUSUM, toward worse, on the per-run means.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoreTrend {
    pub score: String,
    pub higher_is_better: bool,
    /// `pinned` (the suite's pinned runs) or `first_window` (the first `window` runs, and again
    /// the `window` runs after each alarm).
    pub reference: String,
    /// The baseline runs of the current reference.
    #[serde(default)]
    pub baseline_runs: Vec<String>,
    /// The current reference's mean.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<f64>,
    /// The current reference's standard deviation (after its floor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sigma: Option<f64>,
    /// The minimum effect the allowance is half of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_effect: Option<f64>,
    /// k, in score units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowance: Option<f64>,
    /// h, in score units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<f64>,
    /// The CUSUM after each watched run, oldest first.
    #[serde(default)]
    pub points: Vec<TrendPoint>,
    /// Every alarm, oldest first.
    #[serde(default)]
    pub shifts: Vec<TrendShift>,
    /// Why the trend is not watched yet (too few runs, no spread to judge by).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The thresholds of behaviour drift.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct DriftConfig {
    /// Every score's own p-value must be below this.
    pub alpha: f64,
    /// The smallest change of a score that counts, unless the evaluator declares its own.
    pub min_effect: f64,
    /// The false discovery rate across a run's scores, and across its features
    /// (Benjamini–Hochberg). Engines before 0.1.0-beta.3 do not send it.
    #[serde(default = "default_q")]
    pub q: f64,
}

/// Benjamini–Hochberg at a false discovery rate of 10 % within a run.
pub const DEFAULT_Q: f64 = 0.10;

fn default_q() -> f64 {
    DEFAULT_Q
}

impl Default for DriftConfig {
    fn default() -> Self {
        Self {
            alpha: 0.01,
            min_effect: 0.02,
            q: DEFAULT_Q,
        }
    }
}

/// What an evaluator declares about its score, recorded with each eval run (`__eval__.evaluators`).
/// Every field is optional; without them the engine falls back to the score's name and the
/// `[drift]` settings.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ScoreMeta {
    /// Whether a higher value is better. Without it, scores named like latency, error, loss, cost,
    /// toxicity, hallucination or time count as lower-is-better.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub higher_is_better: Option<bool>,
    /// The value from which an item passes, for scores without a pass flag (default 0.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_threshold: Option<f64>,
    /// The smallest change that counts, in the score's units (instead of `[drift] min_effect`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_effect: Option<f64>,
    /// The smallest change that counts, as a share of the baseline mean (0.05 for 5 %).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_effect_rel: Option<f64>,
    /// A gate: the run must not get worse on it. Gates are corrected together by Holm's method,
    /// which bounds the chance of any false alarm, instead of the false discovery rate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gate: bool,
}

impl ScoreMeta {
    /// True when nothing is declared.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// One run of a suite.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SuiteRun {
    pub run_id: String,
    pub name: String,
    pub created_at: i64,
    pub status: RunStatus,
    pub dataset_version: Option<u64>,
    pub schedule: Option<String>,
    /// Aggregate scores by score name.
    pub scores: BTreeMap<String, f64>,
}

/// Eval runs that measure the same thing.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Suite {
    pub key: String,
    pub experiment: Option<String>,
    pub target: Value,
    pub dataset: Option<String>,
    pub schedule: Option<String>,
    /// Oldest first.
    pub runs: Vec<SuiteRun>,
    pub scores: Vec<String>,
    /// What the evaluators of the newest run declare about each score.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub score_meta: BTreeMap<String, ScoreMeta>,
    /// Item metadata keys each score is also compared by, per segment: the newest run's
    /// `segment_by` and the engine's `[drift] segment_by`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segment_by: Vec<String>,
}

/// An item whose verdict changed between the previous run and this one.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Flip {
    pub item_id: String,
    pub before: Option<f64>,
    pub after: Option<f64>,
}

/// A test statistic and its p-value.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestResult {
    /// `wilcoxon signed-rank` (paired scores), `mcnemar mid-p` (paired pass/fail scores) or
    /// `mann-whitney u` (unpaired fallback).
    pub name: String,
    pub statistic: f64,
    pub z: f64,
    /// Two-sided.
    pub p: f64,
    /// The pairs that carry information: non-zero differences (Wilcoxon) or discordant pairs
    /// (McNemar).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<usize>,
}

/// The behaviour-drift verdict for one score of one run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BehaviourDrift {
    pub score: String,
    pub run_id: String,
    pub baseline_runs: Vec<String>,
    pub higher_is_better: bool,
    /// True when items were matched and tested in pairs; false for the unpaired fallback.
    pub paired: bool,
    /// Items compared: matched pairs when paired, else the run's items.
    pub n_current: usize,
    /// Baseline values compared: the same matched items when paired, else per-item means.
    pub n_baseline: usize,
    pub current_mean: f64,
    pub baseline_mean: f64,
    pub baseline_std: f64,
    /// current − baseline.
    pub delta: f64,
    pub ci: Option<(f64, f64)>,
    pub test: Option<TestResult>,
    /// The p-value after correcting for the run's other scores: Benjamini–Hochberg, or Holm among
    /// gate scores. Equal to the test's p-value when the run has one score.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p_adjusted: Option<f64>,
    /// `benjamini-hochberg` or `holm`; absent when there was nothing to correct for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjustment: Option<String>,
    /// The rank-biserial correlation, from −1 (every item fell) to 1 (every item rose).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_size: Option<f64>,
    /// The minimum detectable effect: the smallest change this comparison would find with 80 %
    /// power at `alpha`, given its items and their spread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mde: Option<f64>,
    /// The smallest change that counts for this score, in its units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_effect: Option<f64>,
    /// Too little evidence to call the run unchanged: too few items, or a minimum detectable
    /// effect above `min_effect`. Never set on a run that drifted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub insufficient: bool,
    /// Why the evidence is insufficient, in a sentence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Where the direction came from: `evaluator` (declared) or `name` (the score's name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction_from: Option<String>,
    /// A gate score (see [`ScoreMeta::gate`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gate: bool,
    pub worse: bool,
    pub drifted: bool,
    /// The previous run, against which regressions are counted.
    pub previous_run: Option<String>,
    pub regressions: Vec<Flip>,
    pub fixed: Vec<Flip>,
    /// The score within each segment of the items (`segment_by`), when segments are asked for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<SegmentDrift>,
}

/// One score within one segment of the items: the items whose metadata `key` is `value`.
/// Segments are compared like the whole run, on their matched items only, and corrected by
/// Benjamini–Hochberg across every segment and score of the run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SegmentDrift {
    /// The item metadata key, such as `language`.
    pub key: String,
    /// Its value, such as `de`.
    pub value: String,
    pub score: String,
    /// Matched items in the segment.
    pub n: usize,
    pub current_mean: f64,
    pub baseline_mean: f64,
    /// current − baseline.
    pub delta: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<TestResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p_adjusted: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_size: Option<f64>,
    pub worse: bool,
    pub drifted: bool,
}

/// A segment needs at least this many matched items to be compared.
pub const MIN_SEGMENT: usize = 20;

/// One bin or category of a distribution comparison, as shares of each sample.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Bin {
    pub label: String,
    pub baseline: f64,
    pub current: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Stable,
    Moderate,
    Drift,
}

/// The data-drift verdict for one feature of one run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeatureDrift {
    pub feature: String,
    pub kind: String,
    pub n_baseline: usize,
    pub n_current: usize,
    pub psi: Option<f64>,
    pub ks: Option<Ks>,
    pub js: Option<f64>,
    pub chi_squared: Option<ChiSquared>,
    /// The Wasserstein distance divided by the baseline's standard deviation, for numeric features
    /// with more than 1 000 values on each side.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasserstein: Option<f64>,
    /// The reference test's p-value (Kolmogorov–Smirnov or chi-squared) after Benjamini–Hochberg
    /// across the run's features.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p_adjusted: Option<f64>,
    pub level: Level,
    /// Fewer than 100 values on one side: the level stays `stable`, whatever the measures say.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub insufficient: bool,
    /// Why the usual measures are missing, or why the level is lower than they suggest.
    pub note: Option<String>,
    pub bins: Vec<Bin>,
}

/// The result of a two-sample Kolmogorov–Smirnov test.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ks {
    /// The largest gap between the two empirical distribution functions.
    pub d: f64,
    /// Asymptotic p-value.
    pub p: f64,
}

/// The result of a chi-squared test.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChiSquared {
    pub statistic: f64,
    pub df: f64,
    pub p: f64,
}
