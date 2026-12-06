//! Connectors: sources outside vigily that the engine imports from. The first kind is Langfuse,
//! whose prompts (every version, its labels and tags) become read-only prompts in the registry
//! named `langfuse/<connector>/<name>`.
//!
//! A connector can also import traces and their scores (off by default): Langfuse generations that
//! used a prompt become vigily traces with `source: langfuse`, linked to the imported prompt
//! version, and their scores become trace scores. Imported traces pass the engine's payload policy
//! like traces sent to vigily; inputs and outputs are not even requested unless `import.payloads`
//! is set.
//!
//! A connector holds its settings (host, public key, sync interval, whether resolved templates
//! are stored, what it imports) and two secrets, `secret_key` (required) and `webhook_secret` (optional, for
//! signed webhooks). Secrets are write-only, as for notification channels: they are sent as
//! [`SecretInput`] and answered as [`SecretState`], never as values.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::notifications::SecretInput;
use crate::secrets::SecretState;

/// Langfuse Cloud's EU region, the default host.
pub const DEFAULT_LANGFUSE_HOST: &str = "https://cloud.langfuse.com";

/// The default time between two polling syncs, in seconds.
pub const DEFAULT_INTERVAL: u64 = 300;

/// The shortest time between two polling syncs, in seconds.
pub const MIN_INTERVAL: u64 = 60;

/// The longest time between two polling syncs, in seconds (one day).
pub const MAX_INTERVAL: u64 = 86_400;

/// The folder imported prompts are named under: `langfuse/<connector>/<name>`.
pub const IMPORT_FOLDER: &str = "langfuse";

/// The default budget of rate-limited requests (observations, scores) per minute: under the 30 a
/// minute Langfuse Cloud's Hobby plan allows for its general API.
pub const DEFAULT_REQUESTS_PER_MINUTE: u32 = 20;

/// The largest `max_requests_per_minute`.
pub const MAX_REQUESTS_PER_MINUTE: u32 = 1_000;

/// How far back the first trace import reaches, in days.
pub const BACKFILL_DAYS: u32 = 30;

/// The value of `source` on imported traces and scores.
pub const LANGFUSE_SOURCE: &str = "langfuse";

/// What a connector imports. Prompts are on by default; traces, scores and payloads are off.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImportSettings {
    /// Prompt versions, labels and tags.
    #[serde(default = "yes")]
    pub prompts: bool,
    /// Generations that used a prompt, as traces (Langfuse observations).
    #[serde(default)]
    pub traces: bool,
    /// The scores of imported traces. Needs `traces`.
    #[serde(default)]
    pub scores: bool,
    /// Also request the generations' inputs and outputs. They are stored as the payload policy
    /// allows; without this, imported traces hold metadata only.
    #[serde(default)]
    pub payloads: bool,
    /// The vigily project whose payload policy applies to imported traces; without one, the
    /// strictest configured policy applies, as for traces whose project is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

impl Default for ImportSettings {
    fn default() -> Self {
        Self {
            prompts: true,
            traces: false,
            scores: false,
            payloads: false,
            project: None,
        }
    }
}

/// `PATCH connectors/{id}`: the import settings to change.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImportPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traces: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scores: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payloads: Option<bool>,
    /// An empty string removes the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

fn default_requests_per_minute() -> u32 {
    DEFAULT_REQUESTS_PER_MINUTE
}

/// What a connector imports from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectorKind {
    #[default]
    Langfuse,
}

impl ConnectorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConnectorKind::Langfuse => "langfuse",
        }
    }

    /// The secret fields of this kind and whether each is required.
    pub fn secret_fields(&self) -> &'static [(&'static str, bool)] {
        match self {
            ConnectorKind::Langfuse => &[("secret_key", true), ("webhook_secret", false)],
        }
    }
}

/// A connector's settings that are not secret.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectorSettings {
    /// The base URL: `https://cloud.langfuse.com` (EU, the default), another Langfuse Cloud
    /// region, or a self-hosted address.
    pub host: String,
    /// The project's public key (`pk-lf-...`); the user name of HTTP Basic authentication.
    pub public_key: String,
    /// Seconds between two polling syncs ([`MIN_INTERVAL`] to [`MAX_INTERVAL`]).
    pub interval: u64,
    /// Also store each version's resolved template (prompt references inlined) beside the raw
    /// one.
    #[serde(default)]
    pub resolve: bool,
    /// Import only prompts whose Langfuse name matches one of these globs (`*` any characters,
    /// `?` one); every prompt when empty. Imported traces are filtered by their prompt the same
    /// way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompts: Vec<String>,
    /// What the connector imports.
    #[serde(default)]
    pub import: ImportSettings,
    /// Rate-limited requests (observations and scores) per minute, at most; also the most such
    /// requests one sync sends, so an import larger than that continues at the next sync. Prompt
    /// requests are not rate-limited by Langfuse and do not count.
    #[serde(default = "default_requests_per_minute")]
    pub max_requests_per_minute: u32,
}

/// A connector as the API answers it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Connector {
    pub id: String,
    /// 1 to 64 letters, digits, `.`, `_` or `-`; part of the imported prompts' names, so it
    /// cannot change.
    pub name: String,
    pub kind: ConnectorKind,
    pub enabled: bool,
    pub settings: ConnectorSettings,
    /// Each secret field's state: `secret_key`, `webhook_secret`. Never a value.
    pub secrets: BTreeMap<String, SecretState>,
    /// The folder of its imported prompts: `langfuse/<name>`.
    pub folder: String,
    /// The path Langfuse sends webhooks to, relative to the engine's address:
    /// `/api/v1/connectors/<id>/webhook`.
    pub webhook_path: String,
    pub status: ConnectorStatus,
    /// UTC microseconds.
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_by: Option<String>,
}

/// `GET connectors`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Connectors {
    pub connectors: Vec<Connector>,
}

/// How a connector's syncs stand.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectorState {
    /// No sync has finished yet.
    #[default]
    Never,
    /// The last sync succeeded.
    Ok,
    /// The last sync failed, fewer than [`FAILING_AFTER`] times in a row.
    Retrying,
    /// [`FAILING_AFTER`] or more syncs in a row failed; a `connector_failed` alert was raised.
    Failing,
    /// Switched off: it neither polls nor accepts webhooks.
    Disabled,
}

/// Failed syncs in a row after which a connector is `failing` and raises an alert.
pub const FAILING_AFTER: u32 = 3;

/// Totals over a connector's syncs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncCounts {
    /// Prompts listed by the source (matching the filter); in totals, by the newest full sync.
    #[serde(default)]
    pub prompts: u32,
    /// New versions stored.
    #[serde(default)]
    pub versions: u32,
    /// Label moves and removals applied.
    #[serde(default)]
    pub labels: u32,
    /// Versions marked as deleted upstream.
    #[serde(default)]
    pub deleted: u32,
    /// Entries in the conflict log: what could not be imported cleanly.
    #[serde(default)]
    pub conflicts: u32,
    /// Imported traces stored for the first time.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub traces: u32,
    /// Imported spans (Langfuse generations) stored.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub spans: u32,
    /// Imported scores stored, new or changed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub scores: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// How far the trace and score imports have come.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImportProgress {
    /// Every generation that started before this time (UTC microseconds) and after the
    /// backfill's start is imported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traces_until: Option<i64>,
    /// Every score given before this time is imported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scores_until: Option<i64>,
    /// Where the import began: [`BACKFILL_DAYS`] before traces were first enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backfill_from: Option<i64>,
    /// An import that used up a sync's request budget and continues at the next sync.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
}

/// What started a sync.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncTrigger {
    /// The polling interval.
    #[default]
    Poll,
    /// `POST connectors/{id}/sync`.
    Manual,
    /// A verified webhook, for one prompt.
    Webhook,
}

/// One sync: what it did, or why it failed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SyncReport {
    pub trigger: SyncTrigger,
    /// Whether every prompt was listed (deletions of whole prompts are found only then);
    /// otherwise only prompts changed since the previous sync, or one prompt for a webhook.
    pub full: bool,
    /// The one Langfuse prompt name a webhook sync read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// UTC microseconds.
    pub started_at: i64,
    pub finished_at: i64,
    pub ok: bool,
    pub counts: SyncCounts,
    /// Requests sent to the source, retries included.
    pub requests: u32,
    /// Why it failed; never holds a secret or a URL's path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A connector's sync status.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ConnectorStatus {
    pub state: ConnectorState,
    /// The newest sync, finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync: Option<SyncReport>,
    /// When the newest successful sync started (UTC microseconds); the next incremental sync
    /// asks for changes since then, less five minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<i64>,
    /// The newest failure's message, kept until a sync succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Failed syncs in a row.
    #[serde(default)]
    pub failures: u32,
    /// Prompts this connector has in the registry now.
    #[serde(default)]
    pub prompts: u32,
    /// Totals over every sync.
    #[serde(default)]
    pub totals: SyncCounts,
    /// When the next polling sync is due (UTC microseconds), when enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_sync_at: Option<i64>,
    /// The trace and score imports, when either is or was enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imports: Option<ImportProgress>,
}

/// `POST connectors`: a connector to add. Settings not given take their defaults.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NewConnector {
    pub name: String,
    #[serde(default)]
    pub kind: ConnectorKind,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// [`DEFAULT_LANGFUSE_HOST`] when not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub public_key: String,
    /// [`DEFAULT_INTERVAL`] when not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<u64>,
    #[serde(default)]
    pub resolve: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompts: Vec<String>,
    /// What to import; prompts only when not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<ImportSettings>,
    /// [`DEFAULT_REQUESTS_PER_MINUTE`] when not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_requests_per_minute: Option<u32>,
    /// `secret_key` (required) and `webhook_secret`: `{"value": "..."}` or `{"env": "NAME"}`.
    #[serde(default)]
    pub secrets: BTreeMap<String, SecretInput>,
}

fn yes() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imported_ids_are_stable_and_valid() {
        assert_eq!(imported_id("a1b2c3"), "lf_a1b2c3");
        assert_eq!(
            imported_id("0b7a3d0e-5c4f-4b8e-9d21-3f6a2c1b0e9d"),
            "lf_0b7a3d0e-5c4f-4b8e-9d21-3f6a2c1b0e9d"
        );
        let odd = imported_id("trace:with/odd chars");
        assert_eq!(odd, imported_id("trace:with/odd chars"));
        assert_eq!(odd.len(), 35);
        assert_ne!(odd, imported_id("trace:with/odd chars!"));
        assert_eq!(imported_id(&"x".repeat(62)).len(), 35);
    }

    #[test]
    fn settings_default_to_prompts_only() {
        let s: ConnectorSettings = serde_json::from_value(serde_json::json!({
            "host": DEFAULT_LANGFUSE_HOST, "public_key": "pk-lf-x", "interval": 300
        }))
        .unwrap();
        assert_eq!(s.import, ImportSettings::default());
        assert!(s.import.prompts && !s.import.traces && !s.import.scores && !s.import.payloads);
        assert_eq!(s.max_requests_per_minute, DEFAULT_REQUESTS_PER_MINUTE);
    }
}

/// `PATCH connectors/{id}`: the fields to change; the name cannot change.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ConnectorPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolve: Option<bool>,
    /// Replaces the prompt filter when given (`[]` imports every prompt).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<Vec<String>>,
    /// Import settings to change; those not given stay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<ImportPatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_requests_per_minute: Option<u32>,
    /// Secrets to set, reference or (with an empty value) remove.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, SecretInput>,
}

/// `DELETE connectors/{id}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectorDeleted {
    pub deleted: bool,
    /// Imported prompts deleted with it (`?prompts=delete`); otherwise they stay, read-only.
    pub prompts_deleted: u32,
}

/// `DELETE connectors/{id}` parameters.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeleteConnectorQuery {
    /// `delete` also deletes the prompts it imported; `keep` (the default) leaves them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<String>,
}

/// How serious a log entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Info,
    Warning,
    Error,
}

/// What a log entry is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogKind {
    /// A sync finished or failed.
    Sync,
    /// Something could not be imported cleanly: a name vigily does not accept, a version whose
    /// content changed upstream, a prompt of another source under the same name.
    Conflict,
    /// A webhook was accepted or refused.
    Webhook,
    /// A trace or score import made progress or met a problem.
    Import,
}

/// One entry of a connector's log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    /// UTC microseconds.
    pub at: i64,
    pub level: LogLevel,
    pub kind: LogKind,
    /// The Langfuse prompt name, when the entry is about one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    pub message: String,
}

/// `GET connectors/{id}/log`: entries, newest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectorLog {
    pub entries: Vec<LogEntry>,
}

/// `GET connectors/{id}/log` parameters.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LogQuery {
    /// At most this many entries (100 by default, at most 500).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Only entries of this kind (`conflict` for the conflict log).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<LogKind>,
}

/// `POST connectors/{id}/webhook`: what happened to a webhook call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WebhookAccepted {
    /// The event's id.
    pub event: String,
    /// The Langfuse prompt name a sync was started for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// True when this event id was accepted before: it starts nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub duplicate: bool,
}

/// Checks a connector name: 1 to 64 letters, digits, `.`, `_` or `-`, not `.` or `..`. The name
/// is a folder of the imported prompts' names.
pub fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "connector name {name:?} must be 1 to 64 letters, digits, '.', '_' or '-' (it becomes \
             the folder langfuse/<name>/ of the prompts it imports)"
        ))
    }
}

/// The registry name of Langfuse prompt `upstream` imported by connector `connector`.
pub fn imported_name(connector: &str, upstream: &str) -> String {
    format!("{IMPORT_FOLDER}/{connector}/{upstream}")
}

/// The vigily id of an imported Langfuse id (a trace, an observation or a score): `lf_<id>` when
/// that is a valid vigily id (1 to 64 letters, digits, `-` or `_`), else `lf_` and the id's
/// 128-bit FNV-1a hash in hex. The same upstream id always maps to the same vigily id, which makes
/// imports idempotent.
pub fn imported_id(upstream: &str) -> String {
    let direct = format!("lf_{upstream}");
    let valid = direct.len() <= 64
        && !upstream.is_empty()
        && upstream
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid {
        return direct;
    }
    // FNV-1a, 128 bits: stable across versions and platforms, no dependency.
    let mut h: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for b in upstream.bytes() {
        h ^= u128::from(b);
        h = h.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    format!("lf_{h:032x}")
}
