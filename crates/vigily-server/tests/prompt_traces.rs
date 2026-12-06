//! Prompt versions compared on production evidence: traces sent to the engine with scores, a
//! watched label moved between two versions, the observational behavioural verdict, the output
//! descriptors compared as data drift, and the alerts both send. Every trace, output and score
//! here is synthetic.

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use vigily_core::{now_micros, MemoryRecords, MemoryStore};
use vigily_server::config::Config;
use vigily_server::monitor::{self, Checked};
use vigily_server::{router, AppState};

async fn call(app: &axum::Router, method: &str, uri: &str, body: Option<Value>) -> Value {
    let mut req = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let st = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    assert!(st.is_success(), "{method} {uri}: {st} {v}");
    v
}

fn push(name: &str, system: &str) -> Value {
    json!({"name": name, "model": "example-model",
           "params": {"response_format": {"type": "json_schema", "json_schema": {"name": "answer",
               "schema": {"type": "object", "required": ["answer"],
                          "properties": {"answer": {"type": "string"}}}}}},
           "template": [{"role": "system", "content": system},
                        {"role": "user", "content": "{{question}}"}]})
}

async fn label(app: &axum::Router, name: &str, version: u32) {
    call(
        app,
        "PUT",
        &format!(
            "/api/v1/prompts/{}/labels/production",
            name.replace('/', "%2F")
        ),
        Some(json!({ "version": version })),
    )
    .await;
}

/// `n` production traces of `name@version` starting at `start` (a microsecond apart, so traces
/// sent just after a label move are not in the future), one LLM span each; `refuse(i)`
/// makes trace i's answer a refusal, `score(i)` is its helpfulness.
async fn traffic(
    app: &axum::Router,
    tag: &str,
    (name, version): (&str, u32),
    start: i64,
    n: usize,
    refuse: impl Fn(usize) -> bool,
    score: impl Fn(usize) -> f64,
) {
    let spans: Vec<Value> = (0..n)
        .map(|i| {
            let output = if refuse(i) {
                json!("I can't help with that request.")
            } else {
                json!(format!("{{\"answer\": \"Synthetic answer {i}\"}}"))
            };
            json!({
                "trace_id": format!("{tag}{i:04}"), "span_id": format!("{tag}{i:04}s"),
                "name": "answer", "kind": "llm", "model": "example-model",
                "start_time": start + i as i64, "end_time": start + i as i64 + 500,
                "usage": {"input_tokens": 100, "output_tokens": 30 + (i % 20) as u64},
                "input": [{"role": "user", "content": "Synthetic question"}],
                "output": output,
                "prompt": {"name": name, "version": version}
            })
        })
        .collect();
    call(
        app,
        "POST",
        "/api/v1/traces/ingest",
        Some(json!({ "spans": spans })),
    )
    .await;
    let scores: Vec<Value> = (0..n)
        .map(|i| json!({"trace_id": format!("{tag}{i:04}"), "name": "helpfulness", "value": score(i)}))
        .collect();
    let r = call(
        app,
        "POST",
        "/api/v1/traces/scores",
        Some(json!({ "scores": scores })),
    )
    .await;
    assert_eq!(r["accepted"], n, "{r}");
    assert_eq!(r["linked"], n, "{r}");
}

async fn prompt_alerts(app: &axum::Router) -> Vec<Value> {
    call(app, "GET", "/api/v1/alerts", None)
        .await
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["kind"] == "prompt_drift")
        .cloned()
        .collect()
}

const SYSTEM: &str = "You are a support assistant. Answer in JSON with one field, answer.";

#[tokio::test]
async fn production_scores_and_outputs_judge_a_label_move() {
    let (store, records) = (Arc::new(MemoryStore::new()), Arc::new(MemoryRecords::new()));
    let state = AppState::with(store, records, Config::default());
    let app = router(state.clone());
    let name = "support/answer";
    call(&app, "POST", "/api/v1/prompts", Some(push(name, SYSTEM))).await;
    label(&app, name, 1).await;
    // Before the move: about 0.8 helpfulness, no refusals.
    let before = now_micros() - 3_600_000_000;
    traffic(
        &app,
        "a",
        (name, 1),
        before,
        120,
        |_| false,
        |i| [0.7, 0.8, 0.9][i % 3],
    )
    .await;
    call(
        &app,
        "POST",
        "/api/v1/prompts",
        Some(push(name, &SYSTEM.replace("support", "billing"))),
    )
    .await;
    label(&app, name, 2).await;
    // After: a quarter refusals, and helpfulness about 0.6.
    traffic(
        &app,
        "b",
        (name, 2),
        now_micros(),
        120,
        |i| i % 4 == 0,
        |i| [0.5, 0.6, 0.7][i % 3],
    )
    .await;

    let checked = Checked::default();
    monitor::check(&state, &checked).await.unwrap();
    let alerts = prompt_alerts(&app).await;
    let dedupes: Vec<&str> = alerts
        .iter()
        .map(|a| a["dedupe"].as_str().unwrap())
        .collect();
    assert!(
        dedupes.contains(&"prompt/support/answer/1->2/behaviour/helpfulness"),
        "{dedupes:?}"
    );
    assert!(
        dedupes.contains(&"prompt/support/answer/1->2/outputs"),
        "{dedupes:?}"
    );
    let b = alerts
        .iter()
        .find(|a| a["dedupe"] == "prompt/support/answer/1->2/behaviour/helpfulness")
        .unwrap();
    assert_eq!(b["prompt_drift"]["behaviour"], "regressed");
    assert!(
        b["detail"].as_str().unwrap().contains("Observational"),
        "{b}"
    );
    let o = alerts
        .iter()
        .find(|a| a["dedupe"] == "prompt/support/answer/1->2/outputs")
        .unwrap();
    assert!(o["title"].as_str().unwrap().contains("refusal"), "{o}");

    // The verdict: observational behaviour from traces, and the descriptors.
    let drift = call(&app, "GET", "/api/v1/prompts/support%2Fanswer/drift", None).await;
    let d = drift["verdicts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["from"] == 1 && d["to"] == 2)
        .unwrap();
    assert_eq!(d["pair"], "label:production");
    assert_eq!(d["behaviour"], "regressed", "{d}");
    let checks = d["checks"].as_array().unwrap();
    let t = checks.iter().find(|c| c["check"] == "behaviour").unwrap();
    assert_eq!(t["source"], "traces");
    assert_eq!(t["suite"], "traces");
    assert_eq!(t["windows"]["n_from"], 120);
    assert_eq!(t["windows"]["n_to"], 120);
    assert_eq!(t["windows"]["complete"], false);
    assert_eq!(t["scores"][0]["test"], "mann-whitney u");
    assert!(t["scores"][0]["p_adjusted"].as_f64().unwrap() < 0.10);
    let outs = checks.iter().find(|c| c["check"] == "outputs").unwrap();
    assert_eq!(outs["level"], "drift", "{outs}");
    let feature = |f: &str| {
        outs["features"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["feature"] == f)
            .cloned()
            .unwrap_or(Value::Null)
    };
    assert_eq!(feature("refusal")["level"], "drift");
    assert_eq!(feature("schema_valid")["level"], "drift");
    assert_eq!(feature("output_tokens")["level"], "stable");
    let explanation = d["explanation"].as_array().unwrap();
    assert!(explanation[0]
        .as_str()
        .unwrap()
        .starts_with("helpfulness fell from 0.800 to 0.600 on 120 scored traces"));
    assert!(explanation
        .iter()
        .any(|l| l.as_str().unwrap().starts_with("Outputs: refusal shifted")));
    assert!(explanation
        .iter()
        .any(|l| l.as_str().unwrap().starts_with("Observational:")));

    // Each version's production outputs and scores.
    let s = call(
        &app,
        "GET",
        "/api/v1/prompts/support%2Fanswer/outputs",
        None,
    )
    .await;
    assert_eq!(s["versions"][0]["version"], 2);
    assert_eq!(s["versions"][0]["outputs"], 120);
    assert_eq!(s["versions"][0]["descriptors"]["refusal"], 0.25);
    assert_eq!(s["versions"][1]["descriptors"]["refusal"], 0.0);
    assert_eq!(s["versions"][1]["descriptors"]["json_valid"], 1.0);
    assert_eq!(s["versions"][0]["scores"]["helpfulness"]["n"], 120);

    // A trace answers its scores and its span's descriptors.
    let tr = call(&app, "GET", "/api/v1/traces/b0000", None).await;
    assert_eq!(tr["scores"][0]["name"], "helpfulness");
    assert_eq!(tr["scores"][0]["source"], "api");
    assert_eq!(tr["scores"][0]["prompt"]["version"], 2);
    assert_eq!(tr["spans"][0]["descriptors"]["refusal"], 1);
    assert_eq!(tr["spans"][0]["descriptors"]["tool_mix"], "none");

    // Nothing new: nothing checked again, nothing sent again.
    assert_eq!(monitor::check(&state, &checked).await.unwrap(), 0);
    // A score sent again replaces itself.
    call(
        &app,
        "POST",
        "/api/v1/traces/scores",
        Some(json!({"scores": [{"trace_id": "b0000", "name": "helpfulness", "value": 0.9}]})),
    )
    .await;
    let tr = call(&app, "GET", "/api/v1/traces/b0000", None).await;
    assert_eq!(tr["scores"].as_array().unwrap().len(), 1);
    assert_eq!(tr["scores"][0]["value"], 0.9);
    // Deleting a trace deletes its scores and takes it out of the evidence.
    call(&app, "DELETE", "/api/v1/traces/b0000", None).await;
    let s = call(
        &app,
        "GET",
        "/api/v1/prompts/support%2Fanswer/outputs",
        None,
    )
    .await;
    assert_eq!(s["versions"][0]["outputs"], 119);
    assert_eq!(s["versions"][0]["scores"]["helpfulness"]["n"], 119);
}

#[tokio::test]
async fn too_few_scored_traces_are_insufficient() {
    let (store, records) = (Arc::new(MemoryStore::new()), Arc::new(MemoryRecords::new()));
    let state = AppState::with(store, records, Config::default());
    let app = router(state.clone());
    let name = "triage";
    call(&app, "POST", "/api/v1/prompts", Some(push(name, SYSTEM))).await;
    label(&app, name, 1).await;
    traffic(
        &app,
        "c",
        (name, 1),
        now_micros() - 3_600_000_000,
        20,
        |_| false,
        |_| 1.0,
    )
    .await;
    call(
        &app,
        "POST",
        "/api/v1/prompts",
        Some(push(name, "Sort the ticket.")),
    )
    .await;
    label(&app, name, 2).await;
    traffic(&app, "d", (name, 2), now_micros(), 20, |_| true, |_| 0.0).await;
    monitor::check(&state, &Checked::default()).await.unwrap();
    // Neither scores (20 < 50 a side) nor descriptors (20 < 100 a side) can tell yet.
    assert!(prompt_alerts(&app).await.iter().all(|a| !a["dedupe"]
        .as_str()
        .unwrap()
        .contains("/behaviour/")
        && !a["dedupe"].as_str().unwrap().ends_with("/outputs")));
    let drift = call(&app, "GET", "/api/v1/prompts/triage/drift", None).await;
    let d = drift["verdicts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["from"] == 1 && d["to"] == 2)
        .unwrap();
    assert_eq!(d["behaviour"], "insufficient", "{d}");
    let t = d["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "behaviour")
        .unwrap();
    assert!(t["scores"][0]["note"]
        .as_str()
        .unwrap()
        .contains("needs 50 on each side"));
    let outs = d["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "outputs")
        .unwrap();
    assert_eq!(outs["level"], "stable");
    assert!(outs["features"][0]["insufficient"].as_bool().unwrap());
}

#[tokio::test]
async fn traces_of_runs_are_not_production_evidence() {
    let (store, records) = (Arc::new(MemoryStore::new()), Arc::new(MemoryRecords::new()));
    let state = AppState::with(store, records, Config::default());
    let app = router(state.clone());
    call(&app, "POST", "/api/v1/prompts", Some(push("p", SYSTEM))).await;
    traffic(&app, "e", ("p", 1), now_micros(), 3, |_| false, |_| 1.0).await;
    let s = call(&app, "GET", "/api/v1/prompts/p/outputs", None).await;
    assert_eq!(s["versions"][0]["outputs"], 3);
    // A later batch names a run: the trace is eval traffic now.
    call(
        &app,
        "POST",
        "/api/v1/traces/ingest",
        Some(
            json!({"spans": [{"trace_id": "e0000", "span_id": "e0000r", "name": "root",
                               "start_time": now_micros(), "run_id": "run0001"}]}),
        ),
    )
    .await;
    let s = call(&app, "GET", "/api/v1/prompts/p/outputs", None).await;
    assert_eq!(s["versions"][0]["outputs"], 2);
    assert_eq!(s["versions"][0]["scores"]["helpfulness"]["n"], 2);
    let tr = call(&app, "GET", "/api/v1/traces/e0000", None).await;
    assert_eq!(tr["scores"].as_array().unwrap().len(), 1);
}
