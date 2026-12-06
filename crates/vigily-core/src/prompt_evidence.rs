//! Production evidence of prompt versions: trace scores, and the output descriptors of LLM spans,
//! indexed by the prompt version that produced them.
//!
//! Scores are records `tscore/<trace>/<score id>`, stored with the trace's run as their owner so
//! deleting or purging the run reaches them. Traces that belong to no run are production traffic:
//! their scores and their spans' descriptors are also indexed per prompt version,
//! `pscore/<name>/<version>/<trace>/<score id>` and `pdesc/<name>/<version>/<trace>/<span>` (the
//! name with `/` written `%2F`), so a comparison of two versions reads only their rows.
//!
//! A score counts toward the prompt version its trace names when the score arrives (or, for an
//! imported score, the version its generation used). A trace that is linked to a run later leaves
//! the indexes: eval traffic is judged by its suite, not as production. Deleting a trace deletes
//! its scores and index rows.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::records::RecordStore;
use crate::traces::{valid_id, PayloadMode, TraceSummary, TracingConfig, TRACE};

use vigily_api::prompts::PromptRef;
pub use vigily_api::traces::{ScoreDataType, ScoreIn, ScoresReport, TraceScore};

/// Key prefix of trace scores.
pub const SCORES: &str = "tscore/";
/// Key prefix of the scores of production traces by prompt version.
pub const VERSION_SCORES: &str = "pscore/";
/// Key prefix of the output descriptors of production spans by prompt version.
pub const VERSION_OUTPUTS: &str = "pdesc/";

/// The most scores accepted in one request.
pub const MAX_SCORES_PER_BATCH: usize = 10_000;
/// The longest score name.
pub const MAX_SCORE_NAME: usize = 128;
/// The longest stored category.
pub const MAX_CATEGORY: usize = 64;

/// A prompt name as one key segment.
pub fn esc(name: &str) -> String {
    name.replace('/', "%2F")
}

fn version_prefix(table: &str, p: &PromptRef) -> String {
    format!("{table}{}/{:010}/", esc(&p.name), p.version)
}

/// One score of a production trace, as the version index holds it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexedScore {
    pub trace: String,
    pub name: String,
    pub value: f64,
    /// UTC microseconds: when the score was given.
    pub at: i64,
    /// When the trace started.
    pub trace_at: i64,
}

/// The descriptors of one production span, as the version index holds them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IndexedOutput {
    pub trace: String,
    /// UTC microseconds: when the span started.
    pub at: i64,
    pub d: Map<String, Value>,
}

/// The index row of one span's descriptors.
pub(crate) fn output_row(
    trace: &str,
    span: &str,
    prompt: &PromptRef,
    at: i64,
    d: &Map<String, Value>,
) -> (String, Option<String>, Value) {
    let v = IndexedOutput {
        trace: trace.to_string(),
        at,
        d: d.clone(),
    };
    (
        format!("{}{trace}/{span}", version_prefix(VERSION_OUTPUTS, prompt)),
        None,
        serde_json::to_value(v).unwrap_or(Value::Null),
    )
}

fn decode<T: for<'de> Deserialize<'de>>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|e| Error::Storage(format!("unreadable score record: {e}")))
}

/// A score name: 1 to [`MAX_SCORE_NAME`] characters, no control characters.
fn check_name(name: &str) -> Result<()> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > MAX_SCORE_NAME || n.chars().any(char::is_control) {
        return Err(Error::InvalidArgument(format!(
            "score name {name:?}: use 1 to {MAX_SCORE_NAME} characters without control characters"
        )));
    }
    Ok(())
}

/// `^[A-Za-z0-9_.:-]{1,64}$`: a category kept in `metadata` payload mode.
fn is_category(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_CATEGORY
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The id of a score sent without one: one per trace, span and name.
fn derived_id(s: &ScoreIn) -> String {
    let h = blake3::hash(
        format!(
            "{}\u{0}{}\u{0}{}",
            s.trace_id,
            s.span_id.as_deref().unwrap_or(""),
            s.name.trim()
        )
        .as_bytes(),
    );
    format!("s_{}", &hex(h.as_bytes())[..32])
}

/// A score to store: as sent, with the prompt version it is about when the caller knows it (an
/// imported score's generation), else the trace's first prompt version.
pub struct NewScore {
    pub score: ScoreIn,
    pub prompt: Option<PromptRef>,
}

/// Stores scores of traces from `source` (`api` or `langfuse`) at `now`. A score whose id is
/// stored already replaces it. Categorical values are kept as the trace's payload policy allows:
/// in `metadata` mode only identifier-like categories. Callers serialise writes with ingests (the
/// server holds one lock), so the trace summaries read here are current.
pub async fn put_scores(
    rs: &dyn RecordStore,
    cfg: &TracingConfig,
    scores: Vec<NewScore>,
    source: &str,
    now: i64,
) -> Result<ScoresReport> {
    if scores.len() > MAX_SCORES_PER_BATCH {
        return Err(Error::InvalidArgument(format!(
            "{} scores in one request; send at most {MAX_SCORES_PER_BATCH}",
            scores.len()
        )));
    }
    for n in &scores {
        let s = &n.score;
        if !valid_id(&s.trace_id) {
            return Err(Error::InvalidArgument(format!(
                "trace id {:?}: use 1 to 64 letters, digits, '-' or '_'",
                s.trace_id
            )));
        }
        if let Some(sp) = s.span_id.as_deref().filter(|x| !valid_id(x)) {
            return Err(Error::InvalidArgument(format!(
                "span id {sp:?} is not valid"
            )));
        }
        if let Some(id) = s.id.as_deref().filter(|x| !valid_id(x)) {
            return Err(Error::InvalidArgument(format!(
                "score id {id:?}: use 1 to 64 letters, digits, '-' or '_'"
            )));
        }
        check_name(&s.name)?;
        match &s.value {
            Value::Number(x) if x.as_f64().is_some_and(f64::is_finite) => {}
            Value::Bool(_) | Value::String(_) => {}
            _ => {
                return Err(Error::InvalidArgument(format!(
                    "score {:?}: the value must be a finite number, true or false, or a category",
                    s.name
                )))
            }
        }
    }
    let mut traces: BTreeMap<String, Option<TraceSummary>> = BTreeMap::new();
    let mut rows: Vec<(String, Option<String>, Value)> = Vec::new();
    let mut report = ScoresReport::default();
    for n in scores {
        let s = n.score;
        if !traces.contains_key(&s.trace_id) {
            let sum = match rs.get(&format!("{TRACE}{}", s.trace_id)).await? {
                Some(v) => serde_json::from_value(v).ok(),
                None => None,
            };
            traces.insert(s.trace_id.clone(), sum);
        }
        let sum = traces[&s.trace_id].as_ref();
        let run = sum.and_then(|t| t.run_id.clone());
        let mode = match sum.and_then(|t| t.project.as_deref()) {
            Some(p) => cfg.policy(Some(p)).0,
            None => cfg.strictest().0,
        };
        let (data_type, value, category) = match &s.value {
            Value::Bool(b) => (ScoreDataType::Boolean, Some(f64::from(u8::from(*b))), None),
            Value::Number(x) => (ScoreDataType::Numeric, x.as_f64(), None),
            Value::String(c) => {
                let c = c.trim();
                let keep = match mode {
                    PayloadMode::Metadata => is_category(c),
                    _ => !c.is_empty(),
                };
                let cut: String = c.chars().take(MAX_CATEGORY).collect();
                (ScoreDataType::Categorical, None, keep.then_some(cut))
            }
            _ => continue,
        };
        let id = s.id.clone().unwrap_or_else(|| derived_id(&s));
        let prompt = n
            .prompt
            .filter(|p| p.check().is_ok())
            .or_else(|| sum.and_then(|t| t.prompts.first().cloned()));
        let key = format!("{SCORES}{}/{id}", s.trace_id);
        // A replaced score leaves the index row of its old prompt version.
        if let Some(old) = rs.get(&key).await? {
            if let Ok(old) = decode::<TraceScore>(old) {
                if let Some(p) = old.prompt.filter(|p| Some(p) != prompt.as_ref()) {
                    rows.push((
                        format!("{}{}/{id}", version_prefix(VERSION_SCORES, &p), s.trace_id),
                        None,
                        Value::Null,
                    ));
                }
            }
        }
        let score = TraceScore {
            id: id.clone(),
            trace_id: s.trace_id.clone(),
            span_id: s.span_id.clone(),
            name: s.name.trim().to_string(),
            data_type,
            value,
            category,
            source: source.to_string(),
            at: s.at.unwrap_or(now),
            prompt: prompt.clone(),
        };
        rows.push((
            key,
            run.clone(),
            serde_json::to_value(&score).map_err(|e| Error::Storage(e.to_string()))?,
        ));
        report.accepted += 1;
        if let (None, Some(p), Some(v)) = (&run, &prompt, value) {
            let ix = IndexedScore {
                trace: s.trace_id.clone(),
                name: score.name.clone(),
                value: v,
                at: score.at,
                trace_at: sum.map_or(score.at, |t| t.start_time),
            };
            rows.push((
                format!("{}{}/{id}", version_prefix(VERSION_SCORES, p), s.trace_id),
                None,
                serde_json::to_value(ix).map_err(|e| Error::Storage(e.to_string()))?,
            ));
            report.linked += 1;
        }
    }
    if !rows.is_empty() {
        rs.put_owned(rows).await?;
    }
    Ok(report)
}

/// The scores of one trace, oldest first.
pub async fn scores_of_trace(rs: &dyn RecordStore, trace: &str) -> Result<Vec<TraceScore>> {
    if !valid_id(trace) {
        return Ok(Vec::new());
    }
    let mut out: Vec<TraceScore> = rs
        .scan(&format!("{SCORES}{trace}/"))
        .await?
        .into_iter()
        .filter_map(|(_, v)| serde_json::from_value(v).ok())
        .collect();
    out.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
    Ok(out)
}

/// The rows that take a trace out of the version indexes (every prompt version it names).
pub(crate) async fn unindex_rows(
    rs: &dyn RecordStore,
    trace: &str,
    prompts: &[PromptRef],
) -> Result<Vec<(String, Option<String>, Value)>> {
    let mut rows = Vec::new();
    for p in prompts {
        for table in [VERSION_SCORES, VERSION_OUTPUTS] {
            for k in rs
                .keys(&format!("{}{trace}/", version_prefix(table, p)))
                .await?
            {
                rows.push((k, None, Value::Null));
            }
        }
    }
    Ok(rows)
}

/// The rows that move a trace's scores under run `run` (deleting the unowned copies) and take
/// the trace out of the version indexes: a trace linked to a run is eval traffic.
pub(crate) async fn link_rows(
    rs: &dyn RecordStore,
    trace: &str,
    prompts: &[PromptRef],
    run: &str,
) -> Result<Vec<(String, Option<String>, Value)>> {
    let mut rows = unindex_rows(rs, trace, prompts).await?;
    for (k, v) in rs.scan(&format!("{SCORES}{trace}/")).await? {
        rows.push((k.clone(), None, Value::Null));
        rows.push((k, Some(run.to_string()), v));
    }
    Ok(rows)
}

/// The rows that delete a trace's scores and index rows.
pub(crate) async fn delete_rows(
    rs: &dyn RecordStore,
    sum: &TraceSummary,
) -> Result<Vec<(String, Option<String>, Value)>> {
    let mut rows = unindex_rows(rs, &sum.id, &sum.prompts).await?;
    for k in rs.keys(&format!("{SCORES}{}/", sum.id)).await? {
        rows.push((k, sum.run_id.clone(), Value::Null));
    }
    Ok(rows)
}

/// The scores of production traces of prompt version `p`.
pub async fn version_scores(rs: &dyn RecordStore, p: &PromptRef) -> Result<Vec<IndexedScore>> {
    Ok(rs
        .scan(&version_prefix(VERSION_SCORES, p))
        .await?
        .into_iter()
        .filter_map(|(_, v)| serde_json::from_value(v).ok())
        .collect())
}

/// The output descriptors of production spans of prompt version `p`.
pub async fn version_outputs(rs: &dyn RecordStore, p: &PromptRef) -> Result<Vec<IndexedOutput>> {
    Ok(rs
        .scan(&version_prefix(VERSION_OUTPUTS, p))
        .await?
        .into_iter()
        .filter_map(|(_, v)| serde_json::from_value(v).ok())
        .collect())
}

/// How many index rows a prompt version has, scores and outputs: a cheap signature of its
/// production evidence.
pub async fn version_count(rs: &dyn RecordStore, p: &PromptRef) -> Result<usize> {
    Ok(rs.keys(&version_prefix(VERSION_SCORES, p)).await?.len()
        + rs.keys(&version_prefix(VERSION_OUTPUTS, p)).await?.len())
}
