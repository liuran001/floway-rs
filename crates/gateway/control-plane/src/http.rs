//! What every route shares: the state behind them, what they answer and how
//! they read a request. The checks of a body and a query are those of
//! `zValidator` and of the validator of Hono below it.
//!
//! <https://github.com/honojs/hono/blob/main/src/validator/validator.ts>

use std::collections::HashMap;
use std::ops::Deref;
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use axum::body::to_bytes;
use axum::extract::{FromRef, FromRequest, FromRequestParts, Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use floway_gateway_catalog::{GatewayModelCandidate, ModelsRefresher, TrialKind};
use floway_gateway_dial::DialEnvironment;
use floway_gateway_dump::Dumps;
use floway_gateway_repo::users::User;
use floway_gateway_repo::{Ctx, Repo};
use floway_gateway_runtime::{Auth, Caller, InternalError, header_text};
use floway_http::{BoxFuture, Fetcher};
use floway_json::string::trim;
use floway_json::to_number;
use floway_platform::Env;
use floway_schema::Schema;
use floway_upstream_control_plane::UpstreamControlPlanes;
use regress::Regex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use url::Url;

use crate::leaderboard::LeaderboardUsage;

/// Asks an upstream for a model, on behalf of a user, and says how it did.
pub type TryModel =
    dyn Fn(Arc<User>, TrialKind, GatewayModelCandidate) -> BoxFuture<'static, anyhow::Result<Value>> + Send + Sync;

/// What the routes work with.
pub struct Services {
    pub repo: Repo,
    pub auth: Auth,
    /// Read at each request, as the TypeScript server does.
    pub env: Env,
    pub dumps: Dumps,
    pub dial: DialEnvironment,
    /// Lists the models of upstreams, with what the vendors do at runtime.
    pub models: ModelsRefresher,
    pub try_model: Box<TryModel>,
    /// What the vendors add to the control plane.
    pub vendor_control_planes: UpstreamControlPlanes,
    /// `fetch`.
    pub external: Arc<dyn Fetcher>,
    /// `RUNTIME_LOCATION`, in upper case.
    pub runtime_location: String,
    /// When the process came up.
    pub started: Instant,
    pub leaderboard: LeaderboardUsage,
}

#[derive(Clone)]
pub struct ControlPlane(pub Arc<Services>);

impl Deref for ControlPlane {
    type Target = Services;

    fn deref(&self) -> &Services {
        &self.0
    }
}

impl FromRef<ControlPlane> for Auth {
    fn from_ref(control_plane: &ControlPlane) -> Self {
        control_plane.auth.clone()
    }
}

impl ControlPlane {
    /// Runs `f` against the database.
    pub async fn call<T, F>(&self, f: F) -> Result<T, Fault>
    where
        T: Send + 'static,
        F: FnOnce(Ctx<'_>) -> Result<T, Fault> + Send + 'static,
    {
        self.repo.call(move |repo| Ok(f(repo))).await?
    }

    /// Runs `f`, which computes for long between its statements, aside.
    pub async fn blocking<T, F>(&self, f: F) -> Result<T, Fault>
    where
        T: Send + 'static,
        F: FnOnce(&Statements<'_>) -> Result<T, Fault> + Send + 'static,
    {
        self.repo.blocking(move |repo| Ok(f(&Statements(repo)))).await?
    }
}

/// The database of work that runs aside.
pub struct Statements<'r>(pub &'r Repo);

impl Statements<'_> {
    pub fn call<T>(&self, f: impl FnOnce(Ctx<'_>) -> Result<T, Fault>) -> Result<T, Fault> {
        self.0.call_blocking(|repo| Ok(f(repo)))?
    }
}

/// Why a route does not do what it was asked to.
#[derive(Debug)]
pub enum Fault {
    /// The caller's: a status and a JSON body.
    Refused(StatusCode, Value),
    Internal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for Fault {
    fn from(error: E) -> Self {
        Self::Internal(error.into())
    }
}

impl IntoResponse for Fault {
    fn into_response(self) -> Response {
        match self {
            Self::Refused(status, body) => (status, axum::Json(body)).into_response(),
            Self::Internal(error) => InternalError(error).into_response(),
        }
    }
}

/// Runs `f` so that everything it writes is stored, or nothing if it fails.
pub fn atomically<T>(repo: Ctx<'_>, f: impl FnOnce() -> Result<T, Fault>) -> Result<T, Fault> {
    let mut refused = None;
    let outcome = repo.atomic(|| {
        f().map_err(|fault| match fault {
            Fault::Internal(error) => error,
            fault => {
                refused = Some(fault);
                anyhow::anyhow!("refused")
            }
        })
    });
    outcome.map_err(|error| refused.unwrap_or(Fault::Internal(error)))
}

/// `c.json({ error }, status)`.
pub fn refused(status: StatusCode, error: impl Into<String>) -> Fault {
    Fault::Refused(status, json!({ "error": error.into() }))
}

pub fn bad_request(error: impl Into<String>) -> Fault {
    refused(StatusCode::BAD_REQUEST, error)
}

pub fn forbidden(error: impl Into<String>) -> Fault {
    refused(StatusCode::FORBIDDEN, error)
}

pub fn not_found(error: impl Into<String>) -> Fault {
    refused(StatusCode::NOT_FOUND, error)
}

pub type Answer = Result<Response, Fault>;

/// `c.json(value, status)`.
pub fn answer(status: StatusCode, value: &impl Serialize) -> Answer {
    let body = serde_json::to_vec(value)?;
    let headers = [(CONTENT_TYPE, HeaderValue::from_static("application/json"))];
    Ok((status, headers, body).into_response())
}

pub fn ok(value: &impl Serialize) -> Answer {
    answer(StatusCode::OK, value)
}

pub fn created(value: &impl Serialize) -> Answer {
    answer(StatusCode::CREATED, value)
}

/// `c.json({ ok: true })`.
pub fn done() -> Answer {
    ok(&json!({ "ok": true }))
}

/// Tells a field that is null (`Some(None)`) from one that is not there
/// (`None`, by `#[serde(default)]`).
pub fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    <Option<T> as serde::Deserialize>::deserialize(deserializer).map(Some)
}

/// A body or a query that a schema checks before the handler sees it.
pub trait Checked: DeserializeOwned {
    fn schema() -> &'static Schema;
}

/// Declares the schema of a type.
macro_rules! checked {
    ($($type:ty: $schema:expr),+ $(,)?) => {$(
        impl $crate::http::Checked for $type {
            fn schema() -> &'static floway_schema::Schema {
                static SCHEMA: std::sync::LazyLock<floway_schema::Schema> = std::sync::LazyLock::new(|| $schema);
                &SCHEMA
            }
        }
    )+};
}
pub(crate) use checked;

fn check<T: Checked>(value: Value) -> Result<T, Fault> {
    let value = T::schema()
        .parse(Some(value))
        .map_err(|issue| bad_request(issue.message))?;
    Ok(serde_json::from_value(value.unwrap_or_default())?)
}

/// `zValidator('json', …)`.
pub struct Body<T>(pub T);

/// The JSON of a request, an empty object if it says to hold something else.
pub async fn json_body(request: Request) -> Result<Value, Fault> {
    static QUOTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""(?:[^"\\]|\\.)*""#).expect("a constant expression"));
    static JSON: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^application\/([\w.-]+\+)?json$").expect("a constant expression"));
    let content_type = header_text(request.headers(), CONTENT_TYPE.as_str()).unwrap_or_default();
    if QUOTED.replace_all(&content_type, "").contains(',') {
        return Err(bad_request("Invalid Content-Type"));
    }
    let media_type = content_type.split(';').next().unwrap_or_default();
    if JSON.find(&trim(media_type).to_lowercase()).is_none() {
        return Ok(json!({}));
    }
    let bytes = to_bytes(request.into_body(), usize::MAX).await?;
    let text = String::from_utf8_lossy(bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(&bytes));
    floway_json::parse_as_js(&text).map_err(|_| bad_request("Malformed JSON in request body"))
}

impl<T: Checked, S: Send + Sync> FromRequest<S> for Body<T> {
    type Rejection = Fault;

    async fn from_request(request: Request, _: &S) -> Result<Self, Fault> {
        check(json_body(request).await?).map(Self)
    }
}

/// `zValidator('query', …)`.
pub struct Query<T>(pub T);

/// A parameter given once is a text, one given several times a list.
fn query_values(uri: &Uri) -> Value {
    let mut values = serde_json::Map::new();
    for (name, value) in url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
        match values.get_mut(&*name) {
            None => {
                values.insert(name.into_owned(), Value::from(value));
            }
            Some(Value::Array(given)) => given.push(Value::from(value)),
            Some(given) => *given = json!([given, value]),
        }
    }
    Value::Object(values)
}

impl<T: Checked, S: Send + Sync> FromRequestParts<S> for Query<T> {
    type Rejection = Fault;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Fault> {
        check(query_values(&parts.uri)).map(Self)
    }
}

/// `c.req.param`: the parameters of a path by their names.
pub struct Params(HashMap<String, String>);

impl Params {
    pub fn get(&self, name: &str) -> &str {
        self.0.get(name).map_or("", String::as_str)
    }

    /// `Number(raw)` when that is a positive integer.
    pub fn id(&self, name: &str) -> Option<i64> {
        let id = to_number(self.get(name));
        (id.fract() == 0.0 && id >= 1.0).then_some(id as i64)
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Params {
    type Rejection = Fault;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Fault> {
        let params = axum::extract::Path::<HashMap<String, String>>::from_request_parts(parts, state).await;
        Ok(Self(params.map(|params| params.0).unwrap_or_default()))
    }
}

/// The headers of a request, and where it went.
pub struct Asked(HeaderMap);

impl<S: Send + Sync> FromRequestParts<S> for Asked {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(parts.headers.clone()))
    }
}

impl Asked {
    pub fn header(&self, name: &str) -> Option<String> {
        header_text(&self.0, name)
    }

    /// `new URL(c.req.url)` without what follows the host.
    pub fn site(&self) -> anyhow::Result<Url> {
        let host = self.header("host").unwrap_or_else(|| "localhost".to_owned());
        Ok(Url::parse(&format!("http://{host}/"))?)
    }
}

/// `adminOnlyMiddleware`.
pub async fn admin_only(caller: Caller, request: Request, next: Next) -> Response {
    if caller.user.is_admin {
        next.run(request).await
    } else {
        refused(StatusCode::FORBIDDEN, "Admin privileges required").into_response()
    }
}

pub type Service = State<ControlPlane>;
