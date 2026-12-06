//! `vigily prompts`: the prompt registry through the engine's API (the routes the SDK uses).
//!
//! A push reads the version from a TOML or JSON file:
//!
//! ```toml
//! model = "example-model"
//! commit_message = "Shorter answers"
//! tags = ["support"]
//!
//! [params]
//! temperature = 0.2
//!
//! [[template]]
//! role = "system"
//! content = "You answer questions about {{product}}."
//!
//! [[template]]
//! placeholder = "history"
//!
//! [[template]]
//! role = "user"
//! content = "{{question}}"
//! ```
//!
//! A text prompt has `template = "..."` instead of the `[[template]]` entries.

use std::io::Write;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use serde::Deserialize;
use serde_json::{Map, Value};
use vigily_api::client::Client;
use vigily_api::drift::Level;
use vigily_api::prompt_drift::{
    BehaviourSource, BehaviourVerdict, DiffBlock, DiffQuery, DiffTag, DriftCheck, DriftLevel,
    Finding, PromptDrift, EMBEDDINGS_SECRET,
};
use vigily_api::prompts::{
    LinkedState, LinkedVersion, NewPromptVersion, Prompt, PromptAction, PromptKind, PromptQuery,
    PromptVersion, PromptsQuery, Template,
};

use crate::explain;
use crate::render::{clip, table, utc};

#[derive(Subcommand)]
pub enum PromptsAction {
    /// List prompts: kind, newest version, labels, source and last change.
    List {
        /// Only prompts in this folder (support matches support/answer).
        #[arg(long)]
        folder: Option<String>,
        /// Only prompts with this tag.
        #[arg(long)]
        tag: Option<String>,
    },
    /// Show one version: its model, parameters, variables and template. Without --version or
    /// --label, the version labelled production, else the newest.
    Show {
        /// The prompt's name, such as support/answer.
        name: String,
        /// A version number.
        #[arg(long, conflicts_with = "label")]
        version: Option<u32>,
        /// A label, such as staging, or latest for the newest version.
        #[arg(long)]
        label: Option<String>,
    },
    /// Push a version from a TOML or JSON file. Content equal to the newest version makes no
    /// new version; labels given still move to it.
    Push {
        /// The prompt's name, such as support/answer.
        name: String,
        /// The file: template, and optionally model, params, config, commit_message and tags.
        #[arg(long, short)]
        file: std::path::PathBuf,
        /// Point this label at the pushed version; repeat for several.
        #[arg(long = "label", value_name = "LABEL")]
        labels: Vec<String>,
        /// The commit message (instead of the file's commit_message).
        #[arg(long, short)]
        message: Option<String>,
    },
    /// Point a label at a version, such as production at version 3.
    Label {
        /// The prompt's name.
        name: String,
        /// The version the label moves to.
        version: u32,
        /// The label, such as production.
        label: String,
    },
    /// Versions, newest first, with their labels and line changes, and the label moves.
    History {
        /// The prompt's name.
        name: String,
    },
    /// Compare two versions: a unified diff of the template and the drift verdict. Without
    /// versions, the newest against production (else against the version before it). Exits 0 for
    /// no change or a minor one, 3 for a moderate change, 4 for a major change or a regression.
    Diff {
        /// The prompt's name.
        name: String,
        /// The version compared with.
        from: Option<u32>,
        /// The new version (default: the newest).
        to: Option<u32>,
        /// Print the verdict as JSON instead.
        #[arg(long)]
        json: bool,
    },
    /// The text distance of every step of a prompt's history, to set the text thresholds from
    /// how the team edits.
    Calibrate {
        /// The prompt's name.
        name: String,
        /// Print the calibration as JSON instead.
        #[arg(long)]
        json: bool,
    },
    /// The embeddings provider of the semantic check: whether it is on, its model, the state of
    /// its API key, the model's calibration and the vector cache. Configure it with
    /// PUT /api/v1/prompts/settings, and its key with PUT /api/v1/secrets/embeddings.api_key.
    Embeddings {
        /// Calibrate the model again first (admin; calls the provider).
        #[arg(long)]
        calibrate: bool,
        /// Print the status as JSON instead.
        #[arg(long)]
        json: bool,
    },
}

/// What a prompt file holds.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PromptFile {
    template: Template,
    #[serde(default)]
    kind: Option<PromptKind>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    params: Map<String, Value>,
    #[serde(default)]
    config: Map<String, Value>,
    #[serde(default)]
    commit_message: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
}

/// Reads a prompt file: `.toml` or `.json`.
fn read_file(path: &Path) -> Result<PromptFile> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "toml" => toml::from_str(&text)
            .with_context(|| format!("{} is not a prompt file", path.display())),
        "json" => serde_json::from_str(&text)
            .with_context(|| format!("{} is not a prompt file", path.display())),
        _ => bail!(
            "{}: a prompt file ends in .toml or .json (template, and optionally model, params, \
             config, commit_message and tags)",
            path.display()
        ),
    }
}

/// `production=7 staging=8`, or `-`.
fn labels_text(p: &Prompt) -> String {
    if p.labels.is_empty() {
        return "-".into();
    }
    p.labels
        .iter()
        .map(|(l, v)| format!("{l}={v}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `+3 -1`, or `-` for a first version.
fn changes_text(c: Option<vigily_api::prompts::LineChanges>) -> String {
    match c {
        Some(c) => format!("+{} -{}", c.added, c.removed),
        None => "-".into(),
    }
}

/// Runs a `vigily prompts` command.
pub async fn prompts(c: &Client, out: &mut dyn Write, action: &PromptsAction) -> Result<ExitCode> {
    match action {
        PromptsAction::List { folder, tag } => list(c, out, folder, tag).await,
        PromptsAction::Show {
            name,
            version,
            label,
        } => show(c, out, name, *version, label).await,
        PromptsAction::Push {
            name,
            file,
            labels,
            message,
        } => push(c, out, name, file, labels, message).await,
        PromptsAction::Label {
            name,
            version,
            label,
        } => label_version(c, out, name, *version, label).await,
        PromptsAction::History { name } => history(c, out, name).await,
        PromptsAction::Diff {
            name,
            from,
            to,
            json,
        } => diff(c, out, name, *from, *to, *json).await,
        PromptsAction::Calibrate { name, json } => calibrate(c, out, name, *json).await,
        PromptsAction::Embeddings { calibrate, json } => {
            embeddings(c, out, *calibrate, *json).await
        }
    }
}

async fn list(
    c: &Client,
    out: &mut dyn Write,
    folder: &Option<String>,
    tag: &Option<String>,
) -> Result<ExitCode> {
    let q = PromptsQuery {
        folder: folder.clone(),
        tag: tag.clone(),
        ..Default::default()
    };
    let ps = c.prompts(&q).await.map_err(|e| explain(e, c))?.prompts;
    if ps.is_empty() {
        writeln!(
            out,
            "No prompts. Push one with `vigily prompts push NAME --file prompt.toml`."
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    let rows: Vec<Vec<String>> = ps
        .iter()
        .map(|p| {
            vec![
                p.name.clone(),
                p.kind.as_str().into(),
                format!("v{}", p.latest_version),
                labels_text(p),
                p.source.as_str().into(),
                utc(p.updated_at),
            ]
        })
        .collect();
    write!(
        out,
        "{}",
        table(
            &["NAME", "KIND", "LATEST", "LABELS", "SOURCE", "UPDATED"],
            &rows
        )
    )?;
    Ok(ExitCode::SUCCESS)
}

fn write_version(out: &mut dyn Write, v: &PromptVersion) -> Result<()> {
    let labels = if v.labels.is_empty() {
        String::new()
    } else {
        format!("  labels: {}", v.labels.join(", "))
    };
    writeln!(
        out,
        "{} v{}  {}{labels}",
        v.name,
        v.version,
        v.kind.as_str()
    )?;
    if let Some(m) = &v.model {
        writeln!(out, "model      {m}")?;
    }
    if !v.params.is_empty() {
        writeln!(out, "params     {}", Value::Object(v.params.clone()))?;
    }
    if !v.config.is_empty() {
        writeln!(out, "config     {}", Value::Object(v.config.clone()))?;
    }
    if !v.variables.is_empty() {
        writeln!(out, "variables  {}", v.variables.join(", "))?;
    }
    let by = v.author.as_deref().unwrap_or("unknown");
    writeln!(out, "pushed     {} by {by}", utc(v.created_at))?;
    if let Some(m) = &v.commit_message {
        writeln!(out, "message    {m}")?;
    }
    writeln!(out, "hash       {}", v.content_hash)?;
    writeln!(out)?;
    write!(out, "{}", v.template.to_text())?;
    if !v.template.to_text().ends_with('\n') {
        writeln!(out)?;
    }
    Ok(())
}

async fn show(
    c: &Client,
    out: &mut dyn Write,
    name: &str,
    version: Option<u32>,
    label: &Option<String>,
) -> Result<ExitCode> {
    let q = PromptQuery {
        version,
        label: label.clone(),
    };
    let v = c.prompt(name, &q).await.map_err(|e| explain(e, c))?;
    write_version(out, &v)?;
    Ok(ExitCode::SUCCESS)
}

async fn push(
    c: &Client,
    out: &mut dyn Write,
    name: &str,
    file: &Path,
    labels: &[String],
    message: &Option<String>,
) -> Result<ExitCode> {
    let f = read_file(file)?;
    let req = NewPromptVersion {
        name: name.to_string(),
        template: f.template,
        kind: f.kind,
        model: f.model,
        params: f.params,
        config: f.config,
        commit_message: message.clone().or(f.commit_message),
        labels: labels.to_vec(),
        tags: f.tags,
    };
    let v = c.push_prompt(&req).await.map_err(|e| explain(e, c))?;
    if v.created == Some(true) {
        let lines = match v.changes {
            Some(ch) => format!(" ({} lines against v{})", changes_text(Some(ch)), ch.from),
            None => String::new(),
        };
        writeln!(out, "Pushed {} v{}{lines}.", v.name, v.version)?;
    } else {
        writeln!(
            out,
            "{} v{} already has this content; no new version.",
            v.name, v.version
        )?;
    }
    if !v.labels.is_empty() {
        writeln!(out, "Labels on v{}: {}.", v.version, v.labels.join(", "))?;
    }
    if v.created == Some(true) || !v.labels.is_empty() {
        write_linked(c, out, name, v.version).await?;
    }
    Ok(ExitCode::SUCCESS)
}

/// What the linked schedules did for version `version`, when any is linked: started, pending,
/// superseded, or nothing for the first version.
async fn write_linked(c: &Client, out: &mut dyn Write, name: &str, version: u32) -> Result<()> {
    let vs = c.prompt_versions(name).await.map_err(|e| explain(e, c))?;
    if let Some(l) = vs
        .versions
        .iter()
        .find(|x| x.version == version)
        .and_then(|x| x.linked.as_ref())
    {
        writeln!(out, "Linked schedules ({}): {}", l.state.as_str(), l.note)?;
    }
    Ok(())
}

/// The LINKED column of `history`.
fn linked_text(l: Option<&LinkedVersion>) -> String {
    match l {
        None => "-".into(),
        Some(l) => match (l.state, l.superseded_by) {
            (LinkedState::Superseded, Some(by)) => format!("superseded by v{by}"),
            (LinkedState::FirstVersion, _) => "first version".into(),
            (LinkedState::NotStarted, _) => "not started".into(),
            (s, _) => s.as_str().into(),
        },
    }
}

async fn label_version(
    c: &Client,
    out: &mut dyn Write,
    name: &str,
    version: u32,
    label: &str,
) -> Result<ExitCode> {
    let before = c
        .prompt_versions(name)
        .await
        .map_err(|e| explain(e, c))?
        .prompt
        .labels
        .get(label)
        .copied();
    c.set_prompt_label(name, label, version)
        .await
        .map_err(|e| explain(e, c))?;
    match before {
        Some(b) if b == version => writeln!(out, "{label} already points at {name} v{version}.")?,
        Some(b) => writeln!(out, "{label} now points at {name} v{version} (was v{b}).")?,
        None => writeln!(out, "{label} now points at {name} v{version}.")?,
    }
    Ok(ExitCode::SUCCESS)
}

async fn history(c: &Client, out: &mut dyn Write, name: &str) -> Result<ExitCode> {
    let vs = c.prompt_versions(name).await.map_err(|e| explain(e, c))?;
    let p = &vs.prompt;
    writeln!(
        out,
        "{} ({}, {}): {} versions, labels {}",
        p.name,
        p.kind.as_str(),
        p.source.as_str(),
        p.latest_version,
        labels_text(p)
    )?;
    writeln!(out)?;
    let any_linked = vs.versions.iter().any(|v| v.linked.is_some());
    let rows: Vec<Vec<String>> = vs
        .versions
        .iter()
        .map(|v| {
            let mut labels = v.labels.clone();
            if v.version == p.latest_version {
                labels.push("latest".into());
            }
            let mut row = vec![
                format!("v{}", v.version),
                if labels.is_empty() {
                    "-".into()
                } else {
                    labels.join(",")
                },
                changes_text(v.changes),
                v.author.clone().unwrap_or_else(|| "-".into()),
                utc(v.created_at),
                clip(v.commit_message.as_deref().unwrap_or(""), 60),
            ];
            if any_linked {
                row.insert(3, linked_text(v.linked.as_ref()));
            }
            row
        })
        .collect();
    let mut head = vec!["VERSION", "LABELS", "LINES", "AUTHOR", "CREATED", "MESSAGE"];
    if any_linked {
        head.insert(3, "LINKED");
    }
    write!(out, "{}", table(&head, &rows))?;
    let moves: Vec<Vec<String>> = c
        .prompt_events(name)
        .await
        .map_err(|e| explain(e, c))?
        .events
        .iter()
        .filter(|e| e.action != PromptAction::Created)
        .take(20)
        .map(|e| {
            let label = e.label.clone().unwrap_or_default();
            let what = match (e.action, e.previous) {
                (PromptAction::Labelled, Some(p)) => format!("{label}: v{p} -> v{}", e.version),
                (PromptAction::Labelled, None) => format!("{label}: set on v{}", e.version),
                (PromptAction::Unlabelled, _) => format!("{label}: removed from v{}", e.version),
                (_, _) => format!("v{} {}", e.version, e.action.as_str()),
            };
            vec![utc(e.at), e.principal.clone(), what]
        })
        .collect();
    if !moves.is_empty() {
        writeln!(out)?;
        writeln!(out, "Label moves, newest first:")?;
        write!(out, "{}", table(&["WHEN", "BY", "CHANGE"], &moves))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// The exit code of a verdict: 0 for no change or a minor one, 3 for moderate, 4 for major or a
/// regression.
pub fn diff_exit_code(d: &PromptDrift) -> u8 {
    if d.level >= DriftLevel::Major || d.behaviour == Some(BehaviourVerdict::Regressed) {
        4
    } else if d.level == DriftLevel::Moderate {
        3
    } else {
        0
    }
}

/// Lines of context around each change in the unified diff.
const CONTEXT: usize = 3;

fn span_text(l: &vigily_api::prompt_drift::DiffLine) -> String {
    l.spans.iter().map(|s| s.text.as_str()).collect()
}

/// One block as a unified diff: changed lines with three lines of context.
fn write_block(out: &mut dyn Write, from: u32, to: u32, b: &DiffBlock) -> Result<()> {
    let changed: Vec<usize> = (0..b.lines.len())
        .filter(|i| b.lines[*i].tag != DiffTag::Equal)
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    writeln!(out, "--- v{from} {}", b.message)?;
    writeln!(out, "+++ v{to} {}", b.message)?;
    let near = |i: usize| changed.iter().any(|c| c.abs_diff(i) <= CONTEXT);
    let mut gap = false;
    for (i, l) in b.lines.iter().enumerate() {
        if !near(i) {
            gap = true;
            continue;
        }
        if gap {
            writeln!(out, "@@")?;
            gap = false;
        }
        let mark = match l.tag {
            DiffTag::Equal => ' ',
            DiffTag::Delete => '-',
            DiffTag::Insert => '+',
        };
        writeln!(out, "{mark}{}", span_text(l))?;
    }
    Ok(())
}

fn findings_text(f: &[Finding]) -> String {
    f.iter()
        .map(|x| {
            let mut s = x.what.clone();
            if let Some(k) = &x.key {
                s.push(' ');
                s.push_str(k);
            }
            if let Some(d) = &x.detail {
                s.push(' ');
                s.push_str(d);
            }
            s
        })
        .collect::<Vec<_>>()
        .join("; ")
}

async fn diff(
    c: &Client,
    out: &mut dyn Write,
    name: &str,
    from: Option<u32>,
    to: Option<u32>,
    json: bool,
) -> Result<ExitCode> {
    let d = c
        .prompt_diff(name, &DiffQuery { from, to })
        .await
        .map_err(|e| explain(e, c))?;
    if json {
        let mut v = d.clone();
        v.blocks.clear();
        writeln!(out, "{}", serde_json::to_string_pretty(&v)?)?;
        return Ok(ExitCode::from(diff_exit_code(&d)));
    }
    let mut any = false;
    for b in &d.blocks {
        if b.lines.iter().any(|l| l.tag != DiffTag::Equal) {
            any = true;
            write_block(out, d.from, d.to, b)?;
        }
    }
    if !any {
        writeln!(
            out,
            "The templates of v{} and v{} are the same.",
            d.from, d.to
        )?;
    }
    writeln!(out)?;
    writeln!(out, "{}", d.summary)?;
    writeln!(out)?;
    let mut rows = Vec::new();
    for ch in &d.checks {
        match ch {
            DriftCheck::Structural(s) => rows.push(vec![
                "structural".into(),
                s.level.as_str().into(),
                clip(&findings_text(&s.findings), 80),
            ]),
            DriftCheck::Text(t) => rows.push(vec![
                "text".into(),
                t.level.as_str().into(),
                if t.level > DriftLevel::Unchanged {
                    format!(
                        "token distance {:.3}{}, {} lines changed",
                        t.token_distance,
                        t.message
                            .as_ref()
                            .map(|m| format!(" ({m})"))
                            .unwrap_or_default(),
                        t.changed_lines
                    )
                } else {
                    String::new()
                },
            ]),
            DriftCheck::Parameters(p) => rows.push(vec![
                "parameters".into(),
                p.level.as_str().into(),
                clip(&findings_text(&p.findings), 80),
            ]),
            DriftCheck::Semantic(m) => rows.push(vec![
                "semantic".into(),
                m.level.map_or("-", |l| l.as_str()).into(),
                clip(
                    &format!(
                        "mean distance {:.3}, largest {:.3}{}; {}{}",
                        m.mean_distance,
                        m.max_distance,
                        m.chunks
                            .first()
                            .and_then(|c| c.to.as_ref().or(c.from.as_ref()))
                            .map(|s| format!(" ({s})"))
                            .unwrap_or_default(),
                        m.model,
                        if m.level.is_none() {
                            ", not calibrated"
                        } else {
                            ""
                        }
                    ),
                    80,
                ),
            ]),
            DriftCheck::Behaviour(b) => rows.push(vec![
                "behaviour".into(),
                b.verdict.as_str().into(),
                clip(
                    &format!(
                        "{}: {}",
                        if b.source == BehaviourSource::Traces {
                            "production traces"
                        } else {
                            b.dataset.as_deref().unwrap_or("prompt suite")
                        },
                        b.scores
                            .iter()
                            .map(|x| format!(
                                "{} {:.3} → {:.3} ({})",
                                x.score,
                                x.from,
                                x.to,
                                x.verdict.as_str()
                            ))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    80,
                ),
            ]),
            DriftCheck::Outputs(o) => rows.push(vec![
                "outputs".into(),
                level_text(o.level).into(),
                clip(
                    &format!(
                        "{} outputs before, {} after: {}",
                        o.windows.n_from,
                        o.windows.n_to,
                        o.features
                            .iter()
                            .map(|f| format!("{} {}", f.feature, level_text(f.level)))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    80,
                ),
            ]),
            DriftCheck::Other => {}
        }
    }
    write!(out, "{}", table(&["CHECK", "LEVEL", "EVIDENCE"], &rows))?;
    if !d.explanation.is_empty() {
        writeln!(out)?;
        for l in &d.explanation {
            writeln!(out, "- {l}")?;
        }
    }
    Ok(ExitCode::from(diff_exit_code(&d)))
}

fn level_text(l: Level) -> &'static str {
    match l {
        Level::Stable => "stable",
        Level::Moderate => "moderate",
        Level::Drift => "drift",
    }
}
async fn embeddings(
    c: &Client,
    out: &mut dyn Write,
    recalibrate: bool,
    json: bool,
) -> Result<ExitCode> {
    if recalibrate {
        c.calibrate_embeddings().await.map_err(|e| explain(e, c))?;
    }
    let st = c.embeddings_status().await.map_err(|e| explain(e, c))?;
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(&st)?)?;
        return Ok(ExitCode::SUCCESS);
    }
    if !st.enabled {
        writeln!(
            out,
            "The semantic check is off (provider {}): prompt text stays in the engine.",
            st.provider.as_str()
        )?;
        writeln!(
            out,
            "To turn it on, set embeddings {{provider: \"openai-compatible\", url, model}} with \
             PUT /api/v1/prompts/settings, and a key, if the provider needs one, with \
             PUT /api/v1/secrets/{EMBEDDINGS_SECRET}."
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    writeln!(
        out,
        "Provider {} at {}, model {}.",
        st.provider.as_str(),
        st.url.as_deref().unwrap_or("-"),
        st.model.as_deref().unwrap_or("-")
    )?;
    writeln!(
        out,
        "API key ({EMBEDDINGS_SECRET}): {}{}.",
        st.api_key.source,
        st.api_key
            .hint
            .as_ref()
            .map(|h| format!(", {h}"))
            .unwrap_or_default()
    )?;
    match &st.calibration {
        Some(cal) => {
            writeln!(
                out,
                "Calibration ({} pairs each, {}): paraphrases median {:.3}, 95th percentile {:.3}; \
                 different instructions median {:.3}.",
                cal.pairs,
                utc(cal.computed_at),
                cal.paraphrase.p50,
                cal.paraphrase.p95,
                cal.different.p50
            )?;
            if let Some(n) = &cal.note {
                writeln!(out, "{n}")?;
            }
        }
        None => writeln!(
            out,
            "Not calibrated yet: the first comparison calibrates the model."
        )?,
    }
    match (&st.thresholds, &st.thresholds_from) {
        (Some(t), Some(from)) => writeln!(
            out,
            "Thresholds ({from}): minor above {:.3}, moderate from {:.3}, major from {:.3}.",
            t.minor, t.moderate, t.major
        )?,
        _ => writeln!(
            out,
            "No thresholds: distances are reported without a level."
        )?,
    }
    writeln!(
        out,
        "Cache: {} of at most {} vectors.",
        st.cached_vectors, st.cache_limit
    )?;
    Ok(ExitCode::SUCCESS)
}

async fn calibrate(c: &Client, out: &mut dyn Write, name: &str, json: bool) -> Result<ExitCode> {
    let cal = c
        .prompt_calibration(name)
        .await
        .map_err(|e| explain(e, c))?;
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(&cal)?)?;
        return Ok(ExitCode::SUCCESS);
    }
    if cal.steps.is_empty() {
        writeln!(
            out,
            "{name} has one version; calibration needs at least two."
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    let rows: Vec<Vec<String>> = cal
        .steps
        .iter()
        .map(|s| {
            vec![
                format!("v{} → v{}", s.from, s.to),
                format!("{:.3}", s.token_distance),
                s.level.as_str().into(),
            ]
        })
        .collect();
    write!(
        out,
        "{}",
        table(&["STEP", "TOKEN DISTANCE", "TEXT LEVEL"], &rows)
    )?;
    writeln!(out)?;
    if cal.quantiles.is_empty() {
        writeln!(out, "Too few text changes for quantiles.")?;
    } else {
        let q: Vec<String> = ["p50", "p75", "p90", "p95", "max"]
            .iter()
            .filter_map(|k| cal.quantiles.get(*k).map(|v| format!("{k} {v:.3}")))
            .collect();
        writeln!(out, "Token distance of text changes: {}", q.join(", "))?;
    }
    writeln!(
        out,
        "Thresholds: moderate from {:.3}, major from {:.3}.",
        cal.thresholds.text_moderate, cal.thresholds.text_major
    )?;
    let counts: Vec<String> = ["unchanged", "cosmetic", "minor", "moderate", "major"]
        .iter()
        .filter_map(|l| cal.levels.get(*l).map(|n| format!("{n} {l}")))
        .collect();
    writeln!(out, "Steps by text level: {}.", counts.join(", "))?;
    writeln!(
        out,
        "Set per-prompt thresholds under prompts.\"{name}\".thresholds with PUT /api/v1/prompts/settings."
    )?;
    Ok(ExitCode::SUCCESS)
}
