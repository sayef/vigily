//! Prompt drift: how much a prompt changed between two versions, and how the engine says so.
//!
//! The static checks compare the versions themselves, cheapest first: structure (kind, messages,
//! variables, placeholders, few-shot examples, output-format instructions), text (token edit
//! distance per message) and parameters (model, temperature, max_tokens and the rest). The
//! optional semantic check compares the meaning of the two texts through an embeddings provider
//! the operator configures. Each check gives a [`DriftLevel`]; the verdict's level is the highest
//! of them. A static level says how much changed, never whether it got worse: only behavioural
//! evidence from evaluations says that.
//!
//! [`PromptDrift`] is the verdict for one pair of versions, with the evidence of each check, a
//! one-line `summary` for alerts and at most six `explanation` lines, largest finding first.
//! [`PromptSettings`] holds the thresholds, the watched labels, the embeddings provider and what
//! sends an alert.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How much a prompt changed, from nothing to a rewrite. Ordered: `unchanged` < `cosmetic` <
/// `minor` < `moderate` < `major`.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum DriftLevel {
    /// The same content.
    #[default]
    Unchanged,
    /// Whitespace or letter case only.
    Cosmetic,
    /// A small edit: under one word in twenty, or a parameter such as `top_p`.
    Minor,
    /// A real change: a new variable, reordered messages, a few sentences rewritten.
    Moderate,
    /// A different prompt for its callers or its model: a variable removed, the output format or
    /// the model changed, a quarter of the text rewritten.
    Major,
}

impl DriftLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            DriftLevel::Unchanged => "unchanged",
            DriftLevel::Cosmetic => "cosmetic",
            DriftLevel::Minor => "minor",
            DriftLevel::Moderate => "moderate",
            DriftLevel::Major => "major",
        }
    }
}

/// What the evaluations of two versions say about the change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BehaviourVerdict {
    /// A score got significantly worse by at least its minimum effect.
    Regressed,
    /// A score got significantly better by at least its minimum effect, and none got worse.
    Improved,
    /// No score changed, and the comparison could have seen a change of the minimum effect.
    NoChange,
    /// Too little evidence to tell: too few items, or a change of the minimum effect could have
    /// gone unseen.
    Insufficient,
}

impl BehaviourVerdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            BehaviourVerdict::Regressed => "regressed",
            BehaviourVerdict::Improved => "improved",
            BehaviourVerdict::NoChange => "no_change",
            BehaviourVerdict::Insufficient => "insufficient",
        }
    }
}

/// The environment variable that names the prompt version a linked schedule was started for:
/// `support/answer@8`.
pub const PROMPT_ENV: &str = "VIGILY_PROMPT";

/// The pair of a new version and the one before it.
pub const PAIR_PREVIOUS: &str = "previous";
/// The pair of a new version and the last evaluated version (or what `production` pointed at
/// `cumulative_days` ago).
pub const PAIR_CUMULATIVE: &str = "cumulative";
/// A pair asked for directly (`GET prompts/{name}/diff`) that is none of the others.
pub const PAIR_REQUEST: &str = "request";

/// The pair of a version and the version a watched label points at: `label:production`.
pub fn label_pair(label: &str) -> String {
    format!("label:{label}")
}

/// One thing a check found.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    /// `kind_changed`, `variable_removed`, `variable_renamed`, `variable_added`,
    /// `placeholder_added`, `placeholder_removed`, `system_added`, `system_removed`,
    /// `messages_changed`, `response_format_changed`, `tools_changed`, `format_phrase_added`,
    /// `format_phrase_removed`, `few_shot_count_changed`, `few_shot_changed`; parameters:
    /// `model`, `temperature`, `max_tokens`, `param`, `config`.
    pub what: String,
    pub level: DriftLevel,
    /// The variable, placeholder, phrase or role sequence concerned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The parameter or configuration key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The value before (absent when the key was added).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Value>,
    /// The value after (absent when the key was removed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Value>,
}

/// The text check of one message (a chat prompt), or of the whole template (a text prompt).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageChange {
    /// `system`, `user`, `user #2`; `template` for a text prompt.
    pub message: String,
    pub level: DriftLevel,
    /// Token Levenshtein distance divided by the longer token count, from 0 to 1.
    pub token_distance: f64,
    /// Lines added plus lines removed.
    pub changed_lines: u32,
}

/// Structure: kind, messages, variables, placeholders, few-shot examples, output format.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StructuralCheck {
    pub level: DriftLevel,
    #[serde(default)]
    pub findings: Vec<Finding>,
}

/// Text: the token edit distance of each message against its counterpart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextCheck {
    pub level: DriftLevel,
    /// The largest distance of any message.
    pub token_distance: f64,
    /// Lines added plus lines removed, over every message.
    pub changed_lines: u32,
    /// The message with the largest change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Every matched message that changed, in the new version's order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<MessageChange>,
}

/// Parameters and model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ParametersCheck {
    pub level: DriftLevel,
    #[serde(default)]
    pub findings: Vec<Finding>,
}

/// Distances between chunks of the two versions at which the semantic check reaches a level:
/// above `minor` is `minor`, from `moderate` is `moderate`, from `major` is `major`. At or below
/// `minor` (but not identical) is `cosmetic`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticThresholds {
    pub minor: f64,
    pub moderate: f64,
    pub major: f64,
}

impl SemanticThresholds {
    /// Whether the thresholds are usable: 0 ≤ minor < moderate < major ≤ 2.
    pub fn valid(&self) -> bool {
        [self.minor, self.moderate, self.major]
            .iter()
            .all(|x| x.is_finite())
            && 0.0 <= self.minor
            && self.minor < self.moderate
            && self.moderate < self.major
            && self.major <= 2.0
    }
}

/// One aligned pair of chunks, or a chunk without a counterpart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChunkDistance {
    /// The chunk in the older version (`system ¶2`); absent for a chunk only the newer one has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The chunk in the newer version; absent for a chunk only the older one has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// 1 − cosine similarity; 1 for a chunk without a counterpart.
    pub distance: f64,
    /// Words on both sides.
    pub words: u32,
}

/// Semantic: the meaning of each chunk of the texts against its best counterpart, from
/// embeddings. Present only when an embeddings provider is configured.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticCheck {
    /// Absent when the model has no usable calibration and no thresholds are set: the distances
    /// are then reported without a level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<DriftLevel>,
    /// The largest distance of an aligned pair of chunks.
    pub max_distance: f64,
    /// The mean distance over every chunk, weighted by its share of the words; a chunk without
    /// a counterpart counts as 1.
    pub mean_distance: f64,
    /// The embeddings model.
    pub model: String,
    /// The digest of the provider's address and model that keys its vectors and calibration.
    pub model_digest: String,
    /// Whether the thresholds come from a calibration of this model.
    pub calibrated: bool,
    /// The thresholds the level was judged by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thresholds: Option<SemanticThresholds>,
    /// `calibration` or `settings`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thresholds_from: Option<String>,
    pub chunks_from: u32,
    pub chunks_to: u32,
    /// Chunks of either version without a counterpart.
    #[serde(default)]
    pub unmatched: u32,
    /// The aligned pairs and unmatched chunks, largest distance first (at most ten).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<ChunkDistance>,
}

/// One score of a behavioural comparison: version `to`'s newest run against version `from`'s runs
/// on the same items.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoreChange {
    pub score: String,
    pub verdict: BehaviourVerdict,
    /// The mean over the matched items in `from`'s runs (each item's mean over them).
    pub from: f64,
    /// The mean over the matched items in `to`'s run.
    pub to: f64,
    /// `to` − `from`.
    pub delta: f64,
    /// Matched items.
    pub n: usize,
    pub higher_is_better: bool,
    /// `wilcoxon signed-rank`, `mcnemar mid-p`, `mcnemar z` or `mann-whitney u`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    /// One-sided, in the direction of the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p: Option<f64>,
    /// Benjamini–Hochberg across the comparison's scores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p_adjusted: Option<f64>,
    /// Matched-pairs rank-biserial correlation (the signed share of change for pass/fail scores).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_biserial: Option<f64>,
    /// The smallest change the comparison would find with 80 % power at α = 0.05.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mde: Option<f64>,
    /// The smallest change that counts for this score.
    pub min_effect: f64,
    /// Items that passed in `from`'s newest run and fail now.
    pub regressions: u32,
    /// Items that failed in `from`'s newest run and pass now.
    pub fixed: u32,
    /// Why the verdict is `insufficient`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One score within one segment of the items (item metadata `key` = `value`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SegmentChange {
    pub key: String,
    pub value: String,
    pub score: String,
    pub verdict: BehaviourVerdict,
    pub n: usize,
    pub from: f64,
    pub to: f64,
    pub delta: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p: Option<f64>,
    /// Benjamini–Hochberg across every segment and score of the comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub p_adjusted: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_biserial: Option<f64>,
}

/// Where behavioural evidence comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BehaviourSource {
    /// Eval runs of a prompt suite: the same items scored under both versions.
    #[default]
    Evals,
    /// Production traces' scores in the windows before and after a watched label moved. The
    /// comparison is observational: traffic may differ between the windows.
    Traces,
}

impl BehaviourSource {
    pub fn is_evals(&self) -> bool {
        *self == BehaviourSource::Evals
    }
}

/// The time windows production evidence compares: traces of `from` before a watched label moved,
/// and traces of `to` after.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TraceWindows {
    /// The label that moved from `from` to `to`.
    pub label: String,
    /// When it moved, UTC microseconds.
    pub moved_at: i64,
    /// The window before the move: `[from_start, moved_at)`.
    pub from_start: i64,
    /// The window after the move: `[moved_at, to_end)`; `to_end` is now while it is open.
    pub to_end: i64,
    /// The window after the move has closed (its days passed, or the label moved again): the
    /// verdict no longer changes.
    pub complete: bool,
    /// Evidence in each window: scored traces for behaviour, outputs for descriptors.
    pub n_from: usize,
    pub n_to: usize,
}

/// Behaviour: the evaluations of both versions in one prompt suite, or (`source: traces`) the
/// scores of production traces around a label move.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BehaviourCheck {
    pub verdict: BehaviourVerdict,
    /// The prompt suite's key; `traces` for production evidence.
    pub suite: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset: Option<String>,
    /// The runs of `from` compared with, newest last.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub from_runs: Vec<String>,
    /// The newest finished run of `to`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub to_run: String,
    pub scores: Vec<ScoreChange>,
    /// Segments that changed significantly (`regressed` or `improved`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub segments: Vec<SegmentChange>,
    #[serde(default, skip_serializing_if = "BehaviourSource::is_evals")]
    pub source: BehaviourSource,
    /// For `source: traces`, the windows compared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows: Option<TraceWindows>,
}

/// The suite name of production evidence.
pub const TRACES_SUITE: &str = "traces";

/// Outputs: descriptors of production outputs (length, refusals, format validity, tool calls)
/// before and after a watched label moved, compared like data drift.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputsCheck {
    /// The highest level of the descriptors.
    pub level: crate::drift::Level,
    pub windows: TraceWindows,
    /// One per descriptor present on both sides, corrected for each other by
    /// Benjamini–Hochberg.
    pub features: Vec<crate::drift::FeatureDrift>,
}

/// One check of a verdict, by `check`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "check", rename_all = "lowercase")]
pub enum DriftCheck {
    Structural(StructuralCheck),
    Text(TextCheck),
    Parameters(ParametersCheck),
    /// When an embeddings provider is configured.
    Semantic(SemanticCheck),
    /// One per prompt suite that evaluated both versions, or one from production traces.
    Behaviour(BehaviourCheck),
    /// Production output descriptors around a label move.
    Outputs(OutputsCheck),
    /// A check this client does not know (an engine newer than the client).
    #[serde(other)]
    Other,
}

impl DriftCheck {
    /// The check's static level; `None` for checks without one.
    pub fn level(&self) -> Option<DriftLevel> {
        match self {
            DriftCheck::Structural(c) => Some(c.level),
            DriftCheck::Text(c) => Some(c.level),
            DriftCheck::Parameters(c) => Some(c.level),
            DriftCheck::Semantic(c) => c.level,
            DriftCheck::Behaviour(_) | DriftCheck::Outputs(_) | DriftCheck::Other => None,
        }
    }
}

/// One line of a side-by-side diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffTag {
    Equal,
    Delete,
    Insert,
}

/// A run of text within a diff line; `changed` marks the tokens that differ from the other side.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiffSpan {
    pub text: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed: bool,
}

/// One line of a diff: in both versions (`equal`), only in the old one (`delete`) or only in the
/// new one (`insert`). Line numbers count from 1 within the message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiffLine {
    pub tag: DiffTag,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new: Option<u32>,
    pub spans: Vec<DiffSpan>,
}

/// The diff of one message (or of a text template, or of a placeholder).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DiffBlock {
    /// `system`, `user #2`, `placeholder: history`; `template` for a text prompt.
    pub message: String,
    /// The role in the old version; absent when the message was added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_role: Option<String>,
    /// The role in the new version; absent when the message was removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_role: Option<String>,
    pub lines: Vec<DiffLine>,
}

/// The verdict for one pair of versions of a prompt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptDrift {
    pub name: String,
    pub from: u32,
    pub to: u32,
    /// Why this pair was compared: `previous`, `label:<label>`, `cumulative` or `request`.
    pub pair: String,
    /// The highest static level of the checks.
    pub level: DriftLevel,
    /// The behavioural verdict, when both versions were evaluated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behaviour: Option<BehaviourVerdict>,
    pub checks: Vec<DriftCheck>,
    /// One line for alerts.
    pub summary: String,
    /// At most six lines, largest finding first.
    #[serde(default)]
    pub explanation: Vec<String>,
    /// UTC microseconds.
    pub computed_at: i64,
    /// The digest of the thresholds the static checks used; a verdict is computed again when they
    /// change.
    pub config_digest: String,
    /// The side-by-side diff (`GET prompts/{name}/diff` only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<DiffBlock>,
}

/// A prompt's last verdict, kept with its head (`Prompt.drift`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DriftSummary {
    pub from: u32,
    pub to: u32,
    pub pair: String,
    pub level: DriftLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behaviour: Option<BehaviourVerdict>,
    pub summary: String,
    /// UTC microseconds.
    pub computed_at: i64,
}

impl From<&PromptDrift> for DriftSummary {
    fn from(d: &PromptDrift) -> Self {
        Self {
            from: d.from,
            to: d.to,
            pair: d.pair.clone(),
            level: d.level,
            behaviour: d.behaviour,
            summary: d.summary.clone(),
            computed_at: d.computed_at,
        }
    }
}

/// `GET prompts/{name}/drift`: every verdict computed for the prompt, newest `to` first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptDrifts {
    pub name: String,
    pub verdicts: Vec<PromptDrift>,
}

/// `GET prompts/{name}/diff` parameters. Without `to`, the newest version; without `from`, the
/// version `production` points at when that is another version, else the one before `to`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DiffQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<u32>,
}

/// One step of a prompt's history in a calibration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalibrationStep {
    pub from: u32,
    pub to: u32,
    pub token_distance: f64,
    /// The text level under the current thresholds.
    pub level: DriftLevel,
}

/// `GET prompts/{name}/calibration`: the text distance of every step of a prompt's history, so
/// the text thresholds can follow how the team edits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Calibration {
    pub name: String,
    /// Oldest first.
    pub steps: Vec<CalibrationStep>,
    /// Quantiles of `token_distance` over the steps that changed the text: `p50`, `p75`, `p90`,
    /// `p95`, `max`. Empty below two such steps.
    #[serde(default)]
    pub quantiles: BTreeMap<String, f64>,
    /// The thresholds in force for this prompt.
    pub thresholds: Thresholds,
    /// How many steps fall in each text level under them.
    #[serde(default)]
    pub levels: BTreeMap<String, u32>,
}

/// The thresholds of the static checks.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Thresholds {
    /// Text: a message whose token distance reaches this is `moderate` (below it, `minor`).
    #[serde(default = "text_moderate")]
    pub text_moderate: f64,
    /// Text: a message whose token distance reaches this is `major`.
    #[serde(default = "text_major")]
    pub text_major: f64,
    /// Parameters: a temperature change of at least this much (or across 0) is `moderate`.
    #[serde(default = "temperature_step")]
    pub temperature: f64,
}

fn text_moderate() -> f64 {
    0.05
}
fn text_major() -> f64 {
    0.25
}
fn temperature_step() -> f64 {
    0.3
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            text_moderate: text_moderate(),
            text_major: text_major(),
            temperature: temperature_step(),
        }
    }
}

/// Settings for one prompt that differ from the defaults. Every field left out takes the default.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PromptOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thresholds: Option<Thresholds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watched_labels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert_level: Option<DriftLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_on: Option<Vec<BehaviourVerdict>>,
    /// Schedules to start once with `VIGILY_PROMPT=name@N` when version N is created or a watched
    /// label moves to it (besides schedules whose configuration names the prompt).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedules: Option<Vec<String>>,
    /// `false` keeps this prompt out of the semantic check, so its text is never sent to the
    /// embeddings provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic: Option<bool>,
}

/// The secret that holds the embeddings provider's API key.
pub const EMBEDDINGS_SECRET: &str = "embeddings.api_key";

/// Where the semantic check gets its embeddings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EmbeddingProvider {
    /// No semantic check: prompt text never leaves the engine.
    #[default]
    None,
    /// An endpoint that speaks the OpenAI embeddings API (`POST /v1/embeddings`): a hosted
    /// provider, or a local server such as Text Embeddings Inference.
    OpenaiCompatible,
}

impl EmbeddingProvider {
    pub fn as_str(&self) -> &'static str {
        match self {
            EmbeddingProvider::None => "none",
            EmbeddingProvider::OpenaiCompatible => "openai-compatible",
        }
    }
}

/// The embeddings provider of the semantic check. Its API key is the secret
/// [`EMBEDDINGS_SECRET`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingSettings {
    #[serde(default)]
    pub provider: EmbeddingProvider,
    /// The provider's address: a base URL (`https://api.example.com`), one ending in `/v1`, or
    /// the full embeddings endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Thresholds that replace the model's calibration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thresholds: Option<SemanticThresholds>,
}

impl EmbeddingSettings {
    /// Whether the semantic check runs: a provider with an address and a model.
    pub fn enabled(&self) -> bool {
        self.provider != EmbeddingProvider::None
            && self.url.as_deref().is_some_and(|u| !u.trim().is_empty())
            && self.model.as_deref().is_some_and(|m| !m.trim().is_empty())
    }
}

/// Distances of a calibration set: quantiles of 1 − cosine over its pairs.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DistanceQuantiles {
    pub p05: f64,
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
}

/// The calibration of one embeddings model: the distances of the built-in paraphrase pairs and
/// different-instruction pairs, and the thresholds drawn from them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticCalibration {
    pub model: String,
    pub model_digest: String,
    /// The version of the built-in calibration set.
    pub set: String,
    /// Pairs of each kind.
    pub pairs: u32,
    pub paraphrase: DistanceQuantiles,
    pub different: DistanceQuantiles,
    /// `minor` at the paraphrase median, `moderate` at its 95th percentile, `major` at the
    /// different-instruction median; absent when the model does not separate the two sets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thresholds: Option<SemanticThresholds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// UTC microseconds.
    pub computed_at: i64,
}

/// `GET prompts/embeddings`: the embeddings provider, its key's state, the calibration and the
/// cache. Never the key itself, and never prompt text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingsStatus {
    pub provider: EmbeddingProvider,
    /// Whether the semantic check runs.
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_digest: Option<String>,
    /// The state of [`EMBEDDINGS_SECRET`].
    pub api_key: crate::secrets::SecretState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration: Option<SemanticCalibration>,
    /// The thresholds in force: the settings', else the calibration's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thresholds: Option<SemanticThresholds>,
    /// `settings` or `calibration`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thresholds_from: Option<String>,
    /// Vectors in the embedding cache, every model together.
    pub cached_vectors: usize,
    /// The most vectors kept (`[prompts] embedding_cache`).
    pub cache_limit: usize,
}

/// `GET/PUT prompts/settings`: how prompt drift is judged and when it sends an alert. `PUT` sends
/// the whole settings with the `version` it read (409 when they changed since).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptSettings {
    /// 0 before the settings were first saved; each save adds one.
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub thresholds: Thresholds,
    /// Labels whose moves are checked, and whose versions new versions are compared with.
    #[serde(default = "watched_labels")]
    pub watched_labels: Vec<String>,
    /// The lowest static level that sends an alert: `moderate` sends warnings for moderate and
    /// critical alerts for major changes.
    #[serde(default = "alert_level")]
    pub alert_level: DriftLevel,
    /// Behavioural verdicts that send an alert besides `regressed`, such as `improved`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notify_on: Vec<BehaviourVerdict>,
    /// Without an evaluated version, the cumulative pair compares with the version `production`
    /// pointed at this many days ago.
    #[serde(default = "cumulative_days")]
    pub cumulative_days: u32,
    /// Behaviour: how many of the older version's newest runs form the baseline.
    #[serde(default = "window")]
    pub window: usize,
    /// Production evidence: the days before and after a watched label's move whose traces are
    /// compared, when no eval run compares the two versions.
    #[serde(default = "trace_window_days")]
    pub trace_window_days: u32,
    /// Production evidence: the fewest traces with a score (or with output descriptors) each
    /// window needs; below it the verdict is `insufficient`.
    #[serde(default = "min_traces")]
    pub min_traces: usize,
    /// The embeddings provider of the semantic check; `none` (off) by default.
    #[serde(default)]
    pub embeddings: EmbeddingSettings,
    /// Overrides per prompt name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prompts: BTreeMap<String, PromptOverrides>,
    /// UTC microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_by: Option<String>,
}

fn watched_labels() -> Vec<String> {
    vec![crate::prompts::DEFAULT_LABEL.to_string()]
}
fn alert_level() -> DriftLevel {
    DriftLevel::Moderate
}
fn cumulative_days() -> u32 {
    30
}
fn window() -> usize {
    7
}
fn trace_window_days() -> u32 {
    7
}
fn min_traces() -> usize {
    50
}

impl Default for PromptSettings {
    fn default() -> Self {
        Self {
            version: 0,
            thresholds: Thresholds::default(),
            watched_labels: watched_labels(),
            alert_level: alert_level(),
            notify_on: Vec::new(),
            cumulative_days: cumulative_days(),
            window: window(),
            trace_window_days: trace_window_days(),
            min_traces: min_traces(),
            embeddings: EmbeddingSettings::default(),
            prompts: BTreeMap::new(),
            updated_at: None,
            changed_by: None,
        }
    }
}

/// The settings that apply to one prompt: the defaults with its overrides.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectiveSettings {
    pub thresholds: Thresholds,
    pub watched_labels: Vec<String>,
    pub alert_level: DriftLevel,
    pub notify_on: Vec<BehaviourVerdict>,
    pub cumulative_days: u32,
    pub window: usize,
    pub trace_window_days: u32,
    pub min_traces: usize,
    /// Linked schedules from the settings (the engine adds those its configuration links).
    pub schedules: Vec<String>,
    /// Whether the semantic check runs for this prompt: a provider is configured and the prompt
    /// is not opted out.
    pub semantic: bool,
}

impl PromptSettings {
    /// The settings for prompt `name`.
    pub fn effective(&self, name: &str) -> EffectiveSettings {
        let o = self.prompts.get(name).cloned().unwrap_or_default();
        EffectiveSettings {
            thresholds: o.thresholds.unwrap_or(self.thresholds),
            watched_labels: o
                .watched_labels
                .unwrap_or_else(|| self.watched_labels.clone()),
            alert_level: o.alert_level.unwrap_or(self.alert_level),
            notify_on: o.notify_on.unwrap_or_else(|| self.notify_on.clone()),
            cumulative_days: self.cumulative_days,
            window: self.window,
            trace_window_days: self.trace_window_days,
            min_traces: self.min_traces,
            schedules: o.schedules.unwrap_or_default(),
            semantic: self.embeddings.enabled() && o.semantic != Some(false),
        }
    }
}

/// One version's production outputs and scores, from its traces that belong to no run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VersionOutputs {
    pub version: u32,
    /// LLM outputs (spans) with descriptors.
    pub outputs: usize,
    /// The mean of each numeric descriptor (for `refusal`, `json_valid` and `schema_valid`, the
    /// share of outputs), over the traces that have it.
    #[serde(default)]
    pub descriptors: BTreeMap<String, f64>,
    /// The mean of each numeric or boolean score, with the number of scored traces.
    #[serde(default)]
    pub scores: BTreeMap<String, ScoreMean>,
    /// The first and last trace seen, UTC microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_at: Option<i64>,
}

/// A score's mean over a version's traces.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScoreMean {
    pub mean: f64,
    pub n: usize,
}

/// `GET prompts/{name}/outputs?days=`: each version's production outputs and scores over the last
/// `days` days (30 by default), newest version first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptOutputs {
    pub name: String,
    pub days: u32,
    pub versions: Vec<VersionOutputs>,
}
/// The slow-drift trends of one prompt suite.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptSuiteTrends {
    /// The prompt suite's key.
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset: Option<String>,
    /// By score name.
    pub trends: BTreeMap<String, crate::drift::ScoreTrend>,
}

/// `GET prompts/{name}/trends`: a CUSUM on the per-run means of each score of each prompt suite,
/// across versions, with change points and alarms to mark on a chart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptTrends {
    pub name: String,
    pub suites: Vec<PromptSuiteTrends>,
}

/// The two versions an alert compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionPair {
    pub from: u32,
    pub to: u32,
}

/// What a `prompt_drift` alert says beyond its title.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptAlert {
    /// `previous`, `label:<label>`, `cumulative`.
    pub pair: String,
    /// The static level (static alerts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<DriftLevel>,
    /// The behavioural verdict (behavioural alerts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behaviour: Option<BehaviourVerdict>,
    /// The verdict's one-line summary.
    pub summary: String,
    /// At most three lines, largest finding first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub explanation: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_order_from_unchanged_to_major() {
        assert!(DriftLevel::Unchanged < DriftLevel::Cosmetic);
        assert!(DriftLevel::Minor < DriftLevel::Moderate);
        assert!(DriftLevel::Moderate < DriftLevel::Major);
        assert_eq!(
            serde_json::to_value(BehaviourVerdict::NoChange).unwrap(),
            "no_change"
        );
    }

    #[test]
    fn unknown_checks_read_as_other() {
        let c: DriftCheck = serde_json::from_value(serde_json::json!({
            "check": "lexical", "level": "minor", "distance": 0.1
        }))
        .unwrap();
        assert_eq!(c, DriftCheck::Other);
        assert_eq!(c.level(), None);
    }

    #[test]
    fn the_semantic_check_carries_its_level_when_calibrated() {
        let c: DriftCheck = serde_json::from_value(serde_json::json!({
            "check": "semantic", "level": "moderate", "max_distance": 0.21,
            "mean_distance": 0.07, "model": "example-embed", "model_digest": "0123",
            "calibrated": true, "chunks_from": 3, "chunks_to": 3
        }))
        .unwrap();
        assert_eq!(c.level(), Some(DriftLevel::Moderate));
        let DriftCheck::Semantic(mut s) = c else {
            panic!("a semantic check")
        };
        s.level = None;
        assert_eq!(DriftCheck::Semantic(s).level(), None);
    }

    #[test]
    fn the_semantic_check_is_off_until_a_provider_is_configured() {
        let mut s = PromptSettings::default();
        assert_eq!(s.embeddings.provider, EmbeddingProvider::None);
        assert!(!s.effective("a").semantic);
        s.embeddings = EmbeddingSettings {
            provider: EmbeddingProvider::OpenaiCompatible,
            url: Some("http://127.0.0.1:9".into()),
            model: Some("example-embed".into()),
            thresholds: None,
        };
        assert!(s.effective("a").semantic);
        s.prompts.insert(
            "a".into(),
            PromptOverrides {
                semantic: Some(false),
                ..Default::default()
            },
        );
        assert!(!s.effective("a").semantic && s.effective("b").semantic);
        assert_eq!(
            serde_json::to_value(EmbeddingProvider::OpenaiCompatible).unwrap(),
            "openai-compatible"
        );
    }

    #[test]
    fn overrides_replace_the_defaults_per_prompt() {
        let mut s = PromptSettings::default();
        s.prompts.insert(
            "support/answer".into(),
            PromptOverrides {
                watched_labels: Some(vec!["production".into(), "staging".into()]),
                ..Default::default()
            },
        );
        assert_eq!(s.effective("other").watched_labels, ["production"]);
        assert_eq!(s.effective("support/answer").watched_labels.len(), 2);
        assert_eq!(s.effective("other").alert_level, DriftLevel::Moderate);
    }
}
