//! The prompt registry: prompts, their immutable versions and the labels that point at them.
//!
//! A prompt is a name (`support/answer`; slashes form folders) with a kind fixed when it is
//! created: `text` (one template string) or `chat` (a list of messages and placeholders). Each
//! push of new content makes version N + 1; a push identical to the newest version returns that
//! version unchanged, so pushes are idempotent. Versions never change. Labels (`production`,
//! `staging`) move between versions, and every move is kept as a [`PromptEvent`]. `latest` is
//! implicit: it is always the newest version and cannot be set.
//!
//! Templates name their variables as `{{name}}`, with optional spaces or tabs inside the braces
//! (`{{ question }}`), the syntax Langfuse uses. [`variables`] is the one parser; the Python SDK
//! follows the same rules, and `tests/fixtures/prompt_variables.json` pins them for both.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::model::RunStatus;

/// The label `GET prompts/{name}` resolves when neither a version nor a label is asked for.
pub const DEFAULT_LABEL: &str = "production";

/// The implicit label of the newest version; it cannot be set or removed.
pub const LATEST: &str = "latest";

/// The longest prompt name, in characters.
pub const MAX_NAME: usize = 200;

/// The longest label, in characters.
pub const MAX_LABEL: usize = 64;

/// Whether a prompt is one string or a conversation. Fixed when the prompt is created.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptKind {
    Text,
    Chat,
}

impl PromptKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            PromptKind::Text => "text",
            PromptKind::Chat => "chat",
        }
    }
}

/// Where a prompt's versions come from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptSource {
    /// Pushed to vigily (the SDK, the command line or the API).
    #[default]
    Vigily,
    /// Imported from Langfuse by a connector; read-only in vigily.
    Langfuse,
}

impl PromptSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            PromptSource::Vigily => "vigily",
            PromptSource::Langfuse => "langfuse",
        }
    }
}

/// One entry of a chat template.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ChatEntry {
    /// A message: `{"role": "system", "content": "..."}`.
    Message { role: String, content: String },
    /// Where the caller inserts a list of messages (chat history): `{"placeholder": "history"}`.
    Placeholder { placeholder: String },
}

/// A prompt's template: a string for `text`, a list of entries for `chat`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Template {
    Text(String),
    Chat(Vec<ChatEntry>),
}

impl Template {
    /// The kind of prompt this template belongs to.
    pub fn kind(&self) -> PromptKind {
        match self {
            Template::Text(_) => PromptKind::Text,
            Template::Chat(_) => PromptKind::Chat,
        }
    }

    /// The template as text for people and line diffs: a text template as it is; a chat
    /// template as one `[role]` line per message followed by its content, and one
    /// `[placeholder: name]` line per placeholder.
    pub fn to_text(&self) -> String {
        match self {
            Template::Text(t) => t.clone(),
            Template::Chat(entries) => {
                let mut out = String::new();
                for e in entries {
                    match e {
                        ChatEntry::Message { role, content } => {
                            out.push('[');
                            out.push_str(role);
                            out.push_str("]\n");
                            out.push_str(content);
                            if !content.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                        ChatEntry::Placeholder { placeholder } => {
                            out.push_str("[placeholder: ");
                            out.push_str(placeholder);
                            out.push_str("]\n");
                        }
                    }
                }
                out
            }
        }
    }

    /// The variables of the template in order of first appearance (see [`variables`]).
    pub fn variables(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut add = |s: &str| {
            for v in variables(s) {
                if !out.contains(&v) {
                    out.push(v);
                }
            }
        };
        match self {
            Template::Text(t) => add(t),
            Template::Chat(entries) => {
                for e in entries {
                    if let ChatEntry::Message { content, .. } = e {
                        add(content);
                    }
                }
            }
        }
        out
    }

    /// The placeholder names of a chat template, in order.
    pub fn placeholders(&self) -> Vec<String> {
        match self {
            Template::Text(_) => Vec::new(),
            Template::Chat(entries) => entries
                .iter()
                .filter_map(|e| match e {
                    ChatEntry::Placeholder { placeholder } => Some(placeholder.clone()),
                    ChatEntry::Message { .. } => None,
                })
                .collect(),
        }
    }
}

/// A variable reference found in a template string: its name and the byte range of the whole
/// `{{ ... }}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariableRef {
    pub name: String,
    pub start: usize,
    pub end: usize,
}

/// The `{{name}}` references in `s`, left to right, without overlaps. Inside the braces, spaces
/// and tabs may surround the name; the name starts with an ASCII letter or `_` and continues
/// with ASCII letters, digits, `_`, `.` or `-`. Anything else between double braces is text.
/// After a `{{` that does not start a reference, the search goes on at the next character, so
/// `{{{x}}}` holds the reference `{{x}}`.
pub fn variable_refs(s: &str) -> Vec<VariableRef> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < b.len() {
        if b[i] == b'{' && b[i + 1] == b'{' {
            if let Some((name, end)) = reference_at(b, i) {
                out.push(VariableRef {
                    name,
                    start: i,
                    end,
                });
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// The reference starting at `b[i..]` (which begins with `{{`): its name and end.
fn reference_at(b: &[u8], i: usize) -> Option<(String, usize)> {
    let space = |c: u8| c == b' ' || c == b'\t';
    let mut j = i + 2;
    while j < b.len() && space(b[j]) {
        j += 1;
    }
    let start = j;
    if j >= b.len() || !(b[j].is_ascii_alphabetic() || b[j] == b'_') {
        return None;
    }
    j += 1;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || matches!(b[j], b'_' | b'.' | b'-')) {
        j += 1;
    }
    let name = std::str::from_utf8(&b[start..j]).ok()?.to_string();
    while j < b.len() && space(b[j]) {
        j += 1;
    }
    (j + 1 < b.len() && b[j] == b'}' && b[j + 1] == b'}').then(|| (name, j + 2))
}

/// The variable names in `s`, in order of first appearance, each once.
pub fn variables(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in variable_refs(s) {
        if !out.contains(&r.name) {
            out.push(r.name);
        }
    }
    out
}

/// Checks a prompt name: 1 to [`MAX_NAME`] characters of `A-Za-z0-9._-/`, where slashes separate
/// folders, so no empty segment, no segment `.` or `..`, and no slash at either end.
pub fn check_name(name: &str) -> Result<(), String> {
    let chars_ok = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'));
    let segments_ok = name
        .split('/')
        .all(|s| !s.is_empty() && s != "." && s != "..");
    if !name.is_empty() && name.len() <= MAX_NAME && chars_ok && segments_ok {
        Ok(())
    } else {
        Err(format!(
            "prompt name {name:?} must be 1 to {MAX_NAME} letters, digits, '.', '_', '-' or '/', \
             with '/' only between folder names (support/answer)"
        ))
    }
}

/// Checks a label: 1 to [`MAX_LABEL`] letters, digits, `.`, `_` or `-`, and not `latest`.
pub fn check_label(label: &str) -> Result<(), String> {
    if label == LATEST {
        return Err(
            "`latest` always points at the newest version and cannot be set or removed".into(),
        );
    }
    let ok = !label.is_empty()
        && label.len() <= MAX_LABEL
        && label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "label {label:?} must be 1 to {MAX_LABEL} letters, digits, '.', '_' or '-'"
        ))
    }
}

/// The head of a prompt name: its kind, newest version and labels.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Prompt {
    pub name: String,
    pub kind: PromptKind,
    /// The newest version number (what `latest` resolves to).
    pub latest_version: u32,
    /// Where each label points: `{"production": 7, "staging": 8}`. `latest` is not listed.
    #[serde(default)]
    pub labels: BTreeMap<String, u32>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub source: PromptSource,
    /// The connector that imports it, for imported prompts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connector: Option<String>,
    /// UTC microseconds.
    pub created_at: i64,
    /// UTC microseconds of the last new version or label move.
    pub updated_at: i64,
    /// Imported prompts: versions deleted at the source, in order. vigily keeps them for
    /// history; no label points at them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream_deleted: Vec<u32>,
    /// The last drift verdict: the highest of the pairs checked at the last new version or move
    /// of a watched label (answers only; never stored with the head).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift: Option<crate::prompt_drift::DriftSummary>,
}

impl Prompt {
    /// The labels that point at `version`, in name order.
    pub fn labels_of(&self, version: u32) -> Vec<String> {
        self.labels
            .iter()
            .filter(|(_, v)| **v == version)
            .map(|(l, _)| l.clone())
            .collect()
    }
}

/// Where an imported version came from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Upstream {
    /// The connector's id.
    pub connector: String,
    /// The prompt's id or name upstream.
    pub id: String,
    pub version: u32,
    /// UTC microseconds, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

/// How many template lines a version added and removed against the version before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineChanges {
    /// The version compared with (this version − 1).
    pub from: u32,
    pub added: u32,
    pub removed: u32,
}

/// One immutable version of a prompt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptVersion {
    pub name: String,
    /// From 1, sequential per name.
    pub version: u32,
    pub kind: PromptKind,
    pub template: Template,
    /// The template's variables in order of first appearance, derived by the engine.
    #[serde(default)]
    pub variables: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Model parameters: temperature, max_tokens, top_p, stop, seed, response_format, tools, ...
    #[serde(default)]
    pub params: Map<String, Value>,
    /// The rest of the provider configuration, kept verbatim.
    #[serde(default)]
    pub config: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_message: Option<String>,
    /// Who pushed it (the principal), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// UTC microseconds.
    pub created_at: i64,
    #[serde(default)]
    pub source: PromptSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<Upstream>,
    /// Imported versions with prompt references: the template with the references inlined, as
    /// the source resolves it, when the connector stores it (`resolve`) and it differs from
    /// `template`. `template` is always the text as its author wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<Template>,
    /// BLAKE3 (first 32 hex digits) of the canonical template (Unicode NFC), model, params and
    /// config. Labels and tags are not part of it.
    pub content_hash: String,
    /// Template lines added and removed against the previous version; none for version 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<LineChanges>,
    /// The labels that point at this version now (answers only; never stored).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// In the answer to a push: whether it made a new version (false when the content equals
    /// the newest version's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<bool>,
    /// Imported versions deleted at the source (answers only; never stored).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub upstream_deleted: bool,
}

/// `POST prompts`: a version to push.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewPromptVersion {
    pub name: String,
    pub template: Template,
    /// Must match the template's shape when given; a prompt's kind never changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<PromptKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub params: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub config: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_message: Option<String>,
    /// Labels to point at the pushed version (or at the newest one, when nothing changed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// Replaces the prompt's tags when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

/// `GET prompts`: every prompt that matches the filters, by name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Prompts {
    pub prompts: Vec<Prompt>,
    /// What links to each listed prompt, by name; prompts without links are left out.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub links: BTreeMap<String, LinkCounts>,
}

/// How many runs, prompt suites and traces link to any version of a prompt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkCounts {
    /// Eval runs that evaluated a version.
    pub eval_runs: u32,
    /// Other runs linked to a version.
    pub runs: u32,
    /// Prompt suites: experiment, dataset and prompt name.
    pub suites: u32,
    /// Traces with a span that used a version.
    pub traces: u32,
}

/// `GET prompts` parameters.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PromptsQuery {
    /// Only prompts in this folder or below it (`support` matches `support/answer`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Only prompts with this tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Only prompts from this source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<PromptSource>,
    /// Only prompts whose name contains this text (case ignored).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub q: Option<String>,
}

/// `GET prompts/{name}` parameters: a version or a label (at most one). Neither means
/// `production` when that label is set, else the newest version.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PromptQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// One row of `GET prompts/{name}/versions`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptVersionSummary {
    pub version: u32,
    /// The labels that point at it now.
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub created_at: i64,
    pub content_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<LineChanges>,
    /// Imported versions deleted at the source.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub upstream_deleted: bool,
    /// The static drift level against the previous version, once computed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift: Option<crate::prompt_drift::DriftLevel>,
    /// What the prompt's linked schedules did for this version; absent when no schedule is linked
    /// or the version was never a trigger (created, or a watched label moved to it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked: Option<LinkedVersion>,
}

/// What linked schedules did for a version, overall and per schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkedState {
    /// Started for the version, with `VIGILY_PROMPT=name@N`.
    Started,
    /// The schedule was running when the version arrived; the version waits in the schedule's
    /// pending slot and starts when that run ends.
    Pending,
    /// The version waited, and a later change took the slot before the schedule was free. It is
    /// not evaluated by the schedule.
    Superseded,
    /// The prompt's first version: there is no earlier version to compare, so nothing starts.
    FirstVersion,
    /// Not started: the schedule is disabled or no longer configured.
    NotStarted,
}

impl LinkedState {
    pub fn as_str(&self) -> &'static str {
        match self {
            LinkedState::Started => "started",
            LinkedState::Pending => "pending",
            LinkedState::Superseded => "superseded",
            LinkedState::FirstVersion => "first_version",
            LinkedState::NotStarted => "not_started",
        }
    }
}

/// One linked schedule's part in [`LinkedVersion`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkedSchedule {
    pub schedule: String,
    /// `started`, `pending`, `superseded` or `not_started`.
    pub state: LinkedState,
    /// The schedule run started for the version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// The version that took the pending slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<u32>,
    /// When it entered this state (UTC microseconds).
    pub at: i64,
}

/// What the linked schedules did for one version of a prompt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkedVersion {
    /// `pending` while any schedule waits; else `started` when any started; else `superseded`,
    /// `first_version` or `not_started`.
    pub state: LinkedState,
    /// When the version first triggered its linked schedules (UTC microseconds).
    pub at: i64,
    #[serde(default)]
    pub schedules: Vec<LinkedSchedule>,
    /// With `superseded`: the newest version that took its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<u32>,
    /// One or more sentences that say what happened, such as "No earlier version to compare, so no
    /// linked schedule started."
    #[serde(default)]
    pub note: String,
}

/// `GET prompts/{name}/versions`: the head and every version, newest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptVersions {
    pub prompt: Prompt,
    pub versions: Vec<PromptVersionSummary>,
}

/// `PUT prompts/{name}/labels/{label}`: the version the label moves to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SetLabel {
    pub version: u32,
}

/// What happened to a prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptAction {
    /// A new version was pushed or imported.
    Created,
    /// A label was set on a version (moved from `previous`, when it pointed elsewhere).
    Labelled,
    /// A label was removed from a version.
    Unlabelled,
    /// A version was deleted upstream; vigily keeps it for history.
    Deleted,
}

impl PromptAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            PromptAction::Created => "created",
            PromptAction::Labelled => "labelled",
            PromptAction::Unlabelled => "unlabelled",
            PromptAction::Deleted => "deleted",
        }
    }
}

/// One change to a prompt: a version created, or a label set or removed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptEvent {
    /// UTC microseconds.
    pub at: i64,
    /// Who made the change: `local`, `admin`, `token:<name>`, `langfuse:<connector>`.
    pub principal: String,
    pub action: PromptAction,
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// For a label move: the version the label pointed at before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<u32>,
}

/// `GET prompts/{name}/events`: the prompt's changes, newest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptEvents {
    pub name: String,
    pub events: Vec<PromptEvent>,
}

/// `DELETE prompts/{name}`: what was deleted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptDeleted {
    pub name: String,
    /// How many versions were deleted.
    pub versions: u32,
}

/// The reserved run parameter that links a run (an eval run, or any run through
/// `run.link_prompt`) to the prompt version it used: [`PromptLink`].
pub const PROMPT_PARAM: &str = "__prompt__";

/// Span attributes naming the prompt a span used, by family: vigily's own, then the names
/// Langfuse's OpenTelemetry instrumentation sets. The first family with both a name and a
/// version wins.
pub const SPAN_ATTRIBUTES: [(&str, &str); 3] = [
    ("vigily.prompt.name", "vigily.prompt.version"),
    (
        "langfuse.observation.prompt.name",
        "langfuse.observation.prompt.version",
    ),
    ("langfuse.prompt.name", "langfuse.prompt.version"),
];

/// The most distinct prompt versions a trace summary lists.
pub const MAX_TRACE_PROMPTS: usize = 8;

/// A prompt version, by name and number.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PromptRef {
    pub name: String,
    pub version: u32,
}

impl PromptRef {
    /// The prompt a span's attributes name (see [`SPAN_ATTRIBUTES`]), with the two keys it was
    /// read from. The version may be a number or a string of digits; a name that is not a valid
    /// prompt name, or a version below 1, names nothing.
    pub fn from_attributes(attrs: &Map<String, Value>) -> Option<(PromptRef, [&'static str; 2])> {
        SPAN_ATTRIBUTES.iter().find_map(|(n, v)| {
            let name = attrs.get(*n)?.as_str()?.trim();
            let version = match attrs.get(*v)? {
                Value::Number(x) => u32::try_from(x.as_u64()?).ok()?,
                Value::String(s) => s.trim().parse().ok()?,
                _ => return None,
            };
            (version >= 1 && check_name(name).is_ok()).then(|| {
                (
                    PromptRef {
                        name: name.to_string(),
                        version,
                    },
                    [*n, *v],
                )
            })
        })
    }

    /// Checks the name and the version (from 1).
    pub fn check(&self) -> Result<(), String> {
        check_name(&self.name)?;
        if self.version == 0 {
            return Err("prompt versions start at 1".into());
        }
        Ok(())
    }
}

impl std::fmt::Display for PromptRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.name, self.version)
    }
}

/// The value of a run's `__prompt__` parameter: the prompt version it used.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptLink {
    pub name: String,
    pub version: u32,
    /// The version's content hash, when the client knew it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
}

/// A linked run, as `GET prompts/{name}/links` lists it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkedRun {
    pub run_id: String,
    pub name: String,
    /// `eval`, `training` or another kind.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<String>,
    pub created_at: i64,
    pub status: RunStatus,
    pub version: u32,
}

/// One eval run of a prompt suite.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptSuiteRun {
    pub run_id: String,
    pub name: String,
    pub created_at: i64,
    pub status: RunStatus,
    /// The prompt version the run evaluated.
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset_version: Option<u64>,
    /// The run's aggregate scores (the last value of each `eval/<score>` metric).
    #[serde(default)]
    pub scores: BTreeMap<String, f64>,
}

/// A prompt suite: the eval runs that share an experiment, a dataset and a prompt name, whatever
/// their target reference, so runs of successive prompt versions can be compared even when the
/// target reference names the version.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptSuite {
    /// A stable key of experiment, dataset and prompt name (distinct from suite keys).
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset: Option<String>,
    pub prompt: String,
    /// The versions evaluated, ascending.
    pub versions: Vec<u32>,
    /// Every score name seen, sorted.
    pub scores: Vec<String>,
    /// Oldest first.
    pub runs: Vec<PromptSuiteRun>,
}

/// What links to one version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionLinks {
    pub version: u32,
    /// Eval runs that evaluated it.
    pub eval_runs: u32,
    /// Other runs linked to it.
    pub runs: u32,
    /// Traces with a span that used it.
    pub traces: u32,
}

/// `GET prompts/{name}/links?version=`: the runs, prompt suites and trace counts linked to a
/// prompt's versions (to one version with `version`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PromptLinks {
    pub name: String,
    /// Versions with at least one link, newest first.
    pub versions: Vec<VersionLinks>,
    /// The prompt suites, newest activity first.
    pub suites: Vec<PromptSuite>,
    /// Every linked run, newest first.
    pub runs: Vec<LinkedRun>,
}

/// `GET prompts/{name}/links` parameters.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LinksQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_follow_the_double_brace_rules() {
        assert_eq!(
            variables("Hi {{name}}, {{ name }} {{\ttopic\t}}"),
            ["name", "topic"]
        );
        assert_eq!(variables("{{{x}}}"), ["x"]);
        assert!(variables("{{}} {{ }} {{1x}} {{a b}} {x} {{a").is_empty());
        let r = variable_refs("a {{ q }} b");
        assert_eq!((r[0].start, r[0].end), (2, 9));
    }

    #[test]
    fn names_and_labels_are_checked() {
        for ok in ["a", "support/answer", "a.b-c_d/e/f", "v1.2"] {
            assert!(check_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "/a",
            "a/",
            "a//b",
            "a/../b",
            "./a",
            "a b",
            "é",
            &"x".repeat(201),
        ] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        assert!(check_label("production").is_ok());
        assert!(check_label("latest").unwrap_err().contains("newest"));
        assert!(check_label("a/b").is_err());
    }

    #[test]
    fn chat_templates_read_and_render() {
        let t: Template = serde_json::from_value(serde_json::json!([
            {"role": "system", "content": "Be brief."},
            {"placeholder": "history"},
            {"role": "user", "content": "{{question}}"}
        ]))
        .unwrap();
        assert_eq!(t.kind(), PromptKind::Chat);
        assert_eq!(t.variables(), ["question"]);
        assert_eq!(t.placeholders(), ["history"]);
        assert_eq!(
            t.to_text(),
            "[system]\nBe brief.\n[placeholder: history]\n[user]\n{{question}}\n"
        );
        let t: Template = serde_json::from_value(serde_json::json!("Hi {{name}}")).unwrap();
        assert_eq!(t.kind(), PromptKind::Text);
    }
}
