//! The leases of Agent Setup and the scripts they stand for. Port of
//! `gateway/agent-setup/runtime/src/{routes,token,wire}.ts` and
//! `gateway/control-plane/src/agent-setup.ts`.
//!
//! The dashboard takes a lease and shows a command that fetches a script with
//! the lease's token in its path. A user may hold several, one for each open
//! page, and a page only ever writes to its own.

use axum::extract::{Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, EXPIRES, PRAGMA, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderName, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use floway_gateway_agent_setup::{
    AgentSetupConfiguration, AgentSetupConfigurationUpdate, AgentSetupInsert, AgentSetupLeaseRenewal,
    AgentSetupMutation, AgentSetupRecord, AgentSetupRenewal, AgentSetupTokenCollisionError, OMP_EXTENSION,
    PI_EXTENSION, ScriptAgent, ScriptLanguage, SetupScript, agent_setup_configuration,
};
use floway_gateway_repo::Ctx;
use floway_gateway_runtime::Caller;
use floway_http::decode_uri_component;
use floway_json::encode_base64url;
use floway_schema::{number, object, string};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::http::{Answer, Body, ControlPlane, Fault, Service, answer, bad_request, checked, ok};

const LEASE_MS: i64 = 5 * 60 * 1000;

/// Taken tokens are too unlikely to try more often.
const MAX_ATTEMPTS: usize = 5;

/// 32 random bytes in base64url.
const TOKEN_LENGTH: usize = 43;

// --- scripts ---

/// Nothing below a path that has a credential in it may be kept.
const NOT_KEPT: [(HeaderName, &str); 5] = [
    (CACHE_CONTROL, "no-store"),
    (PRAGMA, "no-cache"),
    (EXPIRES, "0"),
    (REFERRER_POLICY, "no-referrer"),
    (X_CONTENT_TYPE_OPTIONS, "nosniff"),
];

const TEXT: [(HeaderName, &str); 1] = [(CONTENT_TYPE, "text/plain; charset=utf-8")];

/// What is served below a token.
#[derive(Clone, Copy)]
enum Resource {
    Script(ScriptAgent, ScriptLanguage),
    Extension(&'static str),
}

impl Resource {
    fn of(file: &str) -> Option<Self> {
        let (agent, extension) = file.split_once('.')?;
        let agent = match agent {
            "claude" => ScriptAgent::Claude,
            "codex" => ScriptAgent::Codex,
            "omp" => ScriptAgent::Omp,
            "pi" => ScriptAgent::Pi,
            _ => return None,
        };
        match (extension, agent) {
            ("sh", _) => Some(Self::Script(agent, ScriptLanguage::Sh)),
            ("ps1", _) => Some(Self::Script(agent, ScriptLanguage::Ps1)),
            ("js", ScriptAgent::Omp) => Some(Self::Extension(OMP_EXTENSION)),
            ("js", ScriptAgent::Pi) => Some(Self::Extension(PI_EXTENSION)),
            _ => None,
        }
    }
}

/// Where a path below `/api/setup/` leads.
struct SetupPath {
    token: String,
    resource: Option<Resource>,
}

impl SetupPath {
    fn of(path: &str) -> Option<Self> {
        let decoded = |segment: &str| decode_uri_component(segment).unwrap_or_else(|| segment.to_owned());
        let mut segments = path.strip_prefix('/')?.split('/').map(decoded);
        if segments.next()? != "api" || segments.next()? != "setup" {
            return None;
        }
        let token = segments.next()?;
        let file = segments.next();
        let resource = match (file, segments.next()) {
            (Some(file), None) => Resource::of(&file),
            _ => None,
        };
        Some(Self { token, resource })
    }

    /// Whether the path has something like a token in it, and so must not be
    /// logged even if it is mistyped.
    fn is_secret(&self) -> bool {
        let is_of_token = |byte: &u8| byte.is_ascii_alphanumeric() || b"-_".contains(byte);
        let start = self.token.as_bytes().get(..TOKEN_LENGTH);
        start.is_some_and(|start| start.iter().all(is_of_token))
    }
}

/// What a lease in force gives to a script.
struct ServedLease {
    api_key: String,
    api_key_name: String,
    configuration: AgentSetupConfiguration,
}

/// A lease that is unknown, over, or whose user or API key is gone: nobody
/// learns which.
fn served_lease(repo: Ctx<'_>, token: &str) -> anyhow::Result<Option<ServedLease>> {
    let record = repo.agent_setup().find_by_token(token)?;
    let Some(record) = record.filter(|record| record.expires_at > repo.now_ms()) else {
        return Ok(None);
    };
    if repo.users().get_by_id(record.user_id)?.is_none() {
        return Ok(None);
    }
    let configuration = AgentSetupConfiguration::read(&record.configuration_json)?;
    let key = repo.api_keys().get_by_id(&configuration.api_key_id)?;
    let key = key.filter(|key| key.user_id == record.user_id);
    Ok(key.map(|key| ServedLease {
        api_key: key.key,
        api_key_name: key.name,
        configuration,
    }))
}

fn nothing() -> Response {
    (StatusCode::NOT_FOUND, NOT_KEPT, TEXT, ()).into_response()
}

/// Why serving failed, without what the error says: that may name the token
/// or the API key.
struct Undisclosed(&'static str);

async fn serve(
    control_plane: &ControlPlane,
    token: String,
    resource: Resource,
    is_head: bool,
) -> Result<Response, Undisclosed> {
    let wanted = token.clone();
    let lease = control_plane.repo.call(move |repo| served_lease(repo, &wanted)).await;
    let Some(lease) = lease.map_err(|_| Undisclosed("reading the lease"))? else {
        return Ok(nothing());
    };
    // Whoever only asks for the headers gets no script made with the API key.
    let body = match resource {
        _ if is_head => String::new(),
        Resource::Extension(source) => source.to_owned(),
        Resource::Script(agent, language) => {
            let name = if agent == ScriptAgent::Pi { "pi" } else { "omp" };
            let script = SetupScript {
                agent,
                language,
                api_key: &lease.api_key,
                api_key_name: &lease.api_key_name,
                configuration: &lease.configuration,
                extension_path: &format!("/api/setup/{token}/{name}.js"),
            };
            script.render().map_err(|_| Undisclosed("rendering the script"))?
        }
    };
    Ok((NOT_KEPT, TEXT, body).into_response())
}

/// Takes the requests with a token in their path before anything else sees
/// them: the token gives access to the API key, so it must not be logged.
pub async fn agent_setup_scripts(State(control_plane): Service, request: Request, next: Next) -> Response {
    let Some(path) = SetupPath::of(request.uri().path()) else {
        return next.run(request).await;
    };
    let is_secret = path.is_secret();
    let is_head = request.method() == Method::HEAD;
    match path.resource {
        Some(resource) if is_head || request.method() == Method::GET => {
            let served = serve(&control_plane, path.token, resource, is_head).await;
            served.unwrap_or_else(|Undisclosed(what)| {
                tracing::error!("Agent Setup: failed to serve a public setup script: {what} failed");
                let error = axum::Json(json!({ "error": { "type": "internal_error" } }));
                (StatusCode::INTERNAL_SERVER_ERROR, NOT_KEPT, error).into_response()
            })
        }
        _ if is_secret => nothing(),
        _ => next.run(request).await,
    }
}

// --- leases ---

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateBody {
    api_key_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateBody {
    token: String,
    configuration: AgentSetupConfiguration,
    expected_revision: i64,
}

#[derive(Deserialize)]
pub struct HeartbeatBody {
    token: String,
}

checked! {
    CreateBody: object(vec![("apiKeyId", string().min_length(1))]),
    UpdateBody: object(vec![
        ("token", string().min_length(1)),
        ("configuration", agent_setup_configuration()),
        ("expectedRevision", number().int().non_negative()),
    ]),
    HeartbeatBody: object(vec![("token", string().min_length(1))]),
}

/// `leaseProjection`.
fn lease(status: &str, record: &AgentSetupRecord) -> anyhow::Result<Value> {
    let token = &record.token;
    let scripts = ["claude", "codex", "omp", "pi"].map(|agent| {
        let path = |language: &str| format!("/api/setup/{token}/{agent}.{language}");
        (agent.to_owned(), json!({ "sh": path("sh"), "ps1": path("ps1") }))
    });
    Ok(json!({
        "status": status,
        "token": token,
        "configuration": AgentSetupConfiguration::read(&record.configuration_json)?,
        "configurationRevision": record.configuration_revision,
        "expiresAt": record.expires_at,
        "scripts": Map::from_iter(scripts),
    }))
}

fn missing() -> Answer {
    answer(StatusCode::CONFLICT, &json!({ "status": "missing" }))
}

fn key_ids(repo: Ctx<'_>, user_id: i64) -> anyhow::Result<Vec<String>> {
    let keys = repo.api_keys().list_by_user_id(user_id)?;
    Ok(keys.into_iter().map(|key| key.id).collect())
}

fn unavailable_key() -> Fault {
    bad_request("The selected API key is not available on your account.")
}

/// `withFreshToken`.
fn insert(repo: Ctx<'_>, user_id: i64, configuration: &AgentSetupConfiguration) -> anyhow::Result<AgentSetupRecord> {
    let now = repo.now_ms();
    let mut lease = AgentSetupInsert {
        user_id,
        token: String::new(),
        configuration_json: serde_json::to_string(configuration)?,
        now,
        expires_at: now + LEASE_MS,
    };
    let mut attempts = 0;
    loop {
        attempts += 1;
        lease.token = encode_base64url(&repo.random_bytes::<32>());
        match repo.agent_setup().insert_for_user(&lease) {
            Err(error) if error.is::<AgentSetupTokenCollisionError>() && attempts < MAX_ATTEMPTS => {}
            inserted => return inserted,
        }
    }
}

/// Takes a lease, with what was last configured if its API key is still there.
pub async fn create(State(control_plane): Service, caller: Caller, Body(body): Body<CreateBody>) -> Answer {
    let created = control_plane.call(move |repo| {
        let user_id = caller.user.id;
        let key_ids = key_ids(repo, user_id)?;
        if key_ids.is_empty() {
            return Ok(None);
        }
        if !key_ids.contains(&body.api_key_id) {
            return Err(unavailable_key());
        }
        let latest = repo.agent_setup().latest_by_user_id(user_id)?;
        let latest = latest.map(|record| AgentSetupConfiguration::read(&record.configuration_json));
        let configuration = match latest.transpose()? {
            Some(latest) if key_ids.contains(&latest.api_key_id) => AgentSetupConfiguration {
                api_key_id: body.api_key_id,
                ..latest
            },
            _ => AgentSetupConfiguration::new(body.api_key_id),
        };
        Ok(Some(lease("ok", &insert(repo, user_id, &configuration)?)?))
    });
    match created.await? {
        Some(lease) => ok(&lease),
        None => answer(StatusCode::CONFLICT, &json!({ "status": "no-selectable-key" })),
    }
}

/// A page that edited an older revision gets the current one, to start over
/// from.
pub async fn update(State(control_plane): Service, caller: Caller, Body(body): Body<UpdateBody>) -> Answer {
    let updated = control_plane.call(move |repo| {
        let user_id = caller.user.id;
        if !key_ids(repo, user_id)?.contains(&body.configuration.api_key_id) {
            return Err(unavailable_key());
        }
        let now = repo.now_ms();
        let update = AgentSetupConfigurationUpdate {
            user_id,
            token: body.token,
            expected_revision: body.expected_revision,
            configuration_json: serde_json::to_string(&body.configuration)?,
            now,
            expires_at: now + LEASE_MS,
        };
        Ok(repo.agent_setup().update_configuration(&update)?)
    });
    match updated.await? {
        AgentSetupMutation::Ok { record } => ok(&lease("ok", &record)?),
        AgentSetupMutation::RevisionConflict { record } => {
            answer(StatusCode::CONFLICT, &lease("revision-conflict", &record)?)
        }
        AgentSetupMutation::Missing => missing(),
    }
}

pub async fn heartbeat(State(control_plane): Service, caller: Caller, Body(body): Body<HeartbeatBody>) -> Answer {
    let renewed = control_plane.call(move |repo| {
        let renewal = AgentSetupLeaseRenewal {
            user_id: caller.user.id,
            token: body.token,
            expires_at: repo.now_ms() + LEASE_MS,
        };
        Ok(repo.agent_setup().renew_lease(&renewal)?)
    });
    match renewed.await? {
        AgentSetupRenewal::Ok { record } => ok(&lease("ok", &record)?),
        AgentSetupRenewal::Missing => missing(),
    }
}
