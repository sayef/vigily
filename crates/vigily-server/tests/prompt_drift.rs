//! Static prompt drift over HTTP: verdicts on push and label moves, the alerts they send and their
//! dedupe across label moves back and forth, the diff, the verdict list, calibration and the
//! settings with their version check.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use vigily_core::{MemoryRecords, MemoryStore};
use vigily_server::auth::AuthMode;
use vigily_server::config::Config;
use vigily_server::{router, AppState, EngineOptions};

const ADMIN: &str = "admin-token-for-tests-only-0003";
const SYSTEM: &str = "You are a support assistant for {{product}}. Answer the customer's question \
                      in a friendly, concise tone. If you do not know the answer, say so and \
                      suggest contacting the support team.";

fn app() -> axum::Router {
    let state = AppState::with_options(
        Arc::new(MemoryStore::new()),
        Arc::new(MemoryRecords::new()),
        Config::default(),
        EngineOptions {
            auth: AuthMode::Server {
                admin_token: ADMIN.into(),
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

fn version(system: &str, labels: &[&str]) -> Value {
    json!({
        "name": "support/answer",
        "template": [{"role": "system", "content": system}, {"role": "user", "content": "{{question}}"}],
        "model": "example-model",
        "labels": labels,
    })
}

async fn push(app: &axum::Router, system: &str, labels: &[&str]) -> u64 {
    let (st, v) = send(
        app,
        "POST",
        "/api/v1/prompts",
        Some(version(system, labels)),
    )
    .await;
    assert!(st.is_success(), "{v}");
    v["version"].as_u64().unwrap()
}

async fn prompt_alerts(app: &axum::Router) -> Vec<Value> {
    let (st, v) = send(app, "GET", "/api/v1/alerts", None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    v.as_array()
        .unwrap()
        .iter()
        .filter(|a| a["kind"] == "prompt_drift")
        .cloned()
        .collect()
}

#[tokio::test]
async fn changes_send_one_static_alert_per_pair_even_across_label_moves() {
    let app = app();
    assert_eq!(push(&app, SYSTEM, &["production"]).await, 1);
    // A typo: minor, so no alert.
    let typo = SYSTEM.replace("friendly", "frienldy");
    assert_eq!(push(&app, &typo, &[]).await, 2);
    assert!(prompt_alerts(&app).await.is_empty());

    // The variable removed: major against production v1 (and v2); one critical alert.
    let removed = SYSTEM.replace(" for {{product}}", "");
    assert_eq!(push(&app, &removed, &[]).await, 3);
    let alerts = prompt_alerts(&app).await;
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    let a = &alerts[0];
    assert_eq!(a["severity"], "critical");
    assert_eq!(
        a["title"],
        "support/answer v3: major change against production v1"
    );
    assert_eq!(a["dedupe"], "prompt/support/answer/1->3/static");
    assert_eq!(a["prompt"], "support/answer");
    assert_eq!(a["prompt_versions"], json!({"from": 1, "to": 3}));
    assert_eq!(a["prompt_drift"]["pair"], "label:production");
    assert_eq!(a["prompt_drift"]["level"], "major");
    assert!(a["detail"]
        .as_str()
        .unwrap()
        .ends_with("not evaluated yet."));
    assert!(
        !a.to_string().contains("friendly"),
        "template text never goes into an alert"
    );

    // production 1 → 3 is the pair already alerted; 3 → 1 is a new pair; 1 → 3 again is not.
    let label = "/api/v1/prompts/support%2Fanswer/labels/production";
    for v in [3, 1, 3] {
        let (st, head) = send(&app, "PUT", label, Some(json!({"version": v}))).await;
        assert_eq!(st, StatusCode::OK, "{head}");
    }
    let dedupes: Vec<String> = prompt_alerts(&app)
        .await
        .iter()
        .map(|a| a["dedupe"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(dedupes.len(), 2, "{dedupes:?}");
    assert!(dedupes.contains(&"prompt/support/answer/3->1/static".to_string()));

    // A label nobody watches moves silently.
    let (st, _) = send(
        &app,
        "PUT",
        "/api/v1/prompts/support%2Fanswer/labels/staging",
        Some(json!({"version": 2})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(prompt_alerts(&app).await.len(), 2);

    // The head and the versions carry the verdicts.
    let (_, list) = send(&app, "GET", "/api/v1/prompts", None).await;
    assert_eq!(list["prompts"][0]["drift"]["level"], "major");
    let (_, vs) = send(
        &app,
        "GET",
        "/api/v1/prompts/support%2Fanswer/versions",
        None,
    )
    .await;
    let levels: Vec<&Value> = vs["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| &v["drift"])
        .collect();
    assert_eq!(levels, [&json!("major"), &json!("minor"), &Value::Null]);
    let (_, all) = send(&app, "GET", "/api/v1/prompts/support%2Fanswer/drift", None).await;
    let pairs: Vec<(u64, u64)> = all["verdicts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| (d["from"].as_u64().unwrap(), d["to"].as_u64().unwrap()))
        .collect();
    assert_eq!(pairs, [(2, 3), (1, 3), (1, 2), (3, 1)]);
}

#[tokio::test]
async fn the_diff_answers_the_verdict_and_side_by_side_blocks() {
    let app = app();
    push(&app, SYSTEM, &[]).await;
    push(
        &app,
        &format!("{SYSTEM} Respond in JSON with the keys answer and confidence."),
        &[],
    )
    .await;
    let (st, d) = send(&app, "GET", "/api/v1/prompts/support%2Fanswer/diff", None).await;
    assert_eq!(st, StatusCode::OK, "{d}");
    assert_eq!((d["from"].clone(), d["to"].clone()), (json!(1), json!(2)));
    assert_eq!(d["pair"], "previous");
    assert_eq!(d["level"], "moderate");
    let blocks = d["blocks"].as_array().unwrap();
    assert_eq!(blocks[0]["message"], "system");
    let lines = blocks[0]["lines"].as_array().unwrap();
    assert!(lines.iter().any(|l| l["tag"] == "insert"
        && l["spans"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["changed"] == true)));
    // Asked the other way round, it is a request.
    let (_, d) = send(
        &app,
        "GET",
        "/api/v1/prompts/support%2Fanswer/diff?from=2&to=1",
        None,
    )
    .await;
    assert_eq!(d["pair"], "request");
    let (st, _) = send(
        &app,
        "GET",
        "/api/v1/prompts/support%2Fanswer/diff?from=9",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = send(&app, "GET", "/api/v1/prompts/nothing/diff", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, cal) = send(
        &app,
        "GET",
        "/api/v1/prompts/support%2Fanswer/calibration",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{cal}");
    assert_eq!(cal["steps"].as_array().unwrap().len(), 1);
    assert_eq!(cal["thresholds"]["text_major"], 0.25);
}

#[tokio::test]
async fn settings_are_versioned_checked_and_change_the_verdicts() {
    let app = app();
    let (st, s) = send(&app, "GET", "/api/v1/prompts/settings", None).await;
    assert_eq!(st, StatusCode::OK, "{s}");
    assert_eq!(s["version"], 0);
    assert_eq!(s["watched_labels"], json!(["production"]));
    assert_eq!(s["alert_level"], "moderate");

    let mut next = s.clone();
    next["thresholds"]["text_moderate"] = json!(0.5);
    let (st, e) = send(&app, "PUT", "/api/v1/prompts/settings", Some(next.clone())).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{e}");

    // Only major changes of support/* alert, and text needs half its words changed for moderate.
    next["prompts"] = json!({"support/answer": {"alert_level": "major",
                              "thresholds": {"text_moderate": 0.5, "text_major": 0.9}}});
    next["thresholds"]["text_moderate"] = json!(0.05);
    let (st, saved) = send(&app, "PUT", "/api/v1/prompts/settings", Some(next.clone())).await;
    assert_eq!(st, StatusCode::OK, "{saved}");
    assert_eq!(saved["version"], 1);
    assert_eq!(saved["changed_by"], "admin");
    let (st, _) = send(&app, "PUT", "/api/v1/prompts/settings", Some(next)).await;
    assert_eq!(st, StatusCode::CONFLICT, "a stale version is refused");

    push(&app, SYSTEM, &[]).await;
    push(
        &app,
        &format!("{SYSTEM} Keep answers under one hundred words."),
        &[],
    )
    .await;
    let (_, d) = send(&app, "GET", "/api/v1/prompts/support%2Fanswer/diff", None).await;
    assert_eq!(d["level"], "minor", "{d}");
    assert!(prompt_alerts(&app).await.is_empty());

    // The name the settings route uses cannot be a prompt.
    let mut reserved = version("x", &[]);
    reserved["name"] = json!("settings");
    let (st, _) = send(&app, "POST", "/api/v1/prompts", Some(reserved)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}
