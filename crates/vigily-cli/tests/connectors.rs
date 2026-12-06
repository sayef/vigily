//! `vigily connectors` against an engine in this process and a small Langfuse mock (one text
//! prompt, Basic authentication checked). The keys are synthetic and must never appear in any
//! output.

#![recursion_limit = "256"]

use std::io::Write as _;
use std::process::{ExitCode, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use clap::Parser;
use serde_json::json;
use vigily_api::client::Client;
use vigily_cli::connectors;
use vigily_cli::{Cli, Command};
use vigily_core::{MemoryRecords, MemoryStore};
use vigily_server::config::Config;
use vigily_server::secrets::{KeySource, SecretKeys};
use vigily_server::{serve, AppState, AuthSetup, EngineOptions, ServeOptions};

const VIGILY: &str = env!("CARGO_BIN_EXE_vigily");
const PUBLIC_KEY: &str = "pk-lf-cli-test";

fn synthetic(prefix: &str) -> String {
    format!("{prefix}-{}", vigily_server::auth::new_secret())
}

/// A local-mode engine with an encryption key; its URL and token.
async fn engine(dir: &std::path::Path) -> (String, String) {
    let state = AppState::with_options(
        Arc::new(MemoryStore::new()),
        Arc::new(MemoryRecords::new()),
        Config::default(),
        EngineOptions {
            secrets: SecretKeys {
                source: KeySource::Env,
                current: Some(synthetic("key")),
                previous: None,
            },
            ..Default::default()
        },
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
    rx.await.unwrap()
}

/// A Langfuse mock with one prompt, accepting only `secret`.
async fn langfuse(secret: String) -> String {
    let check = move |h: &HeaderMap| {
        let got = h
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        got == basic(&format!("{PUBLIC_KEY}:{secret}"))
    };
    let c2 = check.clone();
    let app = Router::new()
        .route(
            "/api/public/v2/prompts",
            get(move |h: HeaderMap| async move {
                if !check(&h) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(json!({
                    "data": [{"name": "greeting", "type": "text", "versions": [1],
                              "labels": ["production", "latest"], "tags": [],
                              "lastUpdatedAt": "2026-12-01T10:00:00.000Z", "lastConfig": {}}],
                    "meta": {"page": 1, "limit": 50, "totalItems": 1, "totalPages": 1}
                }))
                .into_response()
            }),
        )
        .route(
            "/api/public/v2/prompts/{name}",
            get(move |h: HeaderMap| async move {
                if !c2(&h) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(json!({
                    "id": "synthetic-greeting-1", "name": "greeting", "version": 1,
                    "type": "text", "prompt": "Hello {{name}}.", "config": {},
                    "labels": ["production", "latest"], "tags": [], "commitMessage": null,
                    "resolutionGraph": null
                }))
                .into_response()
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn basic(user_pass: &str) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::from("Basic ");
    for c in user_pass.as_bytes().chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() {
                T[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

async fn cmd(
    c: &Client,
    args: &[&str],
    values: &[&str],
) -> (Result<ExitCode>, String, Vec<String>) {
    let mut out = Vec::new();
    let mut given: Vec<String> = values.iter().rev().map(|v| v.to_string()).collect();
    let mut asked = Vec::new();
    let mut read = |what: &str| -> Result<String> {
        asked.push(what.to_string());
        given
            .pop()
            .ok_or_else(|| anyhow::anyhow!("no value for {what}"))
    };
    let mut v = vec!["vigily"];
    v.extend_from_slice(args);
    let r = match Cli::try_parse_from(v).unwrap().command {
        Command::Connectors { action } => {
            connectors::connectors(c, &mut out, &action, &mut read).await
        }
        _ => unreachable!(),
    };
    (r, String::from_utf8_lossy(&out).to_string(), asked)
}

#[tokio::test]
async fn connectors_are_added_synced_shown_and_removed_without_showing_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let (url, token) = engine(dir.path()).await;
    let c = Client::new(&url, Some(token));
    let secret = synthetic("sk-lf");
    let host = langfuse(secret.clone()).await;

    let (r, out, _) = cmd(&c, &["connectors", "list"], &[]).await;
    assert_eq!(r.unwrap(), ExitCode::SUCCESS);
    assert!(out.contains("No connectors"), "{out}");

    let (r, out, asked) = cmd(
        &c,
        &[
            "connectors",
            "add",
            "team",
            "--public-key",
            PUBLIC_KEY,
            "--host",
            &host,
            "--interval",
            "10m",
            "--webhook-secret",
        ],
        &[&secret, "whsec-cli-test"],
    )
    .await;
    assert_eq!(r.unwrap(), ExitCode::SUCCESS, "{out}");
    assert_eq!(asked, ["secret_key", "webhook_secret"]);
    assert!(out.contains("langfuse/team/<name>"), "{out}");
    // Adding it syncs it at once.
    assert!(
        out.contains("First sync: full sync") && out.contains("1 new versions"),
        "{out}"
    );

    let (r, out, _) = cmd(&c, &["connectors", "sync", "team"], &[]).await;
    assert_eq!(r.unwrap(), ExitCode::SUCCESS, "{out}");
    assert!(out.contains("0 new versions"), "{out}");
    let p = c
        .prompt("langfuse/team/greeting", &Default::default())
        .await
        .unwrap();
    assert_eq!(p.version, 1);

    let (r, out, _) = cmd(&c, &["connectors", "show", "team"], &[]).await;
    assert_eq!(r.unwrap(), ExitCode::SUCCESS);
    assert!(out.contains("secret_key: stored …"), "{out}");
    assert!(out.contains("interval: 600 s"), "{out}");
    assert!(out.contains("/webhook"), "{out}");
    assert!(!out.contains(&secret) && !out.contains("whsec-cli-test"));

    let (r, _, _) = cmd(&c, &["connectors", "edit", "team", "--interval", "1d"], &[]).await;
    assert_eq!(r.unwrap(), ExitCode::SUCCESS);
    let (_, out, _) = cmd(&c, &["connectors", "show", "team"], &[]).await;
    assert!(out.contains("interval: 86400 s"), "{out}");

    // A connector added disabled is not synced.
    let (r, out, _) = cmd(
        &c,
        &[
            "connectors",
            "add",
            "paused",
            "--public-key",
            PUBLIC_KEY,
            "--host",
            &host,
            "--env",
            "secret_key=LANGFUSE_SECRET_KEY",
            "--disabled",
        ],
        &[],
    )
    .await;
    assert_eq!(r.unwrap(), ExitCode::SUCCESS, "{out}");
    assert!(
        out.contains("It is disabled") && !out.contains("First sync"),
        "{out}"
    );
    let (r, _, _) = cmd(&c, &["connectors", "remove", "paused"], &[]).await;
    assert_eq!(r.unwrap(), ExitCode::SUCCESS);

    let (r, out, _) = cmd(&c, &["connectors", "list"], &[]).await;
    assert_eq!(r.unwrap(), ExitCode::SUCCESS);
    assert!(out.contains("team") && out.contains(" ok "), "{out}");

    // A wrong key: the sync fails with exit 1 and says what to check.
    let (r, _, _) = cmd(
        &c,
        &["connectors", "edit", "team", "--secret-key"],
        &["sk-lf-wrong"],
    )
    .await;
    assert_eq!(r.unwrap(), ExitCode::SUCCESS);
    let (r, out, _) = cmd(&c, &["connectors", "sync", "team"], &[]).await;
    assert_eq!(r.unwrap(), ExitCode::FAILURE);
    assert!(out.contains("401") && !out.contains("sk-lf-wrong"), "{out}");
    let (r, out, _) = cmd(&c, &["connectors", "status", "team"], &[]).await;
    assert_eq!(r.unwrap(), ExitCode::SUCCESS);
    assert!(
        out.contains("retrying (1 failed)") && out.contains("last error"),
        "{out}"
    );

    let (r, _, _) = cmd(&c, &["connectors", "edit", "team"], &[]).await;
    assert!(format!("{:#}", r.unwrap_err()).contains("nothing to change"));

    let (r, out, _) = cmd(&c, &["connectors", "remove", "team"], &[]).await;
    assert_eq!(r.unwrap(), ExitCode::SUCCESS);
    assert!(out.contains("stay, read-only"), "{out}");
    let (r, _, _) = cmd(&c, &["connectors", "show", "team"], &[]).await;
    assert!(format!("{:#}", r.unwrap_err()).contains("no connector"));
}

#[tokio::test]
async fn the_binary_reads_connector_secrets_from_stdin_and_never_from_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let (url, token) = engine(dir.path()).await;
    let secret = synthetic("sk-lf");
    let host = langfuse(secret.clone()).await;
    let run = |args: Vec<String>, input: String| {
        let (url, token) = (url.clone(), token.clone());
        tokio::task::spawn_blocking(move || {
            let mut child = std::process::Command::new(VIGILY)
                .args(["--url", &url])
                .args(&args)
                .env("VIGILY_TOKEN", &token)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        })
    };
    let o = run(
        [
            "connectors",
            "add",
            "team",
            "--public-key",
            PUBLIC_KEY,
            "--host",
            &host,
            "--stdin",
        ]
        .map(String::from)
        .to_vec(),
        format!("{secret}\n"),
    )
    .await
    .unwrap();
    let (out, errs) = (
        String::from_utf8_lossy(&o.stdout).to_string(),
        String::from_utf8_lossy(&o.stderr).to_string(),
    );
    assert!(o.status.success(), "{out}{errs}");
    let o = run(
        ["connectors", "sync", "team"].map(String::from).to_vec(),
        String::new(),
    )
    .await
    .unwrap();
    let out = String::from_utf8_lossy(&o.stdout).to_string();
    assert!(o.status.success(), "{out}");
    assert!(!out.contains(&secret));

    // Running out of input stops before anything is stored.
    let o = run(
        [
            "connectors",
            "add",
            "other",
            "--public-key",
            PUBLIC_KEY,
            "--stdin",
        ]
        .map(String::from)
        .to_vec(),
        String::new(),
    )
    .await
    .unwrap();
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stderr).contains("standard input ended"));

    // There is no flag that takes the secret on the command line.
    let o = run(
        [
            "connectors",
            "add",
            "x",
            "--public-key",
            PUBLIC_KEY,
            "--secret-key",
            "v",
        ]
        .map(String::from)
        .to_vec(),
        String::new(),
    )
    .await
    .unwrap();
    assert_eq!(o.status.code(), Some(2));
}
