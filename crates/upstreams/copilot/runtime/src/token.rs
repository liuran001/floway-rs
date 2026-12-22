//! Copilot's own tokens, which last some minutes and which GitHub gives for the
//! token of an account. Port of the token half of
//! `upstreams/copilot/runtime/src/auth.ts`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Error, Result};
use floway_http::{DialStage, Fetcher, HttpError, HttpHeaders};
use floway_json::string::trim;
use floway_json::{parse_as_js, read_finite};
use floway_protocols::common::BufferedHttpBody;
use floway_upstream_runtime::body::{body_snippet, parse_buffered_body};
use floway_upstream_runtime::oauth::{OAuthFlights, find_error};
use floway_upstream_runtime::services::UpstreamRuntimeRepo;
use floway_upstream_runtime::{OperationError, ResponseHead};
use parking_lot::Mutex;
use serde_json::Value;

use crate::github::internal_request;
use crate::state::{CopilotState, CopilotToken};

const MAX_RETRIES: u32 = 3;
const FIRST_RETRY: Duration = Duration::from_secs(1);
/// How long a token is used without a look at what is stored.
const CACHED_FOR_MS: i64 = 60_000;

/// `CopilotTokenFetchError`: GitHub gave no token.
#[derive(Debug, Clone, thiserror::Error)]
#[error("Copilot token fetch failed: {} {}", .head.status, body_snippet(.body))]
pub struct TokenRefusedError {
    pub head: ResponseHead,
    pub body: BufferedHttpBody,
}

/// `CopilotTokenResponseError`: a token without what belongs to it.
#[derive(Debug, thiserror::Error)]
#[error("Copilot token exchange {problem}")]
struct TokenResponseError {
    problem: &'static str,
    #[source]
    source: Option<Error>,
}

/// `CopilotAuth`: for what upstream a token is.
#[derive(Clone)]
pub struct Seat {
    pub upstream_id: String,
    /// Of the configuration, so that no token outlasts a change of it.
    pub version: i64,
    pub github_host: String,
    pub github_token: String,
    pub repo: Arc<dyn UpstreamRuntimeRepo>,
    /// Outside of any request's record, as tokens are secrets.
    pub fetcher: Arc<dyn Fetcher>,
}

#[derive(Clone)]
pub struct Acquired {
    pub token: CopilotToken,
    pub is_fresh: bool,
}

struct Cached {
    version: i64,
    token: CopilotToken,
    at: i64,
}

/// The tokens that requests use, each of which is exchanged for once.
#[derive(Default)]
pub struct CopilotTokens {
    cached: Mutex<HashMap<String, Cached>>,
    flights: Arc<OAuthFlights<Acquired>>,
}

fn is_valid(token: &CopilotToken, now: i64) -> bool {
    !token.token.is_empty() && token.expires_at > (now.div_euclid(1000) + 60) as f64
}

impl CopilotTokens {
    /// `acquireCopilotToken`: the one at hand, the stored one, which another
    /// process may have got, or a new one.
    pub async fn acquire(self: &Arc<Self>, seat: Seat) -> Result<Acquired> {
        let now = seat.repo.now_ms();
        let cached = self.cached.lock().get(&seat.upstream_id).and_then(|cached| {
            let is_current = cached.version == seat.version && now - cached.at < CACHED_FOR_MS;
            (is_current && is_valid(&cached.token, now)).then(|| cached.token.clone())
        });
        if let Some(token) = cached {
            return Ok(Acquired { token, is_fresh: false });
        }
        let key = serde_json::json!([seat.upstream_id, seat.version]).to_string();
        let tokens = self.clone();
        self.flights.run(key, async move { tokens.resolve(&seat).await }).await
    }

    async fn resolve(&self, seat: &Seat) -> Result<Acquired> {
        let id = &seat.upstream_id;
        let stored = seat.repo.get_by_id(id).await?;
        let stored = stored.with_context(|| format!("Copilot upstream {id} disappeared mid-token-refresh"))?;
        let (record, version) = stored;
        if version == seat.version {
            let token = CopilotState::read(&record.state)?.token();
            if let Some(token) = token.filter(|token| is_valid(token, seat.repo.now_ms())) {
                self.cache(seat, &token);
                return Ok(Acquired { token, is_fresh: false });
            }
        }
        let token = seat.exchange_with_retries().await?;
        self.cache(seat, &token);
        seat.keep(token.to_value()).await;
        Ok(Acquired { token, is_fresh: true })
    }

    fn cache(&self, seat: &Seat, token: &CopilotToken) {
        let cached = Cached {
            version: seat.version,
            token: token.clone(),
            at: seat.repo.now_ms(),
        };
        self.cached.lock().insert(seat.upstream_id.clone(), cached);
    }

    /// `invalidateCopilotToken`: forgets a token that Copilot refused, but not
    /// one that has come in its place since.
    pub async fn invalidate(&self, upstream_id: &str, refused: &str, repo: &dyn UpstreamRuntimeRepo) -> Result<()> {
        self.cached
            .lock()
            .retain(|id, cached| id != upstream_id || cached.token.token != refused);
        let refused = refused.to_owned();
        let forget = move |current: Value, _| {
            let state = CopilotState::read(&current)?;
            let is_kept = state.token().is_some_and(|token| token.token == refused);
            Ok(if is_kept {
                state.with("copilotToken", Value::Null)
            } else {
                current
            })
        };
        repo.save_state(upstream_id, Box::new(forget)).await
    }
}

/// What a request is told that got no token: what GitHub answered, or that it
/// was not reached, which lets other upstreams be tried.
pub fn operation_error(error: Error) -> OperationError {
    match find_error::<TokenRefusedError>(&error) {
        Some(refused) => OperationError::Raw {
            head: refused.head.clone(),
            body: refused.body.clone(),
        },
        None => OperationError::from_token_failure(error),
    }
}

/// Whether to ask again: only when GitHub itself failed or was not reached.
fn is_transient(error: &Error) -> bool {
    if let Some(refused) = find_error::<TokenRefusedError>(error) {
        return refused.head.status >= 500;
    }
    let is_misconfigured = matches!(
        find_error::<HttpError>(error),
        Some(HttpError::Dial {
            stage: DialStage::Config,
            ..
        })
    );
    !is_misconfigured && find_error::<TokenResponseError>(error).is_none()
}

impl Seat {
    /// `retryCopilotTokenFetch`.
    async fn exchange_with_retries(&self) -> Result<CopilotToken> {
        for retry in 1..=MAX_RETRIES {
            match self.exchange().await {
                Err(error) if is_transient(&error) => {
                    let delay = FIRST_RETRY * (1 << (retry - 1));
                    tracing::warn!("Retry {retry}/{MAX_RETRIES} after {}ms: {error:#}", delay.as_millis());
                    tokio::time::sleep(delay).await;
                }
                outcome => return outcome,
            }
        }
        self.exchange().await
    }

    /// `exchangeCopilotToken`. GitHub takes no `POST` here.
    pub async fn exchange(&self) -> Result<CopilotToken> {
        let request = internal_request(&self.github_host, "v2/token", &self.github_token);
        let response = self.fetcher.fetch(request).await?;
        let status = response.status;
        if !(200..300).contains(&status) {
            let headers = HttpHeaders::from_response(&response.headers);
            let body = parse_buffered_body(response.body.collect().await?, headers.get("content-type"));
            let head = ResponseHead { status, headers };
            return Err(TokenRefusedError { head, body }.into());
        }
        let malformed = |problem, source: Option<Error>| TokenResponseError { problem, source };
        let body = match response.body.text().await {
            Ok(body) => parse_as_js(&body).map_err(Error::from),
            Err(error) => Err(error.into()),
        };
        let told = body.map_err(|error| malformed("returned invalid JSON", Some(error)))?;
        let told = told.as_object();
        let told = told.ok_or_else(|| malformed("response must be a JSON object", None))?;
        fn text(value: Option<&Value>) -> Option<String> {
            let text = value?.as_str().filter(|text| !trim(text).is_empty())?;
            Some(text.to_owned())
        }
        let token = text(told.get("token"));
        let expires_at = told.get("expires_at").and_then(read_finite);
        let base_url = text(told.get("endpoints").and_then(|endpoints| endpoints.get("api")));
        Ok(CopilotToken {
            token: token.ok_or_else(|| malformed("response missing token", None))?,
            expires_at: expires_at.ok_or_else(|| malformed("response missing finite expires_at", None))?,
            base_url: base_url.ok_or_else(|| malformed("response missing endpoints.api", None))?,
        })
    }

    /// `persistMintedTokenBestEffort`: a token that is not kept costs another
    /// exchange later, which is no reason to fail the request.
    async fn keep(&self, token: Value) {
        let version = self.version;
        let keep = move |current: Value, stored: i64| {
            if stored != version {
                return Ok(current);
            }
            Ok(CopilotState::read(&current)?.with("copilotToken", token.clone()))
        };
        if let Err(error) = self.repo.save_state(&self.upstream_id, Box::new(keep)).await {
            tracing::warn!("Failed to persist Copilot token for {}: {error:#}", self.upstream_id);
        }
    }
}
