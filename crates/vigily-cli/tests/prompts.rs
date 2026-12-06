//! `vigily prompts` against an engine in this process: push from TOML and JSON files, idempotent
//! pushes, show, list, label and history.

#![recursion_limit = "256"]

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use vigily_api::client::Client;
use vigily_cli::{prompts, Cli, Command};
use vigily_core::{MemoryRecords, MemoryStore};
use vigily_server::config::Config;
use vigily_server::{serve, AppState, AuthSetup, EngineOptions, ServeOptions};

async fn engine(dir: &std::path::Path) -> Client {
    engine_with(dir, Config::default()).await
}

async fn engine_with(dir: &std::path::Path, config: Config) -> Client {
    let state = AppState::with_options(
        Arc::new(MemoryStore::new()),
        Arc::new(MemoryRecords::new()),
        config,
        EngineOptions::default(),
    );
    let (tx, rx) = tokio::sync::oneshot::channel();
    let opts = ServeOptions {
        addr: "127.0.0.1:0".parse().unwrap(),
        local_only: true,
        optimize: false,
        optimize_every: Duration::from_secs(3600),
        optimize_at_start: false,
        auth: AuthSetup::Local {
            token_file: dir.join("token"),
        },
        port_fallback: false,
        stop: None,
    };
    tokio::spawn(serve(state, opts, move |r| {
        let _ = tx.send((r.url.clone(), r.token.clone().unwrap()));
    }));
    let (url, token) = rx.await.unwrap();
    Client::new(&url, Some(token))
}

async fn cmd(c: &Client, args: &[&str]) -> (Result<ExitCode>, String) {
    let mut v = vec!["vigily"];
    v.extend_from_slice(args);
    let mut out = Vec::new();
    let r = match Cli::try_parse_from(v).unwrap().command {
        Command::Prompts { action } => prompts::prompts(c, &mut out, &action).await,
        _ => unreachable!(),
    };
    (r, String::from_utf8_lossy(&out).to_string())
}

async fn ok(c: &Client, args: &[&str]) -> String {
    let (r, out) = cmd(c, args).await;
    assert_eq!(r.unwrap(), ExitCode::SUCCESS, "{args:?}: {out}");
    out
}

const CHAT: &str = r#"
model = "example-model"
commit_message = "First cut"
tags = ["support"]

[params]
temperature = 0.2

[[template]]
role = "system"
content = "You answer questions about {{product}}."

[[template]]
placeholder = "history"

[[template]]
role = "user"
content = "{{question}}"
"#;

#[tokio::test]
async fn prompts_are_pushed_shown_labelled_and_listed() {
    let dir = tempfile::tempdir().unwrap();
    let c = engine(dir.path()).await;
    let file = dir.path().join("answer.toml");
    let path = file.to_str().unwrap();

    let out = ok(&c, &["prompts", "list"]).await;
    assert!(out.starts_with("No prompts."), "{out}");

    std::fs::write(&file, CHAT).unwrap();
    let out = ok(&c, &["prompts", "push", "support/answer", "--file", path]).await;
    assert_eq!(out, "Pushed support/answer v1.\n");
    let out = ok(
        &c,
        &[
            "prompts",
            "push",
            "support/answer",
            "-f",
            path,
            "--label",
            "production",
        ],
    )
    .await;
    assert_eq!(
        out,
        "support/answer v1 already has this content; no new version.\nLabels on v1: production.\n"
    );

    std::fs::write(
        &file,
        CHAT.replace("{{product}}.", "{{product}}.\\nCite the manual."),
    )
    .unwrap();
    let out = ok(
        &c,
        &[
            "prompts",
            "push",
            "support/answer",
            "-f",
            path,
            "-m",
            "Cite sources",
            "--label",
            "staging",
        ],
    )
    .await;
    assert_eq!(
        out,
        "Pushed support/answer v2 (+1 -0 lines against v1).\nLabels on v2: staging.\n"
    );

    // A JSON file and a text prompt.
    let json = dir.path().join("summarise.json");
    std::fs::write(
        &json,
        r#"{"template": "Summarise {{ticket}} in {{n}} points."}"#,
    )
    .unwrap();
    ok(
        &c,
        &[
            "prompts",
            "push",
            "summarise",
            "--file",
            json.to_str().unwrap(),
        ],
    )
    .await;

    // show: production by default, then by version and label.
    let out = ok(&c, &["prompts", "show", "support/answer"]).await;
    assert!(
        out.starts_with("support/answer v1  chat  labels: production\n"),
        "{out}"
    );
    assert!(out.contains("model      example-model\n"), "{out}");
    assert!(out.contains("params     {\"temperature\":0.2}\n"), "{out}");
    assert!(out.contains("variables  product, question\n"), "{out}");
    assert!(out.contains("message    First cut\n"), "{out}");
    assert!(out.ends_with("[system]\nYou answer questions about {{product}}.\n[placeholder: history]\n[user]\n{{question}}\n"), "{out}");
    let out = ok(
        &c,
        &["prompts", "show", "support/answer", "--label", "latest"],
    )
    .await;
    assert!(out.contains("Cite the manual."), "{out}");
    assert!(out.contains("message    Cite sources\n"), "{out}");
    let out = ok(&c, &["prompts", "show", "summarise", "--version", "1"]).await;
    assert!(out.starts_with("summarise v1  text\n"), "{out}");

    // label moves.
    let out = ok(
        &c,
        &["prompts", "label", "support/answer", "2", "production"],
    )
    .await;
    assert_eq!(
        out,
        "production now points at support/answer v2 (was v1).\n"
    );
    let out = ok(
        &c,
        &["prompts", "label", "support/answer", "2", "production"],
    )
    .await;
    assert_eq!(out, "production already points at support/answer v2.\n");

    let out = ok(&c, &["prompts", "list", "--folder", "support"]).await;
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(lines[0].starts_with("NAME"), "{out}");
    assert!(
        lines[1].contains("support/answer") && lines[1].contains("chat") && lines[1].contains("v2"),
        "{out}"
    );
    assert!(lines[1].contains("production=2 staging=2"), "{out}");
    let out = ok(&c, &["prompts", "list", "--tag", "nothing"]).await;
    assert!(out.starts_with("No prompts."), "{out}");

    let out = ok(&c, &["prompts", "history", "support/answer"]).await;
    assert!(
        out.starts_with(
            "support/answer (chat, vigily): 2 versions, labels production=2 staging=2\n"
        ),
        "{out}"
    );
    let v2 = out.lines().find(|l| l.starts_with("v2")).unwrap();
    assert!(
        v2.contains("production,staging,latest")
            && v2.contains("+1 -0")
            && v2.contains("Cite sources"),
        "{out}"
    );
    let v1 = out.lines().find(|l| l.starts_with("v1 ")).unwrap();
    assert!(v1.contains(" - ") && v1.contains("First cut"), "{out}");
    assert!(out.contains("Label moves, newest first:"), "{out}");
    assert!(out.contains("production: v1 -> v2"), "{out}");
    assert!(out.contains("staging: set on v2"), "{out}");
    assert!(out.contains("production: set on v1"), "{out}");
}

#[tokio::test]
async fn push_and_history_say_what_linked_schedules_did() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        schedule: vec![vigily_server::config::ScheduleConfig {
            name: "prompt-evals".into(),
            description: None,
            cron: "0 2 * * *".into(),
            timezone: "UTC".into(),
            command: vec!["true".into()],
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
        base_dir: dir.path().to_path_buf(),
        ..Default::default()
    };
    let c = engine_with(dir.path(), config).await;
    let file = dir.path().join("p.toml");
    std::fs::write(&file, "template = \"Answer {{question}} briefly.\"\n").unwrap();
    let f = file.to_str().unwrap();
    let out = ok(&c, &["prompts", "push", "support/answer", "-f", f]).await;
    assert_eq!(
        out,
        "Pushed support/answer v1.\nLinked schedules (first_version): No earlier version to \
         compare, so no linked schedule started.\n"
    );
    std::fs::write(
        &file,
        "template = \"Answer {{question}} in one sentence.\"\n",
    )
    .unwrap();
    let out = ok(&c, &["prompts", "push", "support/answer", "-f", f]).await;
    assert!(
        out.contains("Linked schedules (started): prompt-evals started (run "),
        "{out}"
    );
    let out = ok(&c, &["prompts", "history", "support/answer"]).await;
    assert!(out.contains("LINKED"), "{out}");
    let v1 = out.lines().find(|l| l.starts_with("v1 ")).unwrap();
    assert!(v1.contains("first version"), "{out}");
    let v2 = out.lines().find(|l| l.starts_with("v2 ")).unwrap();
    assert!(v2.contains("started"), "{out}");
}

#[tokio::test]
async fn bad_files_and_names_fail_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let c = engine(dir.path()).await;
    let txt = dir.path().join("p.txt");
    std::fs::write(&txt, "hi").unwrap();
    let (r, _) = cmd(&c, &["prompts", "push", "p", "-f", txt.to_str().unwrap()]).await;
    assert!(format!("{:#}", r.unwrap_err()).contains(".toml or .json"));

    let typo = dir.path().join("p.toml");
    std::fs::write(&typo, "messages = []\n").unwrap();
    let (r, _) = cmd(&c, &["prompts", "push", "p", "-f", typo.to_str().unwrap()]).await;
    let e = format!("{:#}", r.unwrap_err());
    assert!(
        e.contains("not a prompt file") && e.contains("messages"),
        "{e}"
    );

    std::fs::write(&typo, "template = \"x\"\n").unwrap();
    let (r, _) = cmd(
        &c,
        &["prompts", "push", "a//b", "-f", typo.to_str().unwrap()],
    )
    .await;
    assert!(format!("{:#}", r.unwrap_err()).contains("prompt name"));
    let (r, _) = cmd(&c, &["prompts", "show", "missing"]).await;
    assert!(format!("{:#}", r.unwrap_err()).contains("missing"));
    let (r, _) = cmd(
        &c,
        &[
            "prompts",
            "push",
            "p",
            "-f",
            typo.to_str().unwrap(),
            "--label",
            "latest",
        ],
    )
    .await;
    assert!(format!("{:#}", r.unwrap_err()).contains("latest"));
}
