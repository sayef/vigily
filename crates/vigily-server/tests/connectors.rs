//! Langfuse connectors against a mock of Langfuse's public API in this process. The mock answers
//! the prompt endpoints with the shapes of Langfuse's OpenAPI specification (`GET
//! /api/public/v2/prompts`, `GET /api/public/v2/prompts/{name}`), the observation and score
//! endpoints the optional imports read (`GET /api/public/v2/observations` and `GET
//! /api/public/v3/scores` with cursors, and the page-numbered `GET /api/public/observations` and
//! `GET /api/public/v2/scores` of older self-hosted versions), checks HTTP Basic authentication,
//! and can throttle (429 with `Retry-After`) or fail. Every key, secret, prompt, generation and
//! score here is synthetic.

#![recursion_limit = "256"]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use vigily_core::{MemoryRecords, MemoryStore};
use vigily_server::auth::AuthMode;
use vigily_server::config::{Config, NetworkConfig, NotificationsConfig};
use vigily_server::connectors::ConnectorOptions;
use vigily_server::delivery::DeliveryOptions;
use vigily_server::langfuse::{sign, ClientOptions};
use vigily_server::secrets::{KeySource, SecretKeys};
use vigily_server::{router, AppState, EngineOptions};

const ADMIN: &str = "admin-token-for-tests-only-0008";
const PUBLIC_KEY: &str = "pk-lf-00000000-test";
const SECRET_KEY: &str = "sk-lf-00000000-test-not-real";
const WEBHOOK_SECRET: &str = "whsec-test-not-a-real-secret";

// ---------------------------------------------------------------------------------------------
// The Langfuse mock

#[derive(Clone)]
struct MockVersion {
    version: u32,
    kind: &'static str,
    prompt: Value,
    /// What `resolve=true` answers, when it differs.
    resolved: Option<Value>,
    config: Value,
    labels: Vec<String>,
    commit: Option<String>,
}

#[derive(Default)]
struct Mock {
    prompts: BTreeMap<String, Vec<MockVersion>>,
    tags: BTreeMap<String, Vec<String>>,
    updated: BTreeMap<String, i64>,
    /// The next this many requests are answered 429 with `Retry-After`.
    throttle: u32,
    retry_after: &'static str,
    /// Every request answers 500.
    down: bool,
    /// Requests seen: path and query.
    seen: Vec<String>,
    /// Observations, in any order (the API answers newest first).
    observations: Vec<Value>,
    /// Scores, in any order.
    scores: Vec<Value>,
    /// Rows per page of observations and scores, whatever `limit` asks (0: as asked).
    rows_per_page: usize,
    /// Answer one empty page that still carries a cursor when a cursor page starts here.
    empty_at: Option<usize>,
    /// No v2 observations and no v3 scores (self-hosted Langfuse before v3).
    legacy: bool,
}

type Shared = Arc<Mutex<Mock>>;

fn iso(micros: i64) -> String {
    chrono::DateTime::from_timestamp_micros(micros)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn b64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in input.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

impl Mock {
    fn touch(&mut self, name: &str) {
        self.updated.insert(name.into(), vigily_core::now_micros());
    }

    fn add(&mut self, name: &str, v: MockVersion) {
        self.prompts.entry(name.into()).or_default().push(v);
        self.touch(name);
    }

    /// Points `label` at `version` of `name`, taking it off any other version.
    fn label(&mut self, name: &str, label: &str, version: u32) {
        for v in self.prompts.get_mut(name).unwrap() {
            v.labels.retain(|l| l != label);
            if v.version == version {
                v.labels.push(label.into());
            }
        }
        self.touch(name);
    }

    fn delete_version(&mut self, name: &str, version: u32) {
        self.prompts
            .get_mut(name)
            .unwrap()
            .retain(|v| v.version != version);
        self.touch(name);
    }

    /// The `latest` label as Langfuse keeps it: on the highest version.
    fn with_latest(&self, name: &str) -> Vec<MockVersion> {
        let mut vs = self.prompts[name].clone();
        let top = vs.iter().map(|v| v.version).max();
        for v in &mut vs {
            v.labels.retain(|l| l != "latest");
            if Some(v.version) == top {
                v.labels.push("latest".into());
            }
        }
        vs
    }

    fn body(&self, name: &str, v: &MockVersion, resolve: bool) -> Value {
        let prompt = match (&v.resolved, resolve) {
            (Some(r), true) => r.clone(),
            _ => v.prompt.clone(),
        };
        json!({
            "id": format!("synthetic-{}-{}", name.replace('/', "-"), v.version),
            "createdAt": iso(1_795_168_800_000_000 + v.version as i64 * 1_000_000),
            "updatedAt": iso(1_795_168_800_000_000 + v.version as i64 * 1_000_000),
            "projectId": "synthetic-project",
            "createdBy": "API",
            "name": name,
            "version": v.version,
            "type": v.kind,
            "prompt": prompt,
            "config": v.config,
            "labels": v.labels,
            "tags": self.tags.get(name).cloned().unwrap_or_default(),
            "commitMessage": v.commit,
            "resolutionGraph": null
        })
    }
}

fn text(version: u32, s: &str, labels: &[&str]) -> MockVersion {
    MockVersion {
        version,
        kind: "text",
        prompt: Value::String(s.into()),
        resolved: None,
        config: json!({"model": "example-model", "temperature": 0.2}),
        labels: labels.iter().map(|l| l.to_string()).collect(),
        commit: Some(format!("Version {version}")),
    }
}

fn chat(version: u32, system: &str, labels: &[&str]) -> MockVersion {
    MockVersion {
        version,
        kind: "chat",
        prompt: json!([
            {"type": "chatmessage", "role": "system", "content": system},
            {"type": "placeholder", "name": "history"},
            {"type": "chatmessage", "role": "user", "content": "{{question}}"}
        ]),
        resolved: None,
        config: json!({}),
        labels: labels.iter().map(|l| l.to_string()).collect(),
        commit: None,
    }
}

/// Throttling, outages and authentication, before any route.
fn gate(m: &mut Mock, headers: &HeaderMap, what: String) -> Option<Response> {
    m.seen.push(what);
    if m.throttle > 0 {
        m.throttle -= 1;
        return Some(
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", m.retry_after)],
                Json(json!({"message": "rate limit exceeded"})),
            )
                .into_response(),
        );
    }
    if m.down {
        return Some((StatusCode::INTERNAL_SERVER_ERROR, "upstream unavailable").into_response());
    }
    let want = format!(
        "Basic {}",
        b64(format!("{PUBLIC_KEY}:{SECRET_KEY}").as_bytes())
    );
    if headers.get("authorization").and_then(|h| h.to_str().ok()) != Some(want.as_str()) {
        return Some(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"message": "Invalid credentials. Confirm that you've configured the correct host."})),
            )
                .into_response(),
        );
    }
    None
}

async fn list(
    State(m): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let mut m = m.lock().unwrap();
    if let Some(r) = gate(&mut m, &headers, format!("list {q:?}")) {
        return r;
    }
    let page: usize = q.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
    let limit: usize = q.get("limit").and_then(|p| p.parse().ok()).unwrap_or(50);
    let from = q.get("fromUpdatedAt").map(|f| {
        chrono::DateTime::parse_from_rfc3339(f)
            .unwrap()
            .timestamp_micros()
    });
    let rows: Vec<Value> = m
        .prompts
        .keys()
        .filter(|n| q.get("name").is_none_or(|x| x == *n))
        .filter(|n| from.is_none_or(|f| m.updated[*n] >= f))
        .map(|n| {
            let vs = m.with_latest(n);
            let mut labels: Vec<String> = vs.iter().flat_map(|v| v.labels.clone()).collect();
            labels.sort();
            labels.dedup();
            json!({
                "name": n,
                "type": vs[0].kind,
                "versions": vs.iter().map(|v| v.version).collect::<Vec<_>>(),
                "labels": labels,
                "tags": m.tags.get(n).cloned().unwrap_or_default(),
                "lastUpdatedAt": iso(m.updated[n]),
                "lastConfig": vs.last().map(|v| v.config.clone())
            })
        })
        .collect();
    let total = rows.len();
    let data: Vec<Value> = rows
        .into_iter()
        .skip((page - 1) * limit)
        .take(limit)
        .collect();
    Json(json!({
        "data": data,
        "meta": {"page": page, "limit": limit, "totalItems": total,
                 "totalPages": total.div_ceil(limit)}
    }))
    .into_response()
}

async fn one(
    State(m): State<Shared>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let mut m = m.lock().unwrap();
    if let Some(r) = gate(&mut m, &headers, format!("get {name} {q:?}")) {
        return r;
    }
    let missing = || {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "LangfuseNotFoundError", "message": "Prompt not found"})),
        )
            .into_response()
    };
    if !m.prompts.contains_key(&name) {
        return missing();
    }
    let vs = m.with_latest(&name);
    let found = match (q.get("version"), q.get("label")) {
        (Some(v), _) => vs.iter().find(|x| x.version.to_string() == *v),
        (None, Some(l)) => vs.iter().find(|x| x.labels.contains(l)),
        (None, None) => vs
            .iter()
            .find(|x| x.labels.iter().any(|l| l == "production")),
    };
    let resolve = q.get("resolve").is_none_or(|r| r == "true");
    match found {
        Some(v) => Json(m.body(&name, v, resolve)).into_response(),
        None => missing(),
    }
}

fn query_time(q: &BTreeMap<String, String>, k: &str) -> Option<i64> {
    q.get(k).map(|t| {
        chrono::DateTime::parse_from_rfc3339(t)
            .unwrap()
            .timestamp_micros()
    })
}

fn row_time(v: &Value, k: &str) -> i64 {
    chrono::DateTime::parse_from_rfc3339(v[k].as_str().unwrap())
        .unwrap()
        .timestamp_micros()
}

/// The rows of `all` in `[from, to)` of field `time`, newest first.
fn in_window(
    all: &[Value],
    q: &BTreeMap<String, String>,
    time: &str,
    from: &str,
    to: &str,
) -> Vec<Value> {
    let (lo, hi) = (query_time(q, from), query_time(q, to));
    let mut rows: Vec<Value> = all
        .iter()
        .filter(|v| lo.is_none_or(|t| row_time(v, time) >= t))
        .filter(|v| hi.is_none_or(|t| row_time(v, time) < t))
        .cloned()
        .collect();
    rows.sort_by_key(|v| std::cmp::Reverse(row_time(v, time)));
    rows
}

/// One cursor page: the cursor is the offset, `e<offset>` for the empty page served once.
fn cursor_page(m: &mut Mock, rows: Vec<Value>, q: &BTreeMap<String, String>) -> Response {
    let limit: usize = q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(50);
    let size = if m.rows_per_page > 0 {
        m.rows_per_page.min(limit)
    } else {
        limit
    };
    let cursor = q.get("cursor").cloned().unwrap_or_default();
    let (offset, after_empty) = match cursor.strip_prefix('e') {
        Some(o) => (o.parse().unwrap(), true),
        None => (cursor.parse().unwrap_or(0), false),
    };
    if !after_empty && m.empty_at == Some(offset) && offset > 0 {
        m.empty_at = None;
        return Json(json!({"data": [], "meta": {"cursor": format!("e{offset}")}})).into_response();
    }
    let page: Vec<Value> = rows.iter().skip(offset).take(size).cloned().collect();
    let next = offset + page.len();
    let meta = if next < rows.len() {
        json!({"cursor": next.to_string()})
    } else {
        json!({})
    };
    Json(json!({"data": page, "meta": meta})).into_response()
}

/// One numbered page, as the older endpoints answer.
fn numbered_page(m: &Mock, rows: Vec<Value>, q: &BTreeMap<String, String>) -> Response {
    let limit: usize = q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(50);
    let size = if m.rows_per_page > 0 {
        m.rows_per_page.min(limit)
    } else {
        limit
    };
    let page: usize = q.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
    let data: Vec<Value> = rows
        .iter()
        .skip((page - 1) * size)
        .take(size)
        .cloned()
        .collect();
    Json(
        json!({"data": data, "meta": {"page": page, "limit": size, "totalItems": rows.len(),
                                       "totalPages": rows.len().div_ceil(size)}}),
    )
    .into_response()
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"message": "Not found"}))).into_response()
}

/// Observations of `type` in the window; inputs and outputs only when `fields` asks for `io`, and
/// `completionStartTime` only when it asks for `time`, and latency and time to first token only
/// when it asks for `metrics` (the v1 endpoint has no
/// `fields` and always answers them).
fn observation_rows(m: &Mock, q: &BTreeMap<String, String>, v2: bool) -> Vec<Value> {
    let group = |g: &str| {
        !v2 || q
            .get("fields")
            .is_some_and(|f| f.split(',').any(|x| x == g))
    };
    let (io, time, metrics) = (group("io"), group("time"), group("metrics"));
    in_window(
        &m.observations,
        q,
        "startTime",
        "fromStartTime",
        "toStartTime",
    )
    .into_iter()
    .filter(|o| q.get("type").is_none_or(|t| o["type"] == t.as_str()))
    .map(|mut o| {
        let m = o.as_object_mut().unwrap();
        if !io {
            m.remove("input");
            m.remove("output");
        }
        // Fields of a group not requested are absent, not null.
        if !time {
            m.remove("completionStartTime");
        }
        if !metrics {
            m.remove("latency");
            m.remove("timeToFirstToken");
        }
        o
    })
    .collect()
}

async fn observations_v2(
    State(m): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let mut m = m.lock().unwrap();
    if let Some(r) = gate(&mut m, &headers, format!("observations v2 {q:?}")) {
        return r;
    }
    if m.legacy {
        return not_found();
    }
    let rows = observation_rows(&m, &q, true);
    cursor_page(&mut m, rows, &q)
}

async fn observations_v1(
    State(m): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let mut m = m.lock().unwrap();
    if let Some(r) = gate(&mut m, &headers, format!("observations v1 {q:?}")) {
        return r;
    }
    let rows = observation_rows(&m, &q, false);
    numbered_page(&m, rows, &q)
}

async fn scores_v3(
    State(m): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let mut m = m.lock().unwrap();
    if let Some(r) = gate(&mut m, &headers, format!("scores v3 {q:?}")) {
        return r;
    }
    if m.legacy {
        return not_found();
    }
    let rows = in_window(&m.scores, &q, "timestamp", "fromTimestamp", "toTimestamp");
    cursor_page(&mut m, rows, &q)
}

async fn scores_v2(
    State(m): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    let mut m = m.lock().unwrap();
    if let Some(r) = gate(&mut m, &headers, format!("scores v2 {q:?}")) {
        return r;
    }
    let rows = in_window(&m.scores, &q, "timestamp", "fromTimestamp", "toTimestamp");
    numbered_page(&m, rows, &q)
}

/// A generation as Langfuse answers it (fields of the v2 observations endpoint).
fn generation(
    id: &str,
    trace: &str,
    prompt: Option<(&str, u32)>,
    start: i64,
    output: Value,
) -> Value {
    json!({
        "id": id, "traceId": trace, "type": "GENERATION", "name": "answer",
        "startTime": iso(start), "endTime": iso(start + 800_000),
        "completionStartTime": iso(start + 300_000),
        // A different value than the timestamps give, so a test sees which one was used.
        "latency": 0.9, "timeToFirstToken": 0.2,
        "model": "example-model", "modelParameters": {"temperature": 0.2},
        "usageDetails": {"input": 120, "output": 24, "total": 144},
        "costDetails": {"total": 0.0012}, "totalCost": 0.0012,
        "level": "DEFAULT", "statusMessage": null, "parentObservationId": null,
        "promptId": prompt.map(|_| "synthetic-prompt-id"),
        "promptName": prompt.map(|p| p.0), "promptVersion": prompt.map(|p| p.1),
        "metadata": {"tenant": "example", "attempt": 1},
        "environment": "production",
        "input": [{"role": "user", "content": "Synthetic question"}],
        "output": output
    })
}

/// A score as Langfuse answers it.
fn lf_score(id: &str, trace: &str, name: &str, value: Value, data_type: &str, at: i64) -> Value {
    let (num, text) = match &value {
        Value::String(s) => (Value::Null, Value::String(s.clone())),
        v => (v.clone(), Value::Null),
    };
    json!({
        "id": id, "traceId": trace, "observationId": null, "sessionId": null,
        "name": name, "value": num, "stringValue": text, "dataType": data_type,
        "source": "API", "comment": "Synthetic comment that is never imported",
        "timestamp": iso(at), "createdAt": iso(at), "updatedAt": iso(at),
        "environment": "production"
    })
}

/// Starts the mock; answers its base URL and state.
async fn langfuse(m: Mock) -> (String, Shared) {
    let shared: Shared = Arc::new(Mutex::new(m));
    let app = Router::new()
        .route("/api/public/v2/prompts", get(list))
        .route("/api/public/v2/prompts/{name}", get(one))
        .route("/api/public/v2/observations", get(observations_v2))
        .route("/api/public/observations", get(observations_v1))
        .route("/api/public/v3/scores", get(scores_v3))
        .route("/api/public/v2/scores", get(scores_v2))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, shared)
}

/// A project with a folder name, a chat prompt and labels, over three list pages of two.
fn project() -> Mock {
    let mut m = Mock {
        retry_after: "1",
        ..Default::default()
    };
    m.add("support/answer", text(1, "Answer {{question}}.", &[]));
    m.add(
        "support/answer",
        text(2, "Answer {{question}} briefly.", &["production"]),
    );
    m.add(
        "support/answer",
        text(3, "Answer {{question}} in two sentences.", &["staging"]),
    );
    m.add("triage", chat(1, "Sort the ticket.", &["production"]));
    m.add("summarise", text(1, "Summarise {{text}}.", &[]));
    m.add(
        "translate/de",
        text(1, "Translate {{text}} into German.", &["production"]),
    );
    m.add(
        "translate/fr",
        text(1, "Translate {{text}} into French.", &[]),
    );
    m.tags.insert("triage".into(), vec!["support".into()]);
    m
}

// ---------------------------------------------------------------------------------------------
// The engine

struct App {
    app: axum::Router,
    state: Arc<AppState>,
}

fn engine_with(config: Config) -> App {
    let state = AppState::with_options(
        Arc::new(MemoryStore::new()),
        Arc::new(MemoryRecords::new()),
        config,
        EngineOptions {
            auth: AuthMode::Server {
                admin_token: ADMIN.into(),
            },
            secrets: SecretKeys {
                current: Some("test-key-0123456789abcdef".into()),
                previous: None,
                source: KeySource::Env,
            },
            delivery: DeliveryOptions {
                attempts: 1,
                base_delay: Duration::from_millis(10),
                max_delay: Duration::from_millis(20),
                timeout: Duration::from_secs(5),
            },
            connectors: ConnectorOptions {
                client: ClientOptions {
                    attempts: 3,
                    base_delay: Duration::from_millis(10),
                    max_delay: Duration::from_millis(50),
                    max_retry_after: Duration::from_secs(5),
                    timeout: Duration::from_secs(5),
                    page_limit: 2,
                    minute: Duration::from_millis(600),
                },
                tick: Duration::from_millis(50),
            },
            ..Default::default()
        },
    );
    App {
        app: router(state.clone()),
        state,
    }
}

/// A server-mode engine that may reach the mock on 127.0.0.1 (`[network]`).
fn engine() -> App {
    engine_with(Config {
        network: NetworkConfig {
            allow_private_networks: true,
        },
        ..Config::default()
    })
}

async fn send(
    app: &App,
    method: &str,
    uri: &str,
    token: Option<&str>,
    headers: &[(&str, String)],
    body: Option<Vec<u8>>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost");
    if let Some(t) = token {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    for (k, v) in headers {
        b = b.header(*k, v);
    }
    let req = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let res = app.app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string())),
    )
}

async fn admin(app: &App, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    send(
        app,
        method,
        uri,
        Some(ADMIN),
        &[],
        body.map(|b| b.to_string().into_bytes()),
    )
    .await
}

/// Adds connector `name` for the mock at `host`; answers its id.
async fn add(app: &App, name: &str, host: &str, extra: Value) -> String {
    let mut body = json!({
        "name": name,
        "host": host,
        "public_key": PUBLIC_KEY,
        "secrets": {"secret_key": {"value": SECRET_KEY},
                    "webhook_secret": {"value": WEBHOOK_SECRET}}
    });
    for (k, v) in extra.as_object().unwrap() {
        body[k] = v.clone();
    }
    let (s, v) = admin(app, "POST", "/api/v1/connectors", Some(body)).await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    v["id"].as_str().unwrap().to_string()
}

async fn sync(app: &App, id: &str) -> Value {
    let (s, v) = admin(app, "POST", &format!("/api/v1/connectors/{id}/sync"), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

async fn events(app: &App, name: &str) -> Vec<Value> {
    let (s, v) = admin(
        app,
        "GET",
        &format!("/api/v1/prompts/{}/events", name.replace('/', "%2F")),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v["events"].as_array().unwrap().clone()
}

async fn versions(app: &App, name: &str) -> Value {
    let (s, v) = admin(
        app,
        "GET",
        &format!("/api/v1/prompts/{}/versions", name.replace('/', "%2F")),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    v
}

async fn log(app: &App, id: &str, kind: &str) -> Vec<Value> {
    let (_, v) = admin(
        app,
        "GET",
        &format!("/api/v1/connectors/{id}/log?kind={kind}"),
        None,
    )
    .await;
    v["entries"].as_array().unwrap().clone()
}

/// Waits until the mock has seen no new request for 300 ms (at most five seconds) and returns
/// how many it has seen.
async fn settled(mock: &Shared) -> usize {
    let start = Instant::now();
    let mut seen = mock.lock().unwrap().seen.len();
    loop {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let now = mock.lock().unwrap().seen.len();
        if now == seen {
            return now;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "requests kept coming"
        );
        seen = now;
    }
}

/// Waits until `check` holds, for at most five seconds.
async fn until<F: std::future::Future<Output = bool>>(mut check: impl FnMut() -> F) {
    let start = Instant::now();
    while !check().await {
        assert!(start.elapsed() < Duration::from_secs(5), "timed out");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ---------------------------------------------------------------------------------------------
// Tests

#[tokio::test]
async fn a_sync_imports_every_page_with_folders_labels_and_chat_prompts() {
    let (url, mock) = langfuse(project()).await;
    let app = engine();
    let id = add(&app, "team", &url, json!({})).await;
    let r = sync(&app, &id).await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["full"], true);
    assert_eq!(r["counts"]["prompts"], 5);
    assert_eq!(r["counts"]["versions"], 7);
    // Five prompts at two a page: three pages.
    assert!(mock
        .lock()
        .unwrap()
        .seen
        .iter()
        .any(|s| s.contains("\"page\": \"3\"")));

    let (_, v) = admin(&app, "GET", "/api/v1/prompts?source=langfuse", None).await;
    let names: Vec<&str> = v["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "langfuse/team/summarise",
            "langfuse/team/support/answer",
            "langfuse/team/translate/de",
            "langfuse/team/translate/fr",
            "langfuse/team/triage"
        ]
    );
    let head = &v["prompts"][1];
    assert_eq!(head["connector"], id.as_str());
    assert_eq!(head["labels"], json!({"production": 2, "staging": 3}));
    assert_eq!(head["latest_version"], 3);

    // The default version is production; model and parameters come out of the config.
    let (_, p) = admin(
        &app,
        "GET",
        "/api/v1/prompts/langfuse%2Fteam%2Fsupport%2Fanswer",
        None,
    )
    .await;
    assert_eq!(p["version"], 2);
    assert_eq!(p["template"], "Answer {{question}} briefly.");
    assert_eq!(p["model"], "example-model");
    assert_eq!(p["params"], json!({"temperature": 0.2}));
    assert_eq!(p["commit_message"], "Version 2");
    assert_eq!(p["source"], "langfuse");
    assert_eq!(p["upstream"]["version"], 2);
    assert_eq!(p["upstream"]["connector"], id.as_str());
    assert_eq!(p["changes"]["from"], 1);

    let (_, t) = admin(
        &app,
        "GET",
        "/api/v1/prompts/langfuse%2Fteam%2Ftriage",
        None,
    )
    .await;
    assert_eq!(
        t["template"],
        json!([{"role": "system", "content": "Sort the ticket."},
               {"placeholder": "history"},
               {"role": "user", "content": "{{question}}"}])
    );
    assert_eq!(t["variables"], json!(["question"]));
    let (_, v) = admin(&app, "GET", "/api/v1/prompts?tag=support", None).await;
    assert_eq!(v["prompts"][0]["name"], "langfuse/team/triage");

    // Imported prompts are read-only.
    let (s, e) = admin(
        &app,
        "POST",
        "/api/v1/prompts",
        Some(
            json!({"name": "langfuse/team/triage", "template": [{"role": "user", "content": "x"}]}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(e["error"]["code"], "prompt_imported");
    let (s, e) = admin(
        &app,
        "PUT",
        "/api/v1/prompts/langfuse%2Fteam%2Fsupport%2Fanswer/labels/production",
        Some(json!({"version": 3})),
    )
    .await;
    assert_eq!(
        (s, e["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("prompt_imported"))
    );

    // Imports are in the audit trail under the connector's principal.
    let (_, a) = admin(&app, "GET", "/api/v1/audit?limit=1000", None).await;
    let entries = a["entries"].as_array().unwrap();
    assert!(entries.iter().any(|e| e["principal"] == "langfuse:team"
        && e["action"] == "prompt.created"
        && e["target"] == "langfuse/team/support/answer@3"));
    assert!(entries.iter().any(|e| e["action"] == "connector.created"));

    // The status counts what is there.
    let (_, st) = admin(
        &app,
        "GET",
        &format!("/api/v1/connectors/{id}/status"),
        None,
    )
    .await;
    assert_eq!(st["state"], "ok");
    assert_eq!(st["prompts"], 5);
    assert_eq!(st["totals"]["versions"], 7);
    assert!(st["next_sync_at"].as_i64().unwrap() > st["last_success_at"].as_i64().unwrap());
}

#[tokio::test]
async fn syncing_again_stores_nothing_twice_and_follows_label_moves_and_deletions() {
    let (url, mock) = langfuse(project()).await;
    let app = engine();
    let id = add(&app, "team", &url, json!({})).await;
    sync(&app, &id).await;
    let before = events(&app, "langfuse/team/support/answer").await.len();
    let r = sync(&app, &id).await;
    assert_eq!(r["full"], false, "the second sync is incremental: {r}");
    assert_eq!(r["counts"]["versions"], 0);
    assert_eq!(r["counts"]["labels"], 0);
    // The incremental list asks for changes since the last sync less five minutes.
    assert!(mock
        .lock()
        .unwrap()
        .seen
        .iter()
        .any(|s| s.contains("fromUpdatedAt")));
    assert_eq!(
        events(&app, "langfuse/team/support/answer").await.len(),
        before
    );

    {
        let mut m = mock.lock().unwrap();
        m.add(
            "support/answer",
            text(4, "Answer {{question}}; cite sources.", &[]),
        );
        m.label("support/answer", "production", 3);
        m.label("support/answer", "staging", 4);
        m.delete_version("support/answer", 1);
    }
    let r = sync(&app, &id).await;
    assert_eq!(r["counts"]["versions"], 1, "{r}");
    assert_eq!(r["counts"]["deleted"], 1);
    assert_eq!(r["counts"]["labels"], 2);
    let v = versions(&app, "langfuse/team/support/answer").await;
    assert_eq!(
        v["prompt"]["labels"],
        json!({"production": 3, "staging": 4})
    );
    assert_eq!(v["prompt"]["upstream_deleted"], json!([1]));
    let rows = v["versions"].as_array().unwrap();
    assert_eq!(rows.len(), 4, "a version deleted upstream is kept");
    assert_eq!(rows[3]["version"], 1);
    assert_eq!(rows[3]["upstream_deleted"], true);
    let (_, one) = admin(
        &app,
        "GET",
        "/api/v1/prompts/langfuse%2Fteam%2Fsupport%2Fanswer?version=1",
        None,
    )
    .await;
    assert_eq!(one["upstream_deleted"], true);

    let ev = events(&app, "langfuse/team/support/answer").await;
    let created = ev.iter().filter(|e| e["action"] == "created").count();
    assert_eq!(created, 4, "one event per version: {ev:?}");
    assert!(ev.iter().any(|e| e["action"] == "labelled"
        && e["label"] == "production"
        && e["version"] == 3
        && e["previous"] == 2
        && e["principal"] == "langfuse:team"));
    assert!(ev
        .iter()
        .any(|e| e["action"] == "deleted" && e["version"] == 1));

    // A webhook for a version already stored, then a sync: still one version each.
    let body = json!({"id": "evt-synthetic-1", "timestamp": iso(vigily_core::now_micros()),
                      "type": "prompt-version", "apiVersion": "v1", "action": "updated",
                      "prompt": {"name": "support/answer", "version": 3}})
    .to_string();
    let now = vigily_core::now_micros() / 1_000_000;
    let (s, _) = send(
        &app,
        "POST",
        &format!("/api/v1/connectors/{id}/webhook"),
        None,
        &[(
            "x-langfuse-signature",
            sign(WEBHOOK_SECRET, now, body.as_bytes()),
        )],
        Some(body.into_bytes()),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    until(|| async {
        let (_, st) = admin(
            &app,
            "GET",
            &format!("/api/v1/connectors/{id}/status"),
            None,
        )
        .await;
        st["last_sync"]["trigger"] == "webhook"
    })
    .await;
    sync(&app, &id).await;
    let ev = events(&app, "langfuse/team/support/answer").await;
    assert_eq!(ev.iter().filter(|e| e["action"] == "created").count(), 4);
    assert_eq!(
        versions(&app, "langfuse/team/support/answer").await["versions"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
}

#[tokio::test]
async fn a_prompt_deleted_at_the_source_is_kept_and_marked() {
    let (url, mock) = langfuse(project()).await;
    let app = engine();
    let id = add(&app, "team", &url, json!({})).await;
    sync(&app, &id).await;
    mock.lock().unwrap().prompts.remove("translate/fr");
    // The deletion webhook names the prompt; the sync finds it gone.
    let body = json!({"id": "evt-synthetic-del", "timestamp": iso(vigily_core::now_micros()),
                      "type": "prompt-version", "action": "deleted",
                      "prompt": {"name": "translate/fr", "version": 1}})
    .to_string();
    let now = vigily_core::now_micros() / 1_000_000;
    let (s, v) = send(
        &app,
        "POST",
        &format!("/api/v1/connectors/{id}/webhook"),
        None,
        &[(
            "x-langfuse-signature",
            sign(WEBHOOK_SECRET, now, body.as_bytes()),
        )],
        Some(body.into_bytes()),
    )
    .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v["prompt"], "translate/fr");
    until(|| async {
        versions(&app, "langfuse/team/translate/fr").await["prompt"]["upstream_deleted"]
            == json!([1])
    })
    .await;
    // Other prompts are untouched.
    assert!(versions(&app, "langfuse/team/translate/de").await["prompt"]
        .get("upstream_deleted")
        .is_none());
}

#[tokio::test]
async fn rate_limits_are_waited_out_as_retry_after_says() {
    let mut m = project();
    m.throttle = 2;
    let (url, mock) = langfuse(m).await;
    let app = engine();
    let id = add(&app, "team", &url, json!({})).await;
    let started = Instant::now();
    let r = sync(&app, &id).await;
    assert_eq!(r["ok"], true, "{r}");
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "two 429s with Retry-After: 1 wait two seconds"
    );
    assert_eq!(r["counts"]["versions"], 7);
    assert!(r["requests"].as_u64().unwrap() >= 2 + 3);

    // Throttled beyond the attempts: the sync fails and says why.
    mock.lock().unwrap().throttle = 10;
    mock.lock().unwrap().retry_after = "0";
    let r = sync(&app, &id).await;
    assert_eq!(r["ok"], false);
    let e = r["error"].as_str().unwrap();
    assert!(e.contains("429") && e.contains("after 3 attempts"), "{e}");
    // A Retry-After beyond what vigily waits fails at once.
    {
        let mut m = mock.lock().unwrap();
        m.throttle = 1;
        m.retry_after = "3600";
    }
    let r = sync(&app, &id).await;
    assert!(r["error"].as_str().unwrap().contains("3600 s"), "{r}");
}

/// A webhook receiver: every body it gets.
async fn receiver() -> (String, Arc<Mutex<Vec<Value>>>) {
    let got: Arc<Mutex<Vec<Value>>> = Arc::default();
    let keep = got.clone();
    let app = Router::new().route(
        "/hook",
        post(move |Json(v): Json<Value>| {
            let keep = keep.clone();
            async move {
                keep.lock().unwrap().push(v);
                StatusCode::OK
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, got)
}

#[tokio::test]
async fn repeated_failures_raise_one_connector_failed_alert_through_the_rules() {
    let mut m = project();
    m.down = true;
    let (url, mock) = langfuse(m).await;
    let app = engine();
    vigily_server::delivery::start(app.state.clone());
    let (hook, got) = receiver().await;
    let (s, ch) = admin(
        &app,
        "POST",
        "/api/v1/notifications/channels",
        Some(json!({"name": "connectors", "kind": "webhook", "secrets": {"url": {"value": hook}}})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{ch}");
    let (s, v) = admin(
        &app,
        "PUT",
        "/api/v1/notifications/rules",
        Some(
            json!({"version": 0, "rules": [{"match": {"kinds": ["connector_failed"]},
                                              "channels": [ch["id"]]}]}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = add(&app, "team", &url, json!({})).await;
    for n in 1..=4 {
        let r = sync(&app, &id).await;
        assert_eq!(r["ok"], false);
        assert!(r["error"].as_str().unwrap().contains("500"), "{r}");
        let (_, st) = admin(
            &app,
            "GET",
            &format!("/api/v1/connectors/{id}/status"),
            None,
        )
        .await;
        assert_eq!(st["failures"], n);
        assert_eq!(st["state"], if n < 3 { "retrying" } else { "failing" });
    }
    let (_, alerts) = admin(&app, "GET", "/api/v1/alerts", None).await;
    let ours: Vec<&Value> = alerts
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["kind"] == "connector_failed")
        .collect();
    assert_eq!(ours.len(), 1, "one alert per run of failures: {alerts}");
    assert_eq!(ours[0]["severity"], "critical");
    assert!(ours[0]["title"].as_str().unwrap().contains("team"));
    until(|| async { !got.lock().unwrap().is_empty() }).await;
    assert_eq!(got.lock().unwrap()[0]["alert"]["kind"], "connector_failed");

    // It recovers, and a later run of failures raises a new alert.
    mock.lock().unwrap().down = false;
    let r = sync(&app, &id).await;
    assert_eq!(r["ok"], true, "{r}");
    let (_, st) = admin(
        &app,
        "GET",
        &format!("/api/v1/connectors/{id}/status"),
        None,
    )
    .await;
    assert_eq!(
        (st["state"].as_str(), st["failures"].as_u64()),
        (Some("ok"), Some(0))
    );
    assert!(st.get("last_error").is_none());
    mock.lock().unwrap().down = true;
    for _ in 0..3 {
        sync(&app, &id).await;
    }
    let (_, alerts) = admin(&app, "GET", "/api/v1/alerts", None).await;
    let n = alerts
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["kind"] == "connector_failed")
        .count();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn wrong_keys_fail_without_showing_the_secret() {
    let (url, _mock) = langfuse(project()).await;
    let app = engine();
    let id = add(&app, "team", &url, json!({})).await;
    let wrong = "sk-lf-wrong-synthetic-value";
    let (s, _) = admin(
        &app,
        "PATCH",
        &format!("/api/v1/connectors/{id}"),
        Some(json!({"secrets": {"secret_key": {"value": wrong}}})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let r = sync(&app, &id).await;
    let e = r["error"].as_str().unwrap();
    assert!(
        e.contains("401") && e.contains("public key and secret key"),
        "{e}"
    );
    assert!(!e.contains(wrong) && !e.contains(SECRET_KEY));
    // Not retried: a refused key will not change by itself.
    assert_eq!(r["requests"], 1);
    for path in ["", "/status", "/log"] {
        let (_, v) = admin(&app, "GET", &format!("/api/v1/connectors/{id}{path}"), None).await;
        let text = v.to_string();
        assert!(
            !text.contains(wrong) && !text.contains(SECRET_KEY) && !text.contains(WEBHOOK_SECRET)
        );
    }
}

#[tokio::test]
async fn webhooks_need_a_fresh_valid_signature_and_replays_start_nothing() {
    let (url, mock) = langfuse(project()).await;
    let app = engine();
    let id = add(&app, "team", &url, json!({})).await;
    let path = format!("/api/v1/connectors/{id}/webhook");
    let body = json!({"id": "evt-synthetic-2", "timestamp": iso(vigily_core::now_micros()),
                      "type": "prompt-version", "apiVersion": "v1", "action": "created",
                      "prompt": {"name": "triage", "version": 1, "type": "chat",
                                 "prompt": [], "labels": ["production"], "config": {}}})
    .to_string()
    .into_bytes();
    let now = vigily_core::now_micros() / 1_000_000;
    let post = |headers: Vec<(&'static str, String)>, body: Vec<u8>| {
        let app = &app;
        let path = path.clone();
        async move { send(app, "POST", &path, None, &headers, Some(body)).await }
    };

    // No header, a wrong secret, a changed body, an old timestamp, a malformed header.
    let (s, e) = post(vec![], body.clone()).await;
    assert_eq!(
        (s, e["error"]["code"].as_str()),
        (StatusCode::UNAUTHORIZED, Some("bad_signature"))
    );
    let wrong = sign("whsec-another-synthetic", now, &body);
    let (s, _) = post(vec![("x-langfuse-signature", wrong)], body.clone()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let mut changed = body.clone();
    changed.extend_from_slice(b" ");
    let sig = sign(WEBHOOK_SECRET, now, &body);
    let (s, _) = post(vec![("x-langfuse-signature", sig.clone())], changed).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let old = sign(WEBHOOK_SECRET, now - 600, &body);
    let (s, e) = post(vec![("x-langfuse-signature", old)], body.clone()).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert!(e["error"]["message"]
        .as_str()
        .unwrap()
        .contains("5 minutes"));
    let (s, _) = post(
        vec![("x-langfuse-signature", "t=1,v1".into())],
        body.clone(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert!(
        mock.lock().unwrap().seen.is_empty(),
        "refused webhooks start no sync"
    );

    // A valid one syncs that prompt only, without a token.
    let (s, v) = post(vec![("x-langfuse-signature", sig.clone())], body.clone()).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    assert_eq!(v, json!({"event": "evt-synthetic-2", "prompt": "triage"}));
    until(|| async {
        let (s, _) = admin(
            &app,
            "GET",
            "/api/v1/prompts/langfuse%2Fteam%2Ftriage",
            None,
        )
        .await;
        s == StatusCode::OK
    })
    .await;
    let (_, all) = admin(&app, "GET", "/api/v1/prompts?source=langfuse", None).await;
    assert_eq!(all["prompts"].as_array().unwrap().len(), 1);
    assert!(mock
        .lock()
        .unwrap()
        .seen
        .iter()
        .all(|s| s.contains("triage")));

    // The same event again (a replay within the window) starts nothing. The prompt is readable
    // before the webhook's sync has made its last request, so wait for that sync to finish first.
    let seen = settled(&mock).await;
    let (s, v) = post(vec![("x-langfuse-signature", sig)], body.clone()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["duplicate"], true);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(mock.lock().unwrap().seen.len(), seen);

    // Webhooks are logged; refused ones are not (anyone can call the route).
    let w = log(&app, &id, "webhook").await;
    assert_eq!(w.len(), 1, "{w:?}");

    // A connector without a webhook secret, a disabled one, an unknown one.
    let other = add(
        &app,
        "nohook",
        &url,
        json!({"secrets": {"secret_key": {"value": SECRET_KEY}}}),
    )
    .await;
    let (s, _) = send(
        &app,
        "POST",
        &format!("/api/v1/connectors/{other}/webhook"),
        None,
        &[("x-langfuse-signature", sign(WEBHOOK_SECRET, now, &body))],
        Some(body.clone()),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    admin(
        &app,
        "PATCH",
        &format!("/api/v1/connectors/{id}"),
        Some(json!({"enabled": false})),
    )
    .await;
    let (s, _) = post(
        vec![("x-langfuse-signature", sign(WEBHOOK_SECRET, now, &body))],
        body.clone(),
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
    let (s, _) = send(
        &app,
        "POST",
        "/api/v1/connectors/0000/webhook",
        None,
        &[],
        Some(body),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn content_changed_upstream_and_unimportable_names_go_to_the_conflict_log_once() {
    let mut m = project();
    m.add("bad name", text(1, "x", &[]));
    m.add("labels", text(1, "y", &["prod/eu"]));
    let (url, mock) = langfuse(m).await;
    let app = engine();
    // A prompt pushed to vigily under the import's name is never written over.
    let (s, _) = admin(
        &app,
        "POST",
        "/api/v1/prompts",
        Some(json!({"name": "langfuse/team/summarise", "template": "Mine.", "labels": ["production"]})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let id = add(&app, "team", &url, json!({})).await;
    let r = sync(&app, &id).await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["counts"]["conflicts"], 3, "{r}");
    let (_, mine) = admin(
        &app,
        "GET",
        "/api/v1/prompts/langfuse%2Fteam%2Fsummarise",
        None,
    )
    .await;
    assert_eq!(
        (mine["template"].as_str(), mine["source"].as_str()),
        (Some("Mine."), Some("vigily"))
    );

    // Version 2's content changes under the same number; the label read notices.
    {
        let mut m = mock.lock().unwrap();
        m.prompts.get_mut("support/answer").unwrap()[1].prompt = json!("Rewritten {{question}}.");
        m.touch("support/answer");
    }
    for _ in 0..2 {
        let r = sync(&app, &id).await;
        assert_eq!(r["ok"], true, "{r}");
    }
    let c = log(&app, &id, "conflict").await;
    assert_eq!(c.len(), 4, "each conflict is logged once: {c:?}");
    assert!(c.iter().any(|e| e["prompt"] == "summarise"
        && e["message"].as_str().unwrap().contains("pushed to vigily")));
    assert!(c.iter().any(|e| e["prompt"] == "support/answer"
        && e["version"] == 2
        && e["message"]
            .as_str()
            .unwrap()
            .contains("changed at the source")));
    assert!(c
        .iter()
        .any(|e| e["prompt"] == "bad name"
            && e["message"].as_str().unwrap().contains("naming rules")));
    assert!(c
        .iter()
        .any(|e| e["message"].as_str().unwrap().contains("prod/eu")));
    // The stored version is kept.
    let (_, p) = admin(
        &app,
        "GET",
        "/api/v1/prompts/langfuse%2Fteam%2Fsupport%2Fanswer?version=2",
        None,
    )
    .await;
    assert_eq!(p["template"], "Answer {{question}} briefly.");
    let (_, st) = admin(
        &app,
        "GET",
        &format!("/api/v1/connectors/{id}/status"),
        None,
    )
    .await;
    assert_eq!(st["totals"]["conflicts"], 4);
}

#[tokio::test]
async fn resolved_templates_are_stored_when_asked_for() {
    let mut m = Mock {
        retry_after: "1",
        ..Default::default()
    };
    let mut v = text(
        1,
        "@@@langfusePrompt:name=base|label=production@@@ Answer {{question}}.",
        &["production"],
    );
    v.resolved = Some(json!("Be kind. Answer {{question}}."));
    m.add("composed", v);
    m.add("plain", text(1, "No references.", &[]));
    let (url, _mock) = langfuse(m).await;
    let app = engine();
    let id = add(
        &app,
        "team",
        &url,
        json!({"resolve": true, "prompts": ["comp*", "plain"]}),
    )
    .await;
    sync(&app, &id).await;
    let (_, p) = admin(
        &app,
        "GET",
        "/api/v1/prompts/langfuse%2Fteam%2Fcomposed",
        None,
    )
    .await;
    assert!(p["template"]
        .as_str()
        .unwrap()
        .starts_with("@@@langfusePrompt"));
    assert_eq!(p["resolved"], "Be kind. Answer {{question}}.");
    let (_, p) = admin(&app, "GET", "/api/v1/prompts/langfuse%2Fteam%2Fplain", None).await;
    assert!(
        p.get("resolved").is_none(),
        "equal to the raw template: {p}"
    );

    // The filter keeps other prompts out.
    let (_, c) = admin(
        &app,
        "PATCH",
        &format!("/api/v1/connectors/{id}"),
        Some(json!({"prompts": ["plain"]})),
    )
    .await;
    assert_eq!(c["settings"]["prompts"], json!(["plain"]));
}

#[tokio::test]
async fn private_hosts_are_refused_in_server_mode_unless_allowed() {
    let (url, mock) = langfuse(project()).await;
    let app = engine_with(Config::default());
    let id = add(&app, "team", &url, json!({})).await;
    let r = sync(&app, &id).await;
    assert_eq!(r["ok"], false);
    let e = r["error"].as_str().unwrap();
    assert!(
        e.contains("refused") && e.contains("127.0.0.1") && e.contains("[network]"),
        "{e}"
    );
    assert!(mock.lock().unwrap().seen.is_empty(), "nothing was sent");

    // The old name of the setting still works.
    let app = engine_with(Config {
        notifications: NotificationsConfig {
            allow_private_networks: true,
        },
        ..Config::default()
    });
    let id = add(&app, "team", &url, json!({})).await;
    assert_eq!(sync(&app, &id).await["ok"], true);
}

#[tokio::test]
async fn connectors_are_validated_scoped_and_removed_with_their_secrets() {
    let (url, _mock) = langfuse(project()).await;
    let app = engine();
    for (body, why) in [
        (
            json!({"name": "a b", "public_key": PUBLIC_KEY, "secrets": {"secret_key": {"value": "x"}}}),
            "name",
        ),
        (json!({"name": "a", "public_key": PUBLIC_KEY}), "secret_key"),
        (
            json!({"name": "a", "public_key": PUBLIC_KEY, "interval": 5, "secrets": {"secret_key": {"value": "x"}}}),
            "interval",
        ),
        (
            json!({"name": "a", "public_key": PUBLIC_KEY, "host": "ftp://x", "secrets": {"secret_key": {"value": "x"}}}),
            "http",
        ),
        (
            json!({"name": "a", "public_key": PUBLIC_KEY, "host": "https://u:p@x.example", "secrets": {"secret_key": {"value": "x"}}}),
            "password",
        ),
        (
            json!({"name": "a", "public_key": PUBLIC_KEY, "secrets": {"api_key": {"value": "x"}}}),
            "no secret",
        ),
    ] {
        let (s, e) = admin(&app, "POST", "/api/v1/connectors", Some(body)).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{why}");
        assert!(
            e["error"]["message"].as_str().unwrap().contains(why),
            "{why}: {e}"
        );
    }
    // Defaults: the EU cloud host, five minutes.
    let (s, c) = admin(
        &app,
        "POST",
        "/api/v1/connectors",
        Some(json!({"name": "eu", "public_key": PUBLIC_KEY,
                    "secrets": {"secret_key": {"env": "LANGFUSE_SECRET_KEY"}}})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{c}");
    assert_eq!(c["settings"]["host"], "https://cloud.langfuse.com");
    assert_eq!(c["settings"]["interval"], 300);
    assert_eq!(
        c["secrets"]["secret_key"]["source"],
        "env:LANGFUSE_SECRET_KEY"
    );
    assert_eq!(c["secrets"]["webhook_secret"]["source"], "none");
    assert_eq!(c["status"]["state"], "never");
    assert_eq!(c["folder"], "langfuse/eu");
    let id = add(&app, "team", &url, json!({})).await;
    let (_, c) = admin(&app, "GET", &format!("/api/v1/connectors/{id}"), None).await;
    assert_eq!(c["secrets"]["secret_key"]["source"], "stored");
    assert!(c["secrets"]["secret_key"]["hint"]
        .as_str()
        .unwrap()
        .starts_with('…'));
    assert_eq!(
        c["webhook_path"],
        format!("/api/v1/connectors/{id}/webhook")
    );
    let (s, _) = admin(&app, "POST", "/api/v1/connectors", Some(json!({"name": "TEAM", "public_key": PUBLIC_KEY, "secrets": {"secret_key": {"value": "x"}}}))).await;
    assert_eq!(s, StatusCode::CONFLICT, "names are unique, case ignored");
    let (s, e) = admin(
        &app,
        "PATCH",
        &format!("/api/v1/connectors/{id}"),
        Some(json!({"name": "other"})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(e["error"]["message"]
        .as_str()
        .unwrap()
        .contains("cannot change"));
    let (s, _) = admin(
        &app,
        "PATCH",
        &format!("/api/v1/connectors/{id}"),
        Some(json!({"secrets": {"secret_key": {"value": ""}}})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "the secret key is required");

    // Without a token: nothing but the webhook.
    let (s, _) = send(&app, "GET", "/api/v1/connectors", None, &[], None).await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = send(
        &app,
        "POST",
        &format!("/api/v1/connectors/{id}/sync"),
        None,
        &[],
        None,
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (_, info) = admin(&app, "GET", "/api/v1/info", None).await;
    assert!(info["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!("connectors")));

    // Removing keeps the prompts unless asked; a new connector of the same name adopts them.
    sync(&app, &id).await;
    let (s, d) = admin(&app, "DELETE", &format!("/api/v1/connectors/{id}"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(d, json!({"deleted": true, "prompts_deleted": 0}));
    let (_, sec) = admin(&app, "GET", "/api/v1/secrets", None).await;
    assert!(
        !sec.to_string().contains(&format!("connector.{id}.")),
        "{sec}"
    );
    let (_, p) = admin(&app, "GET", "/api/v1/prompts?source=langfuse", None).await;
    assert_eq!(p["prompts"].as_array().unwrap().len(), 5);
    let id2 = add(&app, "team", &url, json!({})).await;
    let r = sync(&app, &id2).await;
    assert_eq!(
        (r["ok"].as_bool(), r["counts"]["conflicts"].as_u64()),
        (Some(true), Some(0)),
        "{r}"
    );
    let (_, d) = admin(
        &app,
        "DELETE",
        &format!("/api/v1/connectors/{id2}?prompts=delete"),
        None,
    )
    .await;
    assert_eq!(d["prompts_deleted"], 5);
    let (_, p) = admin(&app, "GET", "/api/v1/prompts?source=langfuse", None).await;
    assert!(p["prompts"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn enabled_connectors_sync_in_the_background() {
    let (url, _mock) = langfuse(project()).await;
    let app = engine();
    vigily_server::connectors::start(app.state.clone());
    let id = add(&app, "team", &url, json!({})).await;
    let off = add(&app, "off", &url, json!({"enabled": false})).await;
    until(|| async {
        let (_, st) = admin(
            &app,
            "GET",
            &format!("/api/v1/connectors/{id}/status"),
            None,
        )
        .await;
        st["last_sync"]["trigger"] == "poll" && st["state"] == "ok"
    })
    .await;
    let (_, st) = admin(
        &app,
        "GET",
        &format!("/api/v1/connectors/{off}/status"),
        None,
    )
    .await;
    assert_eq!(st["state"], "disabled");
    assert!(st.get("last_sync").is_none());
    let (s, _) = admin(
        &app,
        "POST",
        &format!("/api/v1/connectors/{off}/sync"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT);
}

// ---------------------------------------------------------------------------------------------
// Trace and score imports

const HOUR: i64 = 3_600_000_000;

/// Generations of the project's prompts over the last hours, and their scores; `now` is the
/// engine's clock. Around them: a span (not a generation), a generation without a prompt, one
/// older than the backfill, and a failed one.
fn traffic(m: &mut Mock, now: i64) {
    let ok = |s: &str| json!(s);
    m.observations = vec![
        generation(
            "g1",
            "t1",
            Some(("support/answer", 2)),
            now - 5 * HOUR,
            ok("Answer A"),
        ),
        generation(
            "g2",
            "t1",
            Some(("support/answer", 2)),
            now - 5 * HOUR + 1_000_000,
            ok("Answer B"),
        ),
        generation(
            "g3",
            "t2",
            Some(("support/answer", 2)),
            now - 4 * HOUR,
            ok("Answer C"),
        ),
        generation(
            "g4",
            "t3",
            Some(("support/answer", 2)),
            now - 3 * HOUR,
            ok("Answer D"),
        ),
        generation(
            "g5",
            "t4",
            Some(("triage", 1)),
            now - 2 * HOUR,
            ok("billing"),
        ),
        // Within the five minutes every window reads again.
        generation(
            "g6",
            "t5",
            Some(("support/answer", 3)),
            now - 60_000_000,
            ok("Answer E"),
        ),
        generation("n1", "t6", None, now - 2 * HOUR, ok("Answer F")),
        generation(
            "old",
            "t7",
            Some(("support/answer", 1)),
            now - 40 * 24 * HOUR,
            ok("Answer G"),
        ),
    ];
    let mut failed = generation(
        "e1",
        "t8",
        Some(("support/answer", 2)),
        now - HOUR,
        Value::Null,
    );
    failed["level"] = json!("ERROR");
    failed["statusMessage"] = json!("TimeoutError: the provider did not answer");
    // Without timestamps beyond the start: the `metrics` fields are the fallback.
    for k in ["endTime", "completionStartTime"] {
        failed.as_object_mut().unwrap().remove(k);
    }
    m.observations.push(failed);
    let mut span = generation("s1", "t1", None, now - 5 * HOUR, ok("x"));
    span["type"] = json!("SPAN");
    m.observations.push(span);
    let mut on_span = lf_score(
        "sc6",
        "t3",
        "helpfulness",
        json!(0.4),
        "NUMERIC",
        now - 3 * HOUR,
    );
    on_span["observationId"] = json!("g4");
    m.scores = vec![
        lf_score(
            "sc1",
            "t1",
            "helpfulness",
            json!(0.9),
            "NUMERIC",
            now - 4 * HOUR,
        ),
        lf_score("sc2", "t1", "thumbs", json!(1), "BOOLEAN", now - 4 * HOUR),
        lf_score(
            "sc3",
            "t2",
            "topic",
            json!("billing"),
            "CATEGORICAL",
            now - 4 * HOUR,
        ),
        lf_score(
            "sc4",
            "t3",
            "topic",
            json!("the customer was upset"),
            "CATEGORICAL",
            now - 3 * HOUR,
        ),
        // Its trace was not imported (no prompt).
        lf_score(
            "sc5",
            "t6",
            "helpfulness",
            json!(0.1),
            "NUMERIC",
            now - 2 * HOUR,
        ),
        on_span,
    ];
    m.rows_per_page = 2;
}

/// Syncs until the import is no longer pending; answers the number of syncs.
async fn sync_until_imported(app: &App, id: &str) -> usize {
    for n in 1..=12 {
        let r = sync(app, id).await;
        assert_eq!(r["ok"], true, "{r}");
        let (_, c) = admin(app, "GET", &format!("/api/v1/connectors/{id}"), None).await;
        if c["status"]["imports"]["pending"] != true {
            return n;
        }
    }
    panic!("the import did not finish in 12 syncs");
}

async fn trace(app: &App, id: &str) -> Value {
    let (s, v) = admin(app, "GET", &format!("/api/v1/traces/{id}"), None).await;
    assert_eq!(s, StatusCode::OK, "{id}: {v}");
    v
}

#[tokio::test]
async fn traces_and_scores_import_within_the_request_budget_and_once() {
    let mut m = project();
    let now = vigily_core::now_micros();
    traffic(&mut m, now);
    m.empty_at = Some(4);
    m.throttle = 1;
    let (url, mock) = langfuse(m).await;
    let app = engine();
    let id = add(
        &app,
        "team",
        &url,
        json!({"import": {"traces": true, "scores": true}, "max_requests_per_minute": 3}),
    )
    .await;

    // The first sync spends its three rate-limited requests on generations and stops there.
    let r = sync(&app, &id).await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["counts"]["versions"], 7);
    // Newest first, two a page: two generations, then one (the other has no prompt), then an
    // empty page that still carries a cursor.
    assert_eq!(r["counts"]["spans"], 3, "{r}");
    let (_, c) = admin(&app, "GET", &format!("/api/v1/connectors/{id}"), None).await;
    assert_eq!(c["status"]["imports"]["pending"], true, "{c}");
    assert!(c["status"]["imports"]["traces_until"].is_null());
    assert_eq!(c["settings"]["import"]["traces"], true);
    assert_eq!(c["settings"]["max_requests_per_minute"], 3);
    let paused = log(&app, &id, "import").await;
    assert!(paused[0]["message"]
        .as_str()
        .unwrap()
        .contains("budget of 3 requests"));

    let more = sync_until_imported(&app, &id).await;
    assert_eq!(
        more, 2,
        "generations in two syncs, scores in the second and third"
    );
    let (_, c) = admin(&app, "GET", &format!("/api/v1/connectors/{id}"), None).await;
    let totals = &c["status"]["totals"];
    assert_eq!(totals["spans"], 7, "{c}");
    assert_eq!(totals["traces"], 6);
    assert_eq!(totals["scores"], 5);
    assert!(c["status"]["imports"]["scores_until"].is_i64());

    // Traces: imported, linked to the imported prompt versions, metadata only.
    let (_, list) = admin(&app, "GET", "/api/v1/traces", None).await;
    let ids: Vec<&str> = list["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["lf_t5", "lf_t8", "lf_t4", "lf_t3", "lf_t2", "lf_t1"]);
    assert!(list["rows"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["source"] == "langfuse"));
    let t1 = trace(&app, "lf_t1").await;
    assert_eq!(t1["spans"].as_array().unwrap().len(), 2);
    assert_eq!(
        t1["trace"]["prompts"],
        json!([{"name": "langfuse/team/support/answer", "version": 2}])
    );
    let g1 = &t1["spans"][0];
    assert_eq!(g1["span_id"], "lf_g1");
    assert_eq!(g1["kind"], "llm");
    assert_eq!(g1["model"], "example-model");
    assert_eq!(g1["usage"]["output_tokens"], 24);
    assert_eq!(
        g1["end_time"].as_i64().unwrap() - g1["start_time"].as_i64().unwrap(),
        800_000
    );
    assert!(g1["input"].is_null() && g1["output"].is_null(), "{g1}");
    assert_eq!(g1["descriptors"], json!({"output_tokens": 24}));
    assert_eq!(g1["attributes"]["langfuse.cost"], 0.0012);
    assert_eq!(g1["attributes"]["gen_ai.request.temperature"], 0.2);
    assert_eq!(g1["attributes"]["langfuse.metadata.tenant"], "example");
    // From the timestamps, which win over the `metrics` fields.
    assert_eq!(g1["attributes"]["langfuse.time_to_first_token_ms"], 300.0);
    let names: Vec<&str> = t1["scores"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["helpfulness", "thumbs"]);
    assert_eq!(t1["scores"][1]["data_type"], "boolean");
    assert_eq!(t1["scores"][1]["value"], 1.0);
    assert_eq!(t1["scores"][0]["source"], "langfuse");
    assert_eq!(t1["scores"][0]["id"], "lf_sc1");
    assert!(t1["scores"][0].get("comment").is_none());
    let t3 = trace(&app, "lf_t3").await;
    let on_span = t3["scores"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "helpfulness")
        .unwrap();
    assert_eq!(on_span["span_id"], "lf_g4");
    assert_eq!(on_span["prompt"]["version"], 2);
    let t8 = trace(&app, "lf_t8").await;
    assert_eq!(t8["trace"]["status"], "error");
    assert_eq!(
        t8["spans"][0]["error"],
        "TimeoutError: the provider did not answer"
    );
    // Seconds assumed: 0.9 s of latency, 0.2 s to the first token.
    let e1 = &t8["spans"][0];
    assert_eq!(
        e1["end_time"].as_i64().unwrap() - e1["start_time"].as_i64().unwrap(),
        900_000
    );
    assert_eq!(e1["attributes"]["langfuse.time_to_first_token_ms"], 200.0);
    // A generation without a prompt and one older than the backfill are not imported.
    for missing in ["lf_t6", "lf_t7"] {
        let (s, _) = admin(&app, "GET", &format!("/api/v1/traces/{missing}"), None).await;
        assert_eq!(s, StatusCode::NOT_FOUND);
    }
    // Production evidence of the imported prompt version.
    let (_, outs) = admin(
        &app,
        "GET",
        "/api/v1/prompts/langfuse%2Fteam%2Fsupport%2Fanswer/outputs",
        None,
    )
    .await;
    let v2 = outs["versions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["version"] == 2)
        .unwrap();
    assert_eq!(v2["outputs"], 5);
    assert_eq!(v2["scores"]["helpfulness"]["n"], 2);

    // Payloads were never asked for; one throttled request was waited out.
    let seen = mock.lock().unwrap().seen.clone();
    let obs: Vec<&String> = seen
        .iter()
        .filter(|s| s.starts_with("observations"))
        .collect();
    assert!(!obs.is_empty());
    assert!(
        obs.iter()
            .all(|s| s.contains("GENERATION") && !s.contains(",io") && s.contains("metrics")),
        "{obs:?}"
    );
    assert!(seen.iter().any(|s| s.starts_with("scores v3")));

    // Syncing again reads the last five minutes again and stores nothing twice.
    let r = sync(&app, &id).await;
    assert!(r["counts"]["spans"].is_null(), "{r}");
    let t5 = trace(&app, "lf_t5").await;
    assert_eq!(t5["spans"].as_array().unwrap().len(), 1);
    let (_, c) = admin(&app, "GET", &format!("/api/v1/connectors/{id}"), None).await;
    assert_eq!(c["status"]["totals"]["spans"], 7);
    let t1 = trace(&app, "lf_t1").await;
    assert_eq!(t1["scores"].as_array().unwrap().len(), 2);

    // Removing the connector removes its import position too.
    let (s, _) = admin(&app, "DELETE", &format!("/api/v1/connectors/{id}"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(app
        .state
        .records
        .get(&format!("connector-import/{id}"))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn imported_payloads_follow_the_engine_payload_policy() {
    let mut m = project();
    let now = vigily_core::now_micros();
    m.observations = vec![generation(
        "g1",
        "t1",
        Some(("support/answer", 2)),
        now - HOUR,
        json!("I'm sorry, but I can't help with that."),
    )];
    m.scores = vec![
        lf_score(
            "sc1",
            "t1",
            "topic",
            json!("billing"),
            "CATEGORICAL",
            now - HOUR,
        ),
        lf_score(
            "sc2",
            "t1",
            "feedback",
            json!("the customer was upset"),
            "CATEGORICAL",
            now - HOUR,
        ),
    ];
    let (url, mock) = langfuse(m).await;
    let app = engine_with(Config {
        network: NetworkConfig {
            allow_private_networks: true,
        },
        tracing: vigily_core::traces::TracingConfig {
            payloads: vigily_core::traces::PayloadMode::Metadata,
            ..Default::default()
        },
        ..Config::default()
    });
    let id = add(
        &app,
        "team",
        &url,
        json!({"import": {"traces": true, "scores": true, "payloads": true}}),
    )
    .await;
    sync_until_imported(&app, &id).await;
    // Inputs and outputs were asked for, and the metadata policy kept none of them; the
    // descriptors were computed from the output first.
    let seen = mock.lock().unwrap().seen.clone();
    assert!(seen
        .iter()
        .any(|s| s.starts_with("observations v2") && s.contains(",io")));
    let t1 = trace(&app, "lf_t1").await;
    let g1 = &t1["spans"][0];
    assert!(g1["input"].is_null() && g1["output"].is_null(), "{g1}");
    assert_eq!(g1["payloads"], "metadata");
    assert_eq!(g1["descriptors"]["refusal"], 1);
    assert_eq!(g1["descriptors"]["tool_mix"], "none");
    assert_eq!(g1["attributes"]["langfuse.cost"], 0.0012);
    assert!(g1["attributes"].get("langfuse.metadata.tenant").is_none());
    // Categories pass in metadata mode only when they look like identifiers.
    let scores = t1["scores"].as_array().unwrap();
    let cat = |n: &str| scores.iter().find(|s| s["name"] == n).unwrap().clone();
    assert_eq!(cat("topic")["category"], "billing");
    assert!(cat("feedback").get("category").is_none());
}

#[tokio::test]
async fn older_self_hosted_versions_are_read_through_their_endpoints() {
    let mut m = project();
    let now = vigily_core::now_micros();
    traffic(&mut m, now);
    m.legacy = true;
    let (url, mock) = langfuse(m).await;
    let app = engine();
    let id = add(
        &app,
        "team",
        &url,
        json!({"import": {"traces": true, "scores": true}, "max_requests_per_minute": 1000}),
    )
    .await;
    sync_until_imported(&app, &id).await;
    let (_, c) = admin(&app, "GET", &format!("/api/v1/connectors/{id}"), None).await;
    assert_eq!(c["status"]["totals"]["spans"], 7, "{c}");
    assert_eq!(c["status"]["totals"]["scores"], 5);
    let seen = mock.lock().unwrap().seen.clone();
    assert!(seen.iter().any(|s| s.starts_with("observations v1")));
    assert!(seen.iter().any(|s| s.starts_with("scores v2")));
    let entries = log(&app, &id, "import").await;
    assert!(entries.iter().any(|e| e["message"]
        .as_str()
        .unwrap()
        .contains("no v2 observations")));
}

#[tokio::test]
async fn import_settings_are_validated_and_patched_field_by_field() {
    let (url, _) = langfuse(project()).await;
    let app = engine();
    let base = |extra: Value| {
        let mut b = json!({"name": "team", "host": url, "public_key": PUBLIC_KEY,
                           "secrets": {"secret_key": {"value": SECRET_KEY}}});
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    };
    let (s, e) = admin(
        &app,
        "POST",
        "/api/v1/connectors",
        Some(base(json!({"import": {"scores": true}}))),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        e["error"]["message"]
            .as_str()
            .unwrap()
            .contains("needs import.traces"),
        "{e}"
    );
    let (s, _) = admin(
        &app,
        "POST",
        "/api/v1/connectors",
        Some(base(json!({"max_requests_per_minute": 0}))),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let id = add(&app, "team", &url, json!({})).await;
    let (_, c) = admin(&app, "GET", &format!("/api/v1/connectors/{id}"), None).await;
    assert_eq!(
        c["settings"]["import"],
        json!({"prompts": true, "traces": false, "scores": false, "payloads": false})
    );
    assert_eq!(c["settings"]["max_requests_per_minute"], 20);
    let (s, c) = admin(
        &app,
        "PATCH",
        &format!("/api/v1/connectors/{id}"),
        Some(json!({"import": {"traces": true, "project": "support-bot"}})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{c}");
    assert_eq!(
        c["settings"]["import"],
        json!({"prompts": true, "traces": true, "scores": false, "payloads": false,
               "project": "support-bot"})
    );
    let (s, c) = admin(
        &app,
        "PATCH",
        &format!("/api/v1/connectors/{id}"),
        Some(json!({"import": {"scores": true, "project": ""}, "max_requests_per_minute": 100})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{c}");
    assert_eq!(c["settings"]["import"]["scores"], true);
    assert!(c["settings"]["import"].get("project").is_none());
    assert_eq!(c["settings"]["max_requests_per_minute"], 100);
    let (s, _) = admin(
        &app,
        "PATCH",
        &format!("/api/v1/connectors/{id}"),
        Some(json!({"import": {"traces": false}})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}
