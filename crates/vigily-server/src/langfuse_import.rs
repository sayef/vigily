//! The optional Langfuse imports: generations that used a prompt, as vigily traces, and their
//! scores, as trace scores. Both are off by default (`settings.import.traces`, `.scores`).
//!
//! # Traces
//! `GET /api/public/v2/observations?type=GENERATION&fromStartTime=&toStartTime=` with cursor
//! pagination (`meta.cursor`; a page may be empty and still carry a cursor, so pages are read until
//! the cursor is absent), 1 000 observations a page. The request names the field groups it reads
//! (`fields=core,basic,time,usage,model,prompt,metadata,metrics`, and `io` with payloads): fields of
//! a group not requested are absent, not null. Self-hosted Langfuse before v3 has no v2 endpoint;
//! on 404 the import uses `GET /api/public/observations` with page numbers instead. Langfuse Cloud
//! removed that deprecated v1 endpoint (and the v1 and v2 score lists) on 2026-11-16, so the
//! fallbacks only matter for self-hosted instances.
//! Generations without a prompt, or whose prompt the connector's filter leaves out, are skipped.
//!
//! Each generation becomes one span of a trace with `source: langfuse`:
//!
//! | Langfuse                                   | vigily                                        |
//! |--------------------------------------------|-----------------------------------------------|
//! | `traceId`, `id`, `parentObservationId`     | trace, span and parent ids, `lf_<id>`         |
//! | `name`, `startTime`, `endTime`             | name, start and end                           |
//! | `latency` (`metrics`)                      | the end, only when `endTime` is absent        |
//! | `completionStartTime` − `startTime`        | attribute `langfuse.time_to_first_token_ms`   |
//! | `timeToFirstToken` (`metrics`)             | the same, only when `completionStartTime` is absent |
//!
//! The timestamps win because their unit is unambiguous. Langfuse does not document the unit of
//! `latency` and `timeToFirstToken`; the fallbacks assume seconds.
//! | `model` (or `providedModelName`)           | model; vigily prices it from its price table  |
//! | `usageDetails` (or `usage`)                | input, output and cached tokens               |
//! | `totalCost` (or `costDetails.total`)       | attribute `langfuse.cost`                     |
//! | `level: ERROR`, `statusMessage`            | status `error` and the error message          |
//! | `promptName`, `promptVersion`              | the link to `langfuse/<connector>/<name>`     |
//! | `modelParameters`                          | attributes `gen_ai.request.<key>`             |
//! | `metadata`                                 | attributes `langfuse.metadata.<key>`          |
//! | `environment`                              | attribute `langfuse.environment`              |
//! | `input`, `output` (with `import.payloads`) | input and output                              |
//!
//! The spans go through the same ingest as traces sent to vigily: the payload policy (of
//! `import.project`, else the strictest configured), the price table, and the output descriptors.
//! Inputs and outputs are requested only with `import.payloads`; without it, imported traces hold
//! metadata only, and their descriptors are the output token counts. Ids are derived from the
//! upstream ids, so a generation read twice is stored once.
//!
//! # Scores
//! `GET /api/public/v3/scores?fromTimestamp=&toTimestamp=` with cursor pagination, 100 a page (on
//! 404, `GET /api/public/v2/scores` with page numbers). A score is kept when its trace was
//! imported: numeric and boolean scores feed behavioural verdicts from traces, categorical ones
//! are stored as their category (as the payload policy allows). Comments are not imported. Scores
//! are read only up to the time the trace import has reached, so a score never arrives before its
//! trace.
//!
//! # Budget
//! Observations and scores count against `settings.max_requests_per_minute` (20 by default, under
//! the 30 a minute of Langfuse Cloud's Hobby plan): requests are spaced evenly, and one sync sends
//! at most that many. An import larger than one sync's budget keeps its position (window and
//! cursor) and continues at the next sync. The first import reaches back [`BACKFILL_DAYS`] days.
//! A 429 answer's `Retry-After` is waited for, as for every request.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use vigily_api::connectors::{
    imported_id, imported_name, ImportProgress, LogKind, LogLevel, SyncCounts, BACKFILL_DAYS,
    LANGFUSE_SOURCE,
};
use vigily_api::prompts::PromptRef;
use vigily_api::traces::{ScoreIn, SpanIn, Usage};
use vigily_core::prompt_evidence::NewScore;
use vigily_core::traces::valid_id;

use crate::connectors::{self, ConnectorRecord};
use crate::langfuse::Client;
use crate::AppState;

const STATE_PREFIX: &str = "connector-import/";

/// Observations per page (the v2 maximum).
pub const OBSERVATIONS_PAGE: u32 = 1_000;
/// Observations per page of the v1 fallback, and scores per page.
pub const SCORES_PAGE: u32 = 100;

/// Each window starts this long before the previous one ended: generations and scores Langfuse
/// ingests late are read again (and stored once).
const OVERLAP: i64 = 5 * 60 * 1_000_000;

const DAY: i64 = 86_400_000_000;

/// A window being read page by page.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Window {
    /// UTC microseconds, `[from, to)`.
    from: i64,
    to: i64,
    /// The next page's cursor (cursor pagination).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
    /// The next page's number (page pagination of the fallback endpoints).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page: Option<u32>,
}

/// How far a connector's imports have come: `connector-import/<id>`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImportState {
    #[serde(default)]
    backfill_from: Option<i64>,
    #[serde(default)]
    traces_until: Option<i64>,
    #[serde(default)]
    traces: Option<Window>,
    #[serde(default)]
    scores_until: Option<i64>,
    #[serde(default)]
    scores: Option<Window>,
    /// The source has no v2 observations (or v3 scores) endpoint: use the fallback.
    #[serde(default)]
    observations_v1: bool,
    #[serde(default)]
    scores_v2: bool,
}

impl ImportState {
    /// The progress the API shows.
    pub fn progress(&self) -> ImportProgress {
        ImportProgress {
            traces_until: self.traces_until,
            scores_until: self.scores_until,
            backfill_from: self.backfill_from,
            pending: self.traces.is_some() || self.scores.is_some(),
        }
    }
}

/// The stored import state of connector `id`, when it has one.
pub async fn state_of(state: &AppState, id: &str) -> Option<ImportState> {
    state
        .records
        .get(&format!("{STATE_PREFIX}{id}"))
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
}

/// The key prefix of import states, for removing a connector's.
pub fn state_key(id: &str) -> String {
    format!("{STATE_PREFIX}{id}")
}

async fn save(state: &AppState, id: &str, s: &ImportState) -> Result<(), String> {
    let v = serde_json::to_value(s).map_err(|e| e.to_string())?;
    state
        .records
        .put(vec![(state_key(id), v)])
        .await
        .map_err(|e| e.to_string())?;
    state.records.flush().await.map_err(|e| e.to_string())
}

fn iso(micros: i64) -> String {
    chrono::DateTime::from_timestamp_micros(micros)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn micros(v: Option<&Value>) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(v?.as_str()?)
        .ok()
        .map(|d| d.timestamp_micros())
}

fn str_of<'a>(o: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| o.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

fn num_of(o: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|k| {
        let v = o.get(*k)?;
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    })
}

/// Token usage from `usageDetails` (`input`, `output`, cached input under the providers' names) or
/// the older `usage` (`input`/`output`, or `promptTokens`/`completionTokens`).
fn usage(o: &Map<String, Value>) -> Option<Usage> {
    let tokens = |m: &Map<String, Value>, keys: &[&str]| {
        num_of(m, keys).filter(|x| *x >= 0.0).map(|x| x as u64)
    };
    let from = |m: &Map<String, Value>| Usage {
        input_tokens: tokens(
            m,
            &["input", "promptTokens", "prompt_tokens", "input_tokens"],
        ),
        output_tokens: tokens(
            m,
            &[
                "output",
                "completionTokens",
                "completion_tokens",
                "output_tokens",
            ],
        ),
        cached_tokens: tokens(
            m,
            &[
                "input_cached_tokens",
                "cache_read_input_tokens",
                "input_cache_read",
                "cached_tokens",
            ],
        ),
    };
    ["usageDetails", "usage"]
        .iter()
        .filter_map(|k| o.get(*k).and_then(Value::as_object))
        .map(from)
        .find(|u| !u.is_empty())
}

/// What became of one observation.
enum Mapped {
    Span(Box<SpanIn>),
    /// Not a generation with a prompt the connector imports.
    Skipped,
}

/// One Langfuse observation as a span to ingest (see the module documentation).
fn to_span(c: &ConnectorRecord, v: &Value) -> Mapped {
    let Some(o) = v.as_object() else {
        return Mapped::Skipped;
    };
    let (Some(id), Some(trace), Some(start)) = (
        str_of(o, &["id"]),
        str_of(o, &["traceId"]),
        micros(o.get("startTime")),
    ) else {
        return Mapped::Skipped;
    };
    if o.get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.eq_ignore_ascii_case("generation"))
    {
        return Mapped::Skipped;
    }
    let Some(prompt_name) = str_of(o, &["promptName"]).filter(|n| c.wants(n)) else {
        return Mapped::Skipped;
    };
    let Some(version) = num_of(o, &["promptVersion"])
        .filter(|v| *v >= 1.0 && v.fract() == 0.0 && *v <= f64::from(u32::MAX))
        .map(|v| v as u32)
    else {
        return Mapped::Skipped;
    };
    let mut attributes = Map::new();
    attributes.insert("langfuse.observation.id".into(), Value::String(id.into()));
    // The answer carries `totalCost`; there is no `calculatedTotalCost` in v2.
    if let Some(cost) = num_of(o, &["totalCost"]).or_else(|| {
        o.get("costDetails")
            .and_then(Value::as_object)
            .and_then(|m| num_of(m, &["total"]))
    }) {
        attributes.insert("langfuse.cost".into(), Value::from(cost));
    }
    if let Some(e) = str_of(o, &["environment"]) {
        attributes.insert("langfuse.environment".into(), Value::String(e.into()));
    }
    // Time to first token from the timestamps (the `time` group), else `timeToFirstToken` (the
    // `metrics` group). Langfuse does not document that field's unit; seconds is assumed.
    let ttft_ms = micros(o.get("completionStartTime"))
        .map(|first| (first - start) as f64 / 1000.0)
        .or_else(|| {
            num_of(o, &["timeToFirstToken"])
                .filter(|s| s.is_finite())
                .map(|s| s * 1000.0)
        });
    if let Some(ms) = ttft_ms {
        attributes.insert(
            "langfuse.time_to_first_token_ms".into(),
            Value::from(ms.max(0.0)),
        );
    }
    // The end from `endTime`, else start plus `latency` (the `metrics` group). Langfuse does not
    // document that field's unit; seconds is assumed.
    let end_time = micros(o.get("endTime")).or_else(|| {
        num_of(o, &["latency"])
            .filter(|s| s.is_finite() && *s >= 0.0)
            .map(|s| start + (s * 1_000_000.0) as i64)
    });
    for (k, x) in o
        .get("modelParameters")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        if !x.is_null() {
            attributes.insert(format!("gen_ai.request.{k}"), x.clone());
        }
    }
    for (k, x) in o
        .get("metadata")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        attributes.insert(format!("langfuse.metadata.{k}"), x.clone());
    }
    let error = o.get("level").and_then(Value::as_str) == Some("ERROR");
    let payloads = c.settings.import.payloads;
    Mapped::Span(Box::new(SpanIn {
        trace_id: imported_id(trace),
        span_id: imported_id(id),
        parent_id: str_of(o, &["parentObservationId"]).map(imported_id),
        name: str_of(o, &["name"]).unwrap_or("generation").to_string(),
        kind: Some("llm".into()),
        start_time: start,
        end_time,
        status: Some(if error { "error" } else { "ok" }.into()),
        error: error.then(|| str_of(o, &["statusMessage"]).unwrap_or("error").to_string()),
        attributes,
        run_id: None,
        eval_item: None,
        project: c.settings.import.project.clone(),
        model: str_of(o, &["model", "providedModelName"]).map(str::to_string),
        provider: None,
        // Payloads only when the connector imports them: never passed on otherwise, even if
        // the source sent them.
        input: o.get("input").filter(|x| payloads && !x.is_null()).cloned(),
        output: o
            .get("output")
            .filter(|x| payloads && !x.is_null())
            .cloned(),
        usage: usage(o),
        prompt: Some(PromptRef {
            name: imported_name(&c.name, prompt_name),
            version,
        }),
        source: Some(LANGFUSE_SOURCE.into()),
    }))
}

/// One Langfuse score as a score to store, when its trace was imported.
async fn to_score(state: &AppState, v: &Value) -> Option<NewScore> {
    let o = v.as_object()?;
    let (id, trace) = (str_of(o, &["id"])?, str_of(o, &["traceId"])?);
    let trace_id = imported_id(trace);
    if !valid_id(&trace_id)
        || state
            .records
            .get(&format!("{}{trace_id}", vigily_core::traces::TRACE))
            .await
            .ok()
            .flatten()
            .is_none()
    {
        return None;
    }
    let value = match o
        .get("dataType")
        .and_then(Value::as_str)
        .unwrap_or("NUMERIC")
    {
        "BOOLEAN" => Value::Bool(num_of(o, &["value"])? != 0.0),
        "CATEGORICAL" => Value::String(str_of(o, &["stringValue"])?.to_string()),
        _ => Value::from(num_of(o, &["value"]).filter(|x| x.is_finite())?),
    };
    Some(NewScore {
        score: ScoreIn {
            trace_id,
            span_id: str_of(o, &["observationId"]).map(imported_id),
            name: str_of(o, &["name"])?.to_string(),
            value,
            id: Some(imported_id(id)),
            at: micros(o.get("timestamp")),
        },
        prompt: None,
    })
}

/// A page: its rows, and where the next one starts (`None` at the end).
struct Page {
    rows: Vec<Value>,
    next: Option<Window>,
}

/// Reads the next page of `w` from `path` (cursor pagination) or `fallback` (page numbers).
async fn page(
    client: &Client,
    path: &str,
    base: &[(&str, String)],
    limit: u32,
    w: &Window,
    paged: bool,
) -> Result<Option<Page>, String> {
    let mut q: Vec<(&str, String)> = base.to_vec();
    q.push(("limit", limit.to_string()));
    if paged {
        q.push(("page", w.page.unwrap_or(1).to_string()));
    } else if let Some(c) = &w.cursor {
        q.push(("cursor", c.clone()));
    }
    let Some(v) = client.limited(path, &q).await? else {
        return Ok(None);
    };
    let rows = v
        .get("data")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| format!("{path} answered without a data list"))?;
    let meta = v.get("meta");
    let next = if paged {
        let page = w.page.unwrap_or(1);
        let total = meta
            .and_then(|m| m.get("totalPages"))
            .and_then(Value::as_u64);
        let more = match total {
            Some(t) => u64::from(page) < t,
            None => rows.len() as u32 >= limit,
        };
        (more && !rows.is_empty()).then(|| Window {
            page: Some(page + 1),
            ..w.clone()
        })
    } else {
        meta.and_then(|m| m.get("cursor"))
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(|c| Window {
                cursor: Some(c.to_string()),
                ..w.clone()
            })
    };
    Ok(Some(Page { rows, next }))
}

/// Runs the trace import, then the score import, of connector `c` within the client's budget.
/// Progress is saved after every page, so an error loses nothing already read.
pub async fn import(
    state: &AppState,
    c: &ConnectorRecord,
    client: &Client,
    counts: &mut SyncCounts,
    now: i64,
) -> Result<(), String> {
    let mut st = state_of(state, &c.id).await.unwrap_or_default();
    let backfill = *st
        .backfill_from
        .get_or_insert(now - i64::from(BACKFILL_DAYS) * DAY);
    // Traces: windows from where the import stands to the sync's start.
    let mut pages = 0u32;
    loop {
        let w = match st.traces.clone() {
            Some(w) => w,
            None => {
                let from = st
                    .traces_until
                    .map_or(backfill, |t| (t - OVERLAP).max(backfill));
                if from >= now {
                    break;
                }
                Window {
                    from,
                    to: now,
                    ..Default::default()
                }
            }
        };
        if client.budget_left() == 0 {
            st.traces = Some(w);
            break;
        }
        let mut base = vec![
            ("type", "GENERATION".to_string()),
            ("fromStartTime", iso(w.from)),
            ("toStartTime", iso(w.to)),
        ];
        let (path, limit) = if st.observations_v1 {
            ("/api/public/observations", SCORES_PAGE)
        } else {
            let mut fields = "core,basic,time,usage,model,prompt,metadata,metrics".to_string();
            if c.settings.import.payloads {
                fields.push_str(",io");
            }
            base.push(("fields", fields));
            ("/api/public/v2/observations", OBSERVATIONS_PAGE)
        };
        let got = page(client, path, &base, limit, &w, st.observations_v1).await;
        let p = match got {
            Ok(Some(p)) => p,
            Ok(None) if !st.observations_v1 => {
                st.observations_v1 = true;
                connectors::log(
                    state,
                    &c.id,
                    LogLevel::Info,
                    LogKind::Import,
                    None,
                    None,
                    "the source has no v2 observations endpoint; reading /api/public/observations \
                     instead"
                        .into(),
                )
                .await;
                st.traces = Some(Window {
                    page: None,
                    cursor: None,
                    ..w
                });
                continue;
            }
            Ok(None) => {
                save(state, &c.id, &st).await?;
                return Err(format!(
                    "{} has no observations endpoint: check the host",
                    crate::langfuse::origin(&c.settings.host)
                ));
            }
            Err(e) => {
                st.traces = Some(w);
                save(state, &c.id, &st).await?;
                return Err(e);
            }
        };
        pages += 1;
        let spans: Vec<SpanIn> = p
            .rows
            .iter()
            .filter_map(|v| match to_span(c, v) {
                Mapped::Span(s) => Some(*s),
                Mapped::Skipped => None,
            })
            .collect();
        if !spans.is_empty() {
            let report = crate::traces_api::store(state, spans)
                .await
                .map_err(|e| format!("imported spans were refused: {}", e.code()))?;
            counts.traces += report.new_traces as u32;
            counts.spans += report.accepted as u32;
        }
        match p.next {
            Some(next) => st.traces = Some(next),
            None => {
                st.traces = None;
                st.traces_until = Some(w.to);
            }
        }
        save(state, &c.id, &st).await?;
        if st.traces.is_none() {
            break;
        }
    }
    let mut scores_pages = 0u32;
    // Scores: only up to where the traces are complete, so their traces are stored.
    if c.settings.import.scores && st.traces.is_none() {
        let until = st.traces_until.unwrap_or(backfill);
        loop {
            let w = match st.scores.clone() {
                Some(w) => w,
                None => {
                    let from = st
                        .scores_until
                        .map_or(backfill, |t| (t - OVERLAP).max(backfill));
                    if from >= until {
                        break;
                    }
                    Window {
                        from,
                        to: until,
                        ..Default::default()
                    }
                }
            };
            if client.budget_left() == 0 {
                st.scores = Some(w);
                break;
            }
            let base = vec![("fromTimestamp", iso(w.from)), ("toTimestamp", iso(w.to))];
            let path = if st.scores_v2 {
                "/api/public/v2/scores"
            } else {
                "/api/public/v3/scores"
            };
            let p = match page(client, path, &base, SCORES_PAGE, &w, st.scores_v2).await {
                Ok(Some(p)) => p,
                Ok(None) if !st.scores_v2 => {
                    st.scores_v2 = true;
                    st.scores = Some(Window {
                        page: None,
                        cursor: None,
                        ..w
                    });
                    continue;
                }
                Ok(None) => {
                    save(state, &c.id, &st).await?;
                    return Err(format!(
                        "{} has no scores endpoint: check the host",
                        crate::langfuse::origin(&c.settings.host)
                    ));
                }
                Err(e) => {
                    st.scores = Some(w);
                    save(state, &c.id, &st).await?;
                    return Err(e);
                }
            };
            scores_pages += 1;
            let mut new = Vec::new();
            for v in &p.rows {
                if let Some(s) = to_score(state, v).await {
                    new.push(s);
                }
            }
            if !new.is_empty() {
                let report = crate::traces_api::store_scores(state, new, LANGFUSE_SOURCE)
                    .await
                    .map_err(|e| format!("imported scores were refused: {}", e.code()))?;
                counts.scores += report.accepted as u32;
            }
            match p.next {
                Some(next) => st.scores = Some(next),
                None => {
                    st.scores = None;
                    st.scores_until = Some(w.to);
                }
            }
            save(state, &c.id, &st).await?;
            if st.scores.is_none() {
                break;
            }
        }
    }
    save(state, &c.id, &st).await?;
    if pages + scores_pages > 0 && (st.traces.is_some() || st.scores.is_some()) {
        connectors::log(
            state,
            &c.id,
            LogLevel::Info,
            LogKind::Import,
            None,
            None,
            format!(
                "import paused at this sync's budget of {} requests: {} trace and {} score \
                 pages read; it continues at the next sync",
                c.settings.max_requests_per_minute, pages, scores_pages
            ),
        )
        .await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn generations_map_onto_spans() {
        let c = ConnectorRecord::test("team");
        let obs = json!({
            "id": "obs-1", "traceId": "trace-1", "type": "GENERATION", "name": "answer",
            "startTime": "2026-11-20T10:00:00.000Z", "endTime": "2026-11-20T10:00:01.500Z",
            "completionStartTime": "2026-11-20T10:00:00.300Z",
            "model": "example-model", "modelParameters": {"temperature": 0.2, "max_tokens": 300},
            "usageDetails": {"input": 120, "output": 40, "total": 160},
            "totalCost": 0.0021, "level": "DEFAULT", "environment": "production",
            "promptName": "support/answer", "promptVersion": 3,
            "metadata": {"tenant": "example"},
            "input": [{"role": "user", "content": "Question A"}], "output": "Answer A"
        });
        let Mapped::Span(s) = to_span(&c, &obs) else {
            panic!("a generation with a prompt maps")
        };
        assert_eq!(s.trace_id, "lf_trace-1");
        assert_eq!(s.span_id, "lf_obs-1");
        assert_eq!(s.start_time, 1_795_168_800_000_000);
        assert_eq!(s.end_time, Some(1_795_168_801_500_000));
        assert_eq!(s.model.as_deref(), Some("example-model"));
        let u = s.usage.as_ref().unwrap();
        assert_eq!((u.input_tokens, u.output_tokens), (Some(120), Some(40)));
        assert_eq!(s.attributes["langfuse.cost"], json!(0.0021));
        assert_eq!(s.attributes["gen_ai.request.temperature"], json!(0.2));
        assert_eq!(s.attributes["langfuse.metadata.tenant"], json!("example"));
        assert_eq!(
            s.attributes["langfuse.time_to_first_token_ms"],
            json!(300.0)
        );
        let p = s.prompt.as_ref().unwrap();
        assert_eq!(
            (p.name.as_str(), p.version),
            ("langfuse/team/support/answer", 3)
        );
        assert_eq!(s.source.as_deref(), Some("langfuse"));
        // Payloads are off by default: never passed on.
        assert!(s.input.is_none() && s.output.is_none());
        let mut with = c.clone();
        with.settings.import.payloads = true;
        let Mapped::Span(s) = to_span(&with, &obs) else {
            panic!()
        };
        assert_eq!(s.output, Some(json!("Answer A")));
        // Timestamps win over the `metrics` group, whose unit is assumed to be seconds.
        let mut both = obs.clone();
        both["timeToFirstToken"] = json!(0.25);
        both["latency"] = json!(2.0);
        let Mapped::Span(s) = to_span(&c, &both) else {
            panic!()
        };
        assert_eq!(
            s.attributes["langfuse.time_to_first_token_ms"],
            json!(300.0)
        );
        assert_eq!(s.end_time, Some(1_795_168_801_500_000));
        // Without the timestamps, the `metrics` fields are the fallback.
        let mut metrics = both.clone();
        for k in ["endTime", "completionStartTime"] {
            metrics.as_object_mut().unwrap().remove(k);
        }
        let Mapped::Span(s) = to_span(&c, &metrics) else {
            panic!()
        };
        assert_eq!(
            s.attributes["langfuse.time_to_first_token_ms"],
            json!(250.0)
        );
        assert_eq!(s.end_time, Some(1_795_168_802_000_000));
        // Without either, neither is there.
        let mut bare = metrics.clone();
        for k in ["timeToFirstToken", "latency", "completionStartTime"] {
            bare.as_object_mut().unwrap().remove(k);
        }
        let Mapped::Span(s) = to_span(&c, &bare) else {
            panic!()
        };
        assert!(s
            .attributes
            .get("langfuse.time_to_first_token_ms")
            .is_none());
        assert_eq!(s.end_time, None);
        // Errors, other types and generations without a prompt.
        let mut err = obs.clone();
        err["level"] = json!("ERROR");
        err["statusMessage"] = json!("TimeoutError: upstream");
        let Mapped::Span(s) = to_span(&c, &err) else {
            panic!()
        };
        assert_eq!(s.status.as_deref(), Some("error"));
        let mut span = obs.clone();
        span["type"] = json!("SPAN");
        assert!(matches!(to_span(&c, &span), Mapped::Skipped));
        let mut none = obs.clone();
        none["promptName"] = Value::Null;
        assert!(matches!(to_span(&c, &none), Mapped::Skipped));
        let mut filtered = c.clone();
        filtered.settings.prompts = vec!["triage*".into()];
        assert!(matches!(to_span(&filtered, &obs), Mapped::Skipped));
    }
}
