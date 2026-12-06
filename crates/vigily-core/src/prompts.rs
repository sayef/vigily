//! The prompt registry o                hanges: None, a [`RecordStore`]: prompt heads, immutable versions and label events.
//!
//! This module owns the key layout; every other part of vigily goes through these functions.
//!
//! | Key | Value |
//! |---|---|
//! | `prm/{name}` | [`Prompt`]: kind, newest version, labels, tags |
//! | `prv/{name}/{version:010}` | [`PromptVersion`], never rewritten |
//! | `pre/{name}/{at:020}-{n:03}` | [`PromptEvent`]: a version created, a label set or removed |
//!
//! Prompt names may hold `/` (folders), which also separates key segments, so `{name}` is the name
//! with every `/` written as `%2F` (names cannot contain `%`). Without that, the versions of
//! `support` would be read with those of `support/answer`. Dataset names allow no `/`, so their
//! keys needed no escaping.
//!
//! A push writes the version first, then its events, then the head, so a reader that sees a head
//! finds every version it names; versions above the head's `latest_version` belong to a push that
//! did not finish and are hidden. Writes are not serialised here: the engine holds one lock
//! around every change to the registry.
//!
//! Connectors import versions with [`import_version`], keeping the source's version numbers
//! (which may have gaps where versions were deleted upstream), set labels and tags to the
//! source's with [`sync_head`], and mark versions deleted upstream with [`mark_deleted`].
//!
//! A push whose content hash equals the newest version's makes no version. I compare with the
//! newest version only, so going back to an older text is a new version (with its own number
//! and events), which keeps the history in the order things happened.
//!
//! [`links`] reads what used a prompt from the runs and traces themselves: runs whose
//! `__prompt__` parameter names a version, the **prompt suites** of the eval runs among them
//! (experiment, dataset and prompt name, whatever the target reference), and traces whose summary
//! lists the version. Nothing is stored for links, so they need no upkeep when runs are deleted.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;
use vigily_api::prompts::{
    check_label, check_name, ChatEntry, LineChanges, LinkCounts, LinkedRun, NewPromptVersion,
    Prompt, PromptAction, PromptEvent, PromptLink, PromptLinks, PromptQuery, PromptSource,
    PromptSuite, PromptSuiteRun, PromptVersion, PromptVersionSummary, PromptVersions, PromptsQuery,
    Template, VersionLinks, DEFAULT_LABEL, PROMPT_PARAM,
};

use crate::catalog::{RunEntry, Snapshot};
use crate::error::{Error, Result};
use crate::evals::canonical_json;
use crate::records::RecordStore;
use crate::store::now_micros;
use crate::traces::TraceSummary;

/// UTC microseconds that never repeat in this process, so two changes in the same microsecond
/// still get distinct, ordered event keys.
fn tick() -> i64 {
    static LAST: parking_lot::Mutex<i64> = parking_lot::Mutex::new(0);
    let mut last = LAST.lock();
    *last = now_micros().max(*last + 1);
    *last
}

/// The largest template accepted, in bytes of text.
pub const MAX_TEMPLATE: usize = 1024 * 1024;
/// The most entries of a chat template.
pub const MAX_MESSAGES: usize = 1000;
/// The largest `params` or `config`, in bytes of JSON.
pub const MAX_SETTINGS: usize = 256 * 1024;
/// The most labels set by one push.
pub const MAX_PUSH_LABELS: usize = 20;
/// The most tags of a prompt.
pub const MAX_TAGS: usize = 50;

/// A prompt name as a key segment.
fn esc(name: &str) -> String {
    name.replace('/', "%2F")
}

fn head_key(name: &str) -> String {
    format!("prm/{}", esc(name))
}

fn version_key(name: &str, version: u32) -> String {
    format!("prv/{}/{version:010}", esc(name))
}

fn versions_prefix(name: &str) -> String {
    format!("prv/{}/", esc(name))
}

fn events_prefix(name: &str) -> String {
    format!("pre/{}/", esc(name))
}

fn from_value<T: serde::de::DeserializeOwned>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(|e| Error::Storage(format!("bad prompt record: {e}")))
}

fn to_value<T: serde::Serialize>(v: &T) -> Result<Value> {
    serde_json::to_value(v).map_err(|e| Error::Storage(e.to_string()))
}

fn invalid(m: impl Into<String>) -> Error {
    Error::InvalidArgument(m.into())
}

/// The content hash of a version: BLAKE3 over the canonical JSON of template, model, params and
/// config (object keys sorted), with all text in Unicode NFC, so the same text typed on systems
/// that compose accents differently hashes the same. The first 32 hex digits (128 bits).
pub fn content_hash(
    template: &Template,
    model: Option<&str>,
    params: &Map<String, Value>,
    config: &Map<String, Value>,
) -> String {
    let content = serde_json::json!({
        "template": template,
        "model": model,
        "params": params,
        "config": config,
    });
    let text: String = canonical_json(&content).nfc().collect();
    blake3::hash(text.as_bytes()).to_hex()[..32].to_string()
}

/// The template lines `next` adds and removes against version `prev` (a Myers line diff of
/// [`Template::to_text`]).
pub fn line_changes(prev: &PromptVersion, next: &Template) -> LineChanges {
    let (a, b) = (prev.template.to_text(), next.to_text());
    let diff = similar::TextDiff::from_lines(&a, &b);
    let (mut added, mut removed) = (0, 0);
    for c in diff.iter_all_changes() {
        match c.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    LineChanges {
        from: prev.version,
        added,
        removed,
    }
}

/// Checks a template.
fn check_template(t: &Template) -> Result<()> {
    let size = match t {
        Template::Text(s) => s.len(),
        Template::Chat(entries) => {
            if entries.is_empty() {
                return Err(invalid("a chat template needs at least one message"));
            }
            if entries.len() > MAX_MESSAGES {
                return Err(invalid(format!(
                    "a chat template holds at most {MAX_MESSAGES} entries"
                )));
            }
            let mut size = 0;
            for (i, e) in entries.iter().enumerate() {
                match e {
                    ChatEntry::Message { role, content } => {
                        let ok = !role.is_empty()
                            && role.len() <= 64
                            && role
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
                        if !ok {
                            return Err(invalid(format!(
                                "message {} has role {role:?}; a role is 1 to 64 letters, digits, \
                                 '_' or '-' (system, user, assistant)",
                                i + 1
                            )));
                        }
                        size += content.len();
                    }
                    ChatEntry::Placeholder { placeholder } => {
                        let refs =
                            vigily_api::prompts::variables(&format!("{{{{{placeholder}}}}}"));
                        if refs.len() != 1 || refs[0] != *placeholder || placeholder.len() > 64 {
                            return Err(invalid(format!(
                                "entry {} is a placeholder named {placeholder:?}; a placeholder \
                                 name is up to 64 letters, digits, '_', '.' or '-', starting with \
                                 a letter or '_'",
                                i + 1
                            )));
                        }
                    }
                }
            }
            size
        }
    };
    if size > MAX_TEMPLATE {
        return Err(invalid(format!(
            "the template is {size} bytes; at most {MAX_TEMPLATE} are accepted"
        )));
    }
    if matches!(t, Template::Text(s) if s.trim().is_empty()) {
        return Err(invalid("the template is empty"));
    }
    Ok(())
}

/// A name the routes use for something else (`/api/v1/prompts/settings`).
pub const RESERVED_NAMES: [&str; 1] = ["settings"];

fn check_push(req: &NewPromptVersion) -> Result<()> {
    check_name(&req.name).map_err(invalid)?;
    if RESERVED_NAMES.contains(&req.name.as_str()) {
        return Err(invalid(format!(
            "prompt name {:?} is reserved for the prompt settings; use another name, or put it in \
             a folder (team/{})",
            req.name, req.name
        )));
    }
    check_template(&req.template)?;
    if let Some(k) = req.kind {
        if k != req.template.kind() {
            return Err(invalid(format!(
                "kind is {} but the template is {} (a string is a text template, a list of \
                 messages a chat template)",
                k.as_str(),
                req.template.kind().as_str()
            )));
        }
    }
    if req
        .model
        .as_ref()
        .is_some_and(|m| m.trim().is_empty() || m.len() > 256)
    {
        return Err(invalid("model must be 1 to 256 characters"));
    }
    for (what, m) in [("params", &req.params), ("config", &req.config)] {
        let n = Value::Object(m.clone()).to_string().len();
        if n > MAX_SETTINGS {
            return Err(invalid(format!(
                "{what} is {n} bytes of JSON; at most {MAX_SETTINGS} are accepted"
            )));
        }
    }
    if req
        .commit_message
        .as_ref()
        .is_some_and(|m| m.chars().count() > 2000)
    {
        return Err(invalid("a commit message is at most 2000 characters"));
    }
    if req.labels.len() > MAX_PUSH_LABELS {
        return Err(invalid(format!(
            "a push sets at most {MAX_PUSH_LABELS} labels"
        )));
    }
    for l in &req.labels {
        check_label(l).map_err(invalid)?;
    }
    if let Some(tags) = &req.tags {
        if tags.len() > MAX_TAGS {
            return Err(invalid(format!("a prompt has at most {MAX_TAGS} tags")));
        }
        if let Some(t) = tags
            .iter()
            .find(|t| t.trim().is_empty() || t.chars().count() > 64)
        {
            return Err(invalid(format!("tag {t:?} must be 1 to 64 characters")));
        }
    }
    Ok(())
}

/// The head of prompt `name`, if it exists.
pub async fn prompt(rs: &dyn RecordStore, name: &str) -> Result<Option<Prompt>> {
    check_name(name).map_err(invalid)?;
    rs.get(&head_key(name))
        .await?
        .map(from_value::<Prompt>)
        .transpose()
}

async fn head(rs: &dyn RecordStore, name: &str) -> Result<Prompt> {
    prompt(rs, name)
        .await?
        .ok_or_else(|| Error::NotFound(format!("prompt {name}")))
}

/// Every prompt that matches `q`, by name.
pub async fn prompts(rs: &dyn RecordStore, q: &PromptsQuery) -> Result<Vec<Prompt>> {
    let folder = q
        .folder
        .as_deref()
        .map(|f| f.trim_matches('/'))
        .filter(|f| !f.is_empty())
        .map(|f| format!("{f}/"));
    let text =
        q.q.as_deref()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty());
    let mut out = Vec::new();
    for (_, v) in rs.scan("prm/").await? {
        let p: Prompt = from_value(v)?;
        let keep = folder
            .as_ref()
            .is_none_or(|f| p.name.starts_with(f.as_str()))
            && q.tag.as_ref().is_none_or(|t| p.tags.contains(t))
            && q.source.is_none_or(|s| p.source == s)
            && text
                .as_ref()
                .is_none_or(|t| p.name.to_lowercase().contains(t.as_str()));
        if keep {
            out.push(p);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    if !out.is_empty() {
        let mut summaries = crate::prompt_drift::summaries(rs).await?;
        for p in &mut out {
            p.drift = summaries.remove(&p.name);
        }
    }
    Ok(out)
}

/// Version `version` of a prompt whose head is `p`, as stored (without labels).
async fn stored_version(rs: &dyn RecordStore, p: &Prompt, version: u32) -> Result<PromptVersion> {
    let missing = || Error::NotFound(format!("prompt {} version {version}", p.name));
    if version == 0 || version > p.latest_version {
        return Err(missing());
    }
    from_value(
        rs.get(&version_key(&p.name, version))
            .await?
            .ok_or_else(missing)?,
    )
}

/// The version `q` asks for: a version number, a label (`latest` is the newest version), or
/// neither for `production` when it is set and the newest version otherwise. The answer lists
/// the labels that point at it.
pub async fn resolve(rs: &dyn RecordStore, name: &str, q: &PromptQuery) -> Result<PromptVersion> {
    let p = head(rs, name).await?;
    let version = match (q.version, q.label.as_deref()) {
        (Some(_), Some(_)) => return Err(invalid("ask for a version or a label, not both")),
        (Some(v), None) => v,
        (None, Some(vigily_api::prompts::LATEST)) => p.latest_version,
        (None, Some(l)) => *p
            .labels
            .get(l)
            .ok_or_else(|| Error::NotFound(format!("prompt {name} has no label {l}")))?,
        (None, None) => p
            .labels
            .get(DEFAULT_LABEL)
            .copied()
            .unwrap_or(p.latest_version),
    };
    let mut v = stored_version(rs, &p, version).await?;
    v.labels = p.labels_of(v.version);
    v.upstream_deleted = p.upstream_deleted.contains(&v.version);
    Ok(v)
}

/// Every version of a prompt, newest first, with the labels that point at each.
pub async fn versions(rs: &dyn RecordStore, name: &str) -> Result<PromptVersions> {
    let mut p = head(rs, name).await?;
    p.drift = crate::prompt_drift::summary(rs, name).await?;
    let levels = crate::prompt_drift::previous_levels(rs, name).await?;
    let mut linked = crate::prompt_linked::all(rs, name).await?;
    let mut versions = Vec::new();
    for (_, v) in rs.scan(&versions_prefix(name)).await? {
        let v: PromptVersion = from_value(v)?;
        if v.version > p.latest_version {
            continue;
        }
        versions.push(PromptVersionSummary {
            version: v.version,
            labels: p.labels_of(v.version),
            model: v.model,
            commit_message: v.commit_message,
            author: v.author,
            created_at: v.created_at,
            content_hash: v.content_hash,
            changes: v.changes,
            upstream_deleted: p.upstream_deleted.contains(&v.version),
            drift: levels.get(&v.version).copied(),
            linked: linked.remove(&v.version),
        });
    }
    versions.reverse();
    Ok(PromptVersions {
        prompt: p,
        versions,
    })
}

/// Every version of a prompt, oldest first, as stored (without labels).
pub async fn all_versions(rs: &dyn RecordStore, name: &str) -> Result<Vec<PromptVersion>> {
    let p = head(rs, name).await?;
    let mut out = Vec::new();
    for (_, v) in rs.scan(&versions_prefix(name)).await? {
        let v: PromptVersion = from_value(v)?;
        if v.version <= p.latest_version {
            out.push(v);
        }
    }
    Ok(out)
}

/// The changes to a prompt, newest first.
pub async fn events(rs: &dyn RecordStore, name: &str) -> Result<Vec<PromptEvent>> {
    head(rs, name).await?;
    let mut out: Vec<PromptEvent> = rs
        .scan(&events_prefix(name))
        .await?
        .into_iter()
        .map(|(_, v)| from_value(v))
        .collect::<Result<_>>()?;
    out.reverse();
    Ok(out)
}

/// What a push or a label change did.
#[derive(Clone, Debug)]
pub struct Change {
    pub prompt: Prompt,
    /// The pushed version (with its labels and `created`); `None` for a label change.
    pub version: Option<PromptVersion>,
    /// The events it recorded, in order; empty when nothing changed.
    pub events: Vec<PromptEvent>,
}

/// Writes the rows of a change: a new version first, then its events, then the head.
async fn write(
    rs: &dyn RecordStore,
    new_version: Option<&PromptVersion>,
    events: &[PromptEvent],
    head: &Prompt,
) -> Result<()> {
    let mut rows = Vec::new();
    if let Some(v) = new_version {
        rows.push((version_key(&v.name, v.version), to_value(v)?));
    }
    for (i, e) in events.iter().enumerate() {
        rows.push((
            format!("{}{:020}-{i:03}", events_prefix(&head.name), e.at),
            to_value(e)?,
        ));
    }
    // The drift summary is kept under its own key, never with the head.
    let mut stored = head.clone();
    stored.drift = None;
    rows.push((head_key(&head.name), to_value(&stored)?));
    rs.put(rows).await?;
    rs.flush().await
}

/// Points `label` at `version` in `p`, returning the event when it moved.
fn move_label(
    p: &mut Prompt,
    label: &str,
    version: u32,
    at: i64,
    principal: &str,
) -> Option<PromptEvent> {
    let previous = p.labels.insert(label.to_string(), version);
    (previous != Some(version)).then(|| PromptEvent {
        at,
        principal: principal.to_string(),
        action: PromptAction::Labelled,
        version,
        label: Some(label.to_string()),
        previous,
    })
}

/// Pushes a version of a prompt pushed to vigily (the caller refuses imported prompts). A push
/// equal to the newest version makes none and answers that version with `created: false`; its
/// labels and tags still apply.
pub async fn push(rs: &dyn RecordStore, req: NewPromptVersion, principal: &str) -> Result<Change> {
    check_push(&req)?;
    let at = tick();
    let kind = req.template.kind();
    let existing = prompt(rs, &req.name).await?;
    if let Some(p) = &existing {
        if p.kind != kind {
            return Err(Error::Conflict(format!(
                "prompt {} is a {} prompt and stays one; push a {} template, or use a new name",
                p.name,
                p.kind.as_str(),
                p.kind.as_str()
            )));
        }
    }
    let hash = content_hash(
        &req.template,
        req.model.as_deref(),
        &req.params,
        &req.config,
    );
    let newest = match &existing {
        Some(p) => Some(stored_version(rs, p, p.latest_version).await?),
        None => None,
    };
    let mut p = existing.unwrap_or_else(|| Prompt {
        name: req.name.clone(),
        kind,
        latest_version: 0,
        labels: Default::default(),
        tags: Vec::new(),
        source: PromptSource::Vigily,
        connector: None,
        created_at: at,
        updated_at: at,
        upstream_deleted: Vec::new(),
        drift: None,
    });
    let mut events = Vec::new();
    let (mut version, created) = match newest {
        Some(n) if n.content_hash == hash => (n, false),
        newest => {
            let changes = newest.as_ref().map(|n| line_changes(n, &req.template));
            let v = PromptVersion {
                name: req.name.clone(),
                version: p.latest_version + 1,
                kind,
                variables: req.template.variables(),
                template: req.template,
                model: req.model,
                params: req.params,
                config: req.config,
                commit_message: req.commit_message.filter(|m| !m.trim().is_empty()),
                author: Some(principal.to_string()),
                created_at: at,
                source: PromptSource::Vigily,
                upstream: None,
                resolved: None,
                content_hash: hash,
                changes,
                labels: Vec::new(),
                created: None,
                upstream_deleted: false,
            };
            events.push(PromptEvent {
                at,
                principal: principal.to_string(),
                action: PromptAction::Created,
                version: v.version,
                label: None,
                previous: None,
            });
            p.latest_version = v.version;
            (v, true)
        }
    };
    let labels: BTreeSet<&String> = req.labels.iter().collect();
    for l in labels {
        events.extend(move_label(&mut p, l, version.version, at, principal));
    }
    let mut tags_changed = false;
    if let Some(mut tags) = req.tags {
        let mut seen = BTreeSet::new();
        tags.retain(|t| seen.insert(t.clone()));
        tags_changed = tags != p.tags;
        p.tags = tags;
    }
    if !events.is_empty() || tags_changed {
        p.updated_at = at;
        write(rs, created.then_some(&version), &events, &p).await?;
    }
    version.labels = p.labels_of(version.version);
    version.created = Some(created);
    Ok(Change {
        prompt: p,
        version: Some(version),
        events,
    })
}

/// Points `label` at `version`. Setting a label where it already points changes nothing.
pub async fn set_label(
    rs: &dyn RecordStore,
    name: &str,
    label: &str,
    version: u32,
    principal: &str,
) -> Result<Change> {
    check_label(label).map_err(invalid)?;
    let mut p = head(rs, name).await?;
    stored_version(rs, &p, version).await?;
    let at = tick();
    let events: Vec<PromptEvent> = move_label(&mut p, label, version, at, principal)
        .into_iter()
        .collect();
    if !events.is_empty() {
        p.updated_at = at;
        write(rs, None, &events, &p).await?;
    }
    Ok(Change {
        prompt: p,
        version: None,
        events,
    })
}

/// Removes `label`. Removing a label that is not set changes nothing.
pub async fn remove_label(
    rs: &dyn RecordStore,
    name: &str,
    label: &str,
    principal: &str,
) -> Result<Change> {
    check_label(label).map_err(invalid)?;
    let mut p = head(rs, name).await?;
    let at = tick();
    let events: Vec<PromptEvent> = match p.labels.remove(label) {
        Some(version) => vec![PromptEvent {
            at,
            principal: principal.to_string(),
            action: PromptAction::Unlabelled,
            version,
            label: Some(label.to_string()),
            previous: None,
        }],
        None => Vec::new(),
    };
    if !events.is_empty() {
        p.updated_at = at;
        write(rs, None, &events, &p).await?;
    }
    Ok(Change {
        prompt: p,
        version: None,
        events,
    })
}

/// Deletes a prompt: its head, versions and events. Returns how many versions it had.
pub async fn delete(rs: &dyn RecordStore, name: &str) -> Result<u32> {
    let p = head(rs, name).await?;
    // The head goes first: a prompt without a head is gone, even if deleting the rest fails.
    rs.delete(vec![head_key(name)]).await?;
    let mut keys = rs.keys(&versions_prefix(name)).await?;
    keys.extend(rs.keys(&events_prefix(name)).await?);
    if !keys.is_empty() {
        rs.delete(keys).await?;
    }
    crate::prompt_drift::forget(rs, name).await?;
    crate::prompt_linked::forget(rs, name).await?;
    rs.flush().await?;
    Ok(p.latest_version)
}

// ---------------------------------------------------------------------------------------------
// Imports: versions a connector brings in from another prompt registry

/// A version as a connector read it from its source.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportedVersion {
    /// The registry name (`langfuse/<connector>/<name>`).
    pub name: String,
    /// The source's version number, kept as it is.
    pub version: u32,
    pub template: Template,
    /// The template with prompt references inlined, when the connector stores it.
    pub resolved: Option<Template>,
    pub model: Option<String>,
    pub params: Map<String, Value>,
    pub config: Map<String, Value>,
    pub commit_message: Option<String>,
    /// UTC microseconds at the source; the import time when unknown.
    pub created_at: Option<i64>,
    pub upstream: vigily_api::prompts::Upstream,
}

/// What [`import_version`] did.
#[derive(Clone, Debug, PartialEq)]
pub enum Imported {
    /// A new version was stored.
    Created(Box<PromptVersion>),
    /// The version was stored before with the same content: nothing changed.
    Unchanged,
    /// The version was stored before with other content. The stored version is kept.
    Conflict { stored: String, upstream: String },
}

/// Whether connector `connector` may write imports to prompt `p`: never to a prompt pushed to
/// vigily, and only to its own or an orphaned connector's (one that no longer exists, per
/// `known`).
pub fn check_owner(
    p: &Prompt,
    connector: &str,
    known: &(dyn Fn(&str) -> bool + Sync),
) -> Result<()> {
    match (&p.source, p.connector.as_deref()) {
        (PromptSource::Vigily, _) => Err(Error::Conflict(format!(
            "prompt {} was pushed to vigily; an import does not write over it",
            p.name
        ))),
        (_, Some(c)) if c == connector || !known(c) => Ok(()),
        (_, other) => Err(Error::Conflict(format!(
            "prompt {} is imported by another connector ({})",
            p.name,
            other.unwrap_or("unknown")
        ))),
    }
}

/// Stores version `iv.version` of an imported prompt when it is new. The identity is the name
/// and the source's version number: a version stored before is never written again, whether or
/// not its content still matches (a mismatch is answered as [`Imported::Conflict`] so the
/// connector can log it). `known` tells whether a connector id still exists, so prompts of a
/// deleted connector can be adopted by a new one under the same name.
pub async fn import_version(
    rs: &dyn RecordStore,
    connector: &str,
    source: PromptSource,
    iv: ImportedVersion,
    principal: &str,
    known: &(dyn Fn(&str) -> bool + Sync),
) -> Result<(Imported, Vec<PromptEvent>)> {
    check_name(&iv.name).map_err(invalid)?;
    check_template(&iv.template)?;
    if let Some(r) = &iv.resolved {
        check_template(r)?;
    }
    if iv.version == 0 {
        return Err(invalid("version numbers start at 1"));
    }
    let kind = iv.template.kind();
    let hash = content_hash(&iv.template, iv.model.as_deref(), &iv.params, &iv.config);
    let existing = prompt(rs, &iv.name).await?;
    if let Some(p) = &existing {
        check_owner(p, connector, known)?;
        if p.kind != kind {
            return Err(Error::Conflict(format!(
                "prompt {} is a {} prompt; version {} is {}",
                p.name,
                p.kind.as_str(),
                iv.version,
                kind.as_str()
            )));
        }
        if let Some(v) = rs.get(&version_key(&iv.name, iv.version)).await? {
            let stored: PromptVersion = from_value(v)?;
            return Ok((
                if stored.content_hash == hash {
                    Imported::Unchanged
                } else {
                    Imported::Conflict {
                        stored: stored.content_hash,
                        upstream: hash,
                    }
                },
                Vec::new(),
            ));
        }
    }
    let at = tick();
    let mut p = existing.unwrap_or_else(|| Prompt {
        name: iv.name.clone(),
        kind,
        latest_version: 0,
        labels: Default::default(),
        tags: Vec::new(),
        source,
        connector: Some(connector.to_string()),
        created_at: at,
        updated_at: at,
        upstream_deleted: Vec::new(),
        drift: None,
    });
    p.connector = Some(connector.to_string());
    // The version before it, for the line changes: the highest stored number below it.
    let mut before = None;
    for (_, v) in rs.scan(&versions_prefix(&iv.name)).await? {
        let v: PromptVersion = from_value(v)?;
        if v.version < iv.version {
            before = Some(v);
        }
    }
    let resolved = iv.resolved.filter(|r| *r != iv.template);
    let v = PromptVersion {
        name: iv.name.clone(),
        version: iv.version,
        kind,
        variables: iv.template.variables(),
        changes: before.as_ref().map(|b| line_changes(b, &iv.template)),
        template: iv.template,
        model: iv.model.filter(|m| !m.trim().is_empty()),
        params: iv.params,
        config: iv.config,
        commit_message: iv.commit_message.filter(|m| !m.trim().is_empty()),
        author: None,
        created_at: iv.created_at.unwrap_or(at),
        source,
        upstream: Some(iv.upstream),
        resolved,
        content_hash: hash,
        labels: Vec::new(),
        created: None,
        upstream_deleted: false,
    };
    let events = vec![PromptEvent {
        at,
        principal: principal.to_string(),
        action: PromptAction::Created,
        version: v.version,
        label: None,
        previous: None,
    }];
    p.latest_version = p.latest_version.max(v.version);
    p.upstream_deleted.retain(|d| *d != v.version);
    p.updated_at = at;
    write(rs, Some(&v), &events, &p).await?;
    let mut answer = v;
    answer.labels = p.labels_of(answer.version);
    answer.created = Some(true);
    Ok((Imported::Created(Box::new(answer)), events))
}

/// The version numbers stored for prompt `name`, in order; empty when it does not exist.
pub async fn version_numbers(rs: &dyn RecordStore, name: &str) -> Result<Vec<u32>> {
    let Some(p) = prompt(rs, name).await? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (_, v) in rs.scan(&versions_prefix(name)).await? {
        let v: PromptVersion = from_value(v)?;
        if v.version <= p.latest_version {
            out.push(v.version);
        }
    }
    Ok(out)
}

/// Sets an imported prompt's labels and tags to the source's: labels that point elsewhere move,
/// labels the source no longer has are removed, and labels on versions that are not stored are
/// skipped. The caller checks ownership first ([`check_owner`]). Returns the events (none when
/// nothing changed).
pub async fn sync_head(
    rs: &dyn RecordStore,
    name: &str,
    connector: &str,
    labels: &BTreeMap<String, u32>,
    tags: Option<&[String]>,
    principal: &str,
) -> Result<Vec<PromptEvent>> {
    let mut p = head(rs, name).await?;
    // A connector that adopted the prompts of a deleted one takes them over.
    let adopted = p.connector.as_deref() != Some(connector);
    p.connector = Some(connector.to_string());
    let stored: BTreeSet<u32> = version_numbers(rs, name).await?.into_iter().collect();
    let at = tick();
    let mut events = Vec::new();
    let gone: Vec<(String, u32)> = p
        .labels
        .iter()
        .filter(|(l, _)| !labels.contains_key(*l))
        .map(|(l, v)| (l.clone(), *v))
        .collect();
    for (l, v) in gone {
        p.labels.remove(&l);
        events.push(PromptEvent {
            at,
            principal: principal.to_string(),
            action: PromptAction::Unlabelled,
            version: v,
            label: Some(l),
            previous: None,
        });
    }
    for (l, v) in labels {
        if check_label(l).is_err() || !stored.contains(v) || p.upstream_deleted.contains(v) {
            continue;
        }
        events.extend(move_label(&mut p, l, *v, at, principal));
    }
    let mut tags_changed = false;
    if let Some(tags) = tags {
        let mut seen = BTreeSet::new();
        let tags: Vec<String> = tags
            .iter()
            .filter(|t| !t.trim().is_empty() && t.chars().count() <= 64)
            .filter(|t| seen.insert((*t).clone()))
            .take(MAX_TAGS)
            .cloned()
            .collect();
        tags_changed = tags != p.tags;
        p.tags = tags;
    }
    if !events.is_empty() || tags_changed || adopted {
        p.updated_at = at;
        write(rs, None, &events, &p).await?;
    }
    Ok(events)
}

/// Marks versions of an imported prompt as deleted at the source. They stay readable; labels on
/// them are removed. Versions already marked or not stored are skipped. Returns the events.
pub async fn mark_deleted(
    rs: &dyn RecordStore,
    name: &str,
    versions: &[u32],
    principal: &str,
) -> Result<Vec<PromptEvent>> {
    let mut p = head(rs, name).await?;
    let stored: BTreeSet<u32> = version_numbers(rs, name).await?.into_iter().collect();
    let at = tick();
    let mut events = Vec::new();
    for v in versions {
        if !stored.contains(v) || p.upstream_deleted.contains(v) {
            continue;
        }
        let on: Vec<String> = p.labels_of(*v);
        for l in on {
            p.labels.remove(&l);
            events.push(PromptEvent {
                at,
                principal: principal.to_string(),
                action: PromptAction::Unlabelled,
                version: *v,
                label: Some(l),
                previous: None,
            });
        }
        p.upstream_deleted.push(*v);
        events.push(PromptEvent {
            at,
            principal: principal.to_string(),
            action: PromptAction::Deleted,
            version: *v,
            label: None,
            previous: None,
        });
    }
    if !events.is_empty() {
        p.upstream_deleted.sort_unstable();
        p.updated_at = at;
        write(rs, None, &events, &p).await?;
    }
    Ok(events)
}

// ---------------------------------------------------------------------------------------------
// Links: runs, prompt suites and traces that used a prompt's versions

/// The prompt version a run used: its `__prompt__` parameter, when it names a valid version.
pub fn prompt_link(e: &RunEntry) -> Option<PromptLink> {
    let v = e.params.get(PROMPT_PARAM)?;
    serde_json::from_value::<PromptLink>(v.clone())
        .ok()
        .filter(|l| check_name(&l.name).is_ok() && l.version >= 1)
}

/// The key of a prompt suite: experiment, dataset and prompt name.
pub fn prompt_suite_key(experiment: Option<&str>, dataset: Option<&str>, prompt: &str) -> String {
    let s = format!(
        "prompt-suite\u{0}{}\u{0}{}\u{0}{prompt}",
        experiment.unwrap_or(""),
        dataset.unwrap_or("")
    );
    crate::evals::hash_hex(s.as_bytes())[..12].to_string()
}

/// What links to each prompt, by name, in one pass over the runs and traces: the counts of
/// [`links`] over every version. Archived runs are left out, as they are there.
pub fn link_counts(snap: &Snapshot, traces: &[TraceSummary]) -> BTreeMap<String, LinkCounts> {
    let mut out: BTreeMap<String, LinkCounts> = BTreeMap::new();
    let mut suites: BTreeSet<String> = BTreeSet::new();
    for e in &snap.runs {
        if e.run.archived {
            continue;
        }
        let Some(link) = prompt_link(e) else {
            continue;
        };
        let c = out.entry(link.name.clone()).or_default();
        if e.kind() != "eval" {
            c.runs += 1;
            continue;
        }
        c.eval_runs += 1;
        let dataset = e
            .params
            .get(crate::drift::EVAL_META)
            .and_then(|m| m.get("dataset"))
            .and_then(|d| d.get("name"))
            .and_then(Value::as_str);
        if suites.insert(prompt_suite_key(
            e.run.experiment.as_deref(),
            dataset,
            &link.name,
        )) {
            c.suites += 1;
        }
    }
    for t in traces {
        let names: BTreeSet<&str> = t.prompts.iter().map(|p| p.name.as_str()).collect();
        for n in names {
            out.entry(n.to_string()).or_default().traces += 1;
        }
    }
    out
}

/// What links to the versions of prompt `name` (or to `version` only): runs whose `__prompt__`
/// names it, the prompt suites of its eval runs, and the traces whose spans used it. Archived
/// runs are left out, as they are from suites.
pub fn links(
    snap: &Snapshot,
    traces: &[TraceSummary],
    name: &str,
    version: Option<u32>,
) -> PromptLinks {
    let wanted = |v: u32| version.is_none_or(|w| w == v);
    let mut counts: BTreeMap<u32, VersionLinks> = BTreeMap::new();
    let bump = |m: &mut BTreeMap<u32, VersionLinks>, v: u32, f: fn(&mut VersionLinks)| {
        f(m.entry(v).or_insert(VersionLinks {
            version: v,
            eval_runs: 0,
            runs: 0,
            traces: 0,
        }))
    };
    let mut runs = Vec::new();
    let mut suites: BTreeMap<String, PromptSuite> = BTreeMap::new();
    for e in &snap.runs {
        if e.run.archived {
            continue;
        }
        let Some(link) = prompt_link(e) else {
            continue;
        };
        if link.name != name || !wanted(link.version) {
            continue;
        }
        runs.push(LinkedRun {
            run_id: e.run.id.clone(),
            name: e.run.display_name(),
            kind: e.kind().to_string(),
            experiment: e.run.experiment.clone(),
            created_at: e.run.created_at,
            status: e.run.status,
            version: link.version,
        });
        if e.kind() != "eval" {
            bump(&mut counts, link.version, |c| c.runs += 1);
            continue;
        }
        bump(&mut counts, link.version, |c| c.eval_runs += 1);
        let dataset = e
            .params
            .get(crate::drift::EVAL_META)
            .and_then(|m| m.get("dataset"));
        let dataset_name = dataset.and_then(|d| d.get("name")).and_then(Value::as_str);
        let key = prompt_suite_key(e.run.experiment.as_deref(), dataset_name, name);
        let s = suites.entry(key.clone()).or_insert_with(|| PromptSuite {
            key,
            experiment: e.run.experiment.clone(),
            dataset: dataset_name.map(str::to_string),
            prompt: name.to_string(),
            versions: Vec::new(),
            scores: Vec::new(),
            runs: Vec::new(),
        });
        let scores: BTreeMap<String, f64> = e
            .series
            .iter()
            .filter_map(|x| {
                let score = x.series.name.strip_prefix(crate::drift::SCORE_PREFIX)?;
                Some((score.to_string(), x.summary.last?))
            })
            .collect();
        for k in scores.keys() {
            if !s.scores.contains(k) {
                s.scores.push(k.clone());
            }
        }
        if !s.versions.contains(&link.version) {
            s.versions.push(link.version);
        }
        s.runs.push(PromptSuiteRun {
            run_id: e.run.id.clone(),
            name: e.run.display_name(),
            created_at: e.run.created_at,
            status: e.run.status,
            version: link.version,
            dataset_version: dataset
                .and_then(|d| d.get("version"))
                .and_then(Value::as_u64),
            scores,
        });
    }
    for t in traces {
        let mut seen = BTreeSet::new();
        for p in &t.prompts {
            if p.name == name && wanted(p.version) && seen.insert(p.version) {
                bump(&mut counts, p.version, |c| c.traces += 1);
            }
        }
    }
    let mut suites: Vec<PromptSuite> = suites.into_values().collect();
    for s in &mut suites {
        s.runs.sort_by_key(|r| r.created_at);
        s.versions.sort_unstable();
        s.scores.sort();
    }
    suites.sort_by_key(|s| std::cmp::Reverse(s.runs.last().map_or(0, |r| r.created_at)));
    runs.sort_by_key(|r| std::cmp::Reverse(r.created_at));
    PromptLinks {
        name: name.to_string(),
        versions: counts.into_values().rev().collect(),
        suites,
        runs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::records::MemoryRecords;
    use serde_json::json;

    fn new(name: &str, template: Value) -> NewPromptVersion {
        NewPromptVersion {
            name: name.into(),
            template: serde_json::from_value(template).unwrap(),
            kind: None,
            model: Some("example-model".into()),
            params: json!({"temperature": 0.2}).as_object().unwrap().clone(),
            config: Map::new(),
            commit_message: None,
            labels: Vec::new(),
            tags: None,
        }
    }

    #[tokio::test]
    async fn pushes_make_sequential_immutable_versions_and_repeat_pushes_are_idempotent() {
        let rs = MemoryRecords::new();
        let c = push(
            &rs,
            new("support/answer", json!("Answer {{question}}")),
            "local",
        )
        .await
        .unwrap();
        let v1 = c.version.unwrap();
        assert_eq!((v1.version, v1.created), (1, Some(true)));
        assert_eq!(v1.variables, ["question"]);
        assert_eq!(v1.author.as_deref(), Some("local"));
        assert!(v1.changes.is_none());

        let again = push(
            &rs,
            new("support/answer", json!("Answer {{question}}")),
            "ci",
        )
        .await
        .unwrap();
        let same = again.version.unwrap();
        assert_eq!((same.version, same.created), (1, Some(false)));
        assert!(again.events.is_empty());

        let mut req = new("support/answer", json!("Answer {{ question }} briefly."));
        req.labels = vec!["production".into()];
        req.commit_message = Some("Shorter answers".into());
        let c = push(&rs, req, "ci").await.unwrap();
        let v2 = c.version.unwrap();
        assert_eq!(v2.version, 2);
        assert_eq!(v2.labels, ["production"]);
        let changes = v2.changes.unwrap();
        assert_eq!((changes.from, changes.added, changes.removed), (1, 1, 1));
        let actions: Vec<_> = c.events.iter().map(|e| e.action).collect();
        assert_eq!(actions, [PromptAction::Created, PromptAction::Labelled]);

        // Going back to the first text is a new version.
        let v3 = push(
            &rs,
            new("support/answer", json!("Answer {{question}}")),
            "ci",
        )
        .await
        .unwrap()
        .version
        .unwrap();
        assert_eq!(v3.version, 3);
        assert_eq!(v3.content_hash, v1.content_hash);

        // A prompt in the folder is not mixed up with a prompt named like the folder.
        push(&rs, new("support", json!("Other")), "ci")
            .await
            .unwrap();
        assert_eq!(versions(&rs, "support").await.unwrap().versions.len(), 1);
        let all = versions(&rs, "support/answer").await.unwrap();
        assert_eq!(
            all.versions.iter().map(|v| v.version).collect::<Vec<_>>(),
            [3, 2, 1]
        );

        // The default answer is production, else the newest version.
        let q = PromptQuery::default();
        assert_eq!(resolve(&rs, "support/answer", &q).await.unwrap().version, 2);
        assert_eq!(resolve(&rs, "support", &q).await.unwrap().version, 1);
        let latest = PromptQuery {
            label: Some("latest".into()),
            ..q.clone()
        };
        assert_eq!(
            resolve(&rs, "support/answer", &latest)
                .await
                .unwrap()
                .version,
            3
        );
        let e = resolve(
            &rs,
            "support/answer",
            &PromptQuery {
                version: Some(9),
                ..q
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(e, Error::NotFound(_)), "{e}");
    }

    #[tokio::test]
    async fn labels_move_and_every_move_is_an_event() {
        let rs = MemoryRecords::new();
        for t in ["one", "two", "three"] {
            push(&rs, new("p", json!(t)), "local").await.unwrap();
        }
        assert_eq!(
            set_label(&rs, "p", "production", 1, "a")
                .await
                .unwrap()
                .events
                .len(),
            1
        );
        assert!(set_label(&rs, "p", "production", 1, "a")
            .await
            .unwrap()
            .events
            .is_empty());
        let moved = set_label(&rs, "p", "production", 3, "b").await.unwrap();
        assert_eq!(moved.events[0].previous, Some(1));
        assert_eq!(moved.prompt.labels["production"], 3);
        assert!(set_label(&rs, "p", "latest", 1, "a").await.is_err());
        assert!(matches!(
            set_label(&rs, "p", "staging", 4, "a").await.unwrap_err(),
            Error::NotFound(_)
        ));
        let removed = remove_label(&rs, "p", "production", "c").await.unwrap();
        assert_eq!(removed.events[0].action, PromptAction::Unlabelled);
        assert!(removed.prompt.labels.is_empty());
        assert!(remove_label(&rs, "p", "production", "c")
            .await
            .unwrap()
            .events
            .is_empty());

        let ev = events(&rs, "p").await.unwrap();
        let summary: Vec<_> = ev
            .iter()
            .map(|e| (e.action.as_str(), e.version, e.principal.as_str()))
            .collect();
        assert_eq!(
            summary,
            [
                ("unlabelled", 3, "c"),
                ("labelled", 3, "b"),
                ("labelled", 1, "a"),
                ("created", 3, "local"),
                ("created", 2, "local"),
                ("created", 1, "local"),
            ]
        );
        assert_eq!(delete(&rs, "p").await.unwrap(), 3);
        assert!(prompt(&rs, "p").await.unwrap().is_none());
        assert!(rs.keys("prv/").await.unwrap().is_empty());
        assert!(rs.keys("pre/").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn kinds_never_change_and_bad_pushes_are_refused() {
        let rs = MemoryRecords::new();
        push(
            &rs,
            new("chat", json!([{"role": "user", "content": "Hi"}])),
            "l",
        )
        .await
        .unwrap();
        let e = push(&rs, new("chat", json!("Hi")), "l").await.unwrap_err();
        assert!(matches!(e, Error::Conflict(_)), "{e}");
        let mut k = new("x", json!("Hi"));
        k.kind = Some(vigily_api::prompts::PromptKind::Chat);
        assert!(push(&rs, k, "l").await.is_err());
        for (name, t) in [
            ("a//b", json!("Hi")),
            ("empty", json!("  ")),
            ("nochat", json!([])),
            ("role", json!([{"role": "", "content": "x"}])),
            ("ph", json!([{"placeholder": "two words"}])),
        ] {
            assert!(push(&rs, new(name, t), "l").await.is_err(), "{name}");
        }
        let mut l = new("y", json!("Hi"));
        l.labels = vec!["latest".into()];
        assert!(push(&rs, l, "l").await.is_err());
    }

    #[test]
    fn content_hashes_ignore_key_order_and_unicode_composition() {
        let t = |s: &str| Template::Text(s.into());
        let p1 = json!({"temperature": 0.2, "top_p": 1.0});
        let p2 = json!({"top_p": 1.0, "temperature": 0.2});
        let (p1, p2) = (p1.as_object().unwrap(), p2.as_object().unwrap());
        let none = Map::new();
        let composed = content_hash(&t("\u{e9}t\u{e9}"), Some("m"), p1, &none);
        assert_eq!(
            composed,
            content_hash(&t("e\u{301}te\u{301}"), Some("m"), p2, &none)
        );
        assert_eq!(composed.len(), 32);
        assert_ne!(composed, content_hash(&t("ete"), Some("m"), p1, &none));
        assert_ne!(composed, content_hash(&t("\u{e9}t\u{e9}"), None, p1, &none));
    }

    #[tokio::test]
    async fn listing_filters_by_folder_tag_source_and_text() {
        let rs = MemoryRecords::new();
        for name in [
            "support/answer",
            "support/triage",
            "supported",
            "sales/pitch",
        ] {
            let mut r = new(name, json!("x"));
            r.tags = Some(vec![if name.starts_with("sales") {
                "b2b"
            } else {
                "help"
            }
            .into()]);
            push(&rs, r, "l").await.unwrap();
        }
        let names = |ps: Vec<Prompt>| ps.into_iter().map(|p| p.name).collect::<Vec<_>>();
        let q = |f: &str| PromptsQuery {
            folder: Some(f.into()),
            ..Default::default()
        };
        assert_eq!(
            names(prompts(&rs, &q("support/")).await.unwrap()),
            ["support/answer", "support/triage"]
        );
        let tag = PromptsQuery {
            tag: Some("b2b".into()),
            ..Default::default()
        };
        assert_eq!(names(prompts(&rs, &tag).await.unwrap()), ["sales/pitch"]);
        let text = PromptsQuery {
            q: Some("TRI".into()),
            source: Some(PromptSource::Vigily),
            ..Default::default()
        };
        assert_eq!(
            names(prompts(&rs, &text).await.unwrap()),
            ["support/triage"]
        );
    }

    #[cfg(feature = "kv0")]
    #[tokio::test(flavor = "multi_thread")]
    async fn names_with_folders_round_trip_through_kv0() {
        let dir = tempfile::tempdir().unwrap();
        let rs = crate::records::Kv0Records::open(dir.path().to_str().unwrap())
            .await
            .unwrap();
        push(&rs, new("team/support/answer", json!("A {{q}}")), "l")
            .await
            .unwrap();
        push(&rs, new("team/support/answer", json!("B {{q}}")), "l")
            .await
            .unwrap();
        push(&rs, new("team", json!("C")), "l").await.unwrap();
        set_label(&rs, "team/support/answer", "production", 1, "l")
            .await
            .unwrap();
        let v = resolve(&rs, "team/support/answer", &PromptQuery::default())
            .await
            .unwrap();
        assert_eq!(
            (v.version, v.labels.clone()),
            (1, vec!["production".to_string()])
        );
        assert_eq!(
            versions(&rs, "team/support/answer")
                .await
                .unwrap()
                .versions
                .len(),
            2
        );
        assert_eq!(events(&rs, "team").await.unwrap().len(), 1);
        assert_eq!(prompts(&rs, &Default::default()).await.unwrap().len(), 2);
    }
}

#[cfg(test)]
mod fixtures {
    use super::*;

    /// The content hashes in vigily-api's wire fixtures are the ones the engine computes.
    #[test]
    fn fixture_hashes_are_real() {
        for name in ["prompt_version", "prompt_version_text"] {
            let path = format!(
                "{}/../vigily-api/tests/fixtures/{name}.json",
                env!("CARGO_MANIFEST_DIR")
            );
            let v: PromptVersion =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let got = content_hash(&v.template, v.model.as_deref(), &v.params, &v.config);
            assert_eq!(v.content_hash, got, "{name}");
        }
    }
}

#[cfg(test)]
mod diffs {
    use super::*;

    fn version(t: Template) -> PromptVersion {
        PromptVersion {
            name: "p".into(),
            version: 4,
            kind: t.kind(),
            variables: Vec::new(),
            template: t,
            model: None,
            params: Map::new(),
            config: Map::new(),
            commit_message: None,
            author: None,
            created_at: 0,
            source: PromptSource::Vigily,
            upstream: None,
            resolved: None,
            content_hash: String::new(),
            changes: None,
            labels: Vec::new(),
            created: None,
            upstream_deleted: false,
        }
    }

    #[test]
    fn line_changes_count_added_and_removed_lines() {
        let a = version(Template::Text("one\ntwo\nthree\n".into()));
        let c = line_changes(&a, &Template::Text("one\n2\nthree\nfour\n".into()));
        assert_eq!((c.from, c.added, c.removed), (4, 2, 1));
        let chat = |s: &str| {
            Template::Chat(vec![
                ChatEntry::Message {
                    role: "system".into(),
                    content: s.into(),
                },
                ChatEntry::Placeholder {
                    placeholder: "history".into(),
                },
            ])
        };
        let c = line_changes(&version(chat("Be brief.")), &chat("Be brief.\nCite."));
        assert_eq!((c.added, c.removed), (1, 0));
        let c = line_changes(&version(chat("x")), &chat("x"));
        assert_eq!((c.added, c.removed), (0, 0));
    }
}

#[cfg(test)]
mod trace_links {
    use serde_json::json;
    use vigily_api::prompts::PromptRef;
    use vigily_api::traces::{PayloadMode, SpanIn, TracingConfig};

    use crate::records::MemoryRecords;
    use crate::traces;

    fn span(trace: &str, id: &str, attributes: serde_json::Value) -> SpanIn {
        SpanIn {
            trace_id: trace.into(),
            span_id: id.into(),
            name: format!("span {id}"),
            kind: Some("llm".into()),
            start_time: 1,
            end_time: Some(2),
            attributes: attributes.as_object().unwrap().clone(),
            ..Default::default()
        }
    }

    fn no_runs(_: &str) -> Option<String> {
        None
    }

    fn r(name: &str, version: u32) -> PromptRef {
        PromptRef {
            name: name.into(),
            version,
        }
    }

    /// vigily's and Langfuse's attribute names both link a span, the span's own field wins, the
    /// link survives metadata mode, and the summary keeps distinct versions in order.
    #[tokio::test]
    async fn spans_link_to_prompt_versions_by_either_attribute_family() {
        let rs = MemoryRecords::new();
        let cfg = TracingConfig {
            payloads: PayloadMode::Metadata,
            ..Default::default()
        };
        let mut own = span(
            "t1",
            "a",
            json!({"vigily.prompt.name": "ignored", "vigily.prompt.version": 9}),
        );
        own.prompt = Some(r("support/answer", 3));
        let spans = vec![
            span(
                "t1",
                "b",
                json!({"vigily.prompt.name": "support/answer", "vigily.prompt.version": 2, "retries": 1}),
            ),
            span(
                "t1",
                "c",
                json!({"langfuse.observation.prompt.name": "support/answer", "langfuse.observation.prompt.version": "1"}),
            ),
            span(
                "t1",
                "d",
                json!({"langfuse.prompt.name": "summarise", "langfuse.prompt.version": 4}),
            ),
            span(
                "t1",
                "e",
                json!({"vigily.prompt.name": "support/answer", "vigily.prompt.version": 2}),
            ),
            own,
            // Not a link: a version below 1, an invalid name, a name without a version.
            span(
                "t1",
                "f",
                json!({"vigily.prompt.name": "support/answer", "vigily.prompt.version": 0}),
            ),
            span(
                "t1",
                "g",
                json!({"vigily.prompt.name": "a b", "vigily.prompt.version": 1}),
            ),
            span("t1", "h", json!({"langfuse.prompt.name": "x"})),
        ];
        traces::ingest(&rs, &cfg, spans, &no_runs).await.unwrap();
        let (sum, stored) = traces::get(&rs, "t1").await.unwrap().unwrap();
        let by_id = |id: &str| stored.iter().find(|s| s.span_id == id).unwrap();
        assert_eq!(by_id("b").prompt, Some(r("support/answer", 2)));
        // The attributes that named it are not stored twice; others follow the payload mode.
        assert_eq!(
            by_id("b").attributes,
            json!({"retries": 1}).as_object().unwrap().clone()
        );
        assert_eq!(by_id("c").prompt, Some(r("support/answer", 1)));
        assert_eq!(by_id("d").prompt, Some(r("summarise", 4)));
        assert_eq!(by_id("a").prompt, Some(r("support/answer", 3)));
        for id in ["f", "g", "h"] {
            assert_eq!(by_id(id).prompt, None, "{id}");
        }
        assert_eq!(
            sum.prompts,
            [
                r("support/answer", 2),
                r("support/answer", 1),
                r("summarise", 4),
                r("support/answer", 3)
            ]
        );
    }

    #[tokio::test]
    async fn otlp_spans_with_langfuse_attributes_link_and_summaries_keep_eight() {
        let body = json!({"resourceSpans": [{"scopeSpans": [{"spans": [{
        "traceId": "0af7651916cd43dd8448eb211c80319c", "spanId": "b7ad6b7169203331",
        "name": "generation", "startTimeUnixNano": "1700000000000000000",
        "endTimeUnixNano": "1700000001000000000",
        "attributes": [
            {"key": "langfuse.observation.prompt.name", "value": {"stringValue": "team/qa"}},
            {"key": "langfuse.observation.prompt.version", "value": {"intValue": "5"}}
        ]}]}]}]});
        let spans = traces::from_otlp(&body).unwrap();
        let rs = MemoryRecords::new();
        let cfg = TracingConfig::default();
        traces::ingest(&rs, &cfg, spans, &no_runs).await.unwrap();
        let (sum, _) = traces::get(&rs, "0af7651916cd43dd8448eb211c80319c")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sum.prompts, [r("team/qa", 5)]);

        let many: Vec<SpanIn> = (1..=12)
            .map(|v| {
                let mut s = span("t2", &format!("s{v}"), json!({}));
                s.prompt = Some(r("p", v));
                s
            })
            .collect();
        traces::ingest(&rs, &cfg, many, &no_runs).await.unwrap();
        let (sum, _) = traces::get(&rs, "t2").await.unwrap().unwrap();
        assert_eq!(sum.prompts.len(), vigily_api::prompts::MAX_TRACE_PROMPTS);
        assert_eq!(sum.prompts[0], r("p", 1));
    }
}
