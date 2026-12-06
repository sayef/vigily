//! Prompt drift: how much a prompt changed between two versions (the static checks), the pairs
//! of versions the engine compares, and where verdicts and settings are kept.
//!
//! **Checks**, cheapest first; each gives a [`DriftLevel`], and a verdict's level is the highest:
//!
//! 1. *Structural*: the kind, the message roles in order, the system message, the variables, the
//!    placeholders, few-shot examples (chat: user/assistant pairs before the last user message;
//!    text: blocks opened by lines such as `Example:` or `Q:`) and output-format instructions
//!    (`response_format`, `tools` and functions in params or config, compared as canonical JSON;
//!    phrases such as "respond in JSON" or a code fence in the text). See [`structural`].
//! 2. *Text*: each message against its counterpart (by role and position, else by best match):
//!    after Unicode NFC, `\r\n` → `\n`, trailing whitespace stripped, runs of spaces collapsed and
//!    every `{{variable}}` written `{{}}`, the token Levenshtein distance divided by the longer
//!    token count. `cosmetic` when only whitespace or letter case differ, `minor` below 0.05,
//!    `moderate` below 0.25, `major` from 0.25. A renamed variable is a structural finding, not a
//!    text one. See [`text`].
//! 3. *Parameters*: a changed model is `major`; temperature moved by 0.3 or more, or to or from
//!    0, is `moderate`; a lowered or new `max_tokens` is `moderate`; anything else is `minor`. See
//!    [`parameters`].
//! 4. *Semantic*, only with an embeddings provider: the meaning of each paragraph against its
//!    best counterpart. See [`crate::semantic`]; [`with_semantic`] adds it to a verdict.
//!
//! Edit size predicts the effect of a change poorly, so these levels sort and explain changes;
//! they never say whether a version is better. Only evaluations say that.
//!
//! **Pairs.** When a version is created, or a watched label moves to it, the engine compares it
//! with the version before it (`previous`), with the version each watched label points at
//! (`label:<label>`; for a move, the version the label left), and with the last evaluated version
//! below it (`cumulative`; without one, the version `production` pointed at `cumulative_days`
//! ago). Pairs of the same two versions are compared once ([`pairs`]).
//!
//! **Keys.** `prd/{name}/{from:010}/{to:010}` holds a verdict ([`PromptDrift`], without its diff
//! blocks) with the digest of the thresholds it used; a verdict whose digest differs is computed
//! again. `prs/{name}` holds the prompt's last summary, `prompts/settings` the settings.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;
use vigily_api::prompts::{
    variable_refs, ChatEntry, Prompt, PromptAction, PromptEvent, PromptKind, PromptVersion,
    Template, DEFAULT_LABEL,
};

use crate::error::{Error, Result};
use crate::evals::canonical_json;
use crate::records::RecordStore;
use crate::stats;

pub use vigily_api::prompt_drift::*;

/// The version of the static checks; part of every config digest, so a change to the algorithms
/// recomputes cached verdicts.
pub const STATIC_CHECKS: &str = "static/1";

/// At most this many explanation lines.
pub const MAX_EXPLANATION: usize = 6;

/// Above this many candidate pairs per role, messages are matched by position only.
const MAX_MATCHING: usize = 400;

// ---------------------------------------------------------------------------------------------
// Normalisation and tokens

/// Every `{{variable}}` of `s` written `{{}}`.
fn blank_variables(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut at = 0;
    for r in variable_refs(s) {
        out.push_str(&s[at..r.start]);
        out.push_str("{{}}");
        at = r.end;
    }
    out.push_str(&s[at..]);
    out
}

/// The text as the text check reads it: Unicode NFC, `\r\n` → `\n`, trailing whitespace stripped
/// from each line, runs of spaces and tabs collapsed to one space, variables blanked.
pub fn normalise(s: &str) -> String {
    let nfc: String = s.nfc().collect();
    let nfc = blank_variables(&nfc.replace("\r\n", "\n"));
    let mut out = String::with_capacity(nfc.len());
    for (i, line) in nfc.split('\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let mut space = false;
        for c in line.trim_end().chars() {
            if c == ' ' || c == '\t' {
                if !space {
                    out.push(' ');
                }
                space = true;
            } else {
                out.push(c);
                space = false;
            }
        }
    }
    out.trim_end_matches('\n').to_string()
}

/// Words (letters, digits and `_`), single punctuation characters and blanked variables (`{{}}`);
/// whitespace separates tokens and is not one.
pub fn tokens(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut word: Option<usize> = None;
    let mut iter = s.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        if c.is_alphanumeric() || c == '_' {
            word.get_or_insert(i);
            continue;
        }
        if let Some(w) = word.take() {
            out.push(&s[w..i]);
        }
        if c.is_whitespace() {
            continue;
        }
        if s[i..].starts_with("{{}}") {
            out.push(&s[i..i + 4]);
            for _ in 0..3 {
                iter.next();
            }
            continue;
        }
        out.push(&s[i..i + c.len_utf8()]);
    }
    if let Some(w) = word {
        out.push(&s[w..]);
    }
    out
}

/// The token distance of two normalised texts: Levenshtein distance on tokens over the longer
/// token count, in [0, 1]. Above [`stats::LEVENSHTEIN_MAX`] tokens a side, one minus the
/// similarity ratio of a line diff.
pub fn token_distance(a: &str, b: &str) -> f64 {
    let (ta, tb) = (tokens(a), tokens(b));
    stats::normalized_levenshtein(&ta, &tb)
        .unwrap_or_else(|| 1.0 - f64::from(similar::TextDiff::from_lines(a, b).ratio()))
}

/// Lines added plus lines removed by a Myers line diff.
fn changed_lines(a: &str, b: &str) -> u32 {
    similar::TextDiff::from_lines(a, b)
        .iter_all_changes()
        .filter(|c| c.tag() != similar::ChangeTag::Equal)
        .count() as u32
}

/// The text level of a token distance under `t` (for texts that differ after normalisation).
pub fn text_level(distance: f64, t: &Thresholds) -> DriftLevel {
    if distance >= t.text_major {
        DriftLevel::Major
    } else if distance >= t.text_moderate {
        DriftLevel::Moderate
    } else if distance > 0.0 {
        DriftLevel::Minor
    } else {
        DriftLevel::Cosmetic
    }
}

/// The text check of two strings: their level, token distance and changed lines.
fn compare_text(a: &str, b: &str, t: &Thresholds) -> (DriftLevel, f64, u32) {
    if blank_variables(a) == blank_variables(b) {
        // Only variable names differ (or nothing): the structural check reports renames.
        return (DriftLevel::Unchanged, 0.0, 0);
    }
    let lines = changed_lines(a, b);
    let (na, nb) = (normalise(a), normalise(b));
    if na == nb || na.to_lowercase() == nb.to_lowercase() {
        return (DriftLevel::Cosmetic, 0.0, lines);
    }
    let d = token_distance(&na, &nb);
    (text_level(d, t), d, lines)
}

// ---------------------------------------------------------------------------------------------
// Messages

/// One message of a version (a text template is one message, `template`).
#[derive(Clone, Debug)]
pub(crate) struct Message<'a> {
    pub(crate) role: &'a str,
    pub(crate) content: &'a str,
    /// Its position among the version's entries.
    pub(crate) index: usize,
    /// `system`, `user #2`, `template`.
    pub(crate) name: String,
}

pub(crate) fn messages(v: &PromptVersion) -> Vec<Message<'_>> {
    match &v.template {
        Template::Text(t) => vec![Message {
            role: "template",
            content: t,
            index: 0,
            name: "template".into(),
        }],
        Template::Chat(entries) => {
            let mut count: BTreeMap<&str, usize> = BTreeMap::new();
            for e in entries {
                if let ChatEntry::Message { role, .. } = e {
                    *count.entry(role.as_str()).or_default() += 1;
                }
            }
            let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
            entries
                .iter()
                .enumerate()
                .filter_map(|(index, e)| match e {
                    ChatEntry::Message { role, content } => {
                        let k = seen.entry(role.as_str()).or_default();
                        *k += 1;
                        let name = if count[role.as_str()] > 1 {
                            format!("{role} #{k}")
                        } else {
                            role.clone()
                        };
                        Some(Message {
                            role,
                            content,
                            index,
                            name,
                        })
                    }
                    ChatEntry::Placeholder { .. } => None,
                })
                .collect()
        }
    }
}

/// Pairs the messages of two versions: by role and position when a role has as many messages on
/// both sides, else by the smallest token distance first. Returns index pairs into `a` and `b`.
fn match_messages(a: &[Message], b: &[Message]) -> Vec<(usize, usize)> {
    let roles: BTreeSet<&str> = a.iter().chain(b).map(|m| m.role).collect();
    let mut out = Vec::new();
    for role in roles {
        let ia: Vec<usize> = (0..a.len()).filter(|i| a[*i].role == role).collect();
        let ib: Vec<usize> = (0..b.len()).filter(|i| b[*i].role == role).collect();
        if ia.len() == ib.len() || ia.len() * ib.len() > MAX_MATCHING {
            out.extend(ia.iter().copied().zip(ib.iter().copied()));
            continue;
        }
        let na: Vec<String> = ia.iter().map(|i| normalise(a[*i].content)).collect();
        let nb: Vec<String> = ib.iter().map(|i| normalise(b[*i].content)).collect();
        let mut cand: Vec<(f64, usize, usize)> = Vec::new();
        for (x, sa) in na.iter().enumerate() {
            for (y, sb) in nb.iter().enumerate() {
                cand.push((token_distance(sa, sb), x, y));
            }
        }
        cand.sort_by(|p, q| p.0.total_cmp(&q.0).then(p.1.cmp(&q.1)).then(p.2.cmp(&q.2)));
        let (mut used_a, mut used_b) = (BTreeSet::new(), BTreeSet::new());
        for (_, x, y) in cand {
            if !used_a.contains(&x) && !used_b.contains(&y) {
                used_a.insert(x);
                used_b.insert(y);
                out.push((ia[x], ib[y]));
            }
        }
    }
    out.sort_by_key(|p| p.1);
    out
}

// ---------------------------------------------------------------------------------------------
// Structural

/// Phrases that ask for an output format, matched in lower case.
pub const FORMAT_PHRASES: [&str; 14] = [
    "respond in json",
    "respond with json",
    "reply in json",
    "return json",
    "output json",
    "valid json",
    "json object",
    "json schema",
    "output format",
    "response format",
    "return only",
    "respond only with",
    "answer only with",
    "in the following format",
];

/// Output-format keys of params or config: (finding, keys).
const FORMAT_KEYS: [(&str, &[&str]); 2] = [
    ("response_format_changed", &["response_format"]),
    (
        "tools_changed",
        &["tools", "functions", "tool_choice", "function_call"],
    ),
];

/// The output-format phrases of a template, a code fence and a JSON schema block included.
fn format_phrases(text: &str) -> BTreeSet<&'static str> {
    let lower = text.to_lowercase();
    let mut out: BTreeSet<&'static str> = FORMAT_PHRASES
        .iter()
        .copied()
        .filter(|p| lower.contains(p))
        .collect();
    if lower.contains("```") {
        out.insert("code fence");
    }
    if lower.contains("\"properties\"") && lower.contains("\"type\"") {
        out.insert("JSON schema");
    }
    out
}

/// Few-shot examples of a version: their count and their text.
fn few_shot(v: &PromptVersion) -> (usize, String) {
    match &v.template {
        Template::Chat(entries) => {
            let msgs: Vec<(&str, &str)> = entries
                .iter()
                .filter_map(|e| match e {
                    ChatEntry::Message { role, content } => Some((role.as_str(), content.as_str())),
                    ChatEntry::Placeholder { .. } => None,
                })
                .collect();
            let Some(last_user) = msgs.iter().rposition(|m| m.0 == "user") else {
                return (0, String::new());
            };
            let mut n = 0;
            let mut text = String::new();
            for i in 1..last_user {
                if msgs[i].0 == "assistant" && msgs[i - 1].0 == "user" {
                    n += 1;
                    text.push_str(msgs[i - 1].1);
                    text.push('\u{0}');
                    text.push_str(msgs[i].1);
                    text.push('\u{0}');
                }
            }
            (n, text)
        }
        Template::Text(t) => {
            // Blocks opened by `Example ...:`, else by `Input:`/`Q:`, else by `Output:`/`A:`.
            let mut by: BTreeMap<&str, usize> = BTreeMap::new();
            let mut text = String::new();
            for line in t.lines() {
                let l = line.trim_start().to_lowercase();
                for kw in ["example", "input", "output", "q", "a"] {
                    if let Some(rest) = l.strip_prefix(kw) {
                        let boundary = rest
                            .chars()
                            .next()
                            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
                        if boundary && rest.contains(':') {
                            *by.entry(kw).or_default() += 1;
                            text.push_str(line);
                            text.push('\n');
                            break;
                        }
                    }
                }
            }
            let count = |k: &str| by.get(k).copied().unwrap_or(0);
            let n = if count("example") > 0 {
                count("example")
            } else if count("input") + count("q") > 0 {
                count("input") + count("q")
            } else {
                count("output") + count("a")
            };
            (n, if n > 0 { text } else { String::new() })
        }
    }
}

fn finding(what: &str, level: DriftLevel, detail: Option<String>) -> Finding {
    Finding {
        what: what.into(),
        level,
        detail,
        key: None,
        from: None,
        to: None,
    }
}

/// A format key's value, from params first, then config.
fn format_value<'a>(v: &'a PromptVersion, keys: &[&str]) -> Vec<(&'a str, &'a Value)> {
    keys.iter()
        .filter_map(|k| {
            v.params
                .get_key_value(*k)
                .or_else(|| v.config.get_key_value(*k))
                .map(|(k, x)| (k.as_str(), x))
        })
        .collect()
}

/// The structural check (see the module documentation).
pub fn structural(a: &PromptVersion, b: &PromptVersion) -> StructuralCheck {
    let mut f = Vec::new();
    if a.kind != b.kind {
        f.push(finding(
            "kind_changed",
            DriftLevel::Major,
            Some(format!("{} → {}", a.kind.as_str(), b.kind.as_str())),
        ));
    }
    let (va, vb) = (a.template.variables(), b.template.variables());
    let removed: Vec<&String> = va.iter().filter(|v| !vb.contains(v)).collect();
    let added: Vec<&String> = vb.iter().filter(|v| !va.contains(v)).collect();
    if removed.len() == 1 && added.len() == 1 {
        f.push(finding(
            "variable_renamed",
            DriftLevel::Major,
            Some(format!("{} → {}", removed[0], added[0])),
        ));
    } else {
        for v in removed {
            f.push(finding(
                "variable_removed",
                DriftLevel::Major,
                Some(v.clone()),
            ));
        }
        for v in added {
            f.push(finding(
                "variable_added",
                DriftLevel::Moderate,
                Some(v.clone()),
            ));
        }
    }
    let (pa, pb) = (a.template.placeholders(), b.template.placeholders());
    for p in pa.iter().filter(|p| !pb.contains(p)) {
        f.push(finding(
            "placeholder_removed",
            DriftLevel::Moderate,
            Some(p.clone()),
        ));
    }
    for p in pb.iter().filter(|p| !pa.contains(p)) {
        f.push(finding(
            "placeholder_added",
            DriftLevel::Moderate,
            Some(p.clone()),
        ));
    }
    if a.kind == PromptKind::Chat && b.kind == PromptKind::Chat {
        let (ma, mb) = (messages(a), messages(b));
        let sys = |m: &[Message]| m.iter().filter(|x| x.role == "system").count();
        let (sa, sb) = (sys(&ma), sys(&mb));
        if sa == 0 && sb > 0 {
            f.push(finding("system_added", DriftLevel::Major, None));
        } else if sa > 0 && sb == 0 {
            f.push(finding("system_removed", DriftLevel::Major, None));
        }
        // A system message added or removed is its own finding, not a changed sequence.
        let keep_system = (sa == 0) == (sb == 0);
        let roles = |m: &[Message]| -> Vec<String> {
            m.iter()
                .filter(|x| keep_system || x.role != "system")
                .map(|x| x.role.to_string())
                .collect()
        };
        let (ra, rb) = (roles(&ma), roles(&mb));
        if ra != rb {
            f.push(finding(
                "messages_changed",
                DriftLevel::Moderate,
                Some(format!("{} → {}", ra.join(", "), rb.join(", "))),
            ));
        }
    }
    for (what, keys) in FORMAT_KEYS {
        let (fa, fb) = (format_value(a, keys), format_value(b, keys));
        let canon = |v: &[(&str, &Value)]| -> Vec<(String, String)> {
            v.iter()
                .map(|(k, x)| (k.to_string(), canonical_json(x)))
                .collect()
        };
        if canon(&fa) != canon(&fb) {
            let detail = match (fa.is_empty(), fb.is_empty()) {
                (true, false) => "added",
                (false, true) => "removed",
                _ => "changed",
            };
            f.push(finding(what, DriftLevel::Major, Some(detail.into())));
        }
    }
    let (ta, tb) = (a.template.to_text(), b.template.to_text());
    let (xa, xb) = (format_phrases(&ta), format_phrases(&tb));
    for p in xb.difference(&xa) {
        f.push(finding(
            "format_phrase_added",
            DriftLevel::Moderate,
            Some((*p).into()),
        ));
    }
    for p in xa.difference(&xb) {
        f.push(finding(
            "format_phrase_removed",
            DriftLevel::Moderate,
            Some((*p).into()),
        ));
    }
    let ((na, sa), (nb, sb)) = (few_shot(a), few_shot(b));
    if na != nb {
        f.push(finding(
            "few_shot_count_changed",
            DriftLevel::Moderate,
            Some(format!("{na} → {nb}")),
        ));
    } else if na > 0 && normalise(&sa) != normalise(&sb) {
        f.push(finding("few_shot_changed", DriftLevel::Minor, None));
    }
    StructuralCheck {
        level: f.iter().map(|x| x.level).max().unwrap_or_default(),
        findings: f,
    }
}

// ---------------------------------------------------------------------------------------------
// Text

/// The text check (see the module documentation). Messages without a counterpart are left to
/// the structural check.
pub fn text(a: &PromptVersion, b: &PromptVersion, t: &Thresholds) -> TextCheck {
    let (ma, mb) = (messages(a), messages(b));
    let pairs = if a.kind == PromptKind::Text && b.kind == PromptKind::Text {
        vec![(0, 0)]
    } else {
        match_messages(&ma, &mb)
    };
    let mut changes = Vec::new();
    for (i, j) in pairs {
        let (level, d, lines) = compare_text(ma[i].content, mb[j].content, t);
        if level > DriftLevel::Unchanged {
            changes.push(MessageChange {
                message: mb[j].name.clone(),
                level,
                token_distance: round4(d),
                changed_lines: lines,
            });
        }
    }
    let top = changes.iter().max_by(|x, y| {
        x.level
            .cmp(&y.level)
            .then(x.token_distance.total_cmp(&y.token_distance))
    });
    TextCheck {
        level: top.map(|m| m.level).unwrap_or_default(),
        token_distance: top.map_or(0.0, |m| m.token_distance),
        changed_lines: changes.iter().map(|m| m.changed_lines).sum(),
        message: top.map(|m| m.message.clone()),
        messages: changes,
    }
}

fn round4(x: f64) -> f64 {
    (x * 10_000.0).round() / 10_000.0
}

// ---------------------------------------------------------------------------------------------
// Parameters

const MAX_TOKENS_KEYS: [&str; 3] = ["max_tokens", "max_output_tokens", "max_completion_tokens"];

fn param_finding(
    what: &str,
    level: DriftLevel,
    key: &str,
    a: Option<&Value>,
    b: Option<&Value>,
) -> Finding {
    Finding {
        what: what.into(),
        level,
        detail: None,
        key: Some(key.into()),
        from: a.cloned(),
        to: b.cloned(),
    }
}

/// The parameters check (see the module documentation). Output-format keys are left to the
/// structural check.
pub fn parameters(a: &PromptVersion, b: &PromptVersion, t: &Thresholds) -> ParametersCheck {
    let mut f = Vec::new();
    if a.model != b.model {
        f.push(Finding {
            what: "model".into(),
            level: DriftLevel::Major,
            detail: None,
            key: None,
            from: a.model.clone().map(Value::String),
            to: b.model.clone().map(Value::String),
        });
    }
    let format: BTreeSet<&str> = FORMAT_KEYS
        .iter()
        .flat_map(|(_, k)| k.iter().copied())
        .collect();
    let compare =
        |pa: &Map<String, Value>, pb: &Map<String, Value>, config: bool, f: &mut Vec<Finding>| {
            let keys: BTreeSet<&String> = pa.keys().chain(pb.keys()).collect();
            for k in keys {
                if format.contains(k.as_str()) {
                    continue;
                }
                let (x, y) = (pa.get(k), pb.get(k));
                if x.map(canonical_json) == y.map(canonical_json) {
                    continue;
                }
                let num = |v: Option<&Value>| v.and_then(Value::as_f64);
                if config {
                    f.push(param_finding("config", DriftLevel::Minor, k, x, y));
                } else if k == "temperature" {
                    let level = match (num(x), num(y)) {
                        (Some(p), Some(q))
                            if (q - p).abs() >= t.temperature - 1e-12
                                || (p == 0.0) != (q == 0.0) =>
                        {
                            DriftLevel::Moderate
                        }
                        _ => DriftLevel::Minor,
                    };
                    f.push(param_finding("temperature", level, k, x, y));
                } else if MAX_TOKENS_KEYS.contains(&k.as_str()) {
                    let level = match (num(x), num(y)) {
                        (Some(p), Some(q)) if q < p => DriftLevel::Moderate,
                        (None, Some(_)) => DriftLevel::Moderate,
                        _ => DriftLevel::Minor,
                    };
                    f.push(param_finding("max_tokens", level, k, x, y));
                } else {
                    f.push(param_finding("param", DriftLevel::Minor, k, x, y));
                }
            }
        };
    compare(&a.params, &b.params, false, &mut f);
    compare(&a.config, &b.config, true, &mut f);
    ParametersCheck {
        level: f.iter().map(|x| x.level).max().unwrap_or_default(),
        findings: f,
    }
}

// ---------------------------------------------------------------------------------------------
// Verdicts

/// The digest of the thresholds and the version of the checks: a cached verdict with another
/// digest is computed again.
pub fn config_digest(t: &Thresholds) -> String {
    let v = serde_json::json!({"checks": STATIC_CHECKS, "thresholds": t});
    blake3::hash(canonical_json(&v).as_bytes()).to_hex()[..16].to_string()
}

fn value_text(v: Option<&Value>) -> String {
    match v {
        None => "unset".into(),
        Some(Value::String(s)) => s.clone(),
        Some(x) => x.to_string(),
    }
}

fn percent(d: f64) -> String {
    let p = d * 100.0;
    if p < 1.0 {
        format!("{p:.1} %")
    } else {
        format!("{p:.0} %")
    }
}

/// The sentence for a finding.
fn finding_sentence(x: &Finding) -> String {
    let d = x.detail.clone().unwrap_or_default();
    match x.what.as_str() {
        "kind_changed" => format!("The prompt changed kind ({d}); every caller must change too."),
        "variable_removed" => {
            format!("Variable {{{{{d}}}}} was removed; callers that pass it now lose it.")
        }
        "variable_renamed" => {
            let (old, new) = d.split_once(" → ").unwrap_or((&d, ""));
            format!(
                "Variable {{{{{old}}}}} was renamed to {{{{{new}}}}}; callers that pass {old} now \
                 lose it, and those without {new} fail."
            )
        }
        "variable_added" => {
            format!("Variable {{{{{d}}}}} was added; callers that do not pass it fail.")
        }
        "placeholder_added" => {
            format!("Placeholder {d} was added; chat history is inserted differently.")
        }
        "placeholder_removed" => {
            format!("Placeholder {d} was removed; chat history is no longer inserted there.")
        }
        "system_added" => "A system message was added.".into(),
        "system_removed" => "The system message was removed.".into(),
        "messages_changed" => format!("The message sequence changed: {d}."),
        "response_format_changed" => {
            format!("The response format was {d}; output parsing depends on it.")
        }
        "tools_changed" => format!("The tools or functions were {d}."),
        "format_phrase_added" => format!("An output-format instruction was added: \"{d}\"."),
        "format_phrase_removed" => format!("An output-format instruction was removed: \"{d}\"."),
        "few_shot_count_changed" => format!("The number of few-shot examples changed: {d}."),
        "few_shot_changed" => "The content of the few-shot examples changed.".into(),
        "model" => format!(
            "Model {} → {}.",
            value_text(x.from.as_ref()),
            value_text(x.to.as_ref())
        ),
        "max_tokens" => {
            let k = x.key.as_deref().unwrap_or("max_tokens");
            let note = if x.level >= DriftLevel::Moderate {
                "; longer answers may be cut off"
            } else {
                ""
            };
            format!(
                "{k} {} → {}{note}.",
                value_text(x.from.as_ref()),
                value_text(x.to.as_ref())
            )
        }
        "config" => format!(
            "Configuration {} {} → {}.",
            x.key.as_deref().unwrap_or(""),
            value_text(x.from.as_ref()),
            value_text(x.to.as_ref())
        ),
        _ => format!(
            "{} {} → {}.",
            x.key.as_deref().unwrap_or(&x.what),
            value_text(x.from.as_ref()),
            value_text(x.to.as_ref())
        ),
    }
}

/// The sentence for a changed message.
fn message_sentence(m: &MessageChange) -> String {
    let what = if m.message == "template" {
        "Template".to_string()
    } else {
        let mut s = m.message.clone();
        if let Some(c) = s.get_mut(0..1) {
            c.make_ascii_uppercase();
        }
        format!("{s} message")
    };
    match m.level {
        DriftLevel::Cosmetic => format!("{what}: whitespace or letter case only."),
        DriftLevel::Minor => format!(
            "{what} edited: {} of its words changed.",
            percent(m.token_distance)
        ),
        _ => format!(
            "{what} rewritten: {} of its words changed.",
            percent(m.token_distance)
        ),
    }
}

/// The sentence for the semantic check.
fn semantic_sentence(m: &SemanticCheck) -> String {
    let at = m
        .chunks
        .first()
        .map(|c| match (&c.from, &c.to) {
            (_, Some(to)) if c.from.is_none() => format!("; {to} is new"),
            (Some(from), None) => format!("; {from} was removed"),
            (_, Some(to)) => format!(", most in {to}"),
            _ => String::new(),
        })
        .unwrap_or_default();
    format!(
        "Meaning moved (mean distance {:.2}, largest {:.2}{at}, by {}).",
        m.mean_distance, m.max_distance, m.model
    )
}

/// How a pair reads in a summary: `previous version`, `production`, `cumulative`.
pub fn pair_text(pair: &str) -> String {
    match pair {
        PAIR_PREVIOUS => "previous version".into(),
        PAIR_CUMULATIVE => "cumulative".into(),
        PAIR_REQUEST => String::new(),
        p => p.strip_prefix("label:").unwrap_or(p).to_string(),
    }
}

/// The explanation lines of the static checks, largest first.
fn static_explanation(checks: &[DriftCheck]) -> Vec<(DriftLevel, String)> {
    let mut lines = Vec::new();
    for c in checks {
        match c {
            DriftCheck::Structural(s) => {
                lines.extend(s.findings.iter().map(|x| (x.level, finding_sentence(x))))
            }
            DriftCheck::Parameters(p) => {
                lines.extend(p.findings.iter().map(|x| (x.level, finding_sentence(x))))
            }
            DriftCheck::Text(t) => {
                lines.extend(t.messages.iter().map(|m| (m.level, message_sentence(m))))
            }
            DriftCheck::Semantic(m) => {
                if let Some(l) = m.level.filter(|l| *l > DriftLevel::Cosmetic) {
                    lines.push((l, semantic_sentence(m)));
                }
            }
            DriftCheck::Behaviour(_) | DriftCheck::Outputs(_) | DriftCheck::Other => {}
        }
    }
    // Stable: within a level, structure before text before parameters.
    lines.sort_by_key(|l| std::cmp::Reverse(l.0));
    lines
}

/// `0.0009`, or `< 0.0001`.
pub fn p_text(p: f64) -> String {
    if p < 0.0001 {
        "< 0.0001".into()
    } else {
        format!("= {p:.4}")
    }
}

/// The behavioural verdict of several prompt suites: `regressed` if any regressed, else
/// `improved` if any improved, else `no_change` when every suite says so, else `insufficient`.
pub fn combine(verdicts: impl IntoIterator<Item = BehaviourVerdict>) -> Option<BehaviourVerdict> {
    let v: Vec<BehaviourVerdict> = verdicts.into_iter().collect();
    if v.is_empty() {
        return None;
    }
    Some(if v.contains(&BehaviourVerdict::Regressed) {
        BehaviourVerdict::Regressed
    } else if v.contains(&BehaviourVerdict::Improved) {
        BehaviourVerdict::Improved
    } else if v.iter().all(|x| *x == BehaviourVerdict::NoChange) {
        BehaviourVerdict::NoChange
    } else {
        BehaviourVerdict::Insufficient
    })
}

fn moved(verdict: BehaviourVerdict, delta: f64) -> &'static str {
    match verdict {
        BehaviourVerdict::Regressed | BehaviourVerdict::Improved if delta < 0.0 => "fell",
        BehaviourVerdict::Regressed | BehaviourVerdict::Improved => "rose",
        _ => "held",
    }
}

/// The explanation lines of the behaviour checks: regressions first, then improvements, then
/// what could not be told.
fn behaviour_explanation(checks: &[DriftCheck]) -> Vec<String> {
    let mut regressed = Vec::new();
    let mut improved = Vec::new();
    let mut other = Vec::new();
    for c in checks {
        let DriftCheck::Behaviour(b) = c else {
            continue;
        };
        let traces = b.source == BehaviourSource::Traces;
        let unit = if traces {
            "scored traces after the move"
        } else {
            "matched items"
        };
        for x in &b.scores {
            let adjusted = x
                .p_adjusted
                .map(|p| format!(" (p {} adjusted)", p_text(p)))
                .unwrap_or_default();
            let line = format!(
                "{} {} from {:.3} to {:.3} on {} {unit}{adjusted}.",
                x.score,
                moved(x.verdict, x.delta),
                x.from,
                x.to,
                x.n
            );
            match x.verdict {
                BehaviourVerdict::Regressed => regressed.push(line),
                BehaviourVerdict::Improved => improved.push(line),
                BehaviourVerdict::Insufficient => other.push(format!(
                    "{}: {}.",
                    x.score,
                    x.note
                        .clone()
                        .unwrap_or_else(|| "too little evidence to tell".into())
                )),
                BehaviourVerdict::NoChange => {}
            }
        }
        for g in &b.segments {
            let adjusted = g
                .p_adjusted
                .map(|p| format!(" (p {} adjusted)", p_text(p)))
                .unwrap_or_default();
            let line = format!(
                "{} {} from {:.3} to {:.3} for {}={} on {} matched items{adjusted}.",
                g.score,
                if g.delta < 0.0 { "fell" } else { "rose" },
                g.from,
                g.to,
                g.key,
                g.value,
                g.n
            );
            match g.verdict {
                BehaviourVerdict::Regressed => regressed.push(line),
                _ => improved.push(line),
            }
        }
        if b.verdict == BehaviourVerdict::NoChange {
            let n = b.scores.iter().map(|x| x.n).max().unwrap_or(0);
            other.push(format!("No score changed on {n} {unit}."));
        }
        if traces {
            other.push(crate::prompt_traces::OBSERVATIONAL.to_string());
        }
    }
    regressed.into_iter().chain(improved).chain(other).collect()
}

/// The explanation lines of the output-descriptor checks: descriptors that drifted, then those
/// that moved moderately.
fn outputs_explanation(checks: &[DriftCheck]) -> Vec<String> {
    let mut lines: Vec<(u8, String)> = Vec::new();
    for c in checks {
        let DriftCheck::Outputs(o) = c else {
            continue;
        };
        for f in &o.features {
            let rank = match f.level {
                crate::drift::Level::Drift => 2,
                crate::drift::Level::Moderate => 1,
                crate::drift::Level::Stable => continue,
            };
            let measure = match (f.psi, f.js) {
                (Some(p), _) => format!("PSI {p:.2}"),
                (None, Some(j)) => format!("Jensen–Shannon {j:.2}"),
                _ => "shifted".into(),
            };
            let adjusted = f
                .p_adjusted
                .map(|p| format!(", p {} adjusted", p_text(p)))
                .unwrap_or_default();
            lines.push((
                rank,
                format!(
                    "Outputs: {} shifted ({measure}{adjusted}) on {} outputs after the move.",
                    f.feature, f.n_current
                ),
            ));
        }
    }
    lines.sort_by_key(|l| std::cmp::Reverse(l.0));
    lines.into_iter().map(|l| l.1).collect()
}

/// The one-line summary: `support/answer v7 → v8 (production): major change; variable {{tone}}
/// was removed; not evaluated yet.` `behaviour` replaces "not evaluated yet" when evidence exists.
pub fn summary_line(
    name: &str,
    from: u32,
    to: u32,
    pair: &str,
    level: DriftLevel,
    top: Option<&str>,
    behaviour: Option<&str>,
) -> String {
    let p = pair_text(pair);
    let head = if p.is_empty() {
        format!("{name} v{from} → v{to}")
    } else {
        format!("{name} v{from} → v{to} ({p})")
    };
    let what = match level {
        DriftLevel::Unchanged => "no change".to_string(),
        DriftLevel::Cosmetic => "cosmetic change only".to_string(),
        l => format!("{} change", l.as_str()),
    };
    let first_clause = |t: &str| {
        let first = t.split("; ").next().unwrap_or(t);
        let mut s = first.trim_end_matches('.').to_string();
        if let Some(c) = s.get_mut(0..1) {
            c.make_ascii_lowercase();
        }
        s
    };
    let top = top
        .filter(|_| level > DriftLevel::Cosmetic)
        .map(|t| format!("; {}", first_clause(t)))
        .unwrap_or_default();
    let tail = behaviour
        .map(|b| {
            // Keep score names as they are: only the clause's own period goes.
            b.split("; ")
                .next()
                .unwrap_or(b)
                .trim_end_matches('.')
                .to_string()
        })
        .unwrap_or_else(|| "not evaluated yet".into());
    format!("{head}: {what}{top}; {tail}.")
}

/// Recomputes a verdict's level, behavioural verdict, summary and explanation from its checks.
pub fn finish(d: &mut PromptDrift) {
    d.level = d
        .checks
        .iter()
        .filter_map(DriftCheck::level)
        .max()
        .unwrap_or_default();
    d.behaviour = combine(d.checks.iter().filter_map(|c| match c {
        DriftCheck::Behaviour(b) => Some(b.verdict),
        _ => None,
    }));
    let statics = static_explanation(&d.checks);
    let mut behaviour = behaviour_explanation(&d.checks);
    // Descriptor shifts follow the scores' findings, before the static ones.
    let outputs = outputs_explanation(&d.checks);
    let at = behaviour
        .iter()
        .position(|l| !l.contains(" fell ") && !l.contains(" rose "))
        .unwrap_or(behaviour.len());
    behaviour.splice(at..at, outputs);
    let top = statics.first().map(|l| l.1.as_str());
    d.summary = summary_line(
        &d.name,
        d.from,
        d.to,
        &d.pair,
        d.level,
        top,
        behaviour.first().map(String::as_str),
    );
    d.explanation = behaviour
        .into_iter()
        .chain(statics.into_iter().map(|l| l.1))
        .take(MAX_EXPLANATION)
        .collect();
}

/// The static verdict for versions `a` → `b` of one prompt, as pair `pair`, at `now`.
pub fn verdict(
    a: &PromptVersion,
    b: &PromptVersion,
    pair: &str,
    t: &Thresholds,
    now: i64,
) -> PromptDrift {
    let mut d = PromptDrift {
        name: b.name.clone(),
        from: a.version,
        to: b.version,
        pair: pair.to_string(),
        level: DriftLevel::Unchanged,
        behaviour: None,
        summary: String::new(),
        explanation: Vec::new(),
        checks: vec![
            DriftCheck::Structural(structural(a, b)),
            DriftCheck::Text(text(a, b, t)),
            DriftCheck::Parameters(parameters(a, b, t)),
        ],
        computed_at: now,
        config_digest: config_digest(t),
        blocks: Vec::new(),
    };
    finish(&mut d);
    d
}

/// The verdict under another pair name.
pub fn with_pair(mut d: PromptDrift, pair: &str) -> PromptDrift {
    if d.pair != pair {
        d.pair = pair.to_string();
        finish(&mut d);
    }
    d
}

/// The verdict with production evidence from traces (replacing any it had): the behavioural
/// check from scores and the output-descriptor check. Evidence from eval runs stays.
pub fn with_traces(
    mut d: PromptDrift,
    behaviour: Option<BehaviourCheck>,
    outputs: Option<OutputsCheck>,
) -> PromptDrift {
    d.checks.retain(|c| match c {
        DriftCheck::Behaviour(b) => b.source != BehaviourSource::Traces,
        DriftCheck::Outputs(_) => false,
        _ => true,
    });
    d.checks.extend(behaviour.map(DriftCheck::Behaviour));
    d.checks.extend(outputs.map(DriftCheck::Outputs));
    finish(&mut d);
    d
}

/// Whether a verdict holds behavioural evidence from eval runs.
pub fn has_eval_evidence(d: &PromptDrift) -> bool {
    d.checks
        .iter()
        .any(|c| matches!(c, DriftCheck::Behaviour(b) if b.source == BehaviourSource::Evals))
}

/// The verdict with `checks` as its behavioural evidence (replacing any it had).
pub fn with_behaviour(mut d: PromptDrift, checks: Vec<BehaviourCheck>) -> PromptDrift {
    d.checks.retain(|c| !matches!(c, DriftCheck::Behaviour(_)));
    d.checks
        .extend(checks.into_iter().map(DriftCheck::Behaviour));
    finish(&mut d);
    d
}

// ---------------------------------------------------------------------------------------------
// Diff blocks

fn line_diff(a: &str, b: &str) -> Vec<DiffLine> {
    let diff = similar::TextDiff::from_lines(a, b);
    let mut out = Vec::new();
    for op in diff.ops() {
        for c in diff.iter_inline_changes(op) {
            let tag = match c.tag() {
                similar::ChangeTag::Equal => DiffTag::Equal,
                similar::ChangeTag::Delete => DiffTag::Delete,
                similar::ChangeTag::Insert => DiffTag::Insert,
            };
            let mut spans: Vec<DiffSpan> = c
                .iter_strings_lossy()
                .map(|(changed, s)| DiffSpan {
                    text: s.into_owned(),
                    changed: changed && tag != DiffTag::Equal,
                })
                .collect();
            if let Some(last) = spans.last_mut() {
                if last.text.ends_with('\n') {
                    last.text.pop();
                }
            }
            spans.retain(|s| !s.text.is_empty());
            out.push(DiffLine {
                tag,
                old: c.old_index().map(|i| i as u32 + 1),
                new: c.new_index().map(|i| i as u32 + 1),
                spans,
            });
        }
    }
    out
}

/// The side-by-side diff of two versions: one block per message, matched as the text check
/// matches them, removed messages placed where they were.
pub fn diff_blocks(a: &PromptVersion, b: &PromptVersion) -> Vec<DiffBlock> {
    if a.kind == PromptKind::Text && b.kind == PromptKind::Text {
        let (Template::Text(x), Template::Text(y)) = (&a.template, &b.template) else {
            return Vec::new();
        };
        return vec![DiffBlock {
            message: "template".into(),
            from_role: None,
            to_role: None,
            lines: line_diff(x, y),
        }];
    }
    // Every entry as (name, role, text), placeholders as one line.
    let entries = |v: &PromptVersion| -> Vec<(String, Option<String>, String)> {
        let msgs = messages(v);
        match &v.template {
            Template::Text(t) => vec![("template".into(), None, t.clone())],
            Template::Chat(es) => es
                .iter()
                .enumerate()
                .map(|(i, e)| match e {
                    ChatEntry::Message { role, content } => {
                        let name = msgs
                            .iter()
                            .find(|m| m.index == i)
                            .map_or_else(|| role.clone(), |m| m.name.clone());
                        (name, Some(role.clone()), content.clone())
                    }
                    ChatEntry::Placeholder { placeholder } => (
                        format!("placeholder: {placeholder}"),
                        None,
                        format!("[placeholder: {placeholder}]"),
                    ),
                })
                .collect(),
        }
    };
    let (ea, eb) = (entries(a), entries(b));
    // Matches: messages as the text check pairs them, placeholders by name.
    let (ma, mb) = (messages(a), messages(b));
    let mut matched: Vec<(usize, usize)> =
        if a.kind == PromptKind::Chat && b.kind == PromptKind::Chat {
            match_messages(&ma, &mb)
                .into_iter()
                .map(|(i, j)| (ma[i].index, mb[j].index))
                .collect()
        } else {
            Vec::new()
        };
    for (j, e) in eb.iter().enumerate() {
        if e.1.is_none() && e.0.starts_with("placeholder: ") {
            if let Some(i) = ea.iter().position(|x| x.0 == e.0) {
                matched.push((i, j));
            }
        }
    }
    let old_of: BTreeMap<usize, usize> = matched.iter().map(|(i, j)| (*j, *i)).collect();
    let new_of: BTreeMap<usize, usize> = matched.iter().map(|(i, j)| (*i, *j)).collect();
    let mut out = Vec::new();
    let mut next_old = 0;
    let removed = |i: usize, out: &mut Vec<DiffBlock>| {
        let (name, role, text) = &ea[i];
        out.push(DiffBlock {
            message: name.clone(),
            from_role: role.clone(),
            to_role: None,
            lines: line_diff(text, ""),
        });
    };
    for (j, (name, role, text)) in eb.iter().enumerate() {
        if let Some(&i) = old_of.get(&j) {
            while next_old < i {
                if !new_of.contains_key(&next_old) {
                    removed(next_old, &mut out);
                }
                next_old += 1;
            }
            next_old = next_old.max(i + 1);
            out.push(DiffBlock {
                message: name.clone(),
                from_role: ea[i].1.clone(),
                to_role: role.clone(),
                lines: line_diff(&ea[i].2, text),
            });
        } else {
            out.push(DiffBlock {
                message: name.clone(),
                from_role: None,
                to_role: role.clone(),
                lines: line_diff("", text),
            });
        }
    }
    for i in next_old..ea.len() {
        if !new_of.contains_key(&i) {
            removed(i, &mut out);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Pairs

/// A version to check: created, or the new target of watched labels (`moved`: each label and the
/// version it left, if it pointed somewhere).
#[derive(Clone, Debug, PartialEq)]
pub struct Trigger {
    pub to: u32,
    pub moved: Vec<(String, Option<u32>)>,
}

/// The versions a change asks to check: each created version, and each version a watched label
/// moved to. Events of one push that concern the same version make one trigger.
pub fn triggers(events: &[PromptEvent], watched: &[String]) -> Vec<Trigger> {
    let mut out: Vec<Trigger> = Vec::new();
    for e in events {
        let moved = match (e.action, &e.label) {
            (PromptAction::Created, _) => None,
            (PromptAction::Labelled, Some(l)) if watched.contains(l) => {
                Some((l.clone(), e.previous))
            }
            _ => continue,
        };
        let t = match out.iter_mut().find(|t| t.to == e.version) {
            Some(t) => t,
            None => {
                out.push(Trigger {
                    to: e.version,
                    moved: Vec::new(),
                });
                out.last_mut().expect("just pushed")
            }
        };
        if let Some(m) = moved {
            t.moved.push(m);
        }
    }
    out
}

/// Where `label` pointed at `at` (UTC microseconds), from the prompt's events (any order).
pub fn label_at(events: &[PromptEvent], label: &str, at: i64) -> Option<u32> {
    let mut sorted: Vec<&PromptEvent> = events
        .iter()
        .filter(|e| e.at <= at && e.label.as_deref() == Some(label))
        .collect();
    sorted.sort_by_key(|e| e.at);
    sorted.last().and_then(|e| match e.action {
        PromptAction::Labelled => Some(e.version),
        _ => None,
    })
}

/// The pairs `(pair, from, to)` to compare for trigger `t`: each watched label's version (or, for
/// a label that moved, the version it left), the previous version, and the cumulative baseline:
/// the newest evaluated version below `to`, else `production_then`. Pairs of the same versions
/// are kept once, under the first name.
pub fn pairs(
    head: &Prompt,
    t: &Trigger,
    watched: &[String],
    evaluated: &BTreeSet<u32>,
    production_then: Option<u32>,
) -> Vec<(String, u32, u32)> {
    let mut out: Vec<(String, u32, u32)> = Vec::new();
    let mut add = |name: String, from: u32| {
        if from != t.to && from >= 1 && !out.iter().any(|p| p.1 == from) {
            out.push((name, from, t.to));
        }
    };
    for l in watched {
        let from = match t.moved.iter().find(|m| &m.0 == l) {
            Some((_, previous)) => *previous,
            None => head.labels.get(l).copied(),
        };
        if let Some(f) = from {
            add(label_pair(l), f);
        }
    }
    if t.to > 1 {
        add(PAIR_PREVIOUS.into(), t.to - 1);
    }
    if let Some(base) = evaluated
        .range(..t.to)
        .next_back()
        .copied()
        .or(production_then)
    {
        add(PAIR_CUMULATIVE.into(), base);
    }
    out
}

/// The name a pair asked for directly gets: `previous` for consecutive versions, a watched
/// label's pair when `from` is where it points, else `request`.
pub fn pair_name(head: &Prompt, from: u32, to: u32, watched: &[String]) -> String {
    if let Some(l) = watched
        .iter()
        .find(|l| head.labels.get(*l) == Some(&from) && from != to)
    {
        return label_pair(l);
    }
    if from + 1 == to {
        return PAIR_PREVIOUS.into();
    }
    PAIR_REQUEST.into()
}

/// The `production` label as the cumulative fallback reads it.
pub const CUMULATIVE_LABEL: &str = DEFAULT_LABEL;

// ---------------------------------------------------------------------------------------------
// Storage

fn esc(name: &str) -> String {
    name.replace('/', "%2F")
}

fn verdict_key(name: &str, from: u32, to: u32) -> String {
    format!("prd/{}/{from:010}/{to:010}", esc(name))
}

fn verdicts_prefix(name: &str) -> String {
    format!("prd/{}/", esc(name))
}

fn summary_key(name: &str) -> String {
    format!("prs/{}", esc(name))
}

const SETTINGS_KEY: &str = "prompts/settings";

fn bad(e: impl std::fmt::Display) -> Error {
    Error::Storage(format!("bad prompt drift record: {e}"))
}

/// The cached verdict of a pair, whatever its digest.
pub async fn cached(
    rs: &dyn RecordStore,
    name: &str,
    from: u32,
    to: u32,
) -> Result<Option<PromptDrift>> {
    rs.get(&verdict_key(name, from, to))
        .await?
        .map(|v| serde_json::from_value(v).map_err(bad))
        .transpose()
}

/// Stores a verdict (without its diff blocks).
pub async fn store(rs: &dyn RecordStore, d: &PromptDrift) -> Result<()> {
    let mut d = d.clone();
    d.blocks.clear();
    let v = serde_json::to_value(&d).map_err(bad)?;
    rs.put(vec![(verdict_key(&d.name, d.from, d.to), v)])
        .await?;
    rs.flush().await
}

/// Every cached verdict of a prompt, by `from` then `to`.
pub async fn all_cached(rs: &dyn RecordStore, name: &str) -> Result<Vec<PromptDrift>> {
    rs.scan(&verdicts_prefix(name))
        .await?
        .into_iter()
        .map(|(_, v)| serde_json::from_value(v).map_err(bad))
        .collect()
}

/// The static levels of the cached `previous` pairs, by the newer version.
pub async fn previous_levels(
    rs: &dyn RecordStore,
    name: &str,
) -> Result<BTreeMap<u32, DriftLevel>> {
    Ok(all_cached(rs, name)
        .await?
        .into_iter()
        .filter(|d| d.from + 1 == d.to)
        .map(|d| (d.to, d.level))
        .collect())
}

/// The prompt's last summary.
pub async fn summary(rs: &dyn RecordStore, name: &str) -> Result<Option<DriftSummary>> {
    rs.get(&summary_key(name))
        .await?
        .map(|v| serde_json::from_value(v).map_err(bad))
        .transpose()
}

/// Every prompt's last summary, by name.
pub async fn summaries(rs: &dyn RecordStore) -> Result<BTreeMap<String, DriftSummary>> {
    let mut out = BTreeMap::new();
    for (k, v) in rs.scan("prs/").await? {
        let name = k.trim_start_matches("prs/").replace("%2F", "/");
        out.insert(name, serde_json::from_value(v).map_err(bad)?);
    }
    Ok(out)
}

pub async fn put_summary(rs: &dyn RecordStore, name: &str, s: &DriftSummary) -> Result<()> {
    let v = serde_json::to_value(s).map_err(bad)?;
    rs.put(vec![(summary_key(name), v)]).await?;
    rs.flush().await
}

/// Removes every verdict and the summary of a prompt.
pub async fn forget(rs: &dyn RecordStore, name: &str) -> Result<()> {
    let mut keys = rs.keys(&verdicts_prefix(name)).await?;
    keys.push(summary_key(name));
    rs.delete(keys).await?;
    rs.flush().await
}

/// The settings; the defaults before they were first saved.
pub async fn settings(rs: &dyn RecordStore) -> Result<PromptSettings> {
    match rs.get(SETTINGS_KEY).await? {
        Some(v) => serde_json::from_value(v).map_err(bad),
        None => Ok(PromptSettings::default()),
    }
}

pub async fn put_settings(rs: &dyn RecordStore, s: &PromptSettings) -> Result<()> {
    let v = serde_json::to_value(s).map_err(bad)?;
    rs.put(vec![(SETTINGS_KEY.to_string(), v)]).await?;
    rs.flush().await
}

/// The verdict of a pair under thresholds `t`: the cached one when its digest matches, else
/// computed and stored. `pair` names it in the answer.
pub async fn compare_cached(
    rs: &dyn RecordStore,
    a: &PromptVersion,
    b: &PromptVersion,
    pair: &str,
    t: &Thresholds,
) -> Result<PromptDrift> {
    let digest = config_digest(t);
    let old = cached(rs, &b.name, a.version, b.version).await?;
    if let Some(d) = &old {
        if d.config_digest == digest {
            return Ok(with_pair(d.clone(), pair));
        }
    }
    let mut d = verdict(a, b, pair, t, crate::store::now_micros());
    // New thresholds change the static checks only: the evaluations, the semantic check and
    // production evidence stay.
    let kept: Vec<DriftCheck> = old
        .into_iter()
        .flat_map(|o| o.checks)
        .filter(|c| {
            matches!(
                c,
                DriftCheck::Behaviour(_) | DriftCheck::Semantic(_) | DriftCheck::Outputs(_)
            )
        })
        .collect();
    if !kept.is_empty() {
        d.checks.extend(kept);
        finish(&mut d);
    }
    store(rs, &d).await?;
    Ok(d)
}

/// The semantic check of a verdict, if it has one.
pub fn semantic_of(d: &PromptDrift) -> Option<&SemanticCheck> {
    d.checks.iter().find_map(|c| match c {
        DriftCheck::Semantic(s) => Some(s),
        _ => None,
    })
}

/// The verdict with `check` as its semantic check (none: without one). The semantic check goes
/// after the static checks and before the behavioural evidence.
pub fn with_semantic(mut d: PromptDrift, check: Option<SemanticCheck>) -> PromptDrift {
    d.checks.retain(|c| !matches!(c, DriftCheck::Semantic(_)));
    if let Some(s) = check {
        let at = d
            .checks
            .iter()
            .position(|c| matches!(c, DriftCheck::Behaviour(_) | DriftCheck::Other))
            .unwrap_or(d.checks.len());
        d.checks.insert(at, DriftCheck::Semantic(s));
    }
    finish(&mut d);
    d
}

/// The quantile `q` of sorted values (linear interpolation).
fn quantile(sorted: &[f64], q: f64) -> f64 {
    let pos = q * (sorted.len() - 1) as f64;
    let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
    sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
}

/// The calibration of a prompt's history: the text distance and level of each step.
pub fn calibration(name: &str, versions: &[PromptVersion], t: &Thresholds) -> Calibration {
    let mut steps = Vec::new();
    for w in versions.windows(2) {
        let c = text(&w[0], &w[1], t);
        steps.push(CalibrationStep {
            from: w[0].version,
            to: w[1].version,
            token_distance: c.token_distance,
            level: c.level,
        });
    }
    let mut d: Vec<f64> = steps
        .iter()
        .filter(|s| s.level > DriftLevel::Unchanged)
        .map(|s| s.token_distance)
        .collect();
    d.sort_by(f64::total_cmp);
    let mut quantiles = BTreeMap::new();
    if d.len() >= 2 {
        for (k, q) in [
            ("p50", 0.5),
            ("p75", 0.75),
            ("p90", 0.9),
            ("p95", 0.95),
            ("max", 1.0),
        ] {
            quantiles.insert(k.to_string(), round4(quantile(&d, q)));
        }
    }
    let mut levels = BTreeMap::new();
    for s in &steps {
        *levels.entry(s.level.as_str().to_string()).or_insert(0) += 1;
    }
    Calibration {
        name: name.to_string(),
        steps,
        quantiles,
        thresholds: *t,
        levels,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn v(version: u32, template: Value) -> PromptVersion {
        let template: Template = serde_json::from_value(template).unwrap();
        PromptVersion {
            name: "support/answer".into(),
            version,
            kind: template.kind(),
            variables: template.variables(),
            template,
            model: Some("example-model".into()),
            params: Map::new(),
            config: Map::new(),
            commit_message: None,
            author: None,
            created_at: 0,
            source: Default::default(),
            upstream: None,
            content_hash: String::new(),
            changes: None,
            labels: Vec::new(),
            created: None,
            resolved: None,
            upstream_deleted: false,
        }
    }

    #[test]
    fn a_verdict_accounts_for_semantic_traces_and_outputs_checks() {
        let (a, b) = (
            v(1, json!("Answer briefly.")),
            v(2, json!("Answer briefly.")),
        );
        let mut d = verdict(&a, &b, PAIR_PREVIOUS, &Thresholds::default(), 0);
        assert_eq!(d.level, DriftLevel::Unchanged);
        d.checks.push(DriftCheck::Semantic(SemanticCheck {
            level: Some(DriftLevel::Moderate),
            max_distance: 0.3,
            mean_distance: 0.2,
            model: "example-embed".into(),
            model_digest: "d".into(),
            calibrated: true,
            thresholds: None,
            thresholds_from: None,
            chunks_from: 1,
            chunks_to: 1,
            unmatched: 0,
            chunks: Vec::new(),
        }));
        let windows = TraceWindows {
            label: "production".into(),
            moved_at: 0,
            from_start: 0,
            to_end: 1,
            complete: true,
            n_from: 120,
            n_to: 120,
        };
        let traces = BehaviourCheck {
            verdict: BehaviourVerdict::Regressed,
            suite: TRACES_SUITE.into(),
            experiment: None,
            dataset: None,
            from_runs: Vec::new(),
            to_run: String::new(),
            scores: vec![ScoreChange {
                score: "helpfulness".into(),
                verdict: BehaviourVerdict::Regressed,
                from: 0.8,
                to: 0.6,
                delta: -0.2,
                n: 120,
                higher_is_better: true,
                test: Some("mann-whitney u".into()),
                p: Some(1e-9),
                p_adjusted: Some(1e-9),
                rank_biserial: Some(-0.8),
                mde: Some(0.03),
                min_effect: 0.02,
                regressions: 0,
                fixed: 0,
                note: None,
            }],
            segments: Vec::new(),
            source: BehaviourSource::Traces,
            windows: Some(windows.clone()),
        };
        let mut refusal = crate::drift::feature_drift(
            &[&vigily_api::evals::FeatureSample {
                run_id: String::new(),
                feature: "refusal".into(),
                values: vec![json!("no"); 120],
            }],
            &vigily_api::evals::FeatureSample {
                run_id: String::new(),
                feature: "refusal".into(),
                values: (0..120)
                    .map(|i| json!(if i % 4 == 0 { "yes" } else { "no" }))
                    .collect(),
            },
        );
        refusal.level = crate::drift::Level::Drift;
        let outputs = OutputsCheck {
            level: crate::drift::Level::Drift,
            windows,
            features: vec![refusal],
        };
        let d = with_traces(d, Some(traces), Some(outputs));
        // The semantic level counts toward the verdict's; the behaviour comes from the traces.
        assert_eq!(d.level, DriftLevel::Moderate);
        assert_eq!(d.behaviour, Some(BehaviourVerdict::Regressed));
        let e = &d.explanation;
        assert!(e[0].starts_with("helpfulness fell"), "{e:?}");
        assert!(e[1].starts_with("Outputs: refusal shifted"), "{e:?}");
        assert!(e.iter().any(|l| l.starts_with("Observational:")), "{e:?}");
        assert!(e.iter().any(|l| l.starts_with("Meaning moved")), "{e:?}");
        assert!(d.summary.contains("moderate change"), "{}", d.summary);
        // The semantic check stays beside the production evidence.
        assert!(d
            .checks
            .iter()
            .any(|c| matches!(c, DriftCheck::Semantic(_))));
    }

    #[test]
    fn normalisation_and_tokens() {
        assert_eq!(
            normalise("Hi  {{ name }},\t you\r\nok  \n\n"),
            "Hi {{}}, you\nok"
        );
        assert_eq!(
            tokens("Hi {{}}, you're 42!"),
            ["Hi", "{{}}", ",", "you", "'", "re", "42", "!"]
        );
        assert_eq!(token_distance("a b c d", "a b x d"), 0.25);
    }

    #[test]
    fn text_levels_follow_the_thresholds() {
        let t = Thresholds::default();
        let base = "one two three four five six seven eight nine ten eleven twelve thirteen \
                    fourteen fifteen sixteen seventeen eighteen nineteen twenty twentyone";
        let typo = base.replacen(" seven ", " sevn ", 1);
        assert_eq!(compare_text(base, &typo, &t).0, DriftLevel::Minor);
        assert_eq!(
            compare_text(base, &base.to_uppercase(), &t).0,
            DriftLevel::Cosmetic
        );
        assert_eq!(
            compare_text(base, &format!("{base}  "), &t).0,
            DriftLevel::Cosmetic
        );
        assert_eq!(
            compare_text("Use {{a}} please", "Use {{b}} please", &t).0,
            DriftLevel::Unchanged
        );
    }

    #[test]
    fn pairs_cover_label_previous_and_cumulative_once() {
        let mut head = Prompt {
            name: "p".into(),
            kind: PromptKind::Text,
            latest_version: 8,
            labels: [("production".to_string(), 7)].into(),
            tags: vec![],
            source: Default::default(),
            connector: None,
            created_at: 0,
            updated_at: 0,
            upstream_deleted: vec![],
            drift: None,
        };
        let watched = vec!["production".to_string()];
        let t = Trigger {
            to: 8,
            moved: vec![],
        };
        let evaluated: BTreeSet<u32> = [5].into();
        assert_eq!(
            pairs(&head, &t, &watched, &evaluated, None),
            vec![
                ("label:production".into(), 7, 8),
                ("cumulative".into(), 5, 8)
            ]
        );
        // production moves 7 → 8: b against a.
        head.labels.insert("production".into(), 8);
        let t = Trigger {
            to: 8,
            moved: vec![("production".into(), Some(6))],
        };
        assert_eq!(
            pairs(&head, &t, &watched, &BTreeSet::new(), Some(3)),
            vec![
                ("label:production".into(), 6, 8),
                ("previous".into(), 7, 8),
                ("cumulative".into(), 3, 8)
            ]
        );
    }

    #[test]
    fn chat_messages_match_by_role_then_best_match() {
        let a = v(
            1,
            json!([{"role": "system", "content": "Be brief."},
                   {"role": "user", "content": "Example question one"},
                   {"role": "assistant", "content": "Example answer one"},
                   {"role": "user", "content": "{{question}}"}]),
        );
        let b = v(
            2,
            json!([{"role": "system", "content": "Be brief."},
                   {"role": "user", "content": "{{question}}"}]),
        );
        let s = structural(&a, &b);
        let whats: Vec<&str> = s.findings.iter().map(|f| f.what.as_str()).collect();
        assert_eq!(whats, ["messages_changed", "few_shot_count_changed"]);
        // The remaining user message pairs with its own text, not with the example.
        assert_eq!(
            text(&a, &b, &Thresholds::default()).level,
            DriftLevel::Unchanged
        );
        let blocks = diff_blocks(&a, &b);
        let names: Vec<&str> = blocks.iter().map(|b| b.message.as_str()).collect();
        assert_eq!(names, ["system", "user #1", "assistant", "user"]);
    }
}
