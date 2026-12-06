//! Langfuse connectors against a mock of Langfuse's public API in this process. The mock answers
//! the prompt endpoints with the shapes of Langfuse's OpenAPI specification (`GET
//! /api/public/v2/prompts`, `GET /api/public/v2/prompts/{name}`), checks HTTP Basic
//! authentication, and can throttle (429 with `Retry-After`) or fail. Every key, secret and prompt
//! here is synthetic.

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

/// Starts the mock; answers its base URL and state.
async fn langfuse(m: Mock) -> (String, Shared) {
    let shared: Shared = Arc::new(Mutex::new(m));
    let app = Router::new()
        .route("/api/public/v2/prompts", get(list))
        .route("/api/public/v2/prompts/{name}", get(one))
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

    // The same event again (a replay within the window) starts nothing.
    let seen = mock.lock().unwrap().seen.len();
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
