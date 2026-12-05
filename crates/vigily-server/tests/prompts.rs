//! The prompt registry over HTTP: pushes, idempotency, names with folders in paths, labels and
//! their events, the scope each route needs, read-only imported prompts and the audit trail.

#![recursion_limit = "256"]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use vigily_core::{MemoryRecords, MemoryStore, RecordStore};
use vigily_server::auth::AuthMode;
use vigily_server::config::Config;
use vigily_server::{router, AppState, EngineOptions};

const ADMIN: &str = "admin-token-for-tests-only-0002";

async fn app() -> (axum::Router, Arc<MemoryRecords>) {
    let records = Arc::new(MemoryRecords::new());
    let state = AppState::with_options(
        Arc::new(MemoryStore::new()),
        records.clone(),
        Config::default(),
        EngineOptions {
            auth: AuthMode::Server {
                admin_token: ADMIN.into(),
            },
            ..Default::default()
        },
    );
    (router(state), records)
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let b = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {token}"));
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

async fn token(app: &axum::Router, name: &str, scopes: Value) -> String {
    let (st, v) = send(
        app,
        "POST",
        "/api/v1/auth/tokens",
        ADMIN,
        Some(json!({"name": name, "scopes": scopes})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    v["token"].as_str().unwrap().to_string()
}

fn chat(system: &str) -> Value {
    json!({
        "name": "support/answer",
        "template": [
            {"role": "system", "content": system},
            {"placeholder": "history"},
            {"role": "user", "content": "{{question}}"}
        ],
        "model": "example-model",
        "params": {"temperature": 0.2}
    })
}

#[tokio::test]
async fn prompts_are_pushed_read_labelled_and_deleted_with_the_right_scopes() {
    let (app, _) = app().await;
    let read = token(&app, "viewer", json!(["read"])).await;
    let ci = token(&app, "ci", json!(["ingest"])).await;
    let sdk = token(&app, "sdk", json!(["read", "ingest"])).await;

    let (_, info) = send(&app, "GET", "/api/v1/info", "", None).await;
    assert!(info["capabilities"]
        .as_array()
        .unwrap()
        .contains(&json!("prompts")));

    // Pushing needs ingest.
    let (st, v) = send(
        &app,
        "POST",
        "/api/v1/prompts",
        &read,
        Some(chat("Be brief.")),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{v}");
    let (st, v) = send(
        &app,
        "POST",
        "/api/v1/prompts",
        &ci,
        Some(chat("Be brief.")),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(
        (v["version"].clone(), v["created"].clone()),
        (json!(1), json!(true))
    );
    assert_eq!(v["variables"], json!(["question"]));
    assert_eq!(v["author"], "token:ci");
    let hash = v["content_hash"].clone();

    // The same content again: the newest version, 200, created false.
    let (st, v) = send(
        &app,
        "POST",
        "/api/v1/prompts",
        &sdk,
        Some(chat("Be brief.")),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        (v["version"].clone(), v["created"].clone()),
        (json!(1), json!(false))
    );
    assert_eq!(v["content_hash"], hash);

    let mut next = chat("Be brief.\nCite the manual.");
    next["labels"] = json!(["staging"]);
    next["commit_message"] = json!("Cite sources");
    let (st, v) = send(&app, "POST", "/api/v1/prompts", &ci, Some(next)).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    assert_eq!(v["version"], 2);
    assert_eq!(v["labels"], json!(["staging"]));
    assert_eq!(v["changes"], json!({"from": 1, "added": 1, "removed": 0}));

    // A chat prompt stays a chat prompt.
    let mut text = chat("x");
    text["template"] = json!("Plain {{question}}");
    let (st, v) = send(&app, "POST", "/api/v1/prompts", &ci, Some(text)).await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["code"], "conflict");

    // Reading needs read; the name's slash travels as %2F.
    let one = "/api/v1/prompts/support%2Fanswer";
    let (st, _) = send(&app, "GET", one, &ci, None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, v) = send(&app, "GET", one, &read, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["version"], 2, "no production label: the newest version");
    assert!(v.get("created").is_none());
    let (_, v) = send(&app, "GET", &format!("{one}?version=1"), &read, None).await;
    assert_eq!(v["version"], 1);
    let (_, v) = send(&app, "GET", &format!("{one}?label=staging"), &read, None).await;
    assert_eq!(v["version"], 2);
    let (st, v) = send(&app, "GET", &format!("{one}?label=gone"), &read, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{v}");
    let (st, _) = send(
        &app,
        "GET",
        &format!("{one}?version=1&label=staging"),
        &read,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = send(&app, "GET", "/api/v1/prompts/support", &read, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Labels: set and moved with ingest; `latest` is refused.
    let label = format!("{one}/labels/production");
    let (st, _) = send(&app, "PUT", &label, &read, Some(json!({"version": 1}))).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, v) = send(&app, "PUT", &label, &ci, Some(json!({"version": 1}))).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["labels"], json!({"production": 1, "staging": 2}));
    let (_, v) = send(&app, "GET", one, &read, None).await;
    assert_eq!(v["version"], 1, "production now answers");
    let (st, _) = send(&app, "PUT", &label, &ci, Some(json!({"version": 2}))).await;
    assert_eq!(st, StatusCode::OK);
    let (st, v) = send(
        &app,
        "PUT",
        &format!("{one}/labels/latest"),
        &ci,
        Some(json!({"version": 1})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    let (st, _) = send(&app, "PUT", &label, &ci, Some(json!({"version": 9}))).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, v) = send(&app, "DELETE", &format!("{one}/labels/staging"), &ci, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["labels"], json!({"production": 2}));

    let (_, v) = send(&app, "GET", &format!("{one}/versions"), &read, None).await;
    assert_eq!(v["prompt"]["latest_version"], 2);
    let rows: Vec<_> = v["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["version"].clone(), r["labels"].clone()))
        .collect();
    assert_eq!(
        rows,
        [(json!(2), json!(["production"])), (json!(1), json!([]))]
    );

    let (_, v) = send(&app, "GET", &format!("{one}/events"), &read, None).await;
    let events: Vec<_> = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            format!(
                "{} {} {}",
                e["action"].as_str().unwrap(),
                e["version"],
                e["label"].as_str().unwrap_or("-")
            )
        })
        .collect();
    assert_eq!(
        events,
        [
            "unlabelled 2 staging",
            "labelled 2 production",
            "labelled 1 production",
            "labelled 2 staging",
            "created 2 -",
            "created 1 -",
        ]
    );

    let (_, v) = send(&app, "GET", "/api/v1/prompts?folder=support", &read, None).await;
    assert_eq!(v["prompts"].as_array().unwrap().len(), 1);
    let (_, v) = send(&app, "GET", "/api/v1/prompts?folder=sales", &read, None).await;
    assert!(v["prompts"].as_array().unwrap().is_empty());

    // Every change is in the audit trail.
    let (_, v) = send(&app, "GET", "/api/v1/audit", ADMIN, None).await;
    let audit: Vec<_> = v["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            format!(
                "{} {} {}",
                e["principal"].as_str().unwrap(),
                e["action"].as_str().unwrap(),
                e["target"].as_str().unwrap()
            )
        })
        .collect();
    for want in [
        "token:ci prompt.created support/answer@1",
        "token:ci prompt.created support/answer@2",
        "token:ci prompt.labelled support/answer@2 staging",
        "token:ci prompt.labelled support/answer@1 production",
        "token:ci prompt.unlabelled support/answer@2 staging",
    ] {
        assert!(audit.iter().any(|a| a == want), "{want} not in {audit:#?}");
    }
    assert_eq!(
        audit
            .iter()
            .filter(|a| a.contains("prompt.created"))
            .count(),
        2,
        "the repeated push is not audited"
    );

    // Deleting needs admin.
    let (st, _) = send(&app, "DELETE", one, &sdk, None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, v) = send(&app, "DELETE", one, ADMIN, None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"name": "support/answer", "versions": 2}));
    let (st, _) = send(&app, "GET", one, &read, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (_, v) = send(&app, "GET", "/api/v1/audit", ADMIN, None).await;
    assert_eq!(v["entries"][0]["action"], "prompt.deleted");
    assert_eq!(v["entries"][0]["target"], "support/answer");
}

#[tokio::test]
async fn bad_pushes_are_refused_with_the_reason() {
    let (app, _) = app().await;
    for (body, want) in [
        (json!({"name": "a//b", "template": "x"}), "prompt name"),
        (json!({"name": "a", "template": " "}), "empty"),
        (json!({"name": "a", "template": 3}), "send {"),
        (
            json!({"name": "a", "template": "x", "kind": "chat"}),
            "kind is chat",
        ),
        (
            json!({"name": "a", "template": "x", "labels": ["latest"]}),
            "latest",
        ),
        (
            json!({"name": "a", "template": [{"role": "user"}]}),
            "send {",
        ),
    ] {
        let (st, v) = send(&app, "POST", "/api/v1/prompts", ADMIN, Some(body.clone())).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}: {v}");
        let m = v["error"]["message"].as_str().unwrap();
        assert!(m.contains(want), "{body}: {m}");
    }
    // Pushes come from clients: JSON only.
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/prompts")
        .header("host", "localhost")
        .header("authorization", format!("Bearer {ADMIN}"))
        .header("content-type", "text/plain")
        .body(Body::from(
            json!({"name": "a", "template": "x"}).to_string(),
        ))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn imported_prompts_are_read_only() {
    let (app, records) = app().await;
    records
        .put(vec![(
            "prm/team%2Fimported".into(),
            json!({"name": "team/imported", "kind": "text", "latest_version": 0, "labels": {},
                   "tags": [], "source": "langfuse", "connector": "c1",
                   "created_at": 1, "updated_at": 1}),
        )])
        .await
        .unwrap();
    let (_, v) = send(&app, "GET", "/api/v1/prompts?source=langfuse", ADMIN, None).await;
    assert_eq!(v["prompts"][0]["name"], "team/imported");
    let (st, v) = send(
        &app,
        "POST",
        "/api/v1/prompts",
        ADMIN,
        Some(json!({"name": "team/imported", "template": "x"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["code"], "prompt_imported");
    let (st, v) = send(
        &app,
        "DELETE",
        "/api/v1/prompts/team%2Fimported/labels/production",
        ADMIN,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{v}");
    assert_eq!(v["error"]["code"], "prompt_imported");
}
