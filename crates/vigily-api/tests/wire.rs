//! The wire format is pinned: each answer type reads its golden file (captured from the engine's
//! answers) and writes it back unchanged, keys in the same order. A failing test here means the
//! JSON the web app and the SDK read would change.

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use vigily_api::{chart, evals, ingest, runs, traces};

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}.json", env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// Reads fixture `name` as `T` and writes it back: the same JSON, keys in the same order.
fn same<T: Serialize + DeserializeOwned>(name: &str) {
    let want = fixture(name);
    let typed: T = serde_json::from_value(want.clone())
        .unwrap_or_else(|e| panic!("{name}.json does not read as the type: {e}"));
    let got = serde_json::to_value(&typed).unwrap();
    assert_eq!(
        serde_json::to_string_pretty(&got).unwrap(),
        serde_json::to_string_pretty(&want).unwrap(),
        "{name}.json changed shape"
    );
}

#[test]
fn runs_keep_their_wire_shape() {
    same::<runs::Meta>("meta");
    same::<runs::RunsResponse>("runs");
    same::<runs::RunDetail>("run_detail");
}

#[test]
fn charts_keep_their_wire_shape() {
    same::<chart::ChartResponse>("chart");
    same::<chart::ChartResponse>("chart_aggregate");
}

#[test]
fn evaluations_keep_their_wire_shape() {
    same::<Vec<evals::DatasetInfo>>("datasets");
    same::<evals::DatasetResponse>("dataset");
    same::<evals::ItemsResponse>("run_items");
    same::<evals::CompareResponse>("compare");
    same::<Vec<evals::Alert>>("alerts");
}

#[test]
fn schedules_keep_their_wire_shape() {
    same::<evals::SchedulesResponse>("schedules");
    same::<evals::ScheduleRunsResponse>("schedule_runs");
    same::<evals::ScheduleRunDetail>("schedule_run");
}

#[test]
fn suites_keep_their_wire_shape() {
    same::<Vec<evals::SuiteSummary>>("suites");
    same::<evals::SuiteDetail>("suite");
    same::<evals::DataDriftResponse>("data_drift");
}

/// Answers of a 0.1.0-beta.2 engine, before the drift statistics fields existed: a newer client
/// still reads them, with the new fields at their defaults.
#[test]
fn suites_of_older_engines_still_read() {
    fn reads<T: DeserializeOwned>(name: &str) -> T {
        serde_json::from_value(fixture(name))
            .unwrap_or_else(|e| panic!("{name}.json does not read as the type: {e}"))
    }
    let detail: evals::SuiteDetail = reads("suite_beta2");
    assert_eq!(detail.config.q, vigily_api::drift::DEFAULT_Q);
    assert!(detail.score_meta.is_empty());
    assert!(detail
        .drift
        .iter()
        .all(|d| d.drift.p_adjusted.is_none() && !d.drift.insufficient));
    let suites: Vec<evals::SuiteSummary> = reads("suites_beta2");
    assert!(suites
        .iter()
        .flat_map(|s| &s.behaviour)
        .all(|v| v.mde.is_none()));
    let data: evals::DataDriftResponse = reads("data_drift_beta2");
    assert!(data.thresholds.q.is_none());
    assert!(data.features.iter().all(|f| f.p_adjusted.is_none()));
}

#[test]
fn traces_keep_their_wire_shape() {
    same::<traces::TracesResponse>("traces");
    same::<traces::TraceResponse>("trace");
    same::<traces::TraceResponse>("trace_scored");
}

#[test]
fn errors_keep_their_wire_shape() {
    same::<vigily_api::ErrorBody>("error_not_found");
    same::<vigily_api::ErrorBody>("error_query");
    same::<vigily_api::LegacyErrorBody>("legacy_error_not_found");
    same::<vigily_api::LegacyErrorBody>("legacy_error_query");
    same::<vigily_api::Info>("info");
}

#[test]
fn v1_answers_keep_their_wire_shape() {
    same::<runs::RunsResponse<runs::RunSummary>>("runs_summary");
    same::<runs::SeriesPoints>("series_points");
    same::<runs::PurgeSummary>("purge");
    same::<traces::TracingPolicy>("tracing_policy");
    same::<traces::TracesDeleted>("traces_deleted");
    same::<evals::ScheduleRunStarted>("schedule_run_started");
    same::<vigily_api::ErrorBody>("error_tag_blocks_purge");
}

#[test]
fn writes_keep_their_wire_shape() {
    same::<runs::CreatedRun>("created_run");
    same::<runs::ResumedRun>("resumed_run");
    same::<ingest::IngestBatch>("ingest_batch");
    same::<ingest::IngestReport>("ingest_report");
    same::<evals::CommitDataset>("dataset_commit");
}

#[test]
fn auth_keeps_its_wire_shape() {
    same::<vigily_api::auth::Me>("auth_me");
    same::<vigily_api::auth::Tokens>("auth_tokens");
    same::<vigily_api::auth::CreatedToken>("auth_created_token");
}

#[test]
fn secrets_keep_their_wire_shape() {
    use vigily_api::secrets::{AuditLog, NamedSecret, SecretsStatus};
    same::<SecretsStatus>("secrets");
    same::<SecretsStatus>("secrets_no_key");
    same::<NamedSecret>("secret");
    same::<AuditLog>("audit");
}

#[test]
fn notifications_keep_their_wire_shape() {
    use vigily_api::notifications::{Channels, Deliveries, NewChannel, TestResult, WebhookPayload};
    same::<Channels>("channels");
    same::<NewChannel>("channel_new");
    same::<Deliveries>("deliveries");
    same::<TestResult>("channel_test");
    same::<WebhookPayload>("webhook_payload");
    same::<WebhookPayload>("webhook_payload_prompt");
    same::<Vec<evals::Alert>>("alerts_prompt");
    same::<Vec<evals::Alert>>("alerts_deliveries");
}

#[test]
fn routing_rules_keep_their_wire_shape() {
    use vigily_api::notifications::{Rules, RulesUpdate};
    same::<Rules>("rules");
    same::<Rules>("rules_prompt");
    same::<RulesUpdate>("rules_update");
}

#[test]
fn prompts_keep_their_wire_shape() {
    use vigily_api::prompts::{
        NewPromptVersion, PromptEvents, PromptVersion, PromptVersions, Prompts,
    };
    same::<Prompts>("prompts");
    same::<PromptVersion>("prompt_version");
    same::<PromptVersion>("prompt_version_text");
    same::<PromptVersions>("prompt_versions");
    same::<PromptEvents>("prompt_events");
    same::<NewPromptVersion>("prompt_new");
    same::<vigily_api::prompts::PromptLinks>("prompt_links");
}

#[test]
fn prompt_drift_keeps_its_wire_shape() {
    use vigily_api::prompt_drift::{
        Calibration, EmbeddingsStatus, PromptDrift, PromptDrifts, PromptSettings, PromptTrends,
    };
    same::<PromptDrift>("prompt_drift");
    same::<PromptDrift>("prompt_drift_semantic");
    same::<EmbeddingsStatus>("prompt_embeddings");
    same::<PromptTrends>("prompt_trends");
    same::<Vec<evals::Alert>>("alerts_trend");
    same::<PromptDrift>("prompt_drift_behaviour");
    same::<PromptDrift>("prompt_drift_traces");
    same::<vigily_api::prompt_drift::PromptOutputs>("prompt_outputs");
    same::<PromptDrifts>("prompt_drifts");
    same::<PromptSettings>("prompt_settings");
    same::<Calibration>("prompt_calibration");
    let p: Vec<evals::Alert> = serde_json::from_value(fixture("alerts_prompt")).unwrap();
    assert_eq!(p[0].kind, evals::AlertKind::PromptDrift);
}

#[test]
fn connectors_keep_their_wire_shape() {
    use vigily_api::connectors::{ConnectorLog, Connectors, NewConnector, SyncReport};
    same::<Connectors>("connectors");
    same::<NewConnector>("connector_new");
    same::<ConnectorLog>("connector_log");
    same::<SyncReport>("connector_sync");
}

/// A client of this version lists alerts of kinds a newer engine adds, as `Unknown`.
#[test]
fn alerts_of_unknown_kinds_still_read() {
    let mut alerts = fixture("alerts");
    alerts[0]["kind"] = "kind_from_a_newer_engine".into();
    alerts[1]["kind"] = "connector_failed".into();
    let read: Vec<evals::Alert> = serde_json::from_value(alerts).unwrap();
    assert_eq!(read[0].kind, evals::AlertKind::Unknown);
    assert_eq!(read[1].kind, evals::AlertKind::ConnectorFailed);
}

/// The variable rules the Python SDK follows too (its tests read the same file).
#[test]
fn prompt_variables_follow_the_shared_cases() {
    use vigily_api::prompts::{variables, Template};
    let cases = fixture("prompt_variables");
    for c in cases["cases"].as_array().unwrap() {
        let template = c["template"].as_str().unwrap();
        let want: Vec<String> = serde_json::from_value(c["variables"].clone()).unwrap();
        assert_eq!(variables(template), want, "{template:?}");
        assert_eq!(Template::Text(template.into()).variables(), want);
    }
    let v: vigily_api::prompts::PromptVersion =
        serde_json::from_value(fixture("prompt_version")).unwrap();
    assert_eq!(v.template.variables(), v.variables);
}
