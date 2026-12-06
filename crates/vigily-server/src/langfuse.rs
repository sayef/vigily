//! Langfuse: a small client for the public API's prompt endpoints, the mapping of a Langfuse
//! prompt version onto a registry version, webhook signatures, and the prompt sync.
//!
//! I call the HTTP API directly with reqwest rather than through a community crate: there is no
//! official Rust SDK, the sync needs a handful of endpoints, and tests mock exactly those. The
//! optional trace and score imports live in [`crate::langfuse_import`].
//!
//! - `GET /api/public/v2/prompts?page=&limit=&fromUpdatedAt=&name=`: names with their version
//!   numbers, labels, tags and `lastUpdatedAt`, page by page (`meta.totalPages`).
//! - `GET /api/public/v2/prompts/{name}?version=|label=&resolve=`: one version. Names may hold
//!   folders (`a/b`), so the name is percent-encoded as one path segment.
//!
//! Requests use HTTP Basic authentication (the public key as user, the secret key as password),
//! time out, and are retried with exponential back-off on connection errors, 408, 429 and 5xx.
//! A `Retry-After` in seconds is waited for as given, up to a limit. In server mode the host
//! passes the same SSRF guard as notification webhooks ([`crate::ssrf`]).
//!
//! # Sync
//! A sync lists prompts (all of them, those updated since the last successful sync less five
//! minutes, or the one a webhook names), then for each name matching the connector's filter:
//! 1. fetches the versions not stored yet, in order, raw (`resolve=false`) and, when the
//!    connector stores resolved templates, resolved;
//! 2. fetches the version each label points at, which also checks that stored content still
//!    matches (a mismatch goes to the conflict log; the stored version is kept);
//! 3. sets the prompt's labels and tags to the source's (`latest` is implicit in vigily);
//! 4. marks stored versions the source no longer lists as deleted upstream.
//!
//! A full sync (the first, then once a day) also marks every version of a prompt the source no
//! longer has. Versions are keyed by name and version number, so syncing twice, or a webhook
//! after a poll, stores nothing twice.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::Sha256;
use vigily_api::connectors::{imported_name, LogKind, LogLevel, SyncCounts};
use vigily_api::prompts::{ChatEntry, PromptEvent, PromptSource, Template, Upstream};
use vigily_core::prompts::{self as registry, Imported, ImportedVersion};

use crate::connectors::{self, ConnectorRecord};
use crate::AppState;

/// Retries, timeouts and page size of the Langfuse client.
#[derive(Clone, Debug)]
pub struct ClientOptions {
    /// Attempts per request, the first included.
    pub attempts: u32,
    /// The wait before the second attempt; it doubles for each further one.
    pub base_delay: Duration,
    /// The longest back-off wait.
    pub max_delay: Duration,
    /// The longest `Retry-After` waited for; a longer one fails the request.
    pub max_retry_after: Duration,
    /// Per request, from connecting to the last byte.
    pub timeout: Duration,
    /// Prompts per list page.
    pub page_limit: u32,
    /// The period `max_requests_per_minute` counts in: a minute (tests shorten it).
    pub minute: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            attempts: 3,
            base_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(30),
            max_retry_after: Duration::from_secs(120),
            timeout: Duration::from_secs(30),
            page_limit: 50,
            minute: Duration::from_secs(60),
        }
    }
}

/// The largest response read, in bytes (Langfuse Cloud limits payloads to 5 MB).
const MAX_BODY: usize = 16 * 1024 * 1024;

/// The most list pages read in one sync.
const MAX_PAGES: u32 = 10_000;

/// Model parameters moved from a Langfuse version's `config` into `params`.
const PARAM_KEYS: &[&str] = &[
    "temperature",
    "max_tokens",
    "top_p",
    "stop",
    "seed",
    "response_format",
    "tools",
];

/// One entry of `GET v2/prompts`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptMeta {
    pub name: String,
    #[serde(default)]
    pub versions: Vec<u32>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub last_updated_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageMeta {
    #[serde(default)]
    total_pages: Option<u32>,
}

#[derive(Deserialize)]
struct ListPage {
    #[serde(default)]
    data: Vec<PromptMeta>,
    meta: Option<PageMeta>,
}

/// One version, from `GET v2/prompts/{name}`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LfPrompt {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    pub version: u32,
    #[serde(rename = "type")]
    pub kind: String,
    pub prompt: Value,
    #[serde(default)]
    pub config: Value,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub commit_message: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

/// Which version of a prompt to read.
#[derive(Clone, Copy, Debug)]
pub enum Selector<'a> {
    Version(u32),
    Label(&'a str),
}

/// The pacing of rate-limited requests: at most `per_minute`, evenly spaced, and no more than
/// that in one sync.
struct Limiter {
    interval: Duration,
    next: tokio::sync::Mutex<tokio::time::Instant>,
    left: AtomicU32,
}

/// A Langfuse project's public API.
pub struct Client {
    http: reqwest::Client,
    base: String,
    public_key: String,
    secret_key: String,
    opts: ClientOptions,
    requests: AtomicU32,
    limiter: Option<Limiter>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base", &self.base)
            .field("public_key", &self.public_key)
            .field("secret_key", &"<redacted>")
            .finish()
    }
}

/// `scheme://host:port` of a URL, for messages: never a path or a query.
pub fn origin(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_else(|| "the connector's host".into())
}

/// Percent-encodes everything but unreserved characters: a prompt name as one path segment.
fn segment(s: &str) -> String {
    crate::render::segment(s)
}

/// Seconds of a `Retry-After` header; HTTP dates are not used by Langfuse and are ignored.
fn retry_after(h: &reqwest::header::HeaderMap) -> Option<Duration> {
    h.get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(Duration::from_secs_f64)
}

impl Client {
    /// A client for the Langfuse at `host`. With `guard`, the host must resolve to public
    /// addresses only, and requests go to those addresses.
    pub async fn new(
        host: &str,
        public_key: &str,
        secret_key: &str,
        guard: bool,
        opts: ClientOptions,
    ) -> Result<Self, String> {
        let http = crate::ssrf::client_for(host, guard, opts.timeout).await?;
        Ok(Self {
            http,
            base: host.trim_end_matches('/').to_string(),
            public_key: public_key.to_string(),
            secret_key: secret_key.to_string(),
            opts,
            requests: AtomicU32::new(0),
            limiter: None,
        })
    }

    /// Paces rate-limited requests ([`Client::limited`]) at `per_minute` (at least 1), and allows
    /// that many in this client's lifetime: one sync.
    pub fn with_budget(mut self, per_minute: u32) -> Self {
        let per_minute = per_minute.max(1);
        self.limiter = Some(Limiter {
            interval: self.opts.minute / per_minute,
            next: tokio::sync::Mutex::new(tokio::time::Instant::now()),
            left: AtomicU32::new(per_minute),
        });
        self
    }

    /// Rate-limited requests this sync may still send.
    pub fn budget_left(&self) -> u32 {
        self.limiter
            .as_ref()
            .map_or(u32::MAX, |l| l.left.load(Ordering::Relaxed))
    }

    /// Requests sent so far, retries included.
    pub fn requests(&self) -> u32 {
        self.requests.load(Ordering::Relaxed)
    }

    /// `GET {path}` on Langfuse's rate-limited general API: waits its turn, then counts against the
    /// sync's budget. `Ok(None)` for 404; an error when the budget is spent.
    pub async fn limited(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Option<Value>, String> {
        if let Some(l) = &self.limiter {
            let left = l.left.load(Ordering::Relaxed);
            if left == 0 {
                return Err("the sync's request budget is spent".into());
            }
            l.left.store(left - 1, Ordering::Relaxed);
            let mut next = l.next.lock().await;
            tokio::time::sleep_until(*next).await;
            *next = tokio::time::Instant::now() + l.interval;
        }
        self.get(path, query).await
    }

    /// `GET {path}` with retries. `Ok(None)` for 404.
    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Option<Value>, String> {
        let url = format!("{}{path}", self.base);
        let host = origin(&self.base);
        let mut attempt = 0;
        loop {
            attempt += 1;
            self.requests.fetch_add(1, Ordering::Relaxed);
            let sent = self
                .http
                .get(&url)
                .query(query)
                .basic_auth(&self.public_key, Some(&self.secret_key))
                .header(reqwest::header::ACCEPT, "application/json")
                .header(
                    reqwest::header::USER_AGENT,
                    concat!("vigily/", env!("CARGO_PKG_VERSION")),
                )
                .send()
                .await;
            let (error, retry, wait) = match sent {
                Ok(r) if r.status().is_success() => {
                    let bytes = read_capped(r).await.map_err(|e| format!("{host}: {e}"))?;
                    return serde_json::from_slice(&bytes)
                        .map(Some)
                        .map_err(|e| format!("{host} answered JSON vigily does not read: {e}"));
                }
                Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => return Ok(None),
                Ok(r) => {
                    let status = r.status();
                    let wait = retry_after(r.headers());
                    let text = r.text().await.unwrap_or_default();
                    let text: String = text.trim().chars().take(200).collect();
                    let error = match status.as_u16() {
                        401 | 403 => format!(
                            "{host} answered {status}: check the connector's public key and \
                             secret key (keys belong to one Langfuse project)"
                        ),
                        _ if text.is_empty() => format!("{host} answered {status}"),
                        _ => format!("{host} answered {status}: {text}"),
                    };
                    let retry = status.is_server_error()
                        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                        || status == reqwest::StatusCode::REQUEST_TIMEOUT;
                    (error, retry, wait)
                }
                Err(e) => {
                    let what = if e.is_timeout() {
                        format!("no answer within {} s", self.opts.timeout.as_secs())
                    } else if e.is_connect() {
                        "could not connect".to_string()
                    } else {
                        e.without_url().to_string()
                    };
                    (format!("{host}: {what}"), true, None)
                }
            };
            if !retry || attempt >= self.opts.attempts {
                return Err(if attempt > 1 {
                    format!("{error} (after {attempt} attempts)")
                } else {
                    error
                });
            }
            let backoff = self
                .opts
                .base_delay
                .saturating_mul(1 << (attempt - 1).min(16))
                .min(self.opts.max_delay);
            let wait = match wait {
                Some(w) if w > self.opts.max_retry_after => {
                    return Err(format!(
                        "{error}; it asks to retry after {} s, longer than vigily waits",
                        w.as_secs()
                    ))
                }
                Some(w) => w,
                None => backoff,
            };
            tokio::time::sleep(wait).await;
        }
    }

    /// Every prompt, or those updated since `from` (UTC microseconds), or the one named `name`,
    /// reading every page.
    pub async fn list_prompts(
        &self,
        from: Option<i64>,
        name: Option<&str>,
    ) -> Result<Vec<PromptMeta>, String> {
        let mut out = Vec::new();
        let mut page = 1;
        loop {
            let mut q = vec![
                ("page", page.to_string()),
                ("limit", self.opts.page_limit.to_string()),
            ];
            if let Some(from) = from.and_then(chrono::DateTime::from_timestamp_micros) {
                q.push((
                    "fromUpdatedAt",
                    from.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                ));
            }
            if let Some(n) = name {
                q.push(("name", n.to_string()));
            }
            let Some(v) = self.get("/api/public/v2/prompts", &q).await? else {
                return Err(format!(
                    "{} has no prompt API at /api/public/v2/prompts: check the host",
                    origin(&self.base)
                ));
            };
            let p: ListPage = serde_json::from_value(v)
                .map_err(|e| format!("a page of the prompt list does not read: {e}"))?;
            let n = p.data.len();
            out.extend(p.data);
            let total = p.meta.and_then(|m| m.total_pages);
            let more = match total {
                Some(t) => page < t,
                None => n as u32 >= self.opts.page_limit,
            };
            if !more || n == 0 || page >= MAX_PAGES {
                return Ok(out);
            }
            page += 1;
        }
    }

    /// One version of prompt `name`; `None` when it does not exist.
    pub async fn prompt(
        &self,
        name: &str,
        which: Selector<'_>,
        resolve: bool,
    ) -> Result<Option<LfPrompt>, String> {
        let mut q = vec![("resolve", resolve.to_string())];
        match which {
            Selector::Version(v) => q.push(("version", v.to_string())),
            Selector::Label(l) => q.push(("label", l.to_string())),
        }
        let path = format!("/api/public/v2/prompts/{}", segment(name));
        match self.get(&path, &q).await? {
            None => Ok(None),
            Some(v) => serde_json::from_value(v)
                .map(Some)
                .map_err(|e| format!("prompt {name} does not read: {e}")),
        }
    }
}

async fn read_capped(mut r: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(|e| e.without_url().to_string())? {
        if out.len() + chunk.len() > MAX_BODY {
            return Err(format!("the answer is larger than {MAX_BODY} bytes"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// UTC microseconds of an RFC 3339 time.
fn micros(s: Option<&str>) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s?)
        .ok()
        .map(|d| d.timestamp_micros())
}

/// A Langfuse template as a registry template.
fn template(p: &LfPrompt) -> Result<Template, String> {
    match p.kind.as_str() {
        "text" => match &p.prompt {
            Value::String(s) => Ok(Template::Text(s.clone())),
            _ => Err("a text prompt whose prompt is not a string".into()),
        },
        "chat" => {
            let Value::Array(items) = &p.prompt else {
                return Err("a chat prompt whose prompt is not a list of messages".into());
            };
            let mut out = Vec::with_capacity(items.len());
            for (i, m) in items.iter().enumerate() {
                let o = m.as_object();
                let field = |k: &str| o.and_then(|o| o.get(k)).and_then(Value::as_str);
                if field("type") == Some("placeholder") {
                    let name = field("name")
                        .ok_or_else(|| format!("placeholder {} has no name", i + 1))?;
                    out.push(ChatEntry::Placeholder {
                        placeholder: name.to_string(),
                    });
                    continue;
                }
                match (field("role"), field("content")) {
                    (Some(role), Some(content)) => out.push(ChatEntry::Message {
                        role: role.to_string(),
                        content: content.to_string(),
                    }),
                    _ => {
                        return Err(format!(
                            "message {} has no role or its content is not text",
                            i + 1
                        ))
                    }
                }
            }
            Ok(Template::Chat(out))
        }
        other => Err(format!("prompt type {other:?} is not text or chat")),
    }
}

/// Splits a Langfuse `config` into the model, the usual model parameters and the rest.
fn split_config(config: &Value) -> (Option<String>, Map<String, Value>, Map<String, Value>) {
    let mut rest = match config {
        Value::Object(m) => m.clone(),
        Value::Null => Map::new(),
        other => {
            let mut m = Map::new();
            m.insert("config".into(), other.clone());
            m
        }
    };
    let model = match rest.get("model") {
        Some(Value::String(s)) if !s.trim().is_empty() && s.len() <= 256 => {
            let s = s.clone();
            rest.remove("model");
            Some(s)
        }
        _ => None,
    };
    let mut params = Map::new();
    for k in PARAM_KEYS {
        if let Some(v) = rest.remove(*k) {
            params.insert((*k).to_string(), v);
        }
    }
    (model, params, rest)
}

/// A Langfuse version (and its resolved form) as the version to import.
pub fn to_import(
    connector: &ConnectorRecord,
    p: &LfPrompt,
    resolved: Option<&LfPrompt>,
) -> Result<ImportedVersion, String> {
    let (model, params, config) = split_config(&p.config);
    Ok(ImportedVersion {
        name: imported_name(&connector.name, &p.name),
        version: p.version,
        template: template(p)?,
        resolved: match resolved {
            Some(r) => Some(template(r)?),
            None => None,
        },
        model,
        params,
        config,
        commit_message: p.commit_message.clone(),
        created_at: micros(p.created_at.as_deref()),
        upstream: Upstream {
            connector: connector.id.clone(),
            id: p.id.clone().unwrap_or_else(|| p.name.clone()),
            version: p.version,
            updated_at: micros(p.updated_at.as_deref()),
        },
    })
}

// ---------------------------------------------------------------------------------------------
// Webhook signatures

/// How far a webhook's timestamp may be from the engine's clock, in seconds.
pub const SIGNATURE_TOLERANCE: i64 = 300;

/// The `x-langfuse-signature` value for `body` at `t` (seconds): `t=<t>,v1=<hex>`, the
/// HMAC-SHA256 of `"{t}.{body}"` under `secret`.
pub fn sign(secret: &str, t: i64, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key");
    mac.update(t.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    let hex: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("t={t},v1={hex}")
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Checks an `x-langfuse-signature` header against `body`: its timestamp must be within
/// [`SIGNATURE_TOLERANCE`] of `now` (seconds; a timestamp in milliseconds is accepted too), and
/// one of its `v1` signatures must equal the HMAC-SHA256 of `"{t}.{body}"` under `secret`. The
/// comparison takes the same time wherever the bytes differ.
pub fn verify(header: &str, body: &[u8], secret: &str, now: i64) -> Result<(), &'static str> {
    let mut t = None;
    let mut sigs = Vec::new();
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", v)) => t = Some(v.trim()),
            Some(("v1", v)) => sigs.push(v.trim()),
            _ => {}
        }
    }
    let (Some(t), false) = (t, sigs.is_empty()) else {
        return Err("x-langfuse-signature must hold t=<timestamp>,v1=<signature>");
    };
    let ts: i64 = t
        .parse()
        .map_err(|_| "the signature's timestamp is not a number")?;
    let secs = if ts > 100_000_000_000 { ts / 1000 } else { ts };
    if (now - secs).abs() > SIGNATURE_TOLERANCE {
        return Err("the signature's timestamp is more than 5 minutes from the engine's clock");
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key");
    mac.update(t.as_bytes());
    mac.update(b".");
    mac.update(body);
    for s in sigs {
        if let Some(bytes) = unhex(s) {
            if mac.clone().verify_slice(&bytes).is_ok() {
                return Ok(());
            }
        }
    }
    Err("the signature does not match the body")
}

// ---------------------------------------------------------------------------------------------
// Sync

/// What a sync reads.
#[derive(Clone, Debug)]
pub enum Scope {
    /// Every prompt; whole prompts missing at the source are marked deleted.
    Full,
    /// Prompts updated since this time (UTC microseconds).
    Since(i64),
    /// One prompt (a webhook), checking `version` again when it is stored already.
    One { name: String, version: Option<u32> },
}

/// A sync in progress.
struct Run<'a> {
    state: &'a AppState,
    c: &'a ConnectorRecord,
    client: Client,
    principal: String,
    /// Connector ids that exist, for adopting prompts of deleted connectors.
    known: BTreeSet<String>,
    counts: SyncCounts,
}

impl Run<'_> {
    fn known(&self) -> impl Fn(&str) -> bool + '_ {
        |id: &str| self.known.contains(id)
    }

    async fn conflict(&mut self, prompt: &str, version: Option<u32>, key: &str, message: String) {
        if connectors::conflict_once(self.state, self.c, prompt, version, key, message).await {
            self.counts.conflicts += 1;
        }
    }

    async fn audit(&self, name: &str, events: &[PromptEvent]) {
        for e in events {
            crate::prompts_api::audit(self.state, name, e).await;
        }
        // Imported versions and label moves are checked for drift like pushed ones.
        if !events.is_empty() {
            if let Ok(Some(prompt)) = registry::prompt(&*self.state.records, name).await {
                let change = registry::Change {
                    prompt,
                    version: None,
                    events: events.to_vec(),
                };
                crate::prompt_watch::on_change(self.state, &change).await;
            }
        }
    }

    /// Imports one version; returns whether the version is stored now.
    async fn import(&mut self, p: &LfPrompt, resolved: Option<&LfPrompt>) -> bool {
        let iv = match to_import(self.c, p, resolved) {
            Ok(iv) => iv,
            Err(e) => {
                let key = format!("unreadable/{}", p.version);
                self.conflict(&p.name, Some(p.version), &key, format!("not imported: {e}"))
                    .await;
                return false;
            }
        };
        let name = iv.name.clone();
        let done = {
            let _g = self.state.prompts_lock.lock().await;
            let known = self.known();
            registry::import_version(
                &*self.state.records,
                &self.c.id,
                PromptSource::Langfuse,
                iv,
                &self.principal,
                &known,
            )
            .await
        };
        match done {
            Ok((Imported::Created(_), events)) => {
                self.counts.versions += 1;
                self.audit(&name, &events).await;
                true
            }
            Ok((Imported::Unchanged, _)) => true,
            Ok((Imported::Conflict { stored, upstream }, _)) => {
                let key = format!("content/{}/{upstream}", p.version);
                self.conflict(
                    &p.name,
                    Some(p.version),
                    &key,
                    format!(
                        "version {} changed at the source (content {upstream}, stored {stored}); \
                         vigily keeps the version it stored first",
                        p.version
                    ),
                )
                .await;
                true
            }
            Err(e) => {
                let key = format!("refused/{}", p.version);
                self.conflict(&p.name, Some(p.version), &key, format!("not imported: {e}"))
                    .await;
                false
            }
        }
    }

    /// Brings one Langfuse prompt up to date. `recheck` names a stored version to read again.
    async fn prompt(&mut self, meta: &PromptMeta, recheck: Option<u32>) -> Result<(), String> {
        let name = imported_name(&self.c.name, &meta.name);
        if let Err(e) = vigily_api::prompts::check_name(&name) {
            self.conflict(
                &meta.name,
                None,
                "name",
                format!("not imported: as {name} it breaks vigily's naming rules ({e})"),
            )
            .await;
            return Ok(());
        }
        let rs = &*self.state.records;
        if let Some(p) = registry::prompt(rs, &name)
            .await
            .map_err(|e| e.to_string())?
        {
            let owner = {
                let known = self.known();
                registry::check_owner(&p, &self.c.id, &known)
            };
            if let Err(e) = owner {
                self.conflict(&meta.name, None, "owner", format!("not imported: {e}"))
                    .await;
                return Ok(());
            }
        }
        let stored: BTreeSet<u32> = registry::version_numbers(rs, &name)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect();
        let upstream: BTreeSet<u32> = meta.versions.iter().copied().collect();
        let mut have = stored.clone();
        for v in upstream.difference(&stored) {
            let Some(raw) = self
                .client
                .prompt(&meta.name, Selector::Version(*v), false)
                .await?
            else {
                continue;
            };
            let resolved = if self.c.settings.resolve {
                self.client
                    .prompt(&meta.name, Selector::Version(*v), true)
                    .await?
            } else {
                None
            };
            if self.import(&raw, resolved.as_ref()).await {
                have.insert(*v);
            }
        }
        // Labels: where each points, which also checks stored content against the source.
        let mut labels = BTreeMap::new();
        let mut checked = BTreeSet::new();
        for l in &meta.labels {
            if l == vigily_api::prompts::LATEST {
                continue;
            }
            if let Err(e) = vigily_api::prompts::check_label(l) {
                self.conflict(
                    &meta.name,
                    None,
                    &format!("label/{l}"),
                    format!("label {l:?} not imported: {e}"),
                )
                .await;
                continue;
            }
            let Some(p) = self
                .client
                .prompt(&meta.name, Selector::Label(l), false)
                .await?
            else {
                continue;
            };
            if checked.insert(p.version) && self.import(&p, None).await {
                have.insert(p.version);
            }
            labels.insert(l.clone(), p.version);
        }
        if let Some(v) = recheck.filter(|v| stored.contains(v) && !checked.contains(v)) {
            if let Some(p) = self
                .client
                .prompt(&meta.name, Selector::Version(v), false)
                .await?
            {
                self.import(&p, None).await;
            }
        }
        if have.is_empty() {
            return Ok(());
        }
        let _g = self.state.prompts_lock.lock().await;
        let gone: Vec<u32> = have.difference(&upstream).copied().collect();
        let mut events = registry::mark_deleted(rs, &name, &gone, &self.principal)
            .await
            .map_err(|e| e.to_string())?;
        let moved = registry::sync_head(
            rs,
            &name,
            &self.c.id,
            &labels,
            Some(&meta.tags),
            &self.principal,
        )
        .await
        .map_err(|e| e.to_string())?;
        drop(_g);
        self.counts.deleted += events
            .iter()
            .filter(|e| e.action == vigily_api::prompts::PromptAction::Deleted)
            .count() as u32;
        self.counts.labels += moved.len() as u32;
        events.extend(moved);
        self.audit(&name, &events).await;
        Ok(())
    }

    /// Marks every version of this connector's prompts not in `listed` (Langfuse names) as
    /// deleted upstream.
    async fn gone(&mut self, listed: &BTreeSet<String>) -> Result<(), String> {
        let rs = &*self.state.records;
        for p in connectors::imported_prompts(rs, self.c)
            .await
            .map_err(|e| e.to_string())?
        {
            let upstream = p
                .name
                .strip_prefix(&format!("{}/", self.c.folder()))
                .unwrap_or(&p.name)
                .to_string();
            if listed.contains(&upstream) || !self.c.wants(&upstream) {
                continue;
            }
            let _g = self.state.prompts_lock.lock().await;
            let versions = registry::version_numbers(rs, &p.name)
                .await
                .map_err(|e| e.to_string())?;
            let events = registry::mark_deleted(rs, &p.name, &versions, &self.principal)
                .await
                .map_err(|e| e.to_string())?;
            drop(_g);
            self.counts.deleted += events
                .iter()
                .filter(|e| e.action == vigily_api::prompts::PromptAction::Deleted)
                .count() as u32;
            self.audit(&p.name, &events).await;
        }
        Ok(())
    }
}

/// Runs one sync of connector `c` and answers what it did. Errors that stop the sync (the
/// source unreachable, refused keys) come back as `Err` with counts of what was done before.
pub async fn sync(
    state: &AppState,
    c: &ConnectorRecord,
    secret_key: &str,
    scope: &Scope,
) -> (SyncCounts, u32, Result<(), String>) {
    let guard = state.auth.mode().name() == "server" && !state.config.allow_private_networks();
    let client = match Client::new(
        &c.settings.host,
        &c.settings.public_key,
        secret_key,
        guard,
        state.connector_options.client.clone(),
    )
    .await
    {
        Ok(cl) => cl.with_budget(c.settings.max_requests_per_minute),
        Err(e) => return (SyncCounts::default(), 0, Err(e)),
    };
    let known = match connectors::list(&*state.records).await {
        Ok(l) => l.into_iter().map(|c| c.id).collect(),
        Err(e) => return (SyncCounts::default(), 0, Err(e.to_string())),
    };
    let mut run = Run {
        state,
        c,
        client,
        principal: format!("langfuse:{}", c.name),
        known,
        counts: SyncCounts::default(),
    };
    let started_at = vigily_core::now_micros();
    let result = async {
        if c.settings.import.prompts {
            run.prompts(scope).await?;
        }
        // Webhooks name one prompt: traces and scores wait for the polling sync.
        if !matches!(scope, Scope::One { .. }) && c.settings.import.traces {
            crate::langfuse_import::import(state, c, &run.client, &mut run.counts, started_at)
                .await?;
        }
        Ok::<(), String>(())
    }
    .await;
    if let Err(e) = &result {
        connectors::log(
            state,
            &c.id,
            LogLevel::Error,
            LogKind::Sync,
            None,
            None,
            e.clone(),
        )
        .await;
    }
    (run.counts, run.client.requests(), result)
}

impl Run<'_> {
    /// The prompt sync of `scope`.
    async fn prompts(&mut self, scope: &Scope) -> Result<(), String> {
        let (state, c) = (self.state, self.c);
        let run = self;
        let (from, name) = match scope {
            Scope::Full => (None, None),
            Scope::Since(t) => (Some(*t), None),
            Scope::One { name, .. } => (None, Some(name.as_str())),
        };
        let metas: Vec<PromptMeta> = run
            .client
            .list_prompts(from, name)
            .await?
            .into_iter()
            // The name filter of the list matches exactly; keep it exact here too.
            .filter(|m| name.is_none_or(|n| m.name == n))
            .filter(|m| c.wants(&m.name))
            .collect();
        run.counts.prompts = metas.len() as u32;
        let recheck = match scope {
            Scope::One { version, .. } => *version,
            _ => None,
        };
        for m in &metas {
            run.prompt(m, recheck).await?;
        }
        match scope {
            Scope::Full => {
                let listed = metas.iter().map(|m| m.name.clone()).collect();
                run.gone(&listed).await?;
            }
            Scope::One { name, .. } if metas.is_empty() && c.wants(name) => {
                // The source no longer has it: only this prompt is checked.
                let listed: BTreeSet<String> = connectors::imported_prompts(&*state.records, c)
                    .await
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .filter_map(|p| {
                        p.name
                            .strip_prefix(&format!("{}/", c.folder()))
                            .map(str::to_string)
                    })
                    .filter(|n| n != name)
                    .collect();
                run.gone(&listed).await?;
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "whsec-test-not-a-real-secret";

    #[test]
    fn signatures_verify_and_refuse() {
        let body = br#"{"id":"evt-1"}"#;
        let now = 1_800_000_000;
        let h = sign(SECRET, now, body);
        assert!(verify(&h, body, SECRET, now).is_ok());
        assert!(verify(&h, body, SECRET, now + 299).is_ok());
        // Wrong secret, changed body, old timestamp, malformed headers.
        assert!(verify(&h, body, "another-secret", now).is_err());
        assert!(verify(&h, br#"{"id":"evt-2"}"#, SECRET, now).is_err());
        assert!(verify(&h, body, SECRET, now + 301)
            .unwrap_err()
            .contains("5 minutes"));
        assert!(verify("v1=abc", body, SECRET, now).is_err());
        assert!(verify(&format!("t={now}"), body, SECRET, now).is_err());
        assert!(verify(&format!("t={now},v1=zz"), body, SECRET, now).is_err());
        // Several signatures (a rotated secret): any one may match. Milliseconds are accepted.
        let other = sign("old-secret", now, body);
        let both = format!("{},{}", other, h.split(',').nth(1).unwrap());
        assert!(verify(&both, body, SECRET, now).is_ok());
        let ms = sign(SECRET, now * 1000, body);
        assert!(verify(&ms, body, SECRET, now).is_ok());
    }

    fn lf(kind: &str, prompt: Value, config: Value) -> LfPrompt {
        LfPrompt {
            id: Some("synthetic-id".into()),
            name: "support/answer".into(),
            version: 3,
            kind: kind.into(),
            prompt,
            config,
            labels: vec![],
            tags: vec![],
            commit_message: Some("Shorter".into()),
            created_at: Some("2026-11-20T10:00:00.000Z".into()),
            updated_at: None,
        }
    }

    #[test]
    fn versions_map_onto_the_registry() {
        let c = ConnectorRecord::test("team");
        let p = lf(
            "chat",
            serde_json::json!([
                {"role": "system", "content": "Answer in {{tone}}."},
                {"type": "placeholder", "name": "history"},
                {"type": "chatmessage", "role": "user", "content": "{{question}}"}
            ]),
            serde_json::json!({"model": "example-model", "temperature": 0.2, "max_tokens": 300,
                               "provider": "example"}),
        );
        let iv = to_import(&c, &p, None).unwrap();
        assert_eq!(iv.name, "langfuse/team/support/answer");
        assert_eq!(iv.version, 3);
        assert_eq!(iv.model.as_deref(), Some("example-model"));
        assert_eq!(iv.params.len(), 2);
        assert_eq!(iv.config.keys().collect::<Vec<_>>(), vec!["provider"]);
        assert_eq!(iv.template.placeholders(), vec!["history"]);
        assert_eq!(iv.template.variables(), vec!["tone", "question"]);
        assert_eq!(iv.created_at, Some(1_795_168_800_000_000));
        assert_eq!(iv.upstream.id, "synthetic-id");
        let t = to_import(
            &c,
            &lf("text", Value::String("Hi {{name}}".into()), Value::Null),
            None,
        )
        .unwrap();
        assert_eq!(t.template, Template::Text("Hi {{name}}".into()));
        assert!(to_import(&c, &lf("text", serde_json::json!(["x"]), Value::Null), None).is_err());
        assert!(to_import(
            &c,
            &lf(
                "chat",
                serde_json::json!([{"role": "user", "content": [{"type": "image"}]}]),
                Value::Null
            ),
            None
        )
        .is_err());
        assert!(to_import(&c, &lf("audio", Value::Null, Value::Null), None).is_err());
    }
}
