//! Behavioural prompt drift in the engine: prompt-suite verdicts with a segment named, the alerts
//! they send, linked schedules started with `VIGILY_PROMPT`, and a static alert held for them and
//! then suppressed by the evaluation that arrived first.

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use vigily_core::evals::{self, CommitMode, DatasetVersion, EvalResult, ItemInput, Score};
use vigily_core::{MemoryRecords, MemoryStore, NewRun, RunStatus, Store, TrackOpts};
use vigily_server::config::{Config, ScheduleConfig};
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

/// 400 synthetic items, half `en` and half `de`.
async fn dataset(records: &MemoryRecords) -> DatasetVersion {
    let items: Vec<ItemInput> = (0..ITEMS)
        .map(|i| ItemInput {
            id: Some(format!("q{i:03}")),
            input: json!(format!("question {i}")),
            expected: json!("a"),
            metadata: json!({"language": if i % 2 == 0 { "en" } else { "de" }}),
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

/// Base pass/fail of item `i`: about 85 % pass.
fn base(i: usize) -> bool {
    (i * 7919) % 100 >= 15
}

/// An eval run of `prompt@version` in which item `i` passes when `pass(i)`.
async fn eval_run(
    store: &MemoryStore,
    records: &MemoryRecords,
    ds: &DatasetVersion,
    prompt: &str,
    version: u32,
    at: i64,
    pass: impl Fn(usize) -> bool,
) -> String {
    let w = store
        .create_run(NewRun {
            name: Some(format!("{prompt} v{version}")),
            experiment: Some("support-prompts".into()),
            kind: Some("eval".into()),
            target: Some(json!({"ref": format!("{prompt}@{version}")})),
            created_at: Some(at),
            ..Default::default()
        })
        .await
        .unwrap();
    w.set_params(&json!({
        "__eval__": {"dataset": {"name": "support", "version": 1, "digest": ds.digest, "items": ITEMS},
                     "evaluators": [{"name": "exact_match", "higher_is_better": true, "min_effect": 0.03}],
                     "segment_by": ["language"]},
        "__prompt__": {"name": prompt, "version": version}
    }))
    .unwrap();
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
                value: Some(if pass(i) { 1.0 } else { 0.0 }),
                passed: Some(pass(i)),
                reason: None,
                evaluator: "exact_match".into(),
                evaluator_version: "test".into(),
            }],
            created_at: 0,
            trace_id: None,
        })
        .collect();
    let rate = (0..ITEMS).filter(|i| pass(*i)).count() as f64 / ITEMS as f64;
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

fn push(name: &str, system: &str) -> Value {
    json!({"name": name, "model": "example-model",
           "template": [{"role": "system", "content": system}, {"role": "user", "content": "{{question}}"}]})
}

const SYSTEM: &str = "You are a support assistant. Answer the customer's question in a friendly, \
                      concise tone. If you do not know the answer, say so and suggest contacting \
                      the support team. Never invent order numbers, prices or delivery dates.";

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

#[tokio::test]
async fn a_regression_in_one_segment_is_named_and_alerted() {
    let (store, records) = (Arc::new(MemoryStore::new()), Arc::new(MemoryRecords::new()));
    let ds = dataset(&records).await;
    let state = AppState::with(store.clone(), records.clone(), Config::default());
    let app = router(state.clone());
    let name = "support/answer";
    call(&app, "POST", "/api/v1/prompts", Some(push(name, SYSTEM))).await;
    // A one-word edit: minor, no static alert. A prompt change that leaves the scores alone,
    // apart from a few items flipping both ways.
    call(
        &app,
        "POST",
        "/api/v1/prompts",
        Some(push(name, &SYSTEM.replace("friendly", "warm"))),
    )
    .await;
    // v3 drops 7 points on German items only.
    call(
        &app,
        "POST",
        "/api/v1/prompts",
        Some(push(name, &SYSTEM.replace("friendly", "polite"))),
    )
    .await;
    let noise = |i: usize| (i * 31) % 97 < 2;
    eval_run(&store, &records, &ds, name, 1, 1_000_000_000, base).await;
    eval_run(&store, &records, &ds, name, 2, 2_000_000_000, |i| {
        base(i) != noise(i)
    })
    .await;
    let dropped = |i: usize| i % 2 == 1 && base(i) && (i * 13) % 100 < 9;
    eval_run(&store, &records, &ds, name, 3, 3_000_000_000, |i| {
        base(i) && !dropped(i)
    })
    .await;
    state.catalog.refresh().await.unwrap();

    let checked = Checked::default();
    monitor::check(&state, &checked).await.unwrap();
    let alerts = prompt_alerts(&app).await;
    let dedupes: Vec<&str> = alerts
        .iter()
        .map(|a| a["dedupe"].as_str().unwrap())
        .collect();
    assert!(
        dedupes.contains(&"prompt/support/answer/2->3/behaviour/exact_match@language=de"),
        "{dedupes:?}"
    );
    assert!(dedupes.iter().all(|d| !d.contains("1->2")), "{dedupes:?}");
    let seg = alerts
        .iter()
        .find(|a| a["dedupe"].as_str().unwrap().ends_with("@language=de"))
        .unwrap();
    assert_eq!(seg["prompt_drift"]["behaviour"], "regressed");
    assert_eq!(
        seg["title"],
        "support/answer v3: exact_match fell for language=de against v2"
    );

    let d = call(
        &app,
        "GET",
        "/api/v1/prompts/support%2Fanswer/diff?from=2&to=3",
        None,
    )
    .await;
    assert_eq!(d["behaviour"], "regressed", "{d}");
    let b = d["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "behaviour")
        .unwrap();
    assert_eq!(b["segments"][0]["value"], "de");
    assert!(
        d["explanation"][0]
            .as_str()
            .unwrap()
            .contains("language=de"),
        "{d}"
    );

    let d = call(
        &app,
        "GET",
        "/api/v1/prompts/support%2Fanswer/diff?from=1&to=2",
        None,
    )
    .await;
    assert_eq!(d["behaviour"], "no_change", "{d}");
    assert_eq!(d["level"], "minor");
    // Checked once per set of runs: nothing new on the next tick.
    assert_eq!(monitor::check(&state, &checked).await.unwrap(), 0);
}

fn linked(dir: &std::path::Path) -> Config {
    Config {
        schedule: vec![ScheduleConfig {
            name: "prompt-evals".into(),
            description: None,
            cron: "0 2 * * *".into(),
            timezone: "UTC".into(),
            command: vec![
                "sh".into(),
                "-c".into(),
                "echo evaluating $VIGILY_PROMPT".into(),
            ],
            workdir: None,
            env: Default::default(),
            timeout: "30s".into(),
            retries: 0,
            retry_delay: "0s".into(),
            missed: Default::default(),
            enabled: true,
            keep_runs: 200,
            keep_days: 90,
            keep_output: 50,
            prompt: Some("support/answer".into()),
        }],
        base_dir: dir.to_path_buf(),
        ..Default::default()
    }
}

async fn wait_for_schedule(records: &MemoryRecords) -> evals::ScheduleRun {
    for _ in 0..200 {
        let runs = evals::schedule_runs(records, "prompt-evals").await.unwrap();
        if let Some(r) = runs
            .first()
            .filter(|r| r.status != evals::ScheduleRunStatus::Running)
        {
            return r.clone();
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the linked schedule did not finish");
}

#[tokio::test]
async fn a_static_alert_waits_for_linked_schedules_and_an_evaluation_suppresses_it() {
    let dir = tempfile::tempdir().unwrap();
    let (store, records) = (Arc::new(MemoryStore::new()), Arc::new(MemoryRecords::new()));
    let ds = dataset(&records).await;
    let state = AppState::with(store.clone(), records.clone(), linked(dir.path()));
    let app = router(state.clone());
    let name = "support/answer";
    call(&app, "POST", "/api/v1/prompts", Some(push(name, SYSTEM))).await;
    eval_run(&store, &records, &ds, name, 1, 1_000_000_000, base).await;
    state.catalog.refresh().await.unwrap();
    // v2 adds a sentence (moderate): the linked schedule starts with VIGILY_PROMPT, the alert waits.
    let v2 = format!("{SYSTEM} Keep answers under one hundred words.");
    call(&app, "POST", "/api/v1/prompts", Some(push(name, &v2))).await;
    let run = wait_for_schedule(&records).await;
    let (stdout, _) = evals::schedule_run_output(&*records, "prompt-evals", &run.id)
        .await
        .unwrap();
    assert!(stdout.contains("evaluating support/answer@2"), "{stdout}");
    assert!(
        prompt_alerts(&app).await.is_empty(),
        "held while the schedule runs"
    );
    // The evaluation the schedule would log arrives before the next tick.
    let noise = |i: usize| (i * 31) % 97 < 2;
    eval_run(&store, &records, &ds, name, 2, 2_000_000_000, |i| {
        base(i) != noise(i)
    })
    .await;
    state.catalog.refresh().await.unwrap();
    let checked = Checked::default();
    monitor::check(&state, &checked).await.unwrap();
    assert!(
        prompt_alerts(&app).await.is_empty(),
        "the evaluation (no change) suppresses the static alert"
    );
    let d = call(&app, "GET", "/api/v1/prompts/support%2Fanswer/diff", None).await;
    assert_eq!(
        (d["level"].clone(), d["behaviour"].clone()),
        (json!("moderate"), json!("no_change"))
    );

    // v3 is never evaluated: once the schedule ended, the held static alert goes out.
    let v3 = format!("{v2} Always answer in English.");
    call(&app, "POST", "/api/v1/prompts", Some(push(name, &v3))).await;
    // The schedule starts once per version: moving production to v3 does not start it again.
    call(
        &app,
        "PUT",
        "/api/v1/prompts/support%2Fanswer/labels/production",
        Some(json!({"version": 3})),
    )
    .await;
    wait_for_schedule(&records).await;
    assert_eq!(
        evals::schedule_runs(&*records, "prompt-evals")
            .await
            .unwrap()
            .len(),
        2
    );
    monitor::check(&state, &checked).await.unwrap();
    let alerts = prompt_alerts(&app).await;
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0]["dedupe"], "prompt/support/answer/2->3/static");
    assert!(alerts[0]["detail"]
        .as_str()
        .unwrap()
        .ends_with("not evaluated yet."));
}

#[tokio::test]
async fn suites_compare_segments_too() {
    let (store, records) = (Arc::new(MemoryStore::new()), Arc::new(MemoryRecords::new()));
    let ds = dataset(&records).await;
    let state = AppState::with(store.clone(), records.clone(), Config::default());
    let app = router(state.clone());
    // Two runs of one suite; the second fails 7 German items that passed: 1.75 points overall
    // (below the minimum effect of 3), 3.5 points for language=de.
    eval_run(
        &store,
        &records,
        &ds,
        "other/prompt",
        1,
        1_000_000_000,
        base,
    )
    .await;
    let de: Vec<usize> = (0..ITEMS)
        .filter(|i| i % 2 == 1 && base(*i))
        .take(7)
        .collect();
    eval_run(
        &store,
        &records,
        &ds,
        "other/prompt",
        1,
        2_000_000_000,
        |i| base(i) && !de.contains(&i),
    )
    .await;
    state.catalog.refresh().await.unwrap();
    monitor::check(&state, &Checked::default()).await.unwrap();
    let alerts = call(&app, "GET", "/api/v1/alerts", None).await;
    let drift: Vec<&Value> = alerts
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["kind"] == "behaviour_drift")
        .collect();
    assert_eq!(drift.len(), 1, "{alerts}");
    assert!(
        drift[0]["detail"]
            .as_str()
            .unwrap()
            .contains("For language=de, exact_match is"),
        "{}",
        drift[0]["detail"]
    );
}
