//! Who is calling. Port of `gateway/runtime/src/middleware/auth.ts` on the
//! Node runtime.
//!
//! The TypeScript middleware stamps optional slots on the request and typed
//! accessors throw when a slot is empty. Here a [`Caller`] always has its user,
//! and what only an API key brings is part of [`Credential::ApiKey`].

use std::sync::Arc;

use anyhow::{Context as _, anyhow};
use axum::Json;
use axum::extract::{FromRequestParts, Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use floway_gateway_contracts::client_settings::ResolvedClientSettings;
use floway_gateway_repo::api_keys::ApiKey;
use floway_gateway_repo::key_limits::upstreams_of_key;
use floway_gateway_repo::users::{SEED_ADMIN_USER_ID, User};
use floway_gateway_repo::{Ctx, Repo};
use floway_json::string::{is_js_whitespace, trim};
use floway_platform::timing_safe_equal;
use http::request::Parts;
use http::{HeaderMap, Method, StatusCode, Uri};
use serde::Serialize;
use serde_json::json;

use crate::headers::header_text;
use crate::internal_error::InternalError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthMethod {
    Session,
    AdminKey,
    ApiKey,
}

/// A request made with an API key: the key, its user, and the client settings
/// in effect for both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiKeyCaller {
    pub user: Arc<User>,
    /// Its `upstream_ids` are those of single upstreams, as
    /// [`upstreams_of_key`] has them, not what the key states.
    pub api_key: Arc<ApiKey>,
    pub client_settings: Arc<ResolvedClientSettings>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    /// A dashboard session, by its token.
    Session(String),
    AdminKey,
    ApiKey {
        api_key: Arc<ApiKey>,
        client_settings: Arc<ResolvedClientSettings>,
    },
}

/// The authenticated subject of a control-plane request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub user: Arc<User>,
    pub credential: Credential,
}

impl Caller {
    pub fn method(&self) -> AuthMethod {
        match self.credential {
            Credential::Session(_) => AuthMethod::Session,
            Credential::AdminKey => AuthMethod::AdminKey,
            Credential::ApiKey { .. } => AuthMethod::ApiKey,
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        match &self.credential {
            Credential::Session(id) => Some(id),
            _ => None,
        }
    }

    pub fn api_key(&self) -> Option<&ApiKey> {
        match &self.credential {
            Credential::ApiKey { api_key, .. } => Some(api_key),
            _ => None,
        }
    }

    /// The upstreams the API key narrows its user's Model.Use grants to, in
    /// priority order. `None` leaves every upstream to the access rules, as it
    /// always is for a session or the admin key.
    pub fn upstream_ids(&self) -> Option<&[String]> {
        self.api_key()?.upstream_ids.as_deref()
    }
}

impl From<ApiKeyCaller> for Caller {
    fn from(caller: ApiKeyCaller) -> Self {
        Self {
            user: caller.user,
            credential: Credential::ApiKey {
                api_key: caller.api_key,
                client_settings: caller.client_settings,
            },
        }
    }
}

/// The caller of a route behind [`control_plane_auth`].
impl<S: Sync> FromRequestParts<S> for Caller {
    type Rejection = InternalError;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, InternalError> {
        parts
            .extensions
            .get::<Self>()
            .cloned()
            .ok_or_else(|| InternalError(anyhow!("no authenticated user on this request")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthFailureReason {
    MissingCredentials,
    SessionNotAllowed,
    AdminKeyNotAllowed,
    AdminKeyLoginOnly,
    InvalidApiKey,
    ApiKeyDisabled,
    UserDisabled,
}

impl AuthFailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingCredentials => "missing_credentials",
            Self::SessionNotAllowed => "session_not_allowed",
            Self::AdminKeyNotAllowed => "admin_key_not_allowed",
            Self::AdminKeyLoginOnly => "admin_key_login_only",
            Self::InvalidApiKey => "invalid_api_key",
            Self::ApiKeyDisabled => "api_key_disabled",
            Self::UserDisabled => "user_disabled",
        }
    }
}

/// Why a request was refused; its status is always 401.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthFailure {
    pub reason: AuthFailureReason,
    pub message: &'static str,
}

impl AuthFailure {
    pub const STATUS: StatusCode = StatusCode::UNAUTHORIZED;

    const fn new(reason: AuthFailureReason, message: &'static str) -> Self {
        Self { reason, message }
    }
}

const INVALID_API_KEY: AuthFailure = AuthFailure::new(AuthFailureReason::InvalidApiKey, "Invalid API key.");

fn present(value: &str) -> Option<String> {
    let trimmed = trim(value);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// `Bearer `, in any case and with any run of white space after it.
fn without_bearer(value: &str) -> &str {
    const SCHEME: &str = "Bearer";
    match value.get(..SCHEME.len()) {
        Some(scheme) if scheme.eq_ignore_ascii_case(SCHEME) => {
            let rest = &value[SCHEME.len()..];
            let key = rest.trim_start_matches(is_js_whitespace);
            if key.len() < rest.len() { key } else { value }
        }
        _ => value,
    }
}

/// The first value a query gives for `name`.
pub fn query_parameter(uri: &Uri, name: &str) -> Option<String> {
    url::form_urlencoded::parse(uri.query()?.as_bytes())
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// The API key a request presents. An empty source counts as absent, so it
/// does not hide a key further down: some clients send an empty `x-api-key`
/// next to a real `Authorization`. Surrounding white space is tolerated.
pub fn presented_api_key(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    let header = |name| header_text(headers, name);
    query_parameter(uri, "key")
        .and_then(|key| present(&key))
        .or_else(|| header("x-api-key").and_then(|key| present(&key)))
        .or_else(|| header("x-goog-api-key").and_then(|key| present(&key)))
        .or_else(|| header("authorization").and_then(|value| present(without_bearer(&value))))
}

/// Browsers cannot attach headers to an `EventSource`, so the one endpoint
/// they stream from also takes the session token in its query.
fn is_dump_stream(method: &Method, path: &str) -> bool {
    method == Method::GET
        && path
            .strip_prefix("/api/dump/keys/")
            .and_then(|rest| rest.strip_suffix("/stream"))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

fn presented_session(headers: &HeaderMap, method: &Method, uri: &Uri) -> Option<String> {
    header_text(headers, "x-floway-session")
        .or_else(|| {
            is_dump_stream(method, uri.path())
                .then(|| query_parameter(uri, "session"))
                .flatten()
        })
        .filter(|token| !token.is_empty())
}

/// Resolves the key a request or a WebSocket message presents. Doing so every
/// time refuses keys that were rotated, deleted or disabled since, and applies
/// the policies and settings now in effect.
pub fn resolve_api_key(repo: Ctx<'_>, raw_key: &str) -> anyhow::Result<Result<ApiKeyCaller, AuthFailure>> {
    let Some(api_key) = repo.api_keys().find_by_raw_key(raw_key)? else {
        return Ok(Err(INVALID_API_KEY));
    };
    let Some(user) = repo.users().get_by_id(api_key.user_id)? else {
        return Ok(Err(INVALID_API_KEY));
    };
    if user.enabled == Some(false) {
        return Ok(Err(AuthFailure::new(
            AuthFailureReason::UserDisabled,
            "User account is disabled.",
        )));
    }
    if !api_key.enabled {
        return Ok(Err(AuthFailure::new(
            AuthFailureReason::ApiKeyDisabled,
            "API key is disabled.",
        )));
    }
    let api_key = ApiKey {
        upstream_ids: upstreams_of_key(repo, &api_key, &user)?,
        ..api_key
    };
    let layers = repo.client_settings().get_effective_layers(user.id, &api_key.id)?;
    Ok(Ok(ApiKeyCaller {
        user: Arc::new(user),
        api_key: Arc::new(api_key),
        client_settings: Arc::new(layers.resolve()),
    }))
}

/// Authenticates requests against the repository and `ADMIN_KEY`.
#[derive(Clone)]
pub struct Auth {
    repo: Repo,
    /// `ADMIN_KEY`; `None` when unset or empty.
    admin_key: Option<Arc<str>>,
    /// `NODE_ENV === 'production'`.
    production: bool,
}

/// What a control-plane credential came to.
enum Session {
    Valid(User),
    Disabled,
    Unknown,
}

impl Auth {
    pub fn new(repo: Repo, admin_key: Option<&str>, production: bool) -> Self {
        Self {
            repo,
            admin_key: admin_key.filter(|key| !key.is_empty()).map(Arc::from),
            production,
        }
    }

    fn is_admin_key(&self, presented: &str) -> bool {
        self.admin_key
            .as_deref()
            .is_some_and(|key| timing_safe_equal(presented.as_bytes(), key.as_bytes()))
    }

    /// `resolveAuthenticatedAdminKey`: the seed admin when `presented` is
    /// `ADMIN_KEY`. Without one, a development instance takes any value; in
    /// production that would leave the instance open to the world.
    pub async fn admin(&self, presented: &str) -> anyhow::Result<Option<User>> {
        let accepted = match &self.admin_key {
            Some(_) => self.is_admin_key(presented),
            None => !self.production,
        };
        if !accepted {
            return Ok(None);
        }
        let user = self
            .repo
            .call(|repo| repo.users().get_by_id(SEED_ADMIN_USER_ID))
            .await?;
        user.context("ADMIN_KEY auth: seed admin (user 1) is missing").map(Some)
    }

    async fn api_key(
        &self,
        headers: &HeaderMap,
        uri: &Uri,
        missing: &'static str,
    ) -> anyhow::Result<Result<ApiKeyCaller, AuthFailure>> {
        let Some(raw_key) = presented_api_key(headers, uri) else {
            return Ok(Err(AuthFailure::new(AuthFailureReason::MissingCredentials, missing)));
        };
        if self.is_admin_key(&raw_key) {
            return Ok(Err(AuthFailure::new(
                AuthFailureReason::AdminKeyLoginOnly,
                "ADMIN_KEY is only valid via the x-floway-admin-key header on control-plane routes or POST /auth/login (leave username blank).",
            )));
        }
        self.resolve(raw_key).await
    }

    /// `resolveAuthenticatedApiKey`.
    pub async fn resolve(&self, raw_key: String) -> anyhow::Result<Result<ApiKeyCaller, AuthFailure>> {
        self.repo.call(move |repo| resolve_api_key(repo, &raw_key)).await
    }

    /// `authenticateDataPlaneRequest`: only an API key will do.
    pub async fn data_plane(
        &self,
        headers: &HeaderMap,
        uri: &Uri,
    ) -> anyhow::Result<Result<ApiKeyCaller, AuthFailure>> {
        if header_text(headers, "x-floway-session").is_some_and(|token| !token.is_empty()) {
            return Ok(Err(AuthFailure::new(
                AuthFailureReason::SessionNotAllowed,
                "Session tokens are only valid on dashboard routes; data-plane requests must use an API key.",
            )));
        }
        if headers.contains_key("x-floway-admin-key") {
            return Ok(Err(AuthFailure::new(
                AuthFailureReason::AdminKeyNotAllowed,
                "x-floway-admin-key is only valid on control-plane routes; data-plane requests must use an API key.",
            )));
        }
        self.api_key(headers, uri, "Missing API key.").await
    }

    async fn session(&self, token: String) -> anyhow::Result<Session> {
        self.repo
            .call(move |repo| {
                let Some(session) = repo.sessions().get_by_id_and_touch(&token)? else {
                    return Ok(Session::Unknown);
                };
                match repo.users().get_by_id(session.user_id)? {
                    Some(user) if user.enabled != Some(false) => Ok(Session::Valid(user)),
                    refused => {
                        repo.sessions().delete_by_id(&token)?;
                        Ok(if refused.is_some() {
                            Session::Disabled
                        } else {
                            Session::Unknown
                        })
                    }
                }
            })
            .await
    }

    /// The caller of a control-plane request, or the message refusing it.
    async fn control_plane(
        &self,
        headers: &HeaderMap,
        method: &Method,
        uri: &Uri,
    ) -> anyhow::Result<Result<Caller, &'static str>> {
        if let Some(token) = presented_session(headers, method, uri) {
            return Ok(match self.session(token.clone()).await? {
                Session::Valid(user) => Ok(Caller {
                    user: Arc::new(user),
                    credential: Credential::Session(token),
                }),
                Session::Disabled => Err("Account is disabled"),
                Session::Unknown => Err("Invalid session"),
            });
        }
        if let Some(presented) = header_text(headers, "x-floway-admin-key") {
            return Ok(match self.admin(&presented).await? {
                Some(user) => Ok(Caller {
                    user: Arc::new(user),
                    credential: Credential::AdminKey,
                }),
                None => Err("Invalid admin key"),
            });
        }
        Ok(self
            .api_key(headers, uri, "Unauthorized")
            .await?
            .map(Caller::from)
            .map_err(|failure| failure.message))
    }
}

/// `controlPlaneAuthMiddleware`: a session, the admin key or an API key.
pub async fn control_plane_auth(
    State(auth): State<Auth>,
    mut request: Request,
    next: Next,
) -> Result<Response, InternalError> {
    let caller = auth
        .control_plane(request.headers(), request.method(), request.uri())
        .await?;
    match caller {
        Ok(caller) => {
            request.extensions_mut().insert(caller);
            Ok(next.run(request).await)
        }
        Err(message) => Ok((AuthFailure::STATUS, Json(json!({ "error": message }))).into_response()),
    }
}
