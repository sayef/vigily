//! The prompt registry: prompts, their immutable versions and the labels that move between them
//! (see [`vigily_api::prompts`] and [`vigily_core::prompts`]).
//!
//! | Method and path                                  | Scope  | What it does |
//! |--------------------------------------------------|--------|--------------|
//! | `GET /api/v1/prompts`                            | read   | Prompts, by name (`?folder=&tag=&source=&q=`) |
//! | `POST /api/v1/prompts`                           | ingest | Pushes a version: 201 when new, 200 when equal to the newest |
//! | `GET /api/v1/prompts/{name}`                     | read   | One version (`?version=` or `?label=`; `production`, else the newest) |
//! | `GET /api/v1/prompts/{name}/versions`            | read   | The head and every version, newest first |
//! | `GET /api/v1/prompts/{name}/events`              | read   | Versions created and labels moved, newest first |
//! | `GET /api/v1/prompts/{name}/links`               | read   | Runs, prompt suites and trace counts per version (`?version=`) |
//! | `PUT /api/v1/prompts/{name}/labels/{label}`      | ingest | Points a label at a version (`{version}`) |
//! | `DELETE /api/v1/prompts/{name}/labels/{label}`   | ingest | Removes a label |
//! | `DELETE /api/v1/prompts/{name}`                  | admin  | Deletes the prompt, its versions and events |
//! | `GET /api/v1/prompts/{name}/diff`                | read   | The drift verdict and side-by-side diff of two versions (`?from=&to=`) |
//! | `GET /api/v1/prompts/{name}/drift`               | read   | Every verdict computed for the prompt, newest first |
//! | `GET /api/v1/prompts/{name}/calibration`         | read   | The text distance of each step of the history |
//! | `GET /api/v1/prompts/{name}/outputs`             | read   | Each version's production output descriptors and scores (`?days=`, 30 by default) |
//! | `GET /api/v1/prompts/{name}/trends`              | read   | Slow drift of each prompt suite's scores across versions |
//! | `GET /api/v1/prompts/settings`                   | read   | Drift thresholds, watched labels, the embeddings provider and alert settings |
//! | `PUT /api/v1/prompts/settings`                   | admin  | Replaces them (`version` as read; 409 when stale) |
//!
//! The embeddings provider's status and calibration are served by [`crate::embeddings`].
//!
//! Names hold `/` for folders; in a path, send it as `%2F` (`prompts/support%2Fanswer`). Prompts
//! imported by a connector answer 409 `prompt_imported` to pushes and label changes. Every new
//! version, label change and deletion is also written to the audit trail (`prompt.created`,
//! `prompt.labelled`, `prompt.unlabelled`, `prompt.deleted`, and `prompt.upstream_deleted` for an
//! imported version deleted at its source). A new version or a move of a watched label is checked
//! for drift ([`crate::prompt_watch`]) once it is stored.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Extension, Json, Router};
use serde::de::DeserializeOwned;
use vigily_api::code;
use vigily_api::prompt_drift::{
    Calibration, DiffQuery, DriftLevel, EmbeddingProvider, EmbeddingSettings, PromptDrift,
    PromptDrifts, PromptOutputs, PromptSettings, PromptSuiteTrends, PromptTrends,
};
use vigily_api::prompts::{
    LinksQuery, NewPromptVersion, Prompt, PromptAction, PromptDeleted, PromptEvent, PromptEvents,
    PromptLinks, PromptQuery, PromptSource, PromptVersion, PromptVersions, Prompts, PromptsQuery,
    SetLabel, DEFAULT_LABEL,
};
use vigily_core::now_micros;
use vigily_core::prompt_drift;
use vigily_core::prompts::{self, Change};

use crate::auth::{AuthContext, Scoped};
use crate::{ApiError, AppState};

type ApiResult<T> = Result<Json<T>, ApiError>;

/// The prompt routes, relative to the API root, by the scope they need.
pub fn routes() -> Scoped {
    Scoped::default()
        .read(
            Router::new()
                .route("/prompts", get(list))
                .route("/prompts/{name}", get(show))
                .route("/prompts/{name}/versions", get(versions))
                .route("/prompts/{name}/events", get(events))
                .route("/prompts/{name}/links", get(links))
                .route("/prompts/{name}/diff", get(diff))
                .route("/prompts/{name}/drift", get(drift))
                .route("/prompts/{name}/calibration", get(calibration))
                .route("/prompts/{name}/outputs", get(outputs))
                .route("/prompts/{name}/trends", get(trends))
                .route("/prompts/settings", get(get_settings)),
        )
        .ingest(
            Router::new()
                .route("/prompts", axum::routing::post(push))
                .route(
                    "/prompts/{name}/labels/{label}",
                    put(set_label).delete(remove_label),
                ),
        )
        .admin(
            Router::new()
                .route("/prompts/{name}", axum::routing::delete(delete))
                .route("/prompts/settings", put(put_settings)),
        )
}

fn parse<T: DeserializeOwned>(bytes: &[u8], shape: &str) -> Result<T, ApiError> {
    serde_json::from_slice(bytes)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("send {shape}: {e}")))
}

/// Refuses changes to a prompt a connector imports.
fn writable(p: Option<&Prompt>) -> Result<(), ApiError> {
    match p {
        Some(p) if p.source != PromptSource::Vigily => Err(ApiError::new(
            StatusCode::CONFLICT,
            format!(
                "prompt {} is imported from {} and read-only here; change it there, and the \
                 connector brings the change in",
                p.name,
                p.source.as_str()
            ),
        )
        .with_code(code::PROMPT_IMPORTED)),
        _ => Ok(()),
    }
}

/// The audit entry of a prompt event.
pub(crate) async fn audit(s: &AppState, name: &str, e: &PromptEvent) {
    let (action, target) = match (e.action, &e.label) {
        (PromptAction::Created, _) => ("prompt.created", format!("{name}@{}", e.version)),
        (PromptAction::Labelled, Some(l)) => {
            ("prompt.labelled", format!("{name}@{} {l}", e.version))
        }
        (PromptAction::Unlabelled, Some(l)) => {
            ("prompt.unlabelled", format!("{name}@{} {l}", e.version))
        }
        (PromptAction::Deleted, _) => ("prompt.upstream_deleted", format!("{name}@{}", e.version)),
        _ => return,
    };
    crate::audit::record(&*s.records, &e.principal, action, &target).await;
}

async fn audit_change(s: &AppState, c: &Change) {
    for e in &c.events {
        audit(s, &c.prompt.name, e).await;
    }
}

async fn list(State(s): State<Arc<AppState>>, Query(q): Query<PromptsQuery>) -> ApiResult<Prompts> {
    let list = prompts::prompts(&*s.records, &q).await?;
    let traces = crate::traces_api::summaries(&s).await?;
    let mut links = prompts::link_counts(&s.catalog.snapshot(), &traces);
    links.retain(|name, _| list.iter().any(|p| &p.name == name));
    Ok(Json(Prompts {
        prompts: list,
        links,
    }))
}

async fn show(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<PromptQuery>,
) -> ApiResult<PromptVersion> {
    Ok(Json(prompts::resolve(&*s.records, &name, &q).await?))
}

async fn versions(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> ApiResult<PromptVersions> {
    Ok(Json(prompts::versions(&*s.records, &name).await?))
}

async fn events(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> ApiResult<PromptEvents> {
    let events = prompts::events(&*s.records, &name).await?;
    Ok(Json(PromptEvents { name, events }))
}

async fn links(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<LinksQuery>,
) -> ApiResult<PromptLinks> {
    vigily_api::prompts::check_name(&name)
        .map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
    // A prompt deleted from the registry can still have runs and traces that name it.
    let traces = crate::traces_api::summaries(&s).await?;
    Ok(Json(prompts::links(
        &s.catalog.snapshot(),
        &traces,
        &name,
        q.version,
    )))
}

async fn push(
    State(s): State<Arc<AppState>>,
    Extension(ctx): Extension<AuthContext>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Response, ApiError> {
    crate::from_a_client(&headers, "prompt pushes")?;
    let req: NewPromptVersion = parse(
        &bytes,
        "{\"name\", \"template\": \"text\" or [{\"role\", \"content\"} or {\"placeholder\"}], \
         \"model\"?, \"params\"?, \"config\"?, \"commit_message\"?, \"labels\"?, \"tags\"?}",
    )?;
    let _one = s.prompts_lock.lock().await;
    vigily_api::prompts::check_name(&req.name)
        .map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
    writable(prompts::prompt(&*s.records, &req.name).await?.as_ref())?;
    let c = prompts::push(&*s.records, req, &ctx.principal).await?;
    audit_change(&s, &c).await;
    drop(_one);
    crate::prompt_watch::on_change(&s, &c).await;
    let v = c.version.expect("a push answers its version");
    let status = if v.created == Some(true) {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(v)).into_response())
}

async fn set_label(
    State(s): State<Arc<AppState>>,
    Extension(ctx): Extension<AuthContext>,
    Path((name, label)): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> ApiResult<Prompt> {
    crate::from_a_client(&headers, "label changes")?;
    let req: SetLabel = parse(&bytes, "{\"version\": N}")?;
    let _one = s.prompts_lock.lock().await;
    writable(prompts::prompt(&*s.records, &name).await?.as_ref())?;
    let c = prompts::set_label(&*s.records, &name, &label, req.version, &ctx.principal).await?;
    audit_change(&s, &c).await;
    drop(_one);
    crate::prompt_watch::on_change(&s, &c).await;
    let mut p = c.prompt;
    p.drift = prompt_drift::summary(&*s.records, &name).await?;
    Ok(Json(p))
}

async fn remove_label(
    State(s): State<Arc<AppState>>,
    Extension(ctx): Extension<AuthContext>,
    Path((name, label)): Path<(String, String)>,
) -> ApiResult<Prompt> {
    let _one = s.prompts_lock.lock().await;
    writable(prompts::prompt(&*s.records, &name).await?.as_ref())?;
    let c = prompts::remove_label(&*s.records, &name, &label, &ctx.principal).await?;
    audit_change(&s, &c).await;
    Ok(Json(c.prompt))
}

async fn delete(
    State(s): State<Arc<AppState>>,
    Extension(ctx): Extension<AuthContext>,
    Path(name): Path<String>,
) -> ApiResult<PromptDeleted> {
    let _one = s.prompts_lock.lock().await;
    let versions = prompts::delete(&*s.records, &name).await?;
    crate::audit::record(&*s.records, &ctx.principal, "prompt.deleted", &name).await;
    Ok(Json(PromptDeleted { name, versions }))
}

fn bad(m: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, m)
}

/// The versions `q` names: `to` (default the newest), `from` (default where `production` points
/// when that is another version, else the version before `to`).
fn diff_versions(p: &Prompt, q: &DiffQuery) -> Result<(u32, u32), ApiError> {
    let to = q.to.unwrap_or(p.latest_version);
    let from = match q.from {
        Some(f) => f,
        None => match p.labels.get(DEFAULT_LABEL) {
            Some(&v) if v != to => v,
            _ if to > 1 => to - 1,
            _ => {
                return Err(bad(format!(
                    "{} has only version {to}; push another version, or give from and to",
                    p.name
                )))
            }
        },
    };
    Ok((from, to))
}

async fn version_of(s: &AppState, name: &str, v: u32) -> Result<PromptVersion, ApiError> {
    Ok(prompts::resolve(
        &*s.records,
        name,
        &PromptQuery {
            version: Some(v),
            label: None,
        },
    )
    .await?)
}

/// The head of a prompt, or 404.
async fn head_of(s: &AppState, name: &str) -> Result<Prompt, ApiError> {
    prompts::prompt(&*s.records, name).await?.ok_or_else(|| {
        ApiError::new(StatusCode::NOT_FOUND, format!("prompt {name}")).with_code(code::NOT_FOUND)
    })
}

async fn diff(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<DiffQuery>,
) -> ApiResult<PromptDrift> {
    let head = head_of(&s, &name).await?;
    let (from, to) = diff_versions(&head, &q)?;
    let (a, b) = (
        version_of(&s, &name, from).await?,
        version_of(&s, &name, to).await?,
    );
    let settings = prompt_drift::settings(&*s.records).await?;
    let eff = settings.effective(&name);
    let pair = prompt_drift::pair_name(&head, from, to, &eff.watched_labels);
    let d = prompt_drift::compare_cached(&*s.records, &a, &b, &pair, &eff.thresholds).await?;
    // The semantic check, when a provider is configured; its vectors are cached by text.
    let mut d = crate::embeddings::apply(&s, d, &a, &b, &eff, &settings.embeddings).await;
    // Behavioural evidence, when a prompt suite evaluated both versions.
    // Fresh runs: a diff asked for right after an evaluation should see it.
    let snap = s.catalog.refresh().await?;
    let checks = vigily_core::prompt_behaviour::behaviour(
        &*s.records,
        &snap,
        &name,
        from,
        to,
        &crate::monitor::drift_config(&s),
        eff.window,
    )
    .await?;
    if !checks.is_empty() {
        d = prompt_drift::with_behaviour(d, checks);
        prompt_drift::store(&*s.records, &d).await?;
    }
    d.blocks = prompt_drift::diff_blocks(&a, &b);
    Ok(Json(d))
}

async fn drift(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> ApiResult<PromptDrifts> {
    head_of(&s, &name).await?;
    let t = prompt_drift::settings(&*s.records)
        .await?
        .effective(&name)
        .thresholds;
    let digest = prompt_drift::config_digest(&t);
    let mut verdicts = Vec::new();
    for d in prompt_drift::all_cached(&*s.records, &name).await? {
        if d.config_digest == digest {
            verdicts.push(d);
            continue;
        }
        // Thresholds changed since: compute it again.
        let (a, b) = (
            version_of(&s, &name, d.from).await?,
            version_of(&s, &name, d.to).await?,
        );
        verdicts.push(prompt_drift::compare_cached(&*s.records, &a, &b, &d.pair, &t).await?);
    }
    verdicts.sort_by(|x, y| y.to.cmp(&x.to).then(y.from.cmp(&x.from)));
    Ok(Json(PromptDrifts { name, verdicts }))
}

async fn calibration(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> ApiResult<Calibration> {
    let versions = prompts::all_versions(&*s.records, &name).await?;
    let t = prompt_drift::settings(&*s.records)
        .await?
        .effective(&name)
        .thresholds;
    Ok(Json(prompt_drift::calibration(&name, &versions, &t)))
}

#[derive(serde::Deserialize)]
struct OutputsQuery {
    #[serde(default)]
    days: Option<u32>,
}

async fn outputs(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
    Query(q): Query<OutputsQuery>,
) -> ApiResult<PromptOutputs> {
    let days = q.days.unwrap_or(30);
    if !(1..=365).contains(&days) {
        return Err(bad("days must be between 1 and 365"));
    }
    head_of(&s, &name).await?;
    let versions = prompts::version_numbers(&*s.records, &name).await?;
    Ok(Json(
        vigily_core::prompt_traces::summary(&*s.records, &name, &versions, days, now_micros())
            .await?,
    ))
}
async fn trends(
    State(s): State<Arc<AppState>>,
    Path(name): Path<String>,
) -> ApiResult<PromptTrends> {
    vigily_api::prompts::check_name(&name)
        .map_err(|m| ApiError::new(StatusCode::BAD_REQUEST, m))?;
    let snap = s.catalog.refresh().await?;
    let window = prompt_drift::settings(&*s.records)
        .await?
        .effective(&name)
        .window;
    let cfg = crate::monitor::drift_config(&s);
    let suites = prompts::links(&snap, &[], &name, None)
        .suites
        .into_iter()
        .map(|ps| PromptSuiteTrends {
            trends: vigily_core::trend::prompt_suite_trends(&snap, &ps, &cfg, window),
            key: ps.key,
            experiment: ps.experiment,
            dataset: ps.dataset,
        })
        .collect();
    Ok(Json(PromptTrends { name, suites }))
}

async fn get_settings(State(s): State<Arc<AppState>>) -> ApiResult<PromptSettings> {
    Ok(Json(prompt_drift::settings(&*s.records).await?))
}

/// The most per-prompt overrides the settings hold.
const MAX_OVERRIDES: usize = 1000;

fn check_settings(s: &AppState, p: &PromptSettings) -> Result<(), ApiError> {
    if !(1..=100).contains(&p.window) {
        return Err(bad("window must be between 1 and 100 runs"));
    }
    for (n, o) in &p.prompts {
        for sched in o.schedules.iter().flatten() {
            if !s.config.schedule.iter().any(|c| &c.name == sched) {
                return Err(bad(format!(
                    "prompt {n}: no schedule named {sched} in the configuration"
                )));
            }
        }
    }
    let thresholds = std::iter::once(("", &p.thresholds)).chain(
        p.prompts
            .iter()
            .filter_map(|(n, o)| o.thresholds.as_ref().map(|t| (n.as_str(), t))),
    );
    for (n, t) in thresholds {
        let at = if n.is_empty() {
            String::new()
        } else {
            format!(" (prompt {n})")
        };
        if !(0.0 < t.text_moderate && t.text_moderate < t.text_major && t.text_major <= 1.0) {
            return Err(bad(format!(
                "thresholds{at}: need 0 < text_moderate < text_major <= 1"
            )));
        }
        if !(t.temperature > 0.0 && t.temperature.is_finite()) {
            return Err(bad(format!("thresholds{at}: temperature must be above 0")));
        }
    }
    let labels = std::iter::once(&p.watched_labels)
        .chain(p.prompts.values().filter_map(|o| o.watched_labels.as_ref()));
    for ls in labels {
        if ls.len() > 20 {
            return Err(bad("watch at most 20 labels"));
        }
        for l in ls {
            vigily_api::prompts::check_label(l).map_err(bad)?;
        }
    }
    let levels =
        std::iter::once(p.alert_level).chain(p.prompts.values().filter_map(|o| o.alert_level));
    for l in levels {
        if l == DriftLevel::Unchanged {
            return Err(bad(
                "alert_level must be cosmetic, minor, moderate or major; unchanged would alert on \
                 every push",
            ));
        }
    }
    if !(1..=365).contains(&p.cumulative_days) {
        return Err(bad("cumulative_days must be between 1 and 365"));
    }
    if !(1..=90).contains(&p.trace_window_days) {
        return Err(bad("trace_window_days must be between 1 and 90"));
    }
    if !(10..=100_000).contains(&p.min_traces) {
        return Err(bad(
            "min_traces must be between 10 and 100000 (fewer than 10 traces a window leave a \
             rank test without power)",
        ));
    }
    check_embeddings(&p.embeddings)?;
    if p.prompts.len() > MAX_OVERRIDES {
        return Err(bad(format!("at most {MAX_OVERRIDES} prompt overrides")));
    }
    for n in p.prompts.keys() {
        vigily_api::prompts::check_name(n).map_err(bad)?;
    }
    Ok(())
}

/// Checks the embeddings provider: an address and a model when one is chosen, thresholds in
/// order.
fn check_embeddings(e: &EmbeddingSettings) -> Result<(), ApiError> {
    if let Some(t) = &e.thresholds {
        if !t.valid() {
            return Err(bad(
                "embeddings.thresholds: need 0 <= minor < moderate < major <= 2 (cosine distances)",
            ));
        }
    }
    if let Some(m) = &e.model {
        if m.trim().is_empty() || m.len() > 200 {
            return Err(bad("embeddings.model must be 1 to 200 characters"));
        }
    }
    if let Some(u) = &e.url {
        crate::embeddings::check_url(u).map_err(bad)?;
    }
    if e.provider != EmbeddingProvider::None && (e.url.is_none() || e.model.is_none()) {
        return Err(bad(format!(
            "embeddings provider {} needs a url and a model",
            e.provider.as_str()
        )));
    }
    Ok(())
}

async fn put_settings(
    State(s): State<Arc<AppState>>,
    Extension(ctx): Extension<AuthContext>,
    bytes: Bytes,
) -> ApiResult<PromptSettings> {
    let req: PromptSettings = parse(
        &bytes,
        "{\"version\", \"thresholds\"?: {\"text_moderate\", \"text_major\", \"temperature\"}, \
         \"watched_labels\"?, \"alert_level\"?, \"notify_on\"?, \"cumulative_days\"?, \"window\"?, \
         \"trace_window_days\"?, \"min_traces\"?, \"embeddings\"?: {\"provider\", \"url\", \"model\", \
         \"thresholds\"?}, \"prompts\"?}",
    )?;
    check_settings(&s, &req)?;
    let _one = s.prompts_lock.lock().await;
    let current = prompt_drift::settings(&*s.records).await?;
    if current.version != req.version {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!(
                "the prompt settings changed since version {} (now version {}, by {}); read them \
                 again and reapply your change",
                req.version,
                current.version,
                current.changed_by.as_deref().unwrap_or("someone")
            ),
        ));
    }
    let next = PromptSettings {
        version: current.version + 1,
        updated_at: Some(now_micros()),
        changed_by: Some(ctx.principal.clone()),
        ..req
    };
    prompt_drift::put_settings(&*s.records, &next).await?;
    crate::audit::record(&*s.records, &ctx.principal, "prompts.settings", "prompts").await;
    Ok(Json(next))
}
