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

/// An eval run (or another run) that used `prompt` at `version`, with one score.
async fn linked_run(
    store: &Arc<dyn vigily_core::Store>,
    kind: &str,
    target: Value,
    prompt: &str,
    version: u32,
    created_at: i64,
    score: f64,
) {
    let w = store
        .create_run(vigily_core::NewRun {
            name: Some(format!("{kind} v{version} {created_at}")),
            experiment: Some("support-nightly".into()),
            kind: Some(kind.into()),
            target: Some(target),
            created_at: Some(created_at),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut params =
        json!({"__prompt__": {"name": prompt, "version": version, "content_hash": "0123"}});
    if kind == "eval" {
        params["__eval__"] =
            json!({"dataset": {"name": "support", "version": 1, "digest": "d", "items": 3}});
    }
    w.set_params(&params).unwrap();
    w.track("eval/exact_match", score, Default::default())
        .unwrap();
    w.finish(vigily_core::RunStatus::Finished, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn runs_suites_and_traces_link_to_prompt_versions() {
    let store: Arc<dyn vigily_core::Store> = Arc::new(MemoryStore::new());
    // The target reference names the version, yet the runs share one prompt suite.
    for (i, v) in [1, 1, 2].into_iter().enumerate() {
        let target = json!({"model": "example-model", "prompt": format!("support/answer@{v}")});
        linked_run(
            &store,
            "eval",
            target,
            "support/answer",
            v,
            1_000 + i as i64,
            0.9 - 0.1 * v as f64,
        )
        .await;
    }
    linked_run(
        &store,
        "training",
        json!("tuning"),
        "support/answer",
        2,
        2_000,
        0.5,
    )
    .await;
    linked_run(&store, "eval", json!("other"), "summarise", 1, 3_000, 0.7).await;
    let state = AppState::with_options(
        store,
        Arc::new(MemoryRecords::new()),
        Config::default(),
        EngineOptions::default(),
    );
    state.catalog.refresh().await.unwrap();
    let app = router(state);

    // Spans name versions with vigily's attributes, Langfuse's, or the span's own field.
    let spans = json!({"spans": [
        {"trace_id": "t1", "span_id": "a", "name": "llm", "start_time": 1,
         "attributes": {"vigily.prompt.name": "support/answer", "vigily.prompt.version": 2}},
        {"trace_id": "t1", "span_id": "b", "name": "llm", "start_time": 2,
         "prompt": {"name": "support/answer", "version": 2}},
        {"trace_id": "t2", "span_id": "c", "name": "llm", "start_time": 3,
         "attributes": {"langfuse.observation.prompt.name": "support/answer",
                        "langfuse.observation.prompt.version": "1"}}
    ]});
    let (st, v) = send(&app, "POST", "/api/v1/traces/ingest", "", Some(spans)).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (_, v) = send(&app, "GET", "/api/v1/traces/t1", "", None).await;
    assert_eq!(
        v["trace"]["prompts"],
        json!([{"name": "support/answer", "version": 2}]),
        "{v}"
    );
    // The list filters by prompt name, or by one version.
    for (q, want) in [
        ("support%2Fanswer", vec!["t1", "t2"]),
        ("support%2Fanswer%402", vec!["t1"]),
        ("support%2Fanswer%403", vec![]),
        ("summarise", vec![]),
    ] {
        let (st, v) = send(&app, "GET", &format!("/api/v1/traces?prompt={q}"), "", None).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        let mut ids: Vec<&str> = v["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, want, "prompt={q}");
    }
    // The list counts links per listed prompt: "summarise" has runs but is not in the registry.
    let (st, v) = send(
        &app,
        "POST",
        "/api/v1/prompts",
        "",
        Some(json!({"name": "support/answer", "template": "Answer {{question}}"})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let (_, v) = send(&app, "GET", "/api/v1/prompts", "", None).await;
    assert_eq!(
        v["links"],
        json!({"support/answer": {"eval_runs": 3, "runs": 1, "suites": 1, "traces": 2}}),
        "{v}"
    );

    let (st, v) = send(
        &app,
        "GET",
        "/api/v1/prompts/support%2Fanswer/links",
        "",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(
        v["versions"],
        json!([
            {"version": 2, "eval_runs": 1, "runs": 1, "traces": 1},
            {"version": 1, "eval_runs": 2, "runs": 0, "traces": 1}
        ])
    );
    let suites = v["suites"].as_array().unwrap();
    assert_eq!(suites.len(), 1, "{v}");
    assert_eq!(suites[0]["prompt"], "support/answer");
    assert_eq!(suites[0]["dataset"], "support");
    assert_eq!(suites[0]["versions"], json!([1, 2]));
    let suite_runs: Vec<_> = suites[0]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["version"].clone())
        .collect();
    assert_eq!(suite_runs, [json!(1), json!(1), json!(2)]);
    assert_eq!(suites[0]["runs"][2]["scores"]["exact_match"], 0.7);
    let kinds: Vec<_> = v["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["kind"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["training", "eval", "eval", "eval"], "newest first");

    let (_, v) = send(
        &app,
        "GET",
        "/api/v1/prompts/support%2Fanswer/links?version=1",
        "",
        None,
    )
    .await;
    assert_eq!(v["versions"].as_array().unwrap().len(), 1);
    assert_eq!(v["runs"].as_array().unwrap().len(), 2);
    assert_eq!(v["suites"][0]["versions"], json!([1]));
    let (_, v) = send(&app, "GET", "/api/v1/prompts/nothing/links", "", None).await;
    assert_eq!(
        v,
        json!({"name": "nothing", "versions": [], "suites": [], "runs": []})
    );
}
