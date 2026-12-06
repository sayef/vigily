//! The semantic prompt check over HTTP, against a mock of an OpenAI-compatible embeddings
//! endpoint in this process. The mock answers deterministic vectors (words hashed into a bag of
//! words), records what it was sent, and can fail. Nothing here calls a real provider; every key
//! is synthetic.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use vigily_core::{MemoryRecords, MemoryStore};
use vigily_server::auth::AuthMode;
use vigily_server::config::{Config, NetworkConfig};
use vigily_server::embeddings::EmbeddingOptions;
use vigily_server::secrets::{KeySource, SecretKeys};
use vigily_server::{router, AppState, EngineOptions};

const ADMIN: &str = "admin-token-for-tests-only-0011";
const API_KEY: &str = "test-embeddings-key-not-real-0000";
const SYSTEM: &str = "You are a support assistant for {{product}}. Answer the customer's question \
                      in a friendly, concise tone.\n\nIf you do not know the answer, say so and \
                      suggest contacting the support team.";

// ---------------------------------------------------------------------------------------------
// The embeddings mock

#[derive(Default)]
struct Mock {
    /// Texts embedded, in order.
    texts: Vec<String>,
    requests: usize,
    /// The Authorization header of the last request.
    auth: Option<String>,
    /// Every request answers this status instead.
    fail: Option<u16>,
}

type Shared = Arc<Mutex<Mock>>;

/// FNV-1a, so vectors are the same in every build.
fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

/// A bag of words in 256 dimensions; words are lower-cased and cut to five letters, so
/// "summary" and "summarise" meet.
fn vector(text: &str) -> Vec<f64> {
    let mut v = vec![0.0; 256];
    for w in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2)
    {
        let w: String = w.to_lowercase().chars().take(5).collect();
        v[(fnv(&w) % 256) as usize] += 1.0;
    }
    v[255] += 0.05;
    v
}

async fn embeddings(
    State(m): State<Shared>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let mut m = m.lock().unwrap();
    m.requests += 1;
    m.auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if let Some(code) = m.fail {
        let status = StatusCode::from_u16(code).unwrap();
        return (
            status,
            Json(json!({"error": {"message": "synthetic failure"}})),
        )
            .into_response();
    }
    assert_eq!(body["model"], "example-embed");
    let input: Vec<String> = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap().to_string())
        .collect();
    m.texts.extend(input.iter().cloned());
    // In reverse order, with their index, as a provider may answer.
    let data: Vec<Value> = input
        .iter()
        .enumerate()
        .rev()
        .map(|(i, t)| json!({"object": "embedding", "index": i, "embedding": vector(t)}))
        .collect();
    Json(json!({"object": "list", "data": data, "model": "example-embed"})).into_response()
}

async fn mock() -> (String, Shared) {
    let shared: Shared = Arc::new(Mutex::new(Mock::default()));
    let app = Router::new()
        .route("/v1/embeddings", post(embeddings))
        .with_state(shared.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, shared)
}

// ---------------------------------------------------------------------------------------------
// The engine

fn app(allow_private: bool) -> axum::Router {
    let state = AppState::with_options(
        Arc::new(MemoryStore::new()),
        Arc::new(MemoryRecords::new()),
        Config {
            network: NetworkConfig {
                allow_private_networks: allow_private,
            },
            ..Config::default()
        },
        EngineOptions {
            auth: AuthMode::Server {
                admin_token: ADMIN.into(),
            },
            secrets: SecretKeys {
                current: Some("test-key-0123456789abcdef".into()),
                previous: None,
                source: KeySource::Env,
            },
            embeddings: EmbeddingOptions {
                attempts: 2,
                base_delay: Duration::from_millis(10),
                max_delay: Duration::from_millis(20),
                timeout: Duration::from_secs(5),
                ..EmbeddingOptions::default()
            },
            ..Default::default()
        },
    );
    router(state)
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let b = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {ADMIN}"));
    let req = match body {
        Some(v) => b
            .header("content-type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into())),
    )
}

async fn push(app: &axum::Router, name: &str, system: &str, labels: &[&str]) -> u64 {
    let (st, v) = send(
        app,
        "POST",
        "/api/v1/prompts",
        Some(json!({
            "name": name,
            "template": [{"role": "system", "content": system}, {"role": "user", "content": "{{question}}"}],
            "model": "example-model",
            "labels": labels,
        })),
    )
    .await;
    assert!(st.is_success(), "{v}");
    v["version"].as_u64().unwrap()
}

/// Turns the provider on (with `extra` merged into the settings).
async fn configure(app: &axum::Router, url: &str, extra: Value) {
    let (_, current) = send(app, "GET", "/api/v1/prompts/settings", None).await;
    let mut s = current.clone();
    s["embeddings"] =
        json!({"provider": "openai-compatible", "url": url, "model": "example-embed"});
    for (k, v) in extra.as_object().unwrap() {
        s[k] = v.clone();
    }
    let (st, v) = send(app, "PUT", "/api/v1/prompts/settings", Some(s)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
}

async fn diff(app: &axum::Router, name: &str, from: u32, to: u32) -> Value {
    let (st, v) = send(
        app,
        "GET",
        &format!(
            "/api/v1/prompts/{}/diff?from={from}&to={to}",
            name.replace('/', "%2F")
        ),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    v
}

fn semantic(d: &Value) -> Option<&Value> {
    d["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "semantic")
}

#[tokio::test]
async fn the_semantic_check_is_off_by_default_and_sends_nothing() {
    let (_url, m) = mock().await;
    let app = app(true);
    push(&app, "support/answer", SYSTEM, &["production"]).await;
    push(&app, "support/answer", "Write a poem about the sea.", &[]).await;
    let d = diff(&app, "support/answer", 1, 2).await;
    assert!(semantic(&d).is_none(), "{d}");
    let (st, s) = send(&app, "GET", "/api/v1/prompts/settings/embeddings", None).await;
    assert_eq!(st, StatusCode::OK, "{s}");
    assert_eq!(s["provider"], "none");
    assert_eq!(s["enabled"], false);
    assert_eq!(s["api_key"]["source"], "none");
    let (_, settings) = send(&app, "GET", "/api/v1/prompts/settings", None).await;
    assert_eq!(settings["embeddings"]["provider"], "none");
    let (st, v) = send(
        &app,
        "POST",
        "/api/v1/prompts/settings/embeddings/calibrate",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(
        m.lock().unwrap().requests,
        0,
        "no prompt text left the engine"
    );
}

#[tokio::test]
async fn a_configured_provider_adds_a_calibrated_semantic_level() {
    let (url, m) = mock().await;
    let app = app(true);
    let (st, v) = send(
        &app,
        "PUT",
        "/api/v1/secrets/embeddings.api_key",
        Some(json!({"value": API_KEY})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    configure(&app, &url, json!({})).await;

    push(&app, "support/answer", SYSTEM, &["production"]).await;
    // A paraphrase of the second paragraph only.
    let paraphrased = SYSTEM.replace(
        "If you do not know the answer, say so and suggest contacting the support team.",
        "When you do not know the answer, say so and suggest contacting the support team instead.",
    );
    push(&app, "support/answer", &paraphrased, &[]).await;
    {
        let m = m.lock().unwrap();
        assert_eq!(
            m.auth.as_deref(),
            Some(format!("Bearer {API_KEY}").as_str())
        );
        // The calibration set (80 texts) and the two changed paragraphs.
        assert_eq!(m.texts.len(), 82, "{:?}", &m.texts[80..]);
        assert!(
            m.texts.iter().all(|t| !t.contains("{{product}}")),
            "variables are blanked before embedding"
        );
    }
    let (_, st) = send(&app, "GET", "/api/v1/prompts/settings/embeddings", None).await;
    assert_eq!(st["enabled"], true);
    assert_eq!(st["api_key"]["source"], "stored");
    assert!(
        !st.to_string().contains(API_KEY),
        "the key never comes back"
    );
    let cal = &st["calibration"];
    assert_eq!(cal["pairs"], 40);
    assert_eq!(cal["set"], "calibration/1");
    assert!(
        cal["paraphrase"]["p50"].as_f64().unwrap() < cal["different"]["p50"].as_f64().unwrap(),
        "{cal}"
    );
    assert_eq!(st["thresholds_from"], "calibration", "{st}");
    assert_eq!(st["cached_vectors"], 82);

    let d = diff(&app, "support/answer", 1, 2).await;
    let s = semantic(&d).expect("a semantic check").clone();
    assert_eq!(s["model"], "example-embed");
    assert_eq!(s["calibrated"], true);
    assert_eq!(s["chunks_from"], 3);
    assert_eq!(s["unmatched"], 0);
    assert_eq!(s["chunks"][0]["to"], "system ¶2");
    let level = s["level"].as_str().unwrap();
    assert!(
        ["cosmetic", "minor", "moderate"].contains(&level),
        "a paraphrase of one paragraph: {s}"
    );
    // A different instruction in the whole system message.
    push(
        &app,
        "support/answer",
        "Compose limericks regarding oceans whenever possible.",
        &[],
    )
    .await;
    let d = diff(&app, "support/answer", 2, 3).await;
    let s = semantic(&d).expect("a semantic check");
    assert_eq!(s["level"], "major", "{s}");
    assert!(d["explanation"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l.as_str().unwrap().starts_with("Meaning moved")));

    // Every vector is cached now: diffs and label moves cost nothing.
    let before = m.lock().unwrap().requests;
    diff(&app, "support/answer", 1, 3).await;
    let (st, v) = send(
        &app,
        "PUT",
        "/api/v1/prompts/support%2Fanswer/labels/production",
        Some(json!({"version": 3})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (st, v) = send(
        &app,
        "PUT",
        "/api/v1/prompts/support%2Fanswer/labels/production",
        Some(json!({"version": 1})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(m.lock().unwrap().requests, before, "the cache answers");

    // A prompt opted out keeps its text in the engine.
    let (_, mut settings) = send(&app, "GET", "/api/v1/prompts/settings", None).await;
    settings["prompts"] = json!({"secret/prompt": {"semantic": false}});
    let (st, v) = send(&app, "PUT", "/api/v1/prompts/settings", Some(settings)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let texts = m.lock().unwrap().texts.len();
    push(
        &app,
        "secret/prompt",
        "Confidential instructions, version one.",
        &[],
    )
    .await;
    push(
        &app,
        "secret/prompt",
        "Confidential instructions, version two.",
        &[],
    )
    .await;
    let d = diff(&app, "secret/prompt", 1, 2).await;
    assert!(semantic(&d).is_none());
    assert_eq!(m.lock().unwrap().texts.len(), texts);
    assert!(!m
        .lock()
        .unwrap()
        .texts
        .iter()
        .any(|t| t.contains("Confidential")));

    // Turning the provider off removes the check from verdicts on their next read.
    let (_, mut settings) = send(&app, "GET", "/api/v1/prompts/settings", None).await;
    settings["embeddings"] = json!({"provider": "none"});
    let (st, v) = send(&app, "PUT", "/api/v1/prompts/settings", Some(settings)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert!(semantic(&diff(&app, "support/answer", 2, 3).await).is_none());
}

#[tokio::test]
async fn thresholds_in_the_settings_replace_the_calibration() {
    let (url, m) = mock().await;
    let app = app(true);
    configure(
        &app,
        &url,
        json!({"embeddings": {"provider": "openai-compatible", "url": url, "model": "example-embed",
                              "thresholds": {"minor": 0.01, "moderate": 0.05, "major": 0.5}}}),
    )
    .await;
    push(&app, "a", SYSTEM, &[]).await;
    push(&app, "a", &SYSTEM.replace("friendly", "warm"), &[]).await;
    let d = diff(&app, "a", 1, 2).await;
    let s = semantic(&d).unwrap();
    assert_eq!(s["thresholds_from"], "settings");
    assert_eq!(s["calibrated"], false);
    // The mean is minor; the one paragraph that moved raises it to moderate.
    assert_eq!(s["level"], "moderate", "one paragraph moved: {s}");
    assert!(s["mean_distance"].as_f64().unwrap() < 0.05, "{s}");
    {
        let m = m.lock().unwrap();
        assert_eq!(m.texts.len(), 2, "no calibration, two paragraphs");
        assert_eq!(m.auth, None, "no key stored, no Authorization header");
    }
    // A level the settings change is judged again.
    let (_, mut settings) = send(&app, "GET", "/api/v1/prompts/settings", None).await;
    settings["embeddings"]["thresholds"] = json!({"minor": 0.5, "moderate": 0.8, "major": 0.9});
    let (st, v) = send(&app, "PUT", "/api/v1/prompts/settings", Some(settings)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let s = semantic(&diff(&app, "a", 1, 2).await).unwrap().clone();
    assert_eq!(s["level"], "cosmetic", "{s}");
    assert_eq!(m.lock().unwrap().texts.len(), 2);
}

#[tokio::test]
async fn a_failing_or_private_provider_never_fails_a_push() {
    // Server mode without [network] allow_private_networks: the mock's address is refused.
    let (url, m) = mock().await;
    let guarded = app(false);
    configure(&guarded, &url, json!({})).await;
    push(&guarded, "a", SYSTEM, &[]).await;
    push(&guarded, "a", "Write a poem about the sea.", &[]).await;
    assert!(semantic(&diff(&guarded, "a", 1, 2).await).is_none());
    let (st, v) = send(
        &guarded,
        "POST",
        "/api/v1/prompts/settings/embeddings/calibrate",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY, "{v}");
    assert!(v.to_string().contains("allow_private_networks"), "{v}");
    assert_eq!(m.lock().unwrap().requests, 0);

    // Allowed, but the provider fails: the verdict has no semantic check, and the error names
    // the key without holding it.
    let (url, m) = mock().await;
    m.lock().unwrap().fail = Some(401);
    let app = app(true);
    configure(&app, &url, json!({})).await;
    push(&app, "a", SYSTEM, &[]).await;
    push(&app, "a", "Write a poem about the sea.", &[]).await;
    assert!(semantic(&diff(&app, "a", 1, 2).await).is_none());
    let (st, v) = send(
        &app,
        "POST",
        "/api/v1/prompts/settings/embeddings/calibrate",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY, "{v}");
    assert!(v.to_string().contains("embeddings.api_key"), "{v}");
    // A 500 is retried, then reported with the provider's message.
    m.lock().unwrap().fail = Some(500);
    let before = m.lock().unwrap().requests;
    let (st, v) = send(
        &app,
        "POST",
        "/api/v1/prompts/settings/embeddings/calibrate",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY, "{v}");
    assert!(v.to_string().contains("synthetic failure"), "{v}");
    assert_eq!(m.lock().unwrap().requests, before + 2, "two attempts");
    // Recovered: calibrating answers the calibration.
    m.lock().unwrap().fail = None;
    let (st, v) = send(
        &app,
        "POST",
        "/api/v1/prompts/settings/embeddings/calibrate",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["pairs"], 40);
    let (_, audit) = send(&app, "GET", "/api/v1/audit", None).await;
    assert!(
        audit.to_string().contains("prompts.embeddings.calibrated"),
        "{audit}"
    );
}

#[tokio::test]
async fn settings_check_the_provider() {
    let app = app(true);
    let (_, base) = send(&app, "GET", "/api/v1/prompts/settings", None).await;
    for (embeddings, says) in [
        (
            json!({"provider": "openai-compatible"}),
            "needs a url and a model",
        ),
        (
            json!({"provider": "openai-compatible", "url": "https://user:pw@api.example.com", "model": "m"}),
            "no credentials",
        ),
        (
            json!({"provider": "openai-compatible", "url": "ftp://api.example.com", "model": "m"}),
            "http or https",
        ),
        (
            json!({"provider": "openai-compatible", "url": "https://api.example.com", "model": "m",
                   "thresholds": {"minor": 0.3, "moderate": 0.2, "major": 0.5}}),
            "minor < moderate < major",
        ),
        (json!({"provider": "elsewhere"}), "embeddings"),
    ] {
        let mut s = base.clone();
        s["embeddings"] = embeddings;
        let (st, v) = send(&app, "PUT", "/api/v1/prompts/settings", Some(s)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
        assert!(v.to_string().contains(says), "{v} should say {says}");
    }
}

/// Against a real local embeddings server, when one is given: `VIGILY_TEST_EMBEDDINGS_URL` (and
/// `VIGILY_TEST_EMBEDDINGS_MODEL`, optionally `VIGILY_TEST_EMBEDDINGS_KEY`). Ignored by default;
/// run it with `cargo test -p vigily-server --test prompt_semantic -- --ignored`.
#[tokio::test]
#[ignore = "needs VIGILY_TEST_EMBEDDINGS_URL"]
async fn a_local_openai_compatible_server_calibrates() {
    let Ok(url) = std::env::var("VIGILY_TEST_EMBEDDINGS_URL") else {
        return;
    };
    let model = std::env::var("VIGILY_TEST_EMBEDDINGS_MODEL").unwrap_or_default();
    let key = std::env::var("VIGILY_TEST_EMBEDDINGS_KEY").ok();
    let e = vigily_server::embeddings::HttpEmbedder::new(
        &url,
        &model,
        key,
        false,
        EmbeddingOptions::default(),
    )
    .await
    .unwrap();
    let rs = MemoryRecords::new();
    let digest = vigily_core::semantic::model_digest(&url, &model);
    let c = vigily_core::semantic::calibrate(&rs, &e, &model, &digest)
        .await
        .unwrap();
    assert!(c.paraphrase.p50 < c.different.p50, "{c:?}");
}
