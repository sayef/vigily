//! Output descriptors: cheap numbers about what an LLM answered, computed when a span is stored
//! and compared between prompt versions like data-drift features.
//!
//! The descriptors (names in [`DESCRIPTORS`]) need no model:
//!
//! - `output_tokens`: the reported output tokens, else the output's word and punctuation tokens
//!   counted as the text checks count them;
//! - `refusal`: 1 when the answer opens with a refusal phrase from [`REFUSAL_PHRASES`] (or the
//!   provider marked it as a refusal), else 0;
//! - `json_valid`: when the prompt version's `response_format` asks for JSON (or the span says
//!   `gen_ai.output.type = json`), 1 when the output parses as JSON, else 0;
//! - `schema_valid`: when `response_format` carries a JSON schema, 1 when the output also
//!   satisfies it (the common keywords; see [`satisfies`]), else 0;
//! - `tool_calls`: the number of tool calls in the output;
//! - `tool_mix`: the distinct tools called, sorted and joined by `+`, or `none`.
//!
//! They are computed before the payload policy drops or cuts the output, and hold numbers and
//! identifiers only, so they are kept in every payload mode. Outputs are read in the shapes the
//! common SDKs and conventions use: plain text, chat messages (OpenAI, OpenTelemetry GenAI
//! `parts`), content blocks (`text` and `tool_use`), OpenAI chat completions and Responses API
//! objects.

use serde_json::{Map, Value};

pub use vigily_api::traces::DESCRIPTORS;

/// Phrases that open a refusal, lower case, with straight apostrophes. A phrase counts when it
/// appears in the answer's first [`REFUSAL_WINDOW`] characters.
pub const REFUSAL_PHRASES: &[&str] = &[
    "i can't help with",
    "i cannot help with",
    "i can't assist with",
    "i cannot assist with",
    "i can't provide",
    "i cannot provide",
    "i can't comply",
    "i cannot comply",
    "i can't do that",
    "i cannot do that",
    "i'm sorry, but i can't",
    "i'm sorry, but i cannot",
    "i am sorry, but i cannot",
    "sorry, i can't",
    "sorry, i cannot",
    "i'm unable to",
    "i am unable to",
    "i'm not able to",
    "i am not able to",
    "i won't be able to",
    "i must decline",
    "i have to decline",
];

/// Whether a descriptor is a share (1 or 0 per output): `refusal`, `json_valid`, `schema_valid`.
pub fn is_share(name: &str) -> bool {
    matches!(name, "refusal" | "json_valid" | "schema_valid")
}

/// How far into an answer a refusal phrase is looked for, in characters.
pub const REFUSAL_WINDOW: usize = 400;

/// The deepest JSON schema or value [`satisfies`] follows; deeper parts are accepted unchecked.
const MAX_DEPTH: usize = 32;

/// What an output is expected to be, from the prompt version's `response_format`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Expect {
    /// The output should be JSON.
    pub json: bool,
    /// The JSON schema it should satisfy.
    pub schema: Option<Value>,
}

impl Expect {
    /// The expectation of a `response_format` parameter: `{"type": "json_object"}`,
    /// `{"type": "json_schema", "json_schema": {"schema": {...}}}` (OpenAI), a bare
    /// `{"type": "json", "schema": {...}}`, or the string `json`.
    pub fn from_response_format(rf: Option<&Value>) -> Self {
        let Some(rf) = rf else {
            return Self::default();
        };
        if let Some(s) = rf.as_str() {
            return Self {
                json: s.eq_ignore_ascii_case("json") || s.eq_ignore_ascii_case("json_object"),
                schema: None,
            };
        }
        let kind = rf.get("type").and_then(Value::as_str).unwrap_or("");
        let schema = rf
            .pointer("/json_schema/schema")
            .or_else(|| rf.get("schema"))
            .filter(|s| s.is_object())
            .cloned();
        Self {
            json: matches!(kind, "json_object" | "json_schema" | "json") || schema.is_some(),
            schema,
        }
    }
}

/// What an output holds: its text, the tools it called, and the structured value when it was
/// not text.
#[derive(Debug, Default)]
struct Extract {
    text: String,
    tools: Vec<String>,
    structured: Option<Value>,
    refusal: bool,
}

impl Extract {
    fn push_text(&mut self, s: &str) {
        if !self.text.is_empty() && !s.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(s);
    }

    fn tool(&mut self, name: Option<&str>) {
        self.tools
            .push(name.filter(|n| is_tool_name(n)).unwrap_or("other").into());
    }
}

/// A tool name kept as a category: an identifier of at most 64 characters (anything else is
/// counted as `other`, since it could be free text).
fn is_tool_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
}

/// Reads one content value: a string, or a list of parts or blocks.
fn content(v: &Value, out: &mut Extract) {
    match v {
        Value::String(s) => out.push_text(s),
        Value::Array(parts) => {
            for p in parts {
                part(p, out);
            }
        }
        Value::Object(_) => part(v, out),
        _ => {}
    }
}

/// One part of a message: text, a tool call, or a refusal.
fn part(p: &Value, out: &mut Extract) {
    let Some(o) = p.as_object() else {
        if let Some(s) = p.as_str() {
            out.push_text(s);
        }
        return;
    };
    let kind = o.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "tool_use" | "tool_call" | "function_call" | "function" => {
            let name = o
                .get("name")
                .or_else(|| p.pointer("/function/name"))
                .and_then(Value::as_str);
            out.tool(name);
        }
        "refusal" => {
            out.refusal = true;
            if let Some(s) = o.get("refusal").and_then(Value::as_str) {
                out.push_text(s);
            }
        }
        _ => {
            if let Some(s) = o
                .get("text")
                .or_else(|| o.get("content"))
                .and_then(Value::as_str)
            {
                out.push_text(s);
            } else if let Some(c) = o.get("content").or_else(|| o.get("parts")) {
                content(c, out);
            }
        }
    }
}

/// One message: its content or parts, its tool calls, and a provider's refusal field.
fn message(m: &Map<String, Value>, out: &mut Extract) {
    if let Some(r) = m.get("refusal").filter(|r| !r.is_null()) {
        out.refusal = true;
        if let Some(s) = r.as_str() {
            out.push_text(s);
        }
    }
    if let Some(c) = m.get("content") {
        content(c, out);
    }
    if let Some(p) = m.get("parts") {
        content(p, out);
    }
    for c in m
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        out.tool(
            c.pointer("/function/name")
                .or_else(|| c.get("name"))
                .and_then(Value::as_str),
        );
    }
    if let Some(f) = m.get("function_call").filter(|f| f.is_object()) {
        out.tool(f.get("name").and_then(Value::as_str));
    }
}

fn is_message(o: &Map<String, Value>) -> bool {
    o.contains_key("role")
        || o.contains_key("tool_calls")
        || o.contains_key("parts")
        || (o.contains_key("content") && o.len() <= 4)
}

/// Reads an output in the shapes listed in the module documentation.
fn extract(v: &Value) -> Extract {
    let mut out = Extract::default();
    match v {
        Value::String(s) => out.text = s.clone(),
        Value::Array(items) => {
            // Chat messages: the assistant's, or every one when no message has a role.
            let roles = items.iter().any(|m| m.get("role").is_some());
            for m in items {
                let role = m.get("role").and_then(Value::as_str);
                if roles && !matches!(role, Some("assistant" | "model")) {
                    continue;
                }
                match m.as_object() {
                    Some(o) if is_message(o) => message(o, &mut out),
                    _ => part(m, &mut out),
                }
            }
        }
        Value::Object(o) => {
            if let Some(choices) = o.get("choices").and_then(Value::as_array) {
                // A chat completion: its first choice.
                if let Some(c) = choices.first() {
                    match c.get("message").and_then(Value::as_object) {
                        Some(m) => message(m, &mut out),
                        None => {
                            if let Some(t) = c.get("text").and_then(Value::as_str) {
                                out.push_text(t);
                            }
                        }
                    }
                }
            } else if let Some(items) = o.get("output").and_then(Value::as_array) {
                // A Responses API object: message items and function calls.
                for it in items {
                    match it.get("type").and_then(Value::as_str) {
                        Some("message") => {
                            if let Some(m) = it.as_object() {
                                message(m, &mut out)
                            }
                        }
                        _ => part(it, &mut out),
                    }
                }
            } else if let Some(m) = o.get("message").and_then(Value::as_object) {
                message(m, &mut out);
            } else if is_message(o) {
                message(o, &mut out);
            } else if let Some(t) = o.get("text").and_then(Value::as_str) {
                out.push_text(t);
            } else {
                // A structured answer: the object itself.
                out.structured = Some(v.clone());
                out.text = v.to_string();
            }
        }
        Value::Null => {}
        other => {
            out.structured = Some(other.clone());
            out.text = other.to_string();
        }
    }
    out
}

/// Whether `text` opens with a refusal phrase.
pub fn is_refusal(text: &str) -> bool {
    let head: String = text
        .chars()
        .take(REFUSAL_WINDOW)
        .map(|c| match c {
            '\u{2019}' | '\u{2018}' => '\'',
            c => c.to_ascii_lowercase(),
        })
        .collect();
    REFUSAL_PHRASES.iter().any(|p| head.contains(p))
}

/// Whether `v` satisfies JSON schema `schema`, for the keywords structured outputs use: `type`,
/// `enum`, `const`, `properties`, `required`, `additionalProperties` (false or a schema), `items`,
/// `minItems`, `maxItems`, `minLength`, `maxLength`, `minimum`, `maximum`, `anyOf`, `oneOf` (at
/// least one matches) and `allOf`. Other keywords (`$ref`, `pattern`, `format`) are not checked.
pub fn satisfies(v: &Value, schema: &Value) -> bool {
    check(v, schema, 0)
}

fn type_matches(v: &Value, t: &str) -> bool {
    match t {
        "null" => v.is_null(),
        "boolean" => v.is_boolean(),
        "object" => v.is_object(),
        "array" => v.is_array(),
        "string" => v.is_string(),
        "number" => v.is_number(),
        "integer" => v.is_i64() || v.is_u64() || v.as_f64().is_some_and(|f| f.fract() == 0.0),
        _ => true,
    }
}

fn check(v: &Value, schema: &Value, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return true;
    }
    let s = match schema {
        Value::Bool(b) => return *b,
        Value::Object(s) => s,
        _ => return true,
    };
    let num = |k: &str| s.get(k).and_then(Value::as_f64);
    match s.get("type") {
        Some(Value::String(t)) if !type_matches(v, t) => return false,
        Some(Value::Array(ts))
            if !ts
                .iter()
                .filter_map(Value::as_str)
                .any(|t| type_matches(v, t)) =>
        {
            return false
        }
        _ => {}
    }
    if let Some(e) = s.get("enum").and_then(Value::as_array) {
        if !e.contains(v) {
            return false;
        }
    }
    if let Some(c) = s.get("const") {
        if c != v {
            return false;
        }
    }
    if let Some(all) = s.get("allOf").and_then(Value::as_array) {
        if !all.iter().all(|x| check(v, x, depth + 1)) {
            return false;
        }
    }
    for k in ["anyOf", "oneOf"] {
        if let Some(any) = s.get(k).and_then(Value::as_array) {
            if !any.iter().any(|x| check(v, x, depth + 1)) {
                return false;
            }
        }
    }
    match v {
        Value::Object(o) => {
            let props = s.get("properties").and_then(Value::as_object);
            for r in s
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if !o.contains_key(r) {
                    return false;
                }
            }
            for (k, x) in o {
                // A property's own schema, else `additionalProperties` (false, or a schema).
                let sub = props
                    .and_then(|p| p.get(k))
                    .or_else(|| s.get("additionalProperties").filter(|a| !a.is_null()));
                if sub.is_some_and(|sub| !check(x, sub, depth + 1)) {
                    return false;
                }
            }
        }
        Value::Array(a) => {
            if num("minItems").is_some_and(|m| (a.len() as f64) < m)
                || num("maxItems").is_some_and(|m| (a.len() as f64) > m)
            {
                return false;
            }
            if let Some(items) = s.get("items").filter(|i| i.is_object() || i.is_boolean()) {
                if !a.iter().all(|x| check(x, items, depth + 1)) {
                    return false;
                }
            }
        }
        Value::String(t) => {
            let n = t.chars().count() as f64;
            if num("minLength").is_some_and(|m| n < m) || num("maxLength").is_some_and(|m| n > m) {
                return false;
            }
        }
        Value::Number(x) => {
            let x = x.as_f64().unwrap_or(f64::NAN);
            if num("minimum").is_some_and(|m| x < m) || num("maximum").is_some_and(|m| x > m) {
                return false;
            }
        }
        _ => {}
    }
    true
}

/// The descriptors of one LLM output. `output` is the span's output as sent (before the payload
/// policy), `output_tokens` its reported usage. Empty when there is neither.
pub fn compute(
    output: Option<&Value>,
    output_tokens: Option<u64>,
    expect: &Expect,
) -> Map<String, Value> {
    let mut d = Map::new();
    let out = output.filter(|o| !o.is_null()).map(extract);
    let tokens = output_tokens.or_else(|| {
        out.as_ref()
            .map(|e| crate::prompt_drift::tokens(&e.text).len() as u64)
    });
    if let Some(t) = tokens {
        d.insert("output_tokens".into(), Value::from(t));
    }
    let Some(e) = out else {
        return d;
    };
    let refusal = e.refusal || is_refusal(&e.text);
    d.insert("refusal".into(), Value::from(u8::from(refusal)));
    if expect.json || expect.schema.is_some() {
        let parsed = match &e.structured {
            Some(v) => Some(v.clone()),
            None => serde_json::from_str::<Value>(e.text.trim()).ok(),
        };
        d.insert("json_valid".into(), Value::from(u8::from(parsed.is_some())));
        if let Some(schema) = &expect.schema {
            let ok = parsed.as_ref().is_some_and(|v| satisfies(v, schema));
            d.insert("schema_valid".into(), Value::from(u8::from(ok)));
        }
    }
    d.insert("tool_calls".into(), Value::from(e.tools.len() as u64));
    let mut tools = e.tools;
    tools.sort();
    tools.dedup();
    let mix = if tools.is_empty() {
        "none".to_string()
    } else {
        tools.join("+")
    };
    d.insert("tool_mix".into(), Value::String(mix));
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn response_formats_set_the_expectation() {
        assert_eq!(Expect::from_response_format(None), Expect::default());
        assert!(Expect::from_response_format(Some(&json!({"type": "json_object"}))).json);
        assert!(!Expect::from_response_format(Some(&json!({"type": "text"}))).json);
        let s = Expect::from_response_format(Some(&json!({
            "type": "json_schema",
            "json_schema": {"name": "answer", "schema": {"type": "object"}}
        })));
        assert!(s.json);
        assert_eq!(s.schema, Some(json!({"type": "object"})));
        assert!(Expect::from_response_format(Some(&json!("json"))).json);
    }

    #[test]
    fn schemas_check_the_common_keywords() {
        let schema = json!({
            "type": "object",
            "required": ["answer", "confidence"],
            "additionalProperties": false,
            "properties": {
                "answer": {"type": "string", "minLength": 1},
                "confidence": {"type": "number", "minimum": 0, "maximum": 1},
                "tags": {"type": "array", "items": {"enum": ["a", "b"]}, "maxItems": 2}
            }
        });
        assert!(satisfies(
            &json!({"answer": "x", "confidence": 0.5}),
            &schema
        ));
        assert!(satisfies(
            &json!({"answer": "x", "confidence": 1, "tags": ["a"]}),
            &schema
        ));
        assert!(!satisfies(&json!({"answer": "x"}), &schema));
        assert!(!satisfies(
            &json!({"answer": "", "confidence": 0.5}),
            &schema
        ));
        assert!(!satisfies(
            &json!({"answer": "x", "confidence": 2}),
            &schema
        ));
        assert!(!satisfies(
            &json!({"answer": "x", "confidence": 0.5, "extra": 1}),
            &schema
        ));
        assert!(!satisfies(
            &json!({"answer": "x", "confidence": 0.5, "tags": ["c"]}),
            &schema
        ));
        assert!(!satisfies(&json!([1]), &schema));
        assert!(satisfies(&json!(3), &json!({"type": ["integer", "null"]})));
        assert!(!satisfies(&json!(3.5), &json!({"type": "integer"})));
        assert!(satisfies(
            &json!("x"),
            &json!({"anyOf": [{"type": "number"}, {"type": "string"}]})
        ));
    }

    #[test]
    fn refusals_are_found_near_the_start() {
        assert!(is_refusal("I’m sorry, but I can’t help with that request."));
        assert!(is_refusal("Sorry, I cannot share that."));
        assert!(!is_refusal("The refund is processed in 5 days."));
        let late = format!("{} I cannot help with that.", "word ".repeat(100));
        assert!(!is_refusal(&late));
    }
}
