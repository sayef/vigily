//! Connectors: sources vigily imports prompts from, kept as records `connector/<id>`. The first
//! kind is Langfuse ([`crate::langfuse`]). Secrets (`secret_key`, `webhook_secret`) live in the
//! secret store as `connector.<id>.<field>`, or are read from an environment variable of the
//! engine (`{"env": "NAME"}`) when they are used; answers never hold a value.
//!
//! | Method and path                          | Scope | What it does |
//! |------------------------------------------|-------|--------------|
//! | `GET /api/v1/connectors`                 | read  | Every connector with its status |
//! | `POST /api/v1/connectors`                | admin | Adds one (201) |
//! | `GET /api/v1/connectors/{id}`            | read  | One connector |
//! | `PATCH /api/v1/connectors/{id}`          | admin | Changes one (not its name) |
//! | `DELETE /api/v1/connectors/{id}`         | admin | Removes one and its secrets (`?prompts=delete` also its prompts) |
//! | `GET /api/v1/connectors/{id}/status`     | read  | The sync status |
//! | `GET /api/v1/connectors/{id}/log`        | read  | Syncs, conflicts and webhooks, newest first (`?kind=&limit=`) |
//! | `POST /api/v1/connectors/{id}/sync`      | admin | Syncs now and answers the report |
//! | `POST /api/v1/connectors/{id}/webhook`   | none  | Langfuse prompt-version events, signed |
//!
//! The webhook route takes no token: Langfuse cannot send one. It needs the connector's
//! `webhook_secret` and a valid `x-langfuse-signature` (see [`crate::langfuse::verify`]); event
//! ids are remembered for 24 hours and a repeated one starts nothing. A verified event only names
//! the prompt to sync: the sync reads the prompt through the API, so a replayed or reordered
//! event cannot store stale content.
//!
//! With `import.traces` (and `import.scores`), a polling or manual sync also imports Langfuse
//! generations and their scores ([`crate::langfuse_import`]); webhooks sync prompts only.
//!
//! Every enabled connector is synced in the background once per interval. After
//! [`FAILING_AFTER`] failed syncs in a row the connector is `failing` and raises one
//! `connector_failed` alert per run of failures, routed like every alert.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use vigily_api::code;
use vigily_api::connectors::{
    check_name as check_connector_name, Connector, ConnectorDeleted, ConnectorKind, ConnectorLog,
    ConnectorPatch, ConnectorSettings, ConnectorState, ConnectorStatus, Connectors,
    DeleteConnectorQuery, ImportPatch, ImportSettings, LogEntry, LogKind, LogLevel, LogQuery,
    NewConnector, SyncReport, SyncTrigger, WebhookAccepted, DEFAULT_INTERVAL,
    DEFAULT_LANGFUSE_HOST, DEFAULT_REQUESTS_PER_MINUTE, FAILING_AFTER, IMPORT_FOLDER, MAX_INTERVAL,
    MAX_REQUESTS_PER_MINUTE, MIN_INTERVAL,
};
use vigily_api::evals::{Alert, AlertKind, Severity};
use vigily_api::notifications::SecretInput;
use vigily_api::prompts::{Prompt, PromptsQuery};
use vigily_api::secrets::SecretState;
use vigily_core::{now_micros, RecordStore};

use crate::auth::{AuthContext, Scoped};
use crate::langfuse::{self, Scope};
use crate::secrets::secret_body;
use crate::{ApiError, AppState};

const PREFIX: &str = "connector/";
const STATUS_PREFIX: &str = "connector-status/";
const LOG_PREFIX: &str = "connector-log/";
const CONFLICT_PREFIX: &str = "connector-conflict/";
const EVENT_PREFIX: &str = "connector-event/";

/// Log entries kept per connector; older ones are removed.
pub const MAX_LOG: usize = 500;

/// How long webhook event ids are remembered, in microseconds (24 hours).
const EVENT_MEMORY: i64 = 24 * 3600 * 1_000_000;

/// Incremental syncs ask for changes since the last successful sync less this (clock skew).
const OVERLAP: i64 = 5 * 60 * 1_000_000;

/// A full sync (which notices prompts deleted at the source) at least this often.
const FULL_EVERY: i64 = 24 * 3600 * 1_000_000;

/// The largest webhook body accepted (Langfuse payloads are at most 5 MB).
const MAX_WEBHOOK_BODY: usize = 6 * 1024 * 1024;

/// How connectors sync: the Langfuse client's retries and timeouts, and how often the
/// background task looks for connectors that are due.
#[derive(Clone, Debug)]
pub struct ConnectorOptions {
    pub client: langfuse::ClientOptions,
    pub tick: Duration,
}

impl Default for ConnectorOptions {
    fn default() -> Self {
        Self {
            client: langfuse::ClientOptions::default(),
            tick: Duration::from_secs(15),
        }
    }
}

/// A stored connector.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectorRecord {
    pub id: String,
    pub name: String,
    pub kind: ConnectorKind,
    pub enabled: bool,
    pub settings: ConnectorSettings,
    /// Secret fields read from an environment variable: field → variable name.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub changed_by: Option<String>,
}

impl ConnectorRecord {
    /// The folder of its imported prompts: `langfuse/<name>`.
    pub fn folder(&self) -> String {
        format!("{IMPORT_FOLDER}/{}", self.name)
    }

    /// Whether Langfuse prompt `name` passes the prompt filter.
    pub fn wants(&self, name: &str) -> bool {
        self.settings.prompts.is_empty()
            || self
                .settings
                .prompts
                .iter()
                .any(|p| crate::rules::glob(p, name))
    }

    /// A connector for unit tests.
    #[cfg(test)]
    pub fn test(name: &str) -> Self {
        Self {
            id: "c0ffee".into(),
            name: name.into(),
            kind: ConnectorKind::Langfuse,
            enabled: true,
            settings: ConnectorSettings {
                host: DEFAULT_LANGFUSE_HOST.into(),
                public_key: "pk-lf-test".into(),
                interval: DEFAULT_INTERVAL,
                resolve: false,
                prompts: Vec::new(),
                import: ImportSettings::default(),
                max_requests_per_minute: DEFAULT_REQUESTS_PER_MINUTE,
            },
            env: BTreeMap::new(),
            created_at: 0,
            updated_at: 0,
            changed_by: None,
        }
    }
}

/// The stored sync status, with what the API does not show.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StatusRecord {
    #[serde(flatten)]
    status: ConnectorStatus,
    /// When the newest full sync started (UTC microseconds).
    #[serde(default)]
    last_full_at: Option<i64>,
    /// When the current run of failures began.
    #[serde(default)]
    failing_since: Option<i64>,
}

/// The secret store's name of a connector's secret field.
pub fn secret_name(id: &str, field: &str) -> String {
    format!("connector.{id}.{field}")
}

fn bad(m: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, m)
}

fn not_found(id: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, format!("no connector with id {id}"))
}

fn storage(e: serde_json::Error) -> vigily_core::Error {
    vigily_core::Error::Storage(e.to_string())
}

/// Every stored connector, in id order.
pub async fn list(rs: &dyn RecordStore) -> vigily_core::Result<Vec<ConnectorRecord>> {
    Ok(rs
        .scan(PREFIX)
        .await?
        .into_iter()
        .filter_map(|(k, v)| match serde_json::from_value(v) {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(key = %k, error = %e, "a stored connector does not read");
                None
            }
        })
        .collect())
}

pub async fn get_record(
    rs: &dyn RecordStore,
    id: &str,
) -> vigily_core::Result<Option<ConnectorRecord>> {
    Ok(match rs.get(&format!("{PREFIX}{id}")).await? {
        Some(v) => serde_json::from_value(v).ok(),
        None => None,
    })
}

async fn put_record(rs: &dyn RecordStore, c: &ConnectorRecord) -> vigily_core::Result<()> {
    let v = serde_json::to_value(c).map_err(storage)?;
    rs.put(vec![(format!("{PREFIX}{}", c.id), v)]).await?;
    rs.flush().await
}

async fn status_record(rs: &dyn RecordStore, id: &str) -> vigily_core::Result<StatusRecord> {
    Ok(match rs.get(&format!("{STATUS_PREFIX}{id}")).await? {
        Some(v) => serde_json::from_value(v).unwrap_or_default(),
        None => StatusRecord::default(),
    })
}

async fn put_status(rs: &dyn RecordStore, id: &str, s: &StatusRecord) -> vigily_core::Result<()> {
    let v = serde_json::to_value(s).map_err(storage)?;
    rs.put(vec![(format!("{STATUS_PREFIX}{id}"), v)]).await?;
    rs.flush().await
}

/// The prompts connector `c` imported that are in the registry now.
pub async fn imported_prompts(
    rs: &dyn RecordStore,
    c: &ConnectorRecord,
) -> vigily_core::Result<Vec<Prompt>> {
    let q = PromptsQuery {
        folder: Some(c.folder()),
        ..Default::default()
    };
    Ok(vigily_core::prompts::prompts(rs, &q)
        .await?
        .into_iter()
        .filter(|p| p.connector.as_deref() == Some(c.id.as_str()))
        .collect())
}

/// Adds an entry to a connector's log, keeping the newest [`MAX_LOG`].
pub async fn log(
    state: &AppState,
    id: &str,
    level: LogLevel,
    kind: LogKind,
    prompt: Option<&str>,
    version: Option<u32>,
    message: String,
) {
    let rs = &*state.records;
    let entry = LogEntry {
        at: now_micros(),
        level,
        kind,
        prompt: prompt.map(str::to_string),
        version,
        message,
    };
    let prefix = format!("{LOG_PREFIX}{id}/");
    let key = format!(
        "{prefix}{:020}-{}",
        entry.at,
        &crate::auth::new_secret()[..8]
    );
    let written = async {
        rs.put(vec![(key, serde_json::to_value(&entry).map_err(storage)?)])
            .await?;
        let keys = rs.keys(&prefix).await?;
        if keys.len() > MAX_LOG {
            rs.delete(keys[..keys.len() - MAX_LOG].to_vec()).await?;
        }
        rs.flush().await
    }
    .await;
    if let Err(e) = written {
        tracing::warn!(connector = id, error = %e, "could not write a connector log entry");
    }
}

/// Logs a conflict once: `key` names what conflicts (with the version and content), so a sync
/// that meets the same problem again adds nothing. Returns true when it was new.
pub async fn conflict_once(
    state: &AppState,
    c: &ConnectorRecord,
    prompt: &str,
    version: Option<u32>,
    key: &str,
    message: String,
) -> bool {
    let rs = &*state.records;
    let k = format!(
        "{CONFLICT_PREFIX}{}/{}",
        c.id,
        blake3::hash(format!("{prompt}\u{0}{key}").as_bytes()).to_hex()
    );
    match rs.get(&k).await {
        Ok(Some(_)) => return false,
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(error = %e, "could not read the conflict log");
            return false;
        }
    }
    let _ = rs
        .put(vec![(k, serde_json::Value::from(now_micros()))])
        .await;
    tracing::warn!(connector = %c.name, prompt, "import conflict: {message}");
    log(
        state,
        &c.id,
        LogLevel::Warning,
        LogKind::Conflict,
        Some(prompt),
        version,
        message,
    )
    .await;
    true
}

/// A secret field's state: from the environment, stored, or none.
async fn secret_state(
    state: &AppState,
    c: &ConnectorRecord,
    field: &str,
) -> Result<SecretState, ApiError> {
    if let Some(var) = c.env.get(field) {
        return Ok(SecretState::env(var));
    }
    Ok(state
        .secrets
        .state(&*state.records, &secret_name(&c.id, field))
        .await?)
}

/// A secret field's value: from the environment or the secret store. `Ok(None)` when unset.
pub async fn secret_value(
    state: &AppState,
    c: &ConnectorRecord,
    field: &str,
) -> Result<Option<String>, String> {
    if let Some(var) = c.env.get(field) {
        return match std::env::var(var).ok().filter(|v| !v.trim().is_empty()) {
            Some(v) => Ok(Some(v.trim().to_string())),
            None => Err(format!(
                "the environment variable {var} that holds {field} is not set on the engine"
            )),
        };
    }
    state
        .secrets
        .reveal(&*state.records, &secret_name(&c.id, field))
        .await
        .map_err(|e| e.to_string())
}

/// The status as the API answers it.
async fn status_view(state: &AppState, c: &ConnectorRecord) -> Result<ConnectorStatus, ApiError> {
    let rec = status_record(&*state.records, &c.id).await?;
    let mut s = rec.status;
    s.prompts = imported_prompts(&*state.records, c).await?.len() as u32;
    s.imports = crate::langfuse_import::state_of(state, &c.id)
        .await
        .map(|i| i.progress());
    if !c.enabled {
        s.state = ConnectorState::Disabled;
        s.next_sync_at = None;
    } else {
        s.next_sync_at = Some(next_due(c, &s));
    }
    Ok(s)
}

/// When connector `c` with status `s` is due for its next polling sync.
fn next_due(c: &ConnectorRecord, s: &ConnectorStatus) -> i64 {
    let interval = c.settings.interval as i64 * 1_000_000;
    match &s.last_sync {
        // After a failure, the next attempt waits the interval too: the client already
        // retried, and a short interval would hammer a source that is down.
        Some(r) => r.finished_at + interval,
        None => c.created_at,
    }
}

/// The connector as the API answers it.
pub async fn view(state: &AppState, c: &ConnectorRecord) -> Result<Connector, ApiError> {
    let mut secrets = BTreeMap::new();
    for (field, _) in c.kind.secret_fields() {
        secrets.insert(field.to_string(), secret_state(state, c, field).await?);
    }
    Ok(Connector {
        id: c.id.clone(),
        name: c.name.clone(),
        kind: c.kind,
        enabled: c.enabled,
        settings: c.settings.clone(),
        secrets,
        folder: c.folder(),
        webhook_path: format!("/api/v1/connectors/{}/webhook", c.id),
        status: status_view(state, c).await?,
        created_at: c.created_at,
        updated_at: c.updated_at,
        changed_by: c.changed_by.clone(),
    })
}

fn check_id(id: &str) -> Result<(), ApiError> {
    if !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Ok(())
    } else {
        Err(not_found(id))
    }
}

async fn found(s: &AppState, id: &str) -> Result<ConnectorRecord, ApiError> {
    check_id(id)?;
    get_record(&*s.records, id)
        .await?
        .ok_or_else(|| not_found(id))
}

/// Checks a host: an http(s) URL with a host, no user name, query or fragment. Answers it
/// without a trailing slash.
fn check_host(host: &str) -> Result<String, ApiError> {
    let h = host.trim().trim_end_matches('/');
    let u = reqwest::Url::parse(h).map_err(|_| {
        bad(format!(
            "host {h:?} is not a URL; use {DEFAULT_LANGFUSE_HOST} (EU), another Langfuse region \
             or a self-hosted address such as https://langfuse.example.com"
        ))
    })?;
    if !matches!(u.scheme(), "http" | "https") || u.host().is_none() {
        return Err(bad("host must be an http(s) URL with a host name"));
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err(bad(
            "host must not hold a user name or password; the keys are sent separately",
        ));
    }
    if u.query().is_some() || u.fragment().is_some() {
        return Err(bad("host must not hold a query or a fragment"));
    }
    Ok(h.to_string())
}

fn check_public_key(k: &str) -> Result<String, ApiError> {
    let k = k.trim();
    if k.is_empty() || k.len() > 256 || k.chars().any(|c| c.is_whitespace() || c == ':') {
        return Err(bad(
            "public_key must be the project's public key (pk-lf-...), without spaces or ':'",
        ));
    }
    Ok(k.to_string())
}

fn check_interval(i: u64) -> Result<u64, ApiError> {
    if !(MIN_INTERVAL..=MAX_INTERVAL).contains(&i) {
        return Err(bad(format!(
            "interval must be {MIN_INTERVAL} to {MAX_INTERVAL} seconds"
        )));
    }
    Ok(i)
}

fn check_filter(globs: &[String]) -> Result<Vec<String>, ApiError> {
    if globs.len() > 100 {
        return Err(bad("prompts takes at most 100 patterns"));
    }
    let out: Vec<String> = globs
        .iter()
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty())
        .collect();
    if out.iter().any(|g| g.chars().count() > 200) {
        return Err(bad("a prompts pattern is at most 200 characters"));
    }
    Ok(out)
}

fn check_requests_per_minute(n: u32) -> Result<u32, ApiError> {
    if !(1..=MAX_REQUESTS_PER_MINUTE).contains(&n) {
        return Err(bad(format!(
            "max_requests_per_minute must be 1 to {MAX_REQUESTS_PER_MINUTE}; Langfuse Cloud allows \
             30 a minute on Hobby, 100 on Core and 1 000 on Pro"
        )));
    }
    Ok(n)
}

/// Checks import settings: scores need traces, and a project is a short name.
fn check_import(i: ImportSettings) -> Result<ImportSettings, ApiError> {
    if i.scores && !i.traces {
        return Err(bad(
            "import.scores needs import.traces: scores are imported for imported traces",
        ));
    }
    if let Some(p) = &i.project {
        if p.trim().is_empty() || p.chars().count() > 256 || p.chars().any(char::is_control) {
            return Err(bad(
                "import.project must be a project name (1 to 256 characters)",
            ));
        }
    }
    Ok(ImportSettings {
        project: i.project.map(|p| p.trim().to_string()),
        ..i
    })
}

fn patch_import(mut i: ImportSettings, p: &ImportPatch) -> Result<ImportSettings, ApiError> {
    if let Some(x) = p.prompts {
        i.prompts = x;
    }
    if let Some(x) = p.traces {
        i.traces = x;
    }
    if let Some(x) = p.scores {
        i.scores = x;
    }
    if let Some(x) = p.payloads {
        i.payloads = x;
    }
    if let Some(x) = &p.project {
        i.project = Some(x.clone()).filter(|x| !x.trim().is_empty());
    }
    check_import(i)
}

fn check_env_name(v: &str) -> Result<(), ApiError> {
    let ok = !v.is_empty()
        && v.len() <= 128
        && !v.as_bytes()[0].is_ascii_digit()
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(bad(format!(
            "{v:?} is not an environment variable name: use letters, digits and underscores"
        )))
    }
}

fn check_secret_fields(
    kind: ConnectorKind,
    secrets: &BTreeMap<String, SecretInput>,
) -> Result<(), ApiError> {
    for (field, input) in secrets {
        if !kind.secret_fields().iter().any(|(f, _)| f == field) {
            let known: Vec<_> = kind.secret_fields().iter().map(|(f, _)| *f).collect();
            return Err(bad(format!(
                "a {} connector has no secret {field}; its secrets are {}",
                kind.as_str(),
                known.join(", ")
            )));
        }
        if let SecretInput::Env { env } = input {
            check_env_name(env)?;
        }
    }
    Ok(())
}

/// Applies secret inputs to connector `c` (its `env` map and the secret store), recording each
/// change in the audit trail.
async fn apply_secrets(
    state: &AppState,
    c: &mut ConnectorRecord,
    secrets: &BTreeMap<String, SecretInput>,
    by: &str,
) -> Result<(), ApiError> {
    for (field, input) in secrets {
        let name = secret_name(&c.id, field);
        match input {
            SecretInput::Env { env } => {
                state.secrets.set(&*state.records, &name, "", by).await?;
                c.env.insert(field.clone(), env.clone());
                crate::audit::record(&*state.records, by, "secret.env", &name).await;
            }
            SecretInput::Value { value } => {
                state.secrets.set(&*state.records, &name, value, by).await?;
                c.env.remove(field);
                let action = if value.trim().is_empty() {
                    "secret.removed"
                } else {
                    "secret.set"
                };
                crate::audit::record(&*state.records, by, action, &name).await;
            }
        }
    }
    Ok(())
}

async fn remove_secrets(state: &AppState, c: &ConnectorRecord, by: &str) {
    for (field, _) in c.kind.secret_fields() {
        let name = secret_name(&c.id, field);
        if let Ok(s) = state.secrets.state(&*state.records, &name).await {
            if s.is_set()
                && state
                    .secrets
                    .set(&*state.records, &name, "", by)
                    .await
                    .is_ok()
            {
                crate::audit::record(&*state.records, by, "secret.removed", &name).await;
            }
        }
    }
}

/// The connector routes, relative to the API root.
pub fn routes() -> Scoped {
    Scoped::default()
        .open(
            Router::new()
                .route("/connectors/{id}/webhook", post(webhook))
                .layer(DefaultBodyLimit::max(MAX_WEBHOOK_BODY)),
        )
        .read(
            Router::new()
                .route("/connectors", get(list_connectors))
                .route("/connectors/{id}", get(get_connector))
                .route("/connectors/{id}/status", get(get_status))
                .route("/connectors/{id}/log", get(get_log)),
        )
        .admin(
            Router::new()
                .route("/connectors", post(create))
                .route(
                    "/connectors/{id}",
                    axum::routing::patch(update).delete(remove),
                )
                .route("/connectors/{id}/sync", post(sync_now)),
        )
}

async fn list_connectors(State(s): State<Arc<AppState>>) -> Result<Json<Connectors>, ApiError> {
    let mut connectors = Vec::new();
    for c in list(&*s.records).await? {
        connectors.push(view(&s, &c).await?);
    }
    connectors.sort_by_key(|c| c.name.to_lowercase());
    Ok(Json(Connectors { connectors }))
}

async fn get_connector(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<Connector>, ApiError> {
    let c = found(&s, &id).await?;
    Ok(Json(view(&s, &c).await?))
}

async fn get_status(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> Result<Json<ConnectorStatus>, ApiError> {
    let c = found(&s, &id).await?;
    Ok(Json(status_view(&s, &c).await?))
}

async fn get_log(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<LogQuery>,
) -> Result<Json<ConnectorLog>, ApiError> {
    let c = found(&s, &id).await?;
    let limit = q.limit.unwrap_or(100).clamp(1, MAX_LOG);
    let entries = s
        .records
        .scan(&format!("{LOG_PREFIX}{}/", c.id))
        .await?
        .into_iter()
        .rev()
        .filter_map(|(_, v)| serde_json::from_value::<LogEntry>(v).ok())
        .filter(|e| q.kind.is_none_or(|k| e.kind == k))
        .take(limit)
        .collect();
    Ok(Json(ConnectorLog { entries }))
}

const NEW_SHAPE: &str = "{\"name\", \"kind\"?: \"langfuse\", \"enabled\"?, \"host\"?, \
\"public_key\", \"interval\"?, \"resolve\"?, \"prompts\"?: [\"glob\"], \"import\"?: \
{\"prompts\", \"traces\", \"scores\", \"payloads\", \"project\"}, \"max_requests_per_minute\"?, \
\"secrets\": {\"secret_key\": {\"value\"} | {\"env\"}, \"webhook_secret\"?: ...}}";

async fn create(
    State(s): State<Arc<AppState>>,
    Extension(ctx): Extension<AuthContext>,
    bytes: Bytes,
) -> Result<(StatusCode, Json<Connector>), ApiError> {
    let req: NewConnector = secret_body(&bytes, NEW_SHAPE)?;
    let name = req.name.trim().to_string();
    check_connector_name(&name).map_err(bad)?;
    let settings = ConnectorSettings {
        host: check_host(req.host.as_deref().unwrap_or(DEFAULT_LANGFUSE_HOST))?,
        public_key: check_public_key(&req.public_key)?,
        interval: check_interval(req.interval.unwrap_or(DEFAULT_INTERVAL))?,
        resolve: req.resolve,
        prompts: check_filter(&req.prompts)?,
        import: check_import(req.import.clone().unwrap_or_default())?,
        max_requests_per_minute: check_requests_per_minute(
            req.max_requests_per_minute
                .unwrap_or(DEFAULT_REQUESTS_PER_MINUTE),
        )?,
    };
    check_secret_fields(req.kind, &req.secrets)?;
    for (field, required) in req.kind.secret_fields() {
        let given = match req.secrets.get(*field) {
            Some(SecretInput::Env { .. }) => true,
            Some(SecretInput::Value { value }) => !value.trim().is_empty(),
            None => false,
        };
        if *required && !given {
            return Err(bad(format!(
                "a {} connector needs {field}: send {{\"value\": \"...\"}} or {{\"env\": \"NAME\"}}",
                req.kind.as_str()
            )));
        }
    }
    let taken = list(&*s.records)
        .await?
        .into_iter()
        .any(|c| c.name.eq_ignore_ascii_case(&name));
    if taken {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!("a connector named {name} exists already"),
        ));
    }
    let now = now_micros();
    let mut c = ConnectorRecord {
        id: crate::auth::new_secret()[..16].to_string(),
        name,
        kind: req.kind,
        enabled: req.enabled,
        settings,
        env: BTreeMap::new(),
        created_at: now,
        updated_at: now,
        changed_by: Some(ctx.principal.clone()),
    };
    if let Err(e) = apply_secrets(&s, &mut c, &req.secrets, &ctx.principal).await {
        remove_secrets(&s, &c, &ctx.principal).await;
        return Err(e);
    }
    put_record(&*s.records, &c).await?;
    crate::audit::record(&*s.records, &ctx.principal, "connector.created", &c.id).await;
    Ok((StatusCode::CREATED, Json(view(&s, &c).await?)))
}

async fn update(
    State(s): State<Arc<AppState>>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Json<Connector>, ApiError> {
    #[derive(Deserialize)]
    struct Renaming {
        name: Option<String>,
    }
    let req: ConnectorPatch = secret_body(
        &bytes,
        "{\"enabled\"?, \"host\"?, \"public_key\"?, \"interval\"?, \"resolve\"?, \"prompts\"?, \
         \"import\"?, \"max_requests_per_minute\"?, \"secrets\"?}",
    )?;
    let mut c = found(&s, &id).await?;
    if let Ok(Renaming { name: Some(n) }) = serde_json::from_slice::<Renaming>(&bytes) {
        if n.trim() != c.name {
            return Err(bad(
                "a connector's name is the folder of its prompts and cannot change; add a new \
                 connector instead",
            ));
        }
    }
    if let Some(h) = &req.host {
        c.settings.host = check_host(h)?;
    }
    if let Some(k) = &req.public_key {
        c.settings.public_key = check_public_key(k)?;
    }
    if let Some(i) = req.interval {
        c.settings.interval = check_interval(i)?;
    }
    if let Some(r) = req.resolve {
        c.settings.resolve = r;
    }
    if let Some(p) = &req.prompts {
        c.settings.prompts = check_filter(p)?;
    }
    if let Some(i) = &req.import {
        c.settings.import = patch_import(c.settings.import.clone(), i)?;
    }
    if let Some(n) = req.max_requests_per_minute {
        c.settings.max_requests_per_minute = check_requests_per_minute(n)?;
    }
    if let Some(e) = req.enabled {
        c.enabled = e;
    }
    check_secret_fields(c.kind, &req.secrets)?;
    for (field, required) in c.kind.secret_fields() {
        let clears = matches!(req.secrets.get(*field), Some(SecretInput::Value { value }) if value.trim().is_empty());
        if *required && clears {
            return Err(bad(format!(
                "{field} is required for a {} connector; send a new value instead",
                c.kind.as_str()
            )));
        }
    }
    apply_secrets(&s, &mut c, &req.secrets, &ctx.principal).await?;
    c.updated_at = now_micros();
    c.changed_by = Some(ctx.principal.clone());
    put_record(&*s.records, &c).await?;
    crate::audit::record(&*s.records, &ctx.principal, "connector.updated", &c.id).await;
    Ok(Json(view(&s, &c).await?))
}

async fn remove(
    State(s): State<Arc<AppState>>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<String>,
    Query(q): Query<DeleteConnectorQuery>,
) -> Result<Json<ConnectorDeleted>, ApiError> {
    let delete_prompts = match q.prompts.as_deref() {
        None | Some("keep") => false,
        Some("delete") => true,
        Some(other) => {
            return Err(bad(format!(
                "prompts={other} is neither keep (the default) nor delete"
            )))
        }
    };
    let c = found(&s, &id).await?;
    let lock = sync_lock(&s, &c.id);
    let _running = lock.lock().await;
    let mut prompts_deleted = 0;
    if delete_prompts {
        for p in imported_prompts(&*s.records, &c).await? {
            let _g = s.prompts_lock.lock().await;
            vigily_core::prompts::delete(&*s.records, &p.name).await?;
            drop(_g);
            crate::audit::record(&*s.records, &ctx.principal, "prompt.deleted", &p.name).await;
            prompts_deleted += 1;
        }
    }
    remove_secrets(&s, &c, &ctx.principal).await;
    let mut keys = vec![
        format!("{PREFIX}{}", c.id),
        format!("{STATUS_PREFIX}{}", c.id),
        crate::langfuse_import::state_key(&c.id),
    ];
    for prefix in [LOG_PREFIX, CONFLICT_PREFIX, EVENT_PREFIX] {
        keys.extend(s.records.keys(&format!("{prefix}{}/", c.id)).await?);
    }
    s.records.delete(keys).await?;
    s.records.flush().await?;
    s.connector_syncs.lock().remove(&c.id);
    crate::audit::record(&*s.records, &ctx.principal, "connector.deleted", &c.id).await;
    Ok(Json(ConnectorDeleted {
        deleted: true,
        prompts_deleted,
    }))
}

async fn sync_now(
    State(s): State<Arc<AppState>>,
    Extension(ctx): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Result<Json<SyncReport>, ApiError> {
    let c = found(&s, &id).await?;
    if !c.enabled {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!(
                "connector {} is disabled; enable it first (PATCH {{\"enabled\": true}})",
                c.name
            ),
        ));
    }
    crate::audit::record(&*s.records, &ctx.principal, "connector.synced", &c.id).await;
    Ok(Json(run(&s, &c, SyncTrigger::Manual, None).await?))
}

/// The lock that keeps two syncs of one connector apart.
fn sync_lock(state: &AppState, id: &str) -> Arc<tokio::sync::Mutex<()>> {
    state
        .connector_syncs
        .lock()
        .entry(id.to_string())
        .or_default()
        .clone()
}

/// Runs a sync of `c` now (waiting for one in progress to finish), records its report in the
/// status and the log, and raises `connector_failed` once a run of failures reaches
/// [`FAILING_AFTER`]. `one` limits it to one Langfuse prompt (a webhook).
pub async fn run(
    state: &AppState,
    c: &ConnectorRecord,
    trigger: SyncTrigger,
    one: Option<(String, Option<u32>)>,
) -> Result<SyncReport, ApiError> {
    let lock = sync_lock(state, &c.id);
    let _running = lock.lock().await;
    // It may have been changed or removed while this sync waited.
    let Some(c) = get_record(&*state.records, &c.id).await? else {
        return Err(not_found(&c.id));
    };
    if !c.enabled {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!("connector {} is disabled", c.name),
        ));
    }
    let mut rec = status_record(&*state.records, &c.id).await?;
    let started_at = now_micros();
    let scope = match &one {
        Some((name, version)) => Scope::One {
            name: name.clone(),
            version: *version,
        },
        None => match (rec.status.last_success_at, rec.last_full_at) {
            (Some(ok), Some(full)) if started_at - full < FULL_EVERY => Scope::Since(ok - OVERLAP),
            _ => Scope::Full,
        },
    };
    let full = matches!(scope, Scope::Full);
    let (counts, requests, result) = match secret_value(state, &c, "secret_key").await {
        Ok(Some(key)) => langfuse::sync(state, &c, &key, &scope).await,
        Ok(None) => (
            Default::default(),
            0,
            Err("secret_key is not set; store it with PATCH or `vigily connectors edit`".into()),
        ),
        Err(e) => (Default::default(), 0, Err(e)),
    };
    let report = SyncReport {
        trigger,
        full,
        prompt: one.map(|(n, _)| n),
        started_at,
        finished_at: now_micros(),
        ok: result.is_ok(),
        counts,
        requests,
        error: result.as_ref().err().cloned(),
    };
    let t = &mut rec.status.totals;
    t.versions += counts.versions;
    t.labels += counts.labels;
    t.deleted += counts.deleted;
    t.conflicts += counts.conflicts;
    t.traces += counts.traces;
    t.spans += counts.spans;
    t.scores += counts.scores;
    // Only a full sync sees every prompt the source has.
    if full && result.is_ok() {
        t.prompts = counts.prompts;
    }
    // A webhook sync reads one prompt: it neither moves the polling cursor nor counts toward
    // failures of the polling schedule beyond its own report.
    let polling = trigger != SyncTrigger::Webhook;
    match &result {
        Ok(()) => {
            if polling {
                rec.status.last_success_at = Some(started_at);
                if full {
                    rec.last_full_at = Some(started_at);
                }
            }
            if rec.status.failures > 0 {
                log(
                    state,
                    &c.id,
                    LogLevel::Info,
                    LogKind::Sync,
                    None,
                    None,
                    format!(
                        "syncing works again after {} failed {}",
                        rec.status.failures,
                        if rec.status.failures == 1 {
                            "sync"
                        } else {
                            "syncs"
                        }
                    ),
                )
                .await;
            }
            rec.status.failures = 0;
            rec.failing_since = None;
            rec.status.last_error = None;
            rec.status.state = ConnectorState::Ok;
        }
        Err(e) => {
            rec.status.failures += 1;
            let since = *rec.failing_since.get_or_insert(started_at);
            rec.status.last_error = Some(e.clone());
            rec.status.state = if rec.status.failures >= FAILING_AFTER {
                ConnectorState::Failing
            } else {
                ConnectorState::Retrying
            };
            if rec.status.failures >= FAILING_AFTER {
                raise_failed(state, &c, rec.status.failures, e, since).await;
            }
        }
    }
    if report.ok && (report.counts != Default::default() || report.full) {
        let n = report.counts;
        log(
            state,
            &c.id,
            LogLevel::Info,
            LogKind::Sync,
            report.prompt.as_deref(),
            None,
            format!(
                "{} sync: {} prompts listed, {} new versions, {} label changes, {} versions \
                 deleted upstream, {} new conflicts{}",
                if report.full { "full" } else { "incremental" },
                n.prompts,
                n.versions,
                n.labels,
                n.deleted,
                n.conflicts,
                if c.settings.import.traces {
                    format!(
                        "; {} generations imported ({} new traces), {} scores",
                        n.spans, n.traces, n.scores
                    )
                } else {
                    String::new()
                }
            ),
        )
        .await;
    }
    rec.status.last_sync = Some(report.clone());
    put_status(&*state.records, &c.id, &rec).await?;
    Ok(report)
}

/// The `connector_failed` alert of a run of failures that began at `since`.
async fn raise_failed(
    state: &AppState,
    c: &ConnectorRecord,
    failures: u32,
    error: &str,
    since: i64,
) {
    crate::monitor::notify(
        state,
        Alert {
            id: String::new(),
            kind: AlertKind::ConnectorFailed,
            severity: Severity::Critical,
            title: format!("Connector {} cannot sync", c.name),
            detail: format!(
                "{failures} syncs in a row failed; prompts from {} are not updated until it \
                 syncs again. The last error: {error}",
                langfuse::origin(&c.settings.host)
            ),
            suite: None,
            run_id: None,
            schedule: None,
            created_at: 0,
            acknowledged_at: None,
            dedupe: format!("connector/{}/failed/{since}", c.id),
            delivered: None,
            deliveries: None,
            experiment: None,
            suite_name: None,
            consecutive: None,
            prompt: None,
            prompt_versions: None,
            prompt_drift: None,
            trend: None,
            change_point: None,
        },
    )
    .await;
}

/// Starts the background polling of enabled connectors.
pub fn start(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            if let Err(e) = poll(&state).await {
                tracing::warn!(error = %e, "connector polling failed");
            }
            tokio::time::sleep(state.connector_options.tick).await;
        }
    });
}

/// Starts a sync of every enabled connector that is due and not syncing already.
async fn poll(state: &Arc<AppState>) -> vigily_core::Result<()> {
    let now = now_micros();
    for c in list(&*state.records).await? {
        if !c.enabled {
            continue;
        }
        let rec = status_record(&*state.records, &c.id).await?;
        if next_due(&c, &rec.status) > now {
            continue;
        }
        let lock = sync_lock(state, &c.id);
        if lock.try_lock().is_err() {
            continue;
        }
        let st = state.clone();
        tokio::spawn(async move {
            if let Err(e) = run(&st, &c, SyncTrigger::Poll, None).await {
                tracing::warn!(connector = %c.name, error = %e.code(), "connector sync failed");
            }
        });
    }
    Ok(())
}

/// The part of a Langfuse webhook event vigily reads.
#[derive(Deserialize)]
struct WebhookEvent {
    id: String,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    prompt: Option<WebhookPrompt>,
}

#[derive(Deserialize)]
struct WebhookPrompt {
    name: String,
    #[serde(default)]
    version: Option<u32>,
}

fn refused(status: StatusCode, message: &str) -> ApiError {
    ApiError::new(status, message.to_string()).with_code(code::BAD_SIGNATURE)
}

/// `POST connectors/{id}/webhook`.
async fn webhook(
    State(s): State<Arc<AppState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<WebhookAccepted>), ApiError> {
    let c = found(&s, &id).await?;
    if !c.enabled {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!("connector {} is disabled", c.name),
        ));
    }
    let secret = match secret_value(&s, &c, "webhook_secret").await {
        Ok(Some(v)) => v,
        Ok(None) => {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "this connector takes no webhooks: store its webhook_secret first",
            ))
        }
        Err(e) => {
            tracing::warn!(connector = %c.name, error = %e, "webhook secret unavailable");
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "the connector's webhook secret cannot be read on the engine",
            ));
        }
    };
    let Some(header) = headers
        .get("x-langfuse-signature")
        .and_then(|h| h.to_str().ok())
    else {
        return Err(refused(
            StatusCode::UNAUTHORIZED,
            "the x-langfuse-signature header is missing",
        ));
    };
    if let Err(why) = langfuse::verify(header, &body, &secret, now_micros() / 1_000_000) {
        tracing::warn!(connector = %c.name, reason = why, "webhook refused");
        return Err(refused(StatusCode::UNAUTHORIZED, why));
    }
    let event: WebhookEvent = serde_json::from_slice(&body).map_err(|e| {
        bad(format!(
            "the body is not a Langfuse webhook event (id, type, action, prompt): {e}"
        ))
    })?;
    if event.id.is_empty() || event.id.len() > 256 {
        return Err(bad("the event id must be 1 to 256 characters"));
    }
    // Remember the id; a second delivery of it (a replay, or a retry after an answer that was
    // lost) starts nothing.
    let rs = &*s.records;
    let prefix = format!("{EVENT_PREFIX}{}/", c.id);
    let key = format!("{prefix}{}", blake3::hash(event.id.as_bytes()).to_hex());
    let now = now_micros();
    if let Some(at) = rs.get(&key).await?.and_then(|v| v.as_i64()) {
        if now - at < EVENT_MEMORY {
            return Ok((
                StatusCode::OK,
                Json(WebhookAccepted {
                    event: event.id,
                    prompt: None,
                    duplicate: true,
                }),
            ));
        }
    }
    let mut stale = Vec::new();
    for (k, v) in rs.scan(&prefix).await? {
        if v.as_i64().is_none_or(|at| now - at >= EVENT_MEMORY) {
            stale.push(k);
        }
    }
    if !stale.is_empty() {
        rs.delete(stale).await?;
    }
    rs.put(vec![(key, serde_json::Value::from(now))]).await?;
    rs.flush().await?;
    let target = match (&event.kind, &event.prompt) {
        (Some(k), Some(p)) if k == "prompt-version" => Some((p.name.clone(), p.version)),
        _ => None,
    };
    log(
        &s,
        &c.id,
        LogLevel::Info,
        LogKind::Webhook,
        target.as_ref().map(|(n, _)| n.as_str()),
        target.as_ref().and_then(|(_, v)| *v),
        format!(
            "webhook {} {}: {}",
            event.kind.as_deref().unwrap_or("event"),
            event.action.as_deref().unwrap_or("received"),
            if target.is_some() {
                "syncing this prompt"
            } else {
                "nothing to sync"
            }
        ),
    )
    .await;
    if let Some((name, version)) = target.clone() {
        let st = s.clone();
        tokio::spawn(async move {
            if let Err(e) = run(&st, &c, SyncTrigger::Webhook, Some((name, version))).await {
                tracing::warn!(connector = %c.name, error = %e.code(), "webhook sync failed");
            }
        });
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(WebhookAccepted {
            event: event.id,
            prompt: target.map(|(n, _)| n),
            duplicate: false,
        }),
    ))
}
