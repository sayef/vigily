//! Slow drift in the engine: a score that falls a little with every run, each step too small for
//! one run's test, sends one `behaviour_drift` alert with `trend: true` and its change point, for
//! an evaluation suite and for a prompt suite across versions; the API exposes the CUSUM and its
//! markers. Every dataset, run and prompt here is synthetic.

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use vigily_core::evals::{self, CommitMode, DatasetVersion, EvalResult, ItemInput, Score};
use vigily_core::{MemoryRecords, MemoryStore, NewRun, RunStatus, Store, TrackOpts};
use vigily_server::config::Config;
use vigily_server::monitor::{self, Checked};
use vigily_server::{router, AppState};

const ITEMS: usize = 400;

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

async fn dataset(records: &MemoryRecords) -> DatasetVersion {
    let items: Vec<ItemInput> = (0..ITEMS)
        .map(|i| ItemInput {
            id: Some(format!("q{i:03}")),
            input: json!(format!("question {i}")),
            expected: json!("a"),
            metadata: json!({}),
        })
        .collect();
    evals::commit_dataset(
        records,
        "support",
        items,
        CommitMode::Replace,
        None,
        None,
        None,
    )
    .await
    .unwrap()
}

/// Item `i` passes in a run `step` steps into the decline: 340 of 400 pass at first (85 %), and
/// each step fails three more (0.0075, a quarter of the minimum effect 0.03).
fn passes(i: usize, step: usize) -> bool {
    i >= 60 + 3 * step
}

/// An eval run of `target`, optionally linked to `prompt@version`.
async fn eval_run(
    store: &MemoryStore,
    records: &MemoryRecords,
    ds: &DatasetVersion,
    target: &str,
    prompt: Option<(&str, u32)>,
    at: i64,
    step: usize,
) -> String {
    let w = store
        .create_run(NewRun {
            name: Some(format!("nightly {at}")),
            experiment: Some("support-nightly".into()),
            kind: Some("eval".into()),
            target: Some(json!({"ref": target})),
            created_at: Some(at),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut params = json!({
        "__eval__": {"dataset": {"name": "support", "version": 1, "digest": ds.digest, "items": ITEMS},
                     "evaluators": [{"name": "exact_match", "higher_is_better": true, "min_effect": 0.03}]}
    });
    if let Some((name, version)) = prompt {
        params["__prompt__"] = json!({"name": name, "version": version});
    }
    w.set_params(&params).unwrap();
    let run_id = w.info().id;
    let results: Vec<EvalResult> = ds
        .items
        .iter()
        .enumerate()
        .map(|(i, r)| EvalResult {
            run_id: run_id.clone(),
            item_id: r.id.clone(),
            item_hash: r.hash.clone(),
            dataset: "support".into(),
            dataset_version: 1,
            output: json!(""),
            error: None,
            latency_ms: None,
            scores: vec![Score {
                name: "exact_match".into(),
                value: Some(if passes(i, step) { 1.0 } else { 0.0 }),
                passed: Some(passes(i, step)),
                reason: None,
                evaluator: "exact_match".into(),
                evaluator_version: "test".into(),
            }],
            created_at: 0,
            trace_id: None,
        })
        .collect();
    let rate = (0..ITEMS).filter(|i| passes(*i, step)).count() as f64 / ITEMS as f64;
    evals::put_results(records, results).await.unwrap();
    w.track(
        "eval/exact_match",
        rate,
        TrackOpts {
            step: Some(ITEMS as i64),
            ..Default::default()
        },
    )
    .unwrap();
    w.finish(RunStatus::Finished, Some(at + 1_000_000))
        .await
        .unwrap();
    run_id
}

fn alerts_of(all: &Value, kind: &str) -> Vec<Value> {
    all.as_array()
        .unwrap()
        .iter()
        .filter(|a| a["kind"] == kind)
        .cloned()
        .collect()
}

/// The steps of the series: seven stable runs, then a decline of one step a run.
const STEPS: [usize; 13] = [0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6];

#[tokio::test]
async fn a_slow_decline_of_a_suite_sends_one_trend_alert() {
    let (store, records) = (Arc::new(MemoryStore::new()), Arc::new(MemoryRecords::new()));
    let ds = dataset(&records).await;
    let state = AppState::with(store.clone(), records.clone(), Config::default());
    let app = router(state.clone());
    let checked = Checked::default();
    let mut runs = Vec::new();
    for (n, step) in STEPS.iter().enumerate() {
        let at = 1_796_000_000_000_000 + n as i64 * 86_400_000_000;
        runs.push(eval_run(&store, &records, &ds, "support-bot", None, at, *step).await);
        state.catalog.refresh().await.unwrap();
        monitor::check(&state, &checked).await.unwrap();
    }
    let all = call(&app, "GET", "/api/v1/alerts", None).await;
    let drift = alerts_of(&all, "behaviour_drift");
    // σ is the floor (a quarter of 0.03), the allowance 0.015 (two steps): the sum starts at the
    // third step and crosses 5σ at the fifth. No run's own test saw a drop of 0.03.
    assert_eq!(drift.len(), 1, "{drift:#?}");
    let a = &drift[0];
    assert_eq!(a["trend"], true);
    assert_eq!(a["change_point"]["run_id"], runs[9].as_str());
    assert_eq!(a["run_id"], runs[11].as_str());
    assert_eq!(a["severity"], "warning");
    assert_eq!(a["consecutive"], 3);
    assert_eq!(a["title"], "exact_match falling slowly on support-bot");
    let detail = a["detail"].as_str().unwrap();
    assert!(
        detail.contains("No single run's test counted it as drift")
            && detail.contains("against 0.850"),
        "{detail}"
    );
    assert!(a["dedupe"]
        .as_str()
        .unwrap()
        .ends_with(&format!("/exact_match/{}", runs[9])));
    // The newest run continues the decline: the same change, no second alert.
    assert_eq!(monitor::check(&state, &checked).await.unwrap(), 0);

    // The suite answers the CUSUM and its markers.
    let key = a["suite"].as_str().unwrap();
    let detail = call(&app, "GET", &format!("/api/v1/suites/{key}"), None).await;
    let t = &detail["trends"]["exact_match"];
    assert_eq!(t["reference"], "first_window");
    // After the alarm, the runs that follow form the next baseline.
    assert_eq!(t["baseline_runs"], json!([runs[12]]));
    assert!(
        t["note"].as_str().unwrap().contains("waits for 7 runs"),
        "{t}"
    );
    let shift = &t["shifts"][0];
    assert_eq!(shift["change_run"], runs[9].as_str());
    assert_eq!(shift["alarm_run"], runs[11].as_str());
    assert_eq!(shift["target"], 0.85);
    assert_eq!(shift["sigma"], 0.0075);
    assert_eq!(t["points"].as_array().unwrap().len(), 5);
    assert_eq!(t["points"][4]["run_id"], runs[11].as_str());
    assert!(t["points"][4]["statistic"].as_f64().unwrap() > 5.0);
}

#[tokio::test]
async fn a_pinned_baseline_is_the_reference() {
    let (store, records) = (Arc::new(MemoryStore::new()), Arc::new(MemoryRecords::new()));
    let ds = dataset(&records).await;
    let state = AppState::with(store.clone(), records.clone(), Config::default());
    let app = router(state.clone());
    let mut runs = Vec::new();
    for (n, step) in [0, 0, 0, 1, 3, 5, 7].iter().enumerate() {
        let at = 1_796_000_000_000_000 + n as i64 * 86_400_000_000;
        runs.push(eval_run(&store, &records, &ds, "support-bot", None, at, *step).await);
    }
    state.catalog.refresh().await.unwrap();
    let suites = call(&app, "GET", "/api/v1/suites", None).await;
    let key = suites[0]["key"].as_str().unwrap().to_string();
    call(
        &app,
        "PUT",
        &format!("/api/v1/suites/{key}/baseline"),
        Some(json!({"mode": "pinned", "window": 7, "runs": [runs[0], runs[1], runs[2]], "updated_at": 0})),
    )
    .await;
    let detail = call(&app, "GET", &format!("/api/v1/suites/{key}"), None).await;
    let t = &detail["trends"]["exact_match"];
    assert_eq!(t["reference"], "pinned");
    assert_eq!(
        t["baseline_runs"],
        json!([runs[0], runs[1], runs[2]]),
        "{t}"
    );
    assert_eq!(t["shifts"][0]["change_run"], runs[4].as_str(), "{t}");
}

#[tokio::test]
async fn a_prompt_suite_drifting_across_versions_names_them() {
    let (store, records) = (Arc::new(MemoryStore::new()), Arc::new(MemoryRecords::new()));
    let ds = dataset(&records).await;
    let state = AppState::with(store.clone(), records.clone(), Config::default());
    let app = router(state.clone());
    let checked = Checked::default();
    let name = "support/answer";
    let mut runs = Vec::new();
    for (n, step) in STEPS.iter().enumerate() {
        let version = n as u32 + 1;
        // Each version is a small edit, and its target names the version: every evaluation suite
        // has one run, so only the prompt suite sees the series.
        call(
            &app,
            "POST",
            "/api/v1/prompts",
            Some(json!({"name": name, "template": format!("Answer the question briefly. Revision {version}.")})),
        )
        .await;
        let at = 1_796_000_000_000_000 + n as i64 * 86_400_000_000;
        let target = format!("{name}@{version}");
        runs.push(
            eval_run(
                &store,
                &records,
                &ds,
                &target,
                Some((name, version)),
                at,
                *step,
            )
            .await,
        );
        state.catalog.refresh().await.unwrap();
        monitor::check(&state, &checked).await.unwrap();
    }
    let all = call(&app, "GET", "/api/v1/alerts", None).await;
    let trends: Vec<Value> = alerts_of(&all, "behaviour_drift")
        .into_iter()
        .filter(|a| a["trend"] == true)
        .collect();
    assert_eq!(trends.len(), 1, "{all:#?}");
    let a = &trends[0];
    assert_eq!(a["prompt"], name);
    assert_eq!(a["prompt_versions"], json!({"from": 10, "to": 12}));
    assert_eq!(
        a["change_point"],
        json!({"run_id": runs[9], "created_at": 1_796_000_000_000_000i64 + 9 * 86_400_000_000, "version": 10})
    );
    assert!(a["title"]
        .as_str()
        .unwrap()
        .starts_with("exact_match falling slowly on support/answer (support) (v10 → v12)"));

    let t = call(&app, "GET", "/api/v1/prompts/support%2Fanswer/trends", None).await;
    assert_eq!(t["name"], name);
    let s = &t["suites"][0];
    assert_eq!(s["dataset"], "support");
    let shift = &s["trends"]["exact_match"]["shifts"][0];
    assert_eq!(
        (shift["from_version"].as_u64(), shift["to_version"].as_u64()),
        (Some(10), Some(12))
    );
}
