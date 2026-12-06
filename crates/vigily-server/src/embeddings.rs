//! The embeddings provider of the semantic prompt check (see [`vigily_core::semantic`]).
//!
//! The check is off until `prompts/settings` names a provider, its address and a model:
//! `embeddings: {provider: "openai-compatible", url, model}`. Only then does prompt text leave
//! the engine, and only to that address. The API key, when the provider needs one, is the
//! secret `embeddings.api_key` (`PUT /api/v1/secrets/embeddings.api_key`), sealed like every
//! other stored secret and sent as a bearer token.
//!
//! One client covers hosted providers and local servers that expose the OpenAI embeddings API:
//! `POST {url}/v1/embeddings` with `{"model", "input": [texts]}`, answered with
//! `{"data": [{"index", "embedding"}]}`. Texts go in batches of [`EmbeddingOptions::batch`];
//! requests time out and are retried on connection errors, 408, 429 and 5xx, waiting for a
//! `Retry-After` up to a limit. In server mode the provider's host passes the same guard as
//! webhooks and connectors ([`crate::ssrf`]): a local embeddings server on a private address
//! needs `[network] allow_private_networks = true`. Errors name the host, never prompt text or
//! the key.
//!
//! | Method and path                                    | Scope | What it does |
//! |----------------------------------------------------|-------|--------------|
//! | `GET /api/v1/prompts/settings/embeddings`          | read  | The provider, its key's state, the model's calibration and the cache |
//! | `POST /api/v1/prompts/settings/embeddings/calibrate` | admin | Calibrates the model again and answers the calibration |

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use serde_json::{json, Value};
use vigily_api::prompt_drift::{
    EffectiveSettings, EmbeddingSettings, EmbeddingsStatus, PromptDrift, SemanticCalibration,
    EMBEDDINGS_SECRET,
};
use vigily_api::prompts::PromptVersion;
use vigily_core::prompt_drift;
use vigily_core::semantic::{self, Embedder, Model, SemanticError};

use crate::auth::{AuthContext, Scoped};
use crate::{ApiError, AppState};

/// Retries, timeouts and batch size of the embeddings client.
#[derive(Clone, Debug)]
pub struct EmbeddingOptions {
    /// Attempts per request, the first included.
    pub attempts: u32,
    /// The wait before the second attempt; it doubles for each further one.
    pub base_delay: Duration,
    /// The longest back-off wait.
    pub max_delay: Duration,
    /// The longest `Retry-After` waited for; a longer one fails the request.
    pub max_retry_after: Duration,
    /// Per request, from connecting to the last byte.
    pub timeout: Duration,
    /// Texts per request.
    pub batch: usize,
}

impl Default for EmbeddingOptions {
    fn default() -> Self {
        Self {
            attempts: 3,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(20),
            max_retry_after: Duration::from_secs(60),
            timeout: Duration::from_secs(30),
            batch: 64,
        }
    }
}

/// The largest response read, in bytes.
const MAX_BODY: usize = 64 * 1024 * 1024;

/// The embeddings endpoint of a configured address: as given when it ends in `/embeddings`,
/// else with `/embeddings` after a trailing `/v1`, else with `/v1/embeddings`.
pub fn endpoint(url: &str) -> String {
    let u = url.trim().trim_end_matches('/');
    if u.ends_with("/embeddings") {
        u.to_string()
    } else if u.ends_with("/v1") {
        format!("{u}/embeddings")
    } else {
        format!("{u}/v1/embeddings")
    }
}

/// Checks a provider address: http or https, a host, no credentials in it.
pub fn check_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url.trim())
        .map_err(|_| format!("the embeddings url {url:?} does not parse"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("the embeddings url must use http or https".into());
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("the embeddings url has no host".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "put no credentials in the embeddings url; store the API key as the secret {EMBEDDINGS_SECRET}"
        ));
    }
    if url.len() > 2000 {
        return Err("the embeddings url is longer than 2000 characters".into());
    }
    Ok(())
}

/// The host of a URL, for error messages.
fn host_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "the embeddings provider".into())
}

fn retry_after(h: &reqwest::header::HeaderMap) -> Option<Duration> {
    h.get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(Duration::from_secs_f64)
}

/// A client of an OpenAI-compatible embeddings endpoint.
pub struct HttpEmbedder {
    http: reqwest::Client,
    endpoint: String,
    model: String,
    api_key: Option<String>,
    opts: EmbeddingOptions,
}

impl HttpEmbedder {
    /// A client for `url` and `model`. With `guard`, the host must resolve to public addresses
    /// only, and requests go to those addresses.
    pub async fn new(
        url: &str,
        model: &str,
        api_key: Option<String>,
        guard: bool,
        opts: EmbeddingOptions,
    ) -> Result<Self, String> {
        let endpoint = endpoint(url);
        let http = crate::ssrf::client_for(&endpoint, guard, opts.timeout).await?;
        Ok(Self {
            http,
            endpoint,
            model: model.to_string(),
            api_key,
            opts,
        })
    }

    async fn post(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        let host = host_of(&self.endpoint);
        let body = json!({"model": self.model, "input": texts});
        let mut attempt = 0;
        loop {
            attempt += 1;
            let mut req = self
                .http
                .post(&self.endpoint)
                .header(reqwest::header::ACCEPT, "application/json")
                .header(
                    reqwest::header::USER_AGENT,
                    concat!("vigily/", env!("CARGO_PKG_VERSION")),
                )
                .json(&body);
            if let Some(k) = &self.api_key {
                req = req.bearer_auth(k);
            }
            let (error, retry, wait) = match req.send().await {
                Ok(r) if r.status().is_success() => {
                    let bytes = read_capped(r).await.map_err(|e| format!("{host}: {e}"))?;
                    return parse(&bytes, texts.len()).map_err(|e| format!("{host}: {e}"));
                }
                Ok(r) => {
                    let status = r.status();
                    let wait = retry_after(r.headers());
                    let error = match status.as_u16() {
                        401 | 403 => format!(
                            "{host} answered {status}: check the API key (the secret \
                             {EMBEDDINGS_SECRET})"
                        ),
                        404 => format!(
                            "{host} answered {status}: check the url; vigily posts to {}",
                            reqwest::Url::parse(&self.endpoint)
                                .map(|u| u.path().to_string())
                                .unwrap_or_default()
                        ),
                        _ => {
                            // The provider's own message, short; never the request.
                            let text = r.text().await.unwrap_or_default();
                            let message = serde_json::from_str::<Value>(&text)
                                .ok()
                                .and_then(|v| {
                                    v.pointer("/error/message")
                                        .or_else(|| v.get("error"))
                                        .or_else(|| v.get("message"))
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                })
                                .unwrap_or_default();
                            let message: String = message.trim().chars().take(160).collect();
                            if message.is_empty() {
                                format!("{host} answered {status}")
                            } else {
                                format!("{host} answered {status}: {message}")
                            }
                        }
                    };
                    let retry = status.is_server_error()
                        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                        || status == reqwest::StatusCode::REQUEST_TIMEOUT;
                    (error, retry, wait)
                }
                Err(e) => {
                    let what = if e.is_timeout() {
                        format!("no answer within {} s", self.opts.timeout.as_secs())
                    } else if e.is_connect() {
                        "could not connect".to_string()
                    } else {
                        e.without_url().to_string()
                    };
                    (format!("{host}: {what}"), true, None)
                }
            };
            if !retry || attempt >= self.opts.attempts {
                return Err(if attempt > 1 {
                    format!("{error} (after {attempt} attempts)")
                } else {
                    error
                });
            }
            let backoff = self
                .opts
                .base_delay
                .saturating_mul(1 << (attempt - 1).min(16))
                .min(self.opts.max_delay);
            let wait = match wait {
                Some(w) if w > self.opts.max_retry_after => {
                    return Err(format!(
                        "{error}; it asks to retry after {} s, longer than vigily waits",
                        w.as_secs()
                    ))
                }
                Some(w) => w,
                None => backoff,
            };
            tokio::time::sleep(wait).await;
        }
    }
}

async fn read_capped(mut r: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(|e| e.without_url().to_string())? {
        if out.len() + chunk.len() > MAX_BODY {
            return Err(format!("the answer is larger than {} MB", MAX_BODY >> 20));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// The vectors of an embeddings answer, in input order.
fn parse(bytes: &[u8], n: usize) -> Result<Vec<Vec<f32>>, String> {
    let v: Value = serde_json::from_slice(bytes)
        .map_err(|e| format!("answered JSON vigily does not read: {e}"))?;
    let data = v
        .get("data")
        .and_then(Value::as_array)
        .ok_or("the answer has no data list")?;
    if data.len() != n {
        return Err(format!("asked for {n} vectors, got {}", data.len()));
    }
    let mut out: Vec<Option<Vec<f32>>> = vec![None; n];
    for (pos, d) in data.iter().enumerate() {
        let i = d
            .get("index")
            .and_then(Value::as_u64)
            .map_or(pos, |i| i as usize);
        let e = d
            .get("embedding")
            .and_then(Value::as_array)
            .ok_or("an entry has no embedding list (ask for float vectors)")?;
        let vector: Option<Vec<f32>> = e.iter().map(|x| x.as_f64().map(|x| x as f32)).collect();
        let slot = out.get_mut(i).ok_or("an entry's index is out of range")?;
        *slot = Some(vector.ok_or("an embedding holds something other than numbers")?);
    }
    out.into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| "an index is given twice".to_string())
}

#[async_trait]
impl Embedder for HttpEmbedder {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(self.opts.batch.max(1)) {
            out.extend(self.post(batch).await?);
        }
        Ok(out)
    }
}

/// Whether requests of this engine pass the SSRF guard.
fn guard(state: &AppState) -> bool {
    state.auth.mode().name() == "server" && !state.config.allow_private_networks()
}

/// The model the settings name, with the digest that keys its vectors.
pub fn model_of(e: &EmbeddingSettings) -> Option<Model> {
    if !e.enabled() {
        return None;
    }
    let (url, name) = (e.url.as_deref()?, e.model.as_deref()?);
    Some(Model {
        name: name.trim().to_string(),
        digest: semantic::model_digest(url, name),
        thresholds: e.thresholds,
    })
}

/// A client for the configured provider, with its stored key.
pub async fn embedder(state: &AppState, e: &EmbeddingSettings) -> Result<HttpEmbedder, String> {
    let key = state
        .secrets
        .reveal(&*state.records, EMBEDDINGS_SECRET)
        .await
        .map_err(|e| e.to_string())?;
    HttpEmbedder::new(
        e.url.as_deref().unwrap_or_default(),
        e.model.as_deref().unwrap_or_default(),
        key,
        guard(state),
        state.embedding_options.clone(),
    )
    .await
}

/// Whether a verdict's semantic check still holds under the settings: the same model, the same
/// source of thresholds, and a level.
fn current(d: &PromptDrift, m: &Model) -> bool {
    prompt_drift::semantic_of(d).is_some_and(|s| {
        s.model_digest == m.digest
            && s.level.is_some()
            && match m.thresholds {
                Some(t) => {
                    s.thresholds == Some(t) && s.thresholds_from.as_deref() == Some("settings")
                }
                None => s.thresholds_from.as_deref() != Some("settings"),
            }
    })
}

/// The verdict with its semantic check brought up to date: added when the check runs for this
/// prompt, removed when it does not. A verdict that changed is stored. A provider that fails
/// leaves the verdict without a semantic check and logs why; a push never fails for it.
pub async fn apply(
    state: &AppState,
    d: PromptDrift,
    a: &PromptVersion,
    b: &PromptVersion,
    eff: &EffectiveSettings,
    settings: &EmbeddingSettings,
) -> PromptDrift {
    let model = model_of(settings).filter(|_| eff.semantic);
    let Some(model) = model else {
        if prompt_drift::semantic_of(&d).is_none() {
            return d;
        }
        return store(state, prompt_drift::with_semantic(d, None)).await;
    };
    if current(&d, &model) {
        return d;
    }
    let result = match embedder(state, settings).await {
        Ok(e) => semantic::check(&*state.records, &e, &model, a, b)
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e),
    };
    match result {
        Ok(c) => {
            if let Err(e) =
                semantic::prune(&*state.records, state.config.prompts.embedding_cache).await
            {
                tracing::warn!(error = %e, "could not prune the embedding cache");
            }
            store(state, prompt_drift::with_semantic(d, Some(c))).await
        }
        Err(e) => {
            tracing::warn!(prompt = %b.name, from = a.version, to = b.version, error = %e,
                "semantic prompt check failed");
            if prompt_drift::semantic_of(&d).is_some() {
                store(state, prompt_drift::with_semantic(d, None)).await
            } else {
                d
            }
        }
    }
}

async fn store(state: &AppState, d: PromptDrift) -> PromptDrift {
    if let Err(e) = prompt_drift::store(&*state.records, &d).await {
        tracing::warn!(prompt = %d.name, error = %e, "could not store a prompt drift verdict");
    }
    d
}

// ---------------------------------------------------------------------------------------------
// Routes

pub fn routes() -> Scoped {
    Scoped::default()
        .read(Router::new().route("/prompts/settings/embeddings", get(status)))
        .admin(Router::new().route("/prompts/settings/embeddings/calibrate", post(calibrate)))
}

async fn status(State(s): State<Arc<AppState>>) -> Result<Json<EmbeddingsStatus>, ApiError> {
    let e = prompt_drift::settings(&*s.records).await?.embeddings;
    let model = model_of(&e);
    let calibration = match &model {
        Some(m) => semantic::calibration(&*s.records, &m.digest).await?,
        None => None,
    };
    let (thresholds, from) = match (
        e.thresholds,
        calibration.as_ref().and_then(|c| c.thresholds),
    ) {
        (Some(t), _) => (Some(t), Some("settings".to_string())),
        (None, Some(t)) => (Some(t), Some("calibration".to_string())),
        _ => (None, None),
    };
    Ok(Json(EmbeddingsStatus {
        provider: e.provider,
        enabled: e.enabled(),
        url: e.url.clone(),
        model: e.model.clone(),
        model_digest: model.map(|m| m.digest),
        api_key: s.secrets.state(&*s.records, EMBEDDINGS_SECRET).await?,
        calibration,
        thresholds,
        thresholds_from: from,
        cached_vectors: semantic::cached_vectors(&*s.records).await?,
        cache_limit: s.config.prompts.embedding_cache,
    }))
}

async fn calibrate(
    State(s): State<Arc<AppState>>,
    Extension(ctx): Extension<AuthContext>,
) -> Result<Json<SemanticCalibration>, ApiError> {
    let e = prompt_drift::settings(&*s.records).await?.embeddings;
    let Some(model) = model_of(&e) else {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "no embeddings provider is configured: set embeddings.provider, url and model in \
             the prompt settings first",
        ));
    };
    let client = embedder(&s, &e)
        .await
        .map_err(|m| ApiError::new(StatusCode::BAD_GATEWAY, m))?;
    let c = semantic::calibrate(&*s.records, &client, &model.name, &model.digest)
        .await
        .map_err(|e| match e {
            SemanticError::Provider(m) => ApiError::new(StatusCode::BAD_GATEWAY, m),
            SemanticError::Core(e) => e.into(),
        })?;
    crate::audit::record(
        &*s.records,
        &ctx.principal,
        "prompts.embeddings.calibrated",
        &model.name,
    )
    .await;
    Ok(Json(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_follow_the_openai_layout() {
        assert_eq!(
            endpoint("https://api.example.com"),
            "https://api.example.com/v1/embeddings"
        );
        assert_eq!(
            endpoint("https://api.example.com/v1/"),
            "https://api.example.com/v1/embeddings"
        );
        assert_eq!(
            endpoint("http://127.0.0.1:8080/v1/embeddings"),
            "http://127.0.0.1:8080/v1/embeddings"
        );
    }

    #[test]
    fn urls_need_http_and_no_credentials() {
        assert!(check_url("https://api.example.com").is_ok());
        assert!(check_url("ftp://api.example.com").is_err());
        assert!(check_url("https://user:pass@api.example.com").is_err());
        assert!(check_url("not a url").is_err());
    }

    #[test]
    fn answers_are_read_by_index() {
        let body = br#"{"data": [{"index": 1, "embedding": [0.0, 1.0]},
                                  {"index": 0, "embedding": [1.0, 0.0]}]}"#;
        assert_eq!(
            parse(body, 2).unwrap(),
            vec![vec![1.0, 0.0], vec![0.0, 1.0]]
        );
        assert!(parse(body, 3).is_err());
        assert!(parse(br#"{"data": [{"index": 0, "embedding": "AAAA"}]}"#, 1).is_err());
        assert!(parse(
            br#"{"data": [{"index": 0, "embedding": [1]}, {"index": 0, "embedding": [1]}]}"#,
            2
        )
        .is_err());
    }
}
