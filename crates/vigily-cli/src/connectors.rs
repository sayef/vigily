//! `vigily connectors`: sources the engine imports prompts from (Langfuse), through the engine's
//! API.
//!
//! Secret values (the Langfuse secret key, the webhook secret) never travel as arguments, where
//! shell history and process listings would keep them: they are asked for without echo, or read
//! from standard input with `--stdin`, one line each.

use std::collections::BTreeMap;
use std::io::Write;
use std::process::ExitCode;

use anyhow::{bail, Result};
use clap::{Args, Subcommand};
use vigily_api::client::Client;
use vigily_api::connectors::{
    Connector, ConnectorKind, ConnectorPatch, ConnectorState, ConnectorStatus, ImportPatch,
    ImportSettings, LogQuery, NewConnector, SyncReport, DEFAULT_LANGFUSE_HOST,
};
use vigily_api::notifications::SecretInput;

use crate::explain;
use crate::notify::{secret_text, ReadSecret};
use crate::render::{table, utc};

#[derive(Subcommand)]
pub enum ConnectorsAction {
    /// List the connectors: host, state, last sync and imported prompts.
    List,
    /// Add a Langfuse connector. Its secret key is asked for without echo (or read from
    /// standard input with --stdin) unless --env names a variable for it.
    Add {
        /// A name of letters, digits, '.', '_' or '-'; its prompts are imported as
        /// langfuse/NAME/<prompt>.
        name: String,
        /// The project's public key (pk-lf-...).
        #[arg(long)]
        public_key: String,
        #[command(flatten)]
        settings: SettingsArgs,
        /// Add it switched off: it neither polls nor accepts webhooks. Without it, the first sync
        /// runs at once.
        #[arg(long)]
        disabled: bool,
        /// Also ask for a webhook secret (the signing secret of a Langfuse prompt webhook).
        #[arg(long)]
        webhook_secret: bool,
        #[command(flatten)]
        secrets: SecretArgs,
    },
    /// Change a connector (by id or name). Settings not given stay as they are.
    Edit {
        /// The connector's id or name.
        connector: String,
        /// A new public key.
        #[arg(long)]
        public_key: Option<String>,
        #[command(flatten)]
        settings: SettingsArgs,
        /// Switch it on.
        #[arg(long, conflicts_with = "disable")]
        enable: bool,
        /// Switch it off.
        #[arg(long)]
        disable: bool,
        /// Store a new secret key, asked for without echo.
        #[arg(long)]
        secret_key: bool,
        /// Store a new webhook secret, asked for without echo.
        #[arg(long)]
        webhook_secret: bool,
        /// Remove the webhook secret: webhooks are refused until one is stored again.
        #[arg(long, conflicts_with = "webhook_secret")]
        remove_webhook_secret: bool,
        #[command(flatten)]
        secrets: SecretArgs,
    },
    /// Show one connector (by id or name): settings, secrets (their state, never a value), the
    /// webhook address and the sync status.
    Show {
        /// The connector's id or name.
        connector: String,
    },
    /// Sync a connector (by id or name) now and print what it did. Exits 1 when it fails.
    Sync {
        /// The connector's id or name.
        connector: String,
    },
    /// The sync status of one connector (by id or name), or of every connector, with its
    /// newest log entries.
    Status {
        /// The connector's id or name; every connector when not given.
        connector: Option<String>,
        /// Show only conflicts: what could not be imported cleanly.
        #[arg(long)]
        conflicts: bool,
        /// Log entries to show (10 by default).
        #[arg(long, short = 'n', default_value_t = 10)]
        limit: usize,
    },
    /// Delete a connector (by id or name) and its stored secrets. Its imported prompts stay,
    /// read-only, unless --delete-prompts is given.
    Remove {
        /// The connector's id or name.
        connector: String,
        /// Also delete the prompts it imported.
        #[arg(long)]
        delete_prompts: bool,
    },
}

/// Settings of a connector that are not secret.
#[derive(Args, Default, Clone)]
pub struct SettingsArgs {
    /// The Langfuse address: https://cloud.langfuse.com (EU, the default),
    /// https://us.cloud.langfuse.com, or a self-hosted URL.
    #[arg(long)]
    pub host: Option<String>,
    /// Seconds between two syncs (60 to 86400; 300 by default), or 90s, 5m, 1h, 1d.
    #[arg(long)]
    pub interval: Option<String>,
    /// Also store resolved templates (prompt references inlined): true or false.
    #[arg(long, value_name = "true|false")]
    pub resolve: Option<bool>,
    /// Import only prompts whose Langfuse name matches this glob; repeat for several (replaces
    /// the list when editing; --prompt '' imports every prompt again).
    #[arg(long = "prompt", value_name = "GLOB")]
    pub prompts: Vec<String>,
    /// Import prompts: true (the default) or false.
    #[arg(long, value_name = "true|false")]
    pub import_prompts: Option<bool>,
    /// Import generations that used a prompt as traces: true or false (the default).
    #[arg(long, value_name = "true|false")]
    pub import_traces: Option<bool>,
    /// Import the scores of imported traces (needs --import-traces true): true or false.
    #[arg(long, value_name = "true|false")]
    pub import_scores: Option<bool>,
    /// Also import the generations' inputs and outputs, stored as the payload policy allows:
    /// true or false (the default).
    #[arg(long, value_name = "true|false")]
    pub import_payloads: Option<bool>,
    /// The vigily project whose payload policy applies to imported traces ('' for none).
    #[arg(long, value_name = "PROJECT")]
    pub import_project: Option<String>,
    /// Requests to Langfuse's rate-limited API (observations, scores) per minute, and per sync
    /// (1 to 1000; 20 by default).
    #[arg(long, value_name = "N")]
    pub max_requests_per_minute: Option<u32>,
}

impl SettingsArgs {
    fn import_patch(&self) -> Option<ImportPatch> {
        let p = ImportPatch {
            prompts: self.import_prompts,
            traces: self.import_traces,
            scores: self.import_scores,
            payloads: self.import_payloads,
            project: self.import_project.clone(),
        };
        (p != ImportPatch::default()).then_some(p)
    }

    fn import(&self) -> Option<ImportSettings> {
        let p = self.import_patch()?;
        let d = ImportSettings::default();
        Some(ImportSettings {
            prompts: p.prompts.unwrap_or(d.prompts),
            traces: p.traces.unwrap_or(d.traces),
            scores: p.scores.unwrap_or(d.scores),
            payloads: p.payloads.unwrap_or(d.payloads),
            project: p.project.filter(|x| !x.trim().is_empty()),
        })
    }
}

/// Where secret values come from besides the prompt.
#[derive(Args, Default, Clone)]
pub struct SecretArgs {
    /// Read the secret values from standard input instead of asking, one line each: the secret
    /// key, then the webhook secret.
    #[arg(long)]
    pub stdin: bool,
    /// Let the engine read FIELD (secret_key or webhook_secret) from its own environment
    /// variable NAME when it syncs (FIELD=NAME); no value is stored.
    #[arg(long = "env", value_name = "FIELD=NAME")]
    pub env: Vec<String>,
}

/// `90`, `90s`, `5m`, `1h`, `1d` as seconds. The engine checks the range.
fn seconds(s: &str) -> Result<u64> {
    let s = s.trim();
    let i = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    let n: u64 = s[..i]
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("{s:?} is not an interval such as 300, 90s, 5m, 1h or 1d"))?;
    let unit = match &s[i..] {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => bail!("{s:?}: use s, m, h or d"),
    };
    n.checked_mul(unit)
        .ok_or_else(|| anyhow::anyhow!("{s:?} is too long"))
}

/// The secrets to send: environment references, then values read in the field order
/// (secret_key, webhook_secret) for the fields asked for.
fn secret_inputs(
    a: &SecretArgs,
    ask: &[&str],
    remove: &[&str],
    read: ReadSecret,
) -> Result<BTreeMap<String, SecretInput>> {
    let fields = ConnectorKind::Langfuse.secret_fields();
    let mut out = BTreeMap::new();
    for e in &a.env {
        let Some((f, name)) = e.split_once('=') else {
            bail!("--env takes FIELD=NAME, such as secret_key=LANGFUSE_SECRET_KEY");
        };
        let (f, name) = (f.trim(), name.trim());
        if !fields.iter().any(|(n, _)| *n == f) {
            bail!("a connector has no secret {f:?}; its secrets are secret_key and webhook_secret");
        }
        out.insert(
            f.to_string(),
            SecretInput::Env {
                env: name.to_string(),
            },
        );
    }
    for f in remove {
        out.insert(
            f.to_string(),
            SecretInput::Value {
                value: String::new(),
            },
        );
    }
    for (f, _) in fields {
        if ask.contains(f) {
            if out.contains_key(*f) {
                bail!("{f} is given more than once");
            }
            let value = read(f)?;
            out.insert(f.to_string(), SecretInput::Value { value });
        }
    }
    Ok(out)
}

/// The connector with this id, or else this name (any case).
async fn find(c: &Client, key: &str) -> Result<Connector> {
    let list = c.connectors().await.map_err(|e| explain(e, c))?.connectors;
    if let Some(x) = list.iter().find(|x| x.id == key) {
        return Ok(x.clone());
    }
    if let Some(x) = list.iter().find(|x| x.name.eq_ignore_ascii_case(key)) {
        return Ok(x.clone());
    }
    bail!("no connector with the id or name {key:?}; `vigily connectors list` shows them")
}

fn state_text(s: &ConnectorStatus) -> String {
    match s.state {
        ConnectorState::Never => "not synced yet".into(),
        ConnectorState::Ok => "ok".into(),
        ConnectorState::Retrying => format!("retrying ({} failed)", s.failures),
        ConnectorState::Failing => format!("FAILING ({} in a row)", s.failures),
        ConnectorState::Disabled => "disabled".into(),
    }
}

fn report_text(r: &SyncReport) -> String {
    let n = &r.counts;
    let what = if r.ok {
        format!(
            "{} prompts, {} new versions, {} label changes, {} deleted upstream, {} new conflicts",
            n.prompts, n.versions, n.labels, n.deleted, n.conflicts
        )
    } else {
        format!(
            "failed: {}",
            r.error.as_deref().unwrap_or("no reason given")
        )
    };
    let kind = match (r.full, &r.prompt) {
        (_, Some(p)) => format!("prompt {p}"),
        (true, None) => "full".into(),
        (false, None) => "incremental".into(),
    };
    format!(
        "{kind} sync, {} ms, {} requests: {what}",
        (r.finished_at - r.started_at).max(0) / 1000,
        r.requests
    )
}

fn write_connector(out: &mut dyn Write, x: &Connector) -> Result<()> {
    writeln!(out, "{} ({}, id {})", x.name, x.kind.as_str(), x.id)?;
    writeln!(out, "  host: {}", x.settings.host)?;
    writeln!(out, "  public key: {}", x.settings.public_key)?;
    writeln!(out, "  enabled: {}", if x.enabled { "yes" } else { "no" })?;
    writeln!(out, "  interval: {} s", x.settings.interval)?;
    writeln!(
        out,
        "  resolved templates: {}",
        if x.settings.resolve {
            "stored"
        } else {
            "not stored"
        }
    )?;
    if !x.settings.prompts.is_empty() {
        writeln!(out, "  prompts: {}", x.settings.prompts.join(", "))?;
    }
    writeln!(out, "  imported as: {}/<name>", x.folder)?;
    let i = &x.settings.import;
    let mut what: Vec<&str> = Vec::new();
    for (on, name) in [
        (i.prompts, "prompts"),
        (i.traces, "traces"),
        (i.scores, "scores"),
        (i.payloads, "payloads"),
    ] {
        if on {
            what.push(name);
        }
    }
    writeln!(
        out,
        "  imports: {}",
        if what.is_empty() {
            "nothing".to_string()
        } else {
            what.join(", ")
        }
    )?;
    if let Some(p) = &i.project {
        writeln!(out, "  payload policy of project: {p}")?;
    }
    if i.traces {
        writeln!(
            out,
            "  rate-limited requests: at most {} a minute and a sync",
            x.settings.max_requests_per_minute
        )?;
    }
    for (field, state) in &x.secrets {
        writeln!(out, "  {field}: {}", secret_text(state))?;
    }
    writeln!(out, "  webhook: POST <engine address>{}", x.webhook_path)?;
    write_status(out, &x.status)
}

fn write_status(out: &mut dyn Write, s: &ConnectorStatus) -> Result<()> {
    writeln!(out, "  state: {}", state_text(s))?;
    if let Some(r) = &s.last_sync {
        writeln!(
            out,
            "  last sync: {} ({})",
            utc(r.finished_at),
            report_text(r)
        )?;
    }
    if let Some(at) = s.last_success_at {
        writeln!(out, "  last success: {}", utc(at))?;
    }
    if let Some(e) = &s.last_error {
        writeln!(out, "  last error: {e}")?;
    }
    if let Some(at) = s.next_sync_at {
        writeln!(out, "  next sync: {}", utc(at))?;
    }
    let t = &s.totals;
    writeln!(
        out,
        "  imported: {} prompts now; {} versions, {} label changes, {} deleted upstream, {} \
         conflicts in all",
        s.prompts, t.versions, t.labels, t.deleted, t.conflicts
    )?;
    if t.spans > 0 || t.scores > 0 || s.imports.is_some() {
        writeln!(
            out,
            "  traces: {} generations in {} traces, {} scores in all",
            t.spans, t.traces, t.scores
        )?;
    }
    if let Some(i) = &s.imports {
        if let Some(at) = i.traces_until {
            writeln!(out, "  traces imported up to: {}", utc(at))?;
        }
        if let Some(at) = i.scores_until {
            writeln!(out, "  scores imported up to: {}", utc(at))?;
        }
        if i.pending {
            writeln!(out, "  import continues at the next sync")?;
        }
    }
    Ok(())
}

/// `vigily connectors ...`.
pub async fn connectors(
    c: &Client,
    out: &mut dyn Write,
    action: &ConnectorsAction,
    read: ReadSecret<'_>,
) -> Result<ExitCode> {
    match action {
        ConnectorsAction::List => {
            let list = c.connectors().await.map_err(|e| explain(e, c))?.connectors;
            if list.is_empty() {
                writeln!(
                    out,
                    "No connectors. Add one with: vigily connectors add NAME --public-key pk-lf-..."
                )?;
                return Ok(ExitCode::SUCCESS);
            }
            let rows: Vec<Vec<String>> = list
                .iter()
                .map(|x| {
                    vec![
                        x.id.clone(),
                        x.name.clone(),
                        x.settings.host.clone(),
                        state_text(&x.status),
                        x.status
                            .last_sync
                            .as_ref()
                            .map(|r| utc(r.finished_at))
                            .unwrap_or_else(|| "-".into()),
                        x.status.prompts.to_string(),
                    ]
                })
                .collect();
            write!(
                out,
                "{}",
                table(
                    &["ID", "NAME", "HOST", "STATE", "LAST SYNC", "PROMPTS"],
                    &rows
                )
            )?;
            Ok(ExitCode::SUCCESS)
        }
        ConnectorsAction::Add {
            name,
            public_key,
            settings,
            disabled,
            webhook_secret,
            secrets,
        } => {
            let mut ask = Vec::new();
            if !secrets.env.iter().any(|e| e.starts_with("secret_key=")) {
                ask.push("secret_key");
            }
            if *webhook_secret {
                ask.push("webhook_secret");
            }
            let secrets = secret_inputs(secrets, &ask, &[], read)?;
            let x = c
                .create_connector(&NewConnector {
                    name: name.clone(),
                    kind: ConnectorKind::Langfuse,
                    enabled: !disabled,
                    host: settings.host.clone(),
                    public_key: public_key.clone(),
                    interval: settings.interval.as_deref().map(seconds).transpose()?,
                    resolve: settings.resolve.unwrap_or(false),
                    prompts: settings
                        .prompts
                        .iter()
                        .filter(|p| !p.is_empty())
                        .cloned()
                        .collect(),
                    import: settings.import(),
                    max_requests_per_minute: settings.max_requests_per_minute,
                    secrets,
                })
                .await
                .map_err(|e| explain(e, c))?;
            writeln!(
                out,
                "Added connector {} (id {}) for {}.",
                x.name,
                x.id,
                settings.host.as_deref().unwrap_or(DEFAULT_LANGFUSE_HOST)
            )?;
            writeln!(out, "Its prompts are imported as {}/<name>.", x.folder)?;
            if *disabled {
                writeln!(
                    out,
                    "It is disabled: it neither polls nor accepts webhooks until \
                     `vigily connectors edit {} --enable`.",
                    x.name
                )?;
                return Ok(ExitCode::SUCCESS);
            }
            // The first sync runs now rather than at the next poll, so a wrong key or host shows
            // up here.
            let r = c.sync_connector(&x.id).await.map_err(|e| explain(e, c))?;
            writeln!(out, "First sync: {}", report_text(&r))?;
            if r.ok {
                return Ok(ExitCode::SUCCESS);
            }
            writeln!(
                out,
                "The connector is added; fix it with `vigily connectors edit {}` and sync it \
                 again with `vigily connectors sync {}`.",
                x.name, x.name
            )?;
            Ok(ExitCode::FAILURE)
        }
        ConnectorsAction::Edit {
            connector,
            public_key,
            settings,
            enable,
            disable,
            secret_key,
            webhook_secret,
            remove_webhook_secret,
            secrets,
        } => {
            let x = find(c, connector).await?;
            let mut ask = Vec::new();
            if *secret_key {
                ask.push("secret_key");
            }
            if *webhook_secret {
                ask.push("webhook_secret");
            }
            let remove: &[&str] = if *remove_webhook_secret {
                &["webhook_secret"]
            } else {
                &[]
            };
            let patch = ConnectorPatch {
                enabled: if *enable {
                    Some(true)
                } else if *disable {
                    Some(false)
                } else {
                    None
                },
                host: settings.host.clone(),
                public_key: public_key.clone(),
                interval: settings.interval.as_deref().map(seconds).transpose()?,
                resolve: settings.resolve,
                prompts: (!settings.prompts.is_empty()).then(|| {
                    settings
                        .prompts
                        .iter()
                        .filter(|p| !p.is_empty())
                        .cloned()
                        .collect()
                }),
                import: settings.import_patch(),
                max_requests_per_minute: settings.max_requests_per_minute,
                secrets: secret_inputs(secrets, &ask, remove, read)?,
            };
            if patch == ConnectorPatch::default() {
                bail!(
                    "nothing to change: give a setting, --enable, --disable, --secret-key, \
                     --webhook-secret or --env"
                );
            }
            let x = c
                .update_connector(&x.id, &patch)
                .await
                .map_err(|e| explain(e, c))?;
            writeln!(out, "Saved connector {} (id {}).", x.name, x.id)?;
            Ok(ExitCode::SUCCESS)
        }
        ConnectorsAction::Show { connector } => {
            let x = find(c, connector).await?;
            write_connector(out, &x)?;
            Ok(ExitCode::SUCCESS)
        }
        ConnectorsAction::Sync { connector } => {
            let x = find(c, connector).await?;
            let r = c.sync_connector(&x.id).await.map_err(|e| explain(e, c))?;
            writeln!(out, "{}: {}", x.name, report_text(&r))?;
            Ok(if r.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        ConnectorsAction::Status {
            connector,
            conflicts,
            limit,
        } => {
            let list = match connector {
                Some(k) => vec![find(c, k).await?],
                None => c.connectors().await.map_err(|e| explain(e, c))?.connectors,
            };
            if list.is_empty() {
                writeln!(out, "No connectors.")?;
            }
            for x in &list {
                writeln!(out, "{} (id {})", x.name, x.id)?;
                write_status(out, &x.status)?;
                let q = LogQuery {
                    limit: Some(*limit),
                    kind: conflicts.then_some(vigily_api::connectors::LogKind::Conflict),
                };
                let log = c
                    .connector_log(&x.id, &q)
                    .await
                    .map_err(|e| explain(e, c))?
                    .entries;
                for e in &log {
                    let what = match (&e.prompt, e.version) {
                        (Some(p), Some(v)) => format!(" {p}@{v}"),
                        (Some(p), None) => format!(" {p}"),
                        _ => String::new(),
                    };
                    let level = serde_json::to_value(e.level)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_default();
                    writeln!(out, "    {} {level}{what}: {}", utc(e.at), e.message)?;
                }
            }
            let failing = list
                .iter()
                .any(|x| x.status.state == ConnectorState::Failing);
            Ok(if failing {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        ConnectorsAction::Remove {
            connector,
            delete_prompts,
        } => {
            let x = find(c, connector).await?;
            let r = c
                .delete_connector(&x.id, *delete_prompts)
                .await
                .map_err(|e| explain(e, c))?;
            if *delete_prompts {
                writeln!(
                    out,
                    "Removed connector {} (id {}) and {} imported prompts.",
                    x.name, x.id, r.prompts_deleted
                )?;
            } else {
                writeln!(
                    out,
                    "Removed connector {} (id {}). Its {} prompts under {}/ stay, read-only; \
                     `vigily connectors remove` with --delete-prompts also removes them.",
                    x.name, x.id, x.status.prompts, x.folder
                )?;
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn intervals_take_seconds_minutes_hours_and_days() {
        for (text, secs) in [
            ("300", 300),
            ("90s", 90),
            ("5m", 300),
            ("1h", 3600),
            ("1d", 86_400),
        ] {
            assert_eq!(super::seconds(text).unwrap(), secs, "{text}");
        }
        assert!(super::seconds("1w").is_err());
        assert!(super::seconds(&format!("{}d", u64::MAX)).is_err());
    }
}
