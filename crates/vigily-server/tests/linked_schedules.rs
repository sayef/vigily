//! Schedules linked to a prompt when versions arrive faster than the schedule runs: the pending
//! slot, a superseded version and its held static alert, a pending version that outlives an
//! engine restart, and the first version, which starts nothing.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;
use vigily_core::evals::{self, ScheduleRun, ScheduleRunStatus};
use vigily_core::{MemoryRecords, MemoryStore};
use vigily_server::config::{Config, ScheduleConfig};
use vigily_server::monitor::{self, Checked};
use vigily_server::{router, AppState};

const NAME: &str = "support/answer";
const SCHEDULE: &str = "prompt-evals";

const SYSTEM: &str = "You are a support assistant. Answer the customer's question in a friendly, \
                      concise tone. If you do not know the answer, say so and suggest contacting \
                      the support team. Never invent order numbers, prices or delivery dates.";

/// Each added sentence is a moderate change against the version before.
const ADDED: [&str; 3] = [
    " Keep answers under one hundred words.",
    " Always answer in English, whatever the question's language.",
    " Close every answer by asking whether anything else is unclear.",
];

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

/// Pushes version `n` (1 is the base text; each later one adds a sentence).
async fn push(app: &axum::Router, n: usize) {
    let system: String = std::iter::once(SYSTEM)
        .chain(ADDED.iter().take(n - 1).copied())
        .collect();
    let v = call(
        app,
        "POST",
        "/api/v1/prompts",
        Some(json!({"name": NAME, "model": "example-model",
                    "template": [{"role": "system", "content": system},
                                 {"role": "user", "content": "{{question}}"}]})),
    )
    .await;
    assert_eq!(v["version"], n as u64, "{v}");
}

/// A schedule linked to the prompt whose runs wait until the file `release` exists in `dir`.
fn config(dir: &Path) -> Config {
    let gate = dir.join("release");
    Config {
        schedule: vec![ScheduleConfig {
            name: SCHEDULE.into(),
            description: None,
            cron: "0 2 * * *".into(),
            timezone: "UTC".into(),
            command: vec![
                "sh".into(),
                "-c".into(),
                format!(
                    "while [ ! -f '{}' ]; do sleep 0.05; done; echo evaluating $VIGILY_PROMPT",
                    gate.display()
                ),
            ],
            workdir: None,
            env: Default::default(),
            timeout: "60s".into(),
            retries: 0,
            retry_delay: "0s".into(),
            missed: Default::default(),
            enabled: true,
            keep_runs: 200,
            keep_days: 90,
            keep_output: 50,
            prompt: Some(NAME.into()),
        }],
        base_dir: dir.to_path_buf(),
        ..Default::default()
    }
}

async fn runs(records: &MemoryRecords) -> Vec<ScheduleRun> {
    evals::schedule_runs(records, SCHEDULE).await.unwrap()
}

/// Waits until the schedule has `n` runs and none is running; answers their output, oldest first.
async fn finished(records: &MemoryRecords, n: usize) -> Vec<String> {
    for _ in 0..400 {
        let rs = runs(records).await;
        if rs.len() == n && rs.iter().all(|r| r.status != ScheduleRunStatus::Running) {
            let mut out = Vec::new();
            for r in rs.iter().rev() {
                let (stdout, _) = evals::schedule_run_output(records, SCHEDULE, &r.id)
                    .await
                    .unwrap();
                out.push(stdout.trim().to_string());
            }
            return out;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("expected {n} finished runs, have {:?}", runs(records).await);
}

/// Each version's `linked`, newest first.
async fn linked(app: &axum::Router) -> Vec<Value> {
    call(
        app,
        "GET",
        "/api/v1/prompts/support%2Fanswer/versions",
        None,
    )
    .await["versions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["linked"].clone())
        .collect()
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

#[tokio::test]
async fn a_version_that_arrives_while_the_schedule_runs_waits_and_then_starts() {
    let dir = tempfile::tempdir().unwrap();
    let (store, records) = (Arc::new(MemoryStore::new()), Arc::new(MemoryRecords::new()));
    let state = AppState::with(store, records.clone(), config(dir.path()));
    let app = router(state.clone());
    push(&app, 1).await;
    // The first version has nothing to be compared with: nothing starts, and it says so.
    let l = linked(&app).await;
    assert_eq!(l[0]["state"], "first_version", "{l:?}");
    assert!(l[0]["note"]
        .as_str()
        .unwrap()
        .starts_with("No earlier version to compare"));
    assert!(runs(&records).await.is_empty());

    push(&app, 2).await;
    push(&app, 3).await;
    let l = linked(&app).await;
    assert_eq!(
        (l[0]["state"].clone(), l[1]["state"].clone()),
        (json!("pending"), json!("started")),
        "{l:?}"
    );
    assert_eq!(l[0]["schedules"][0]["state"], "pending");
    assert_eq!(runs(&records).await.len(), 1, "v3 waits");
    assert!(prompt_alerts(&app).await.is_empty(), "both alerts are held");

    // The run for v2 ends: v3 starts at once, without waiting for a tick.
    std::fs::write(dir.path().join("release"), "").unwrap();
    let out = finished(&records, 2).await;
    assert_eq!(
        out,
        ["evaluating support/answer@2", "evaluating support/answer@3"]
    );
    let l = linked(&app).await;
    assert_eq!(
        (l[0]["state"].clone(), l[1]["state"].clone()),
        (json!("started"), json!("started")),
        "{l:?}"
    );
    assert!(l[0]["schedules"][0]["run"].is_string());

    // Neither run logged an evaluation: both held alerts go out once the runs ended.
    monitor::check(&state, &Checked::default()).await.unwrap();
    let mut keys: Vec<String> = prompt_alerts(&app)
        .await
        .iter()
        .map(|a| a["dedupe"].as_str().unwrap().to_string())
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "prompt/support/answer/1->2/static",
            "prompt/support/answer/2->3/static"
        ]
    );
}

#[tokio::test]
async fn the_newest_pending_version_takes_the_slot_and_the_one_it_replaced_is_superseded() {
    let dir = tempfile::tempdir().unwrap();
    let (store, records) = (Arc::new(MemoryStore::new()), Arc::new(MemoryRecords::new()));
    let state = AppState::with(store, records.clone(), config(dir.path()));
    let app = router(state.clone());
    for n in 1..=4 {
        push(&app, n).await;
    }
    let l = linked(&app).await;
    let states: Vec<&Value> = l.iter().map(|x| &x["state"]).collect();
    assert_eq!(
        states,
        [
            &json!("pending"),
            &json!("superseded"),
            &json!("started"),
            &json!("first_version")
        ],
        "{l:?}"
    );
    assert_eq!(l[1]["superseded_by"], 4);
    assert_eq!(l[1]["schedules"][0]["superseded_by"], 4);
    assert!(
        l[1]["note"]
            .as_str()
            .unwrap()
            .contains("v4 took its place while prompt-evals was running"),
        "{}",
        l[1]["note"]
    );

    // v3 will not be evaluated: its held alert goes out now, and says why.
    monitor::check(&state, &Checked::default()).await.unwrap();
    let alerts = prompt_alerts(&app).await;
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0]["dedupe"], "prompt/support/answer/2->3/static");
    assert!(
        alerts[0]["detail"]
            .as_str()
            .unwrap()
            .ends_with("v3 was not evaluated: v4 took its place while prompt-evals was running."),
        "{}",
        alerts[0]["detail"]
    );

    std::fs::write(dir.path().join("release"), "").unwrap();
    let out = finished(&records, 2).await;
    assert_eq!(
        out,
        ["evaluating support/answer@2", "evaluating support/answer@4"]
    );
    assert_eq!(linked(&app).await[0]["state"], "started");

    // A watched label moved to the superseded version queues it again.
    call(
        &app,
        "PUT",
        "/api/v1/prompts/support%2Fanswer/labels/production",
        Some(json!({"version": 3})),
    )
    .await;
    let out = finished(&records, 3).await;
    assert_eq!(out[2], "evaluating support/answer@3");
    let l = linked(&app).await;
    assert_eq!(l[1]["state"], "started", "{l:?}");
    assert!(l[1]["superseded_by"].is_null());
}

#[tokio::test]
async fn a_pending_version_survives_an_engine_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (store, records) = (Arc::new(MemoryStore::new()), Arc::new(MemoryRecords::new()));
    let state = AppState::with(store.clone(), records.clone(), config(dir.path()));
    let app = router(state.clone());
    for n in 1..=3 {
        push(&app, n).await;
    }
    assert_eq!(linked(&app).await[0]["state"], "pending");

    // The engine stops while v2's run goes; the next engine marks that run interrupted at start.
    let mut r = runs(&records).await.remove(0);
    r.status = ScheduleRunStatus::Interrupted;
    r.ended_at = Some(vigily_core::now_micros());
    evals::put_schedule_run(&*records, &r).await.unwrap();
    let next = AppState::with(store, records.clone(), config(dir.path()));
    let app = router(next.clone());
    assert_eq!(linked(&app).await[0]["state"], "pending", "kept in storage");

    // Its first monitor tick starts the version that waited.
    monitor::check(&next, &Checked::default()).await.unwrap();
    let l = linked(&app).await;
    assert_eq!(l[0]["state"], "started", "{l:?}");
    let run = l[0]["schedules"][0]["run"].as_str().unwrap().to_string();
    std::fs::write(dir.path().join("release"), "").unwrap();
    for _ in 0..400 {
        let rs = runs(&records).await;
        if rs.iter().all(|r| r.status != ScheduleRunStatus::Running) && rs.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (stdout, _) = evals::schedule_run_output(&*records, SCHEDULE, &run)
        .await
        .unwrap();
    assert_eq!(stdout.trim(), "evaluating support/answer@3");
}
