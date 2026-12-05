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
//!
//! Names hold `/` for folders; in a path, send it as `%2F` (`prompts/support%2Fanswer`). Prompts
//! imported by a connector answer 409 `prompt_imported` to pushes and label changes. Every new
//! version, label change and deletion is also written to the audit trail (`prompt.created`,
//! `prompt.labelled`, `prompt.unlabelled`, `prompt.deleted`, and `prompt.upstream_deleted` for an
//! imported version deleted at its source).

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::{Extension, Json, Router};
use serde::de::DeserializeOwned;
use vigily_api::code;
use vigily_api::prompts::{
    LinksQuery, NewPromptVersion, Prompt, PromptAction, PromptDeleted, PromptEvent, PromptEvents,
    PromptLinks, PromptQuery, PromptSource, PromptVersion, PromptVersions, Prompts, PromptsQuery,
    SetLabel,
};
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
                .route("/prompts/{name}/links", get(links)),
        )
        .ingest(
            Router::new()
                .route("/prompts", axum::routing::post(push))
                .route(
                    "/prompts/{name}/labels/{label}",
                    put(set_label).delete(remove_label),
                ),
        )
        .admin(Router::new().route("/prompts/{name}", axum::routing::delete(delete)))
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
    Ok(Json(Prompts {
        prompts: prompts::prompts(&*s.records, &q).await?,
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
    Ok(Json(c.prompt))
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
