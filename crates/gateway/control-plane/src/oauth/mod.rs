//! Port of `gateway/control-plane/src/oauth/routes.ts`.

pub mod providers;

use std::sync::LazyLock;

use axum::extract::State;
use axum::http::header::LOCATION;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::accounts::{OAuthIdentityInput, OAuthState};
use floway_gateway_repo::users::{Group, NewUser, User};
use floway_json::date::iso_string;
use floway_json::encode_base64url;
use floway_json::string::trim;
use floway_platform::Env;
use floway_schema::{Schema, object, string};
use regress::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Url;

use crate::auth::security::keep_challenge;
use crate::auth::session::complete_login_response;
use crate::http::{
    Answer, Asked, Body, Fault, Params, Query, Service, atomically, bad_request, checked, created, not_found, ok,
    refused,
};
use crate::invitation_codes::{
    Admission, CODE_REQUIRED, CODE_REQUIRED_TEXT, account_disabled, admit, needs_code, sign_in_expired,
};
use crate::schemas;
use providers::{OAUTH_STATE_TTL_MS, OAuthProfile, OAuthProvider, site_origin, with_params};

const USERNAME_LENGTH: usize = 64;

/// The kind of challenge that stands for an identity without an account, whose
/// owner is asked for an invitation code first.
const REGISTRATION: &str = "oauth_registration";

#[derive(Serialize, Deserialize)]
struct PendingAccount {
    provider: String,
    profile: OAuthProfile,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Register {
    challenge_token: String,
    invitation_code: Option<String>,
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

fn callback_query() -> Schema {
    object(vec![
        ("code", string().optional()),
        ("state", string().optional()),
        ("error", string().optional()),
        ("error_description", string().optional()),
    ])
}

checked! {
    CallbackQuery: callback_query(),
    Register: schemas::auth_register_oauth_body(),
}

/// What is left of a name when only what a username may hold stays.
fn normalize_username(raw: &str) -> String {
    static OTHERS: LazyLock<Regex> = LazyLock::new(|| Regex::new("[^a-zA-Z0-9_.-]+").expect("a constant expression"));
    let name = OTHERS.replace_all(trim(raw), "-");
    let name = name.trim_matches('-');
    name[..name.len().min(USERNAME_LENGTH)].to_owned()
}

fn allocate_username(repo: Ctx<'_>, provider: &str, profile: &OAuthProfile) -> anyhow::Result<String> {
    let base = [
        normalize_username(&profile.username),
        normalize_username(&format!("{provider}_{}", profile.provider_user_id)),
    ]
    .into_iter()
    .find(|name| !name.is_empty())
    .unwrap_or_else(|| "oauth-user".to_owned());
    if repo.users().find_by_username(&base)?.is_none() {
        return Ok(base);
    }
    for suffix in 2..=999 {
        let suffix = format!("-{suffix}");
        let candidate = format!("{}{suffix}", &base[..base.len().min(USERNAME_LENGTH - suffix.len())]);
        if repo.users().find_by_username(&candidate)?.is_none() {
            return Ok(candidate);
        }
    }
    anyhow::bail!("Unable to allocate a username for this OAuth account")
}

/// What the environment says about accounts that come by OAuth. Those that come
/// with an invitation code join the same group.
pub struct SignupPolicy {
    is_allowed: bool,
    default_group: String,
}

impl SignupPolicy {
    pub fn read(env: &Env) -> anyhow::Result<Self> {
        let allowed = env.optional("OAUTH_ALLOW_SIGNUP", "true")?;
        Ok(Self {
            is_allowed: !matches!(&*trim(&allowed).to_lowercase(), "false" | "0" | "no"),
            default_group: trim(&env.optional("OAUTH_DEFAULT_GROUP", "")?).to_owned(),
        })
    }

    fn check(&self) -> Result<(), Fault> {
        match self.is_allowed {
            true => Ok(()),
            false => Err(refused(
                StatusCode::FORBIDDEN,
                "New account registration via OAuth is disabled.",
            )),
        }
    }

    /// The group for whom nothing else says which to join.
    pub fn default_group(&self, repo: Ctx<'_>) -> anyhow::Result<Option<Group>> {
        let configured = &self.default_group;
        if configured.is_empty() {
            return Ok(None);
        }
        let is_id = configured.bytes().all(|byte| byte.is_ascii_digit()) && configured.bytes().any(|byte| byte != b'0');
        let group = if is_id {
            match configured.parse() {
                Ok(id) => repo.groups().get_by_id(id)?,
                Err(_) => None,
            }
        } else {
            repo.groups().find_by_name(configured)?
        };
        Ok(group.filter(|group| group.deleted_at.is_none()))
    }
}

/// The account that belongs to an identity, if it has one.
fn find_user(repo: Ctx<'_>, provider: &str, profile: &OAuthProfile) -> Result<Option<User>, Fault> {
    let existing = repo
        .oauth_identities()
        .find_by_provider_user_id(provider, &profile.provider_user_id)?;
    let Some(identity) = existing else {
        return Ok(None);
    };
    let user = repo.users().get_by_id(identity.user_id)?;
    let user = user.ok_or_else(|| refused(StatusCode::FORBIDDEN, "This account has been deleted."))?;
    if user.enabled == Some(false) {
        return Err(account_disabled(repo, &user, false)?);
    }
    Ok(Some(user))
}

/// What someone hears who has no account yet and needs a code for one, or may
/// use one, with how to go on once they have typed it or passed.
fn ask_for_code(repo: Ctx<'_>, provider: &str, profile: &OAuthProfile, is_needed: bool) -> anyhow::Result<Fault> {
    repo.auth_challenges().delete_expired(&repo.now_iso())?;
    let payload = serde_json::to_value(PendingAccount {
        provider: provider.to_owned(),
        profile: profile.clone(),
    })?;
    let challenge_token = keep_challenge(repo, REGISTRATION, None, &payload)?;
    let (code, text) = match is_needed {
        true => (CODE_REQUIRED, CODE_REQUIRED_TEXT),
        false => (
            "invitation_code_optional",
            "Registration can be completed with or without an invitation code.",
        ),
    };
    Ok(Fault::Refused(
        StatusCode::FORBIDDEN,
        json!({ "error": text, "code": code, "challengeToken": challenge_token }),
    ))
}

fn create_user(
    repo: Ctx<'_>,
    provider: &str,
    profile: &OAuthProfile,
    admission: &Admission,
    policy: &SignupPolicy,
) -> anyhow::Result<User> {
    let created_at = iso_string(repo.now_ms());
    let user = repo.users().create_new_user(&NewUser {
        username: allocate_username(repo, provider, profile)?,
        password_hash: None,
        is_admin: false,
        enabled: None,
        created_at: created_at.clone(),
        deleted_at: None,
        password_change_required: None,
    })?;
    repo.oauth_identities().link(&OAuthIdentityInput {
        user_id: user.id,
        provider: provider.to_owned(),
        provider_user_id: profile.provider_user_id.clone(),
        created_at,
    })?;
    admission.settle(repo, user.id, policy)?;
    Ok(user)
}

fn find_provider(env: &Env, id: &str) -> Result<OAuthProvider, Fault> {
    let provider = OAuthProvider::find(env, id)?.ok_or_else(|| not_found("Unknown OAuth provider"))?;
    if !provider.is_enabled() {
        return Err(not_found(format!("{} sign-in is not configured", provider.name())));
    }
    Ok(provider)
}

fn redirect(location: &str) -> Result<Response, Fault> {
    let location = HeaderValue::from_str(location)?;
    Ok((StatusCode::FOUND, [(LOCATION, location)]).into_response())
}

pub async fn list(State(control_plane): Service) -> Answer {
    let providers = OAuthProvider::configured(&control_plane.env)?;
    let providers = providers
        .iter()
        .map(|provider| json!({ "id": provider.id(), "name": provider.name() }));
    ok(&json!({ "providers": providers.collect::<Vec<_>>() }))
}

pub async fn start(State(control_plane): Service, params: Params, asked: Asked) -> Answer {
    let provider = find_provider(&control_plane.env, params.get("provider"))?;
    let redirect_uri = provider.redirect_uri(&site_origin(&control_plane.env, || asked.site())?);
    let state = control_plane.call({
        let (provider, redirect_uri) = (provider.id().to_owned(), redirect_uri.clone());
        move |repo| {
            let now = repo.now_ms();
            let state = encode_base64url(&repo.random_bytes::<32>());
            repo.oauth_states().delete_expired(&iso_string(now))?;
            repo.oauth_states().create(&OAuthState {
                state: state.clone(),
                provider,
                redirect_uri,
                expires_at: iso_string(now + OAUTH_STATE_TTL_MS),
                created_at: iso_string(now),
            })?;
            Ok(state)
        }
    });
    redirect(&provider.authorize_url(&state.await?, &redirect_uri)?)
}

pub async fn callback(
    State(control_plane): Service,
    params: Params,
    asked: Asked,
    Query(query): Query<CallbackQuery>,
) -> Answer {
    let provider = find_provider(&control_plane.env, params.get("provider"))?;
    // An OAuth app that was registered with the URL of this route sends the
    // browser here; the page that the dashboard has for it takes over.
    let accept = asked.header("accept").unwrap_or_default().to_lowercase();
    if accept.contains("text/html") {
        let origin = Url::parse(&site_origin(&control_plane.env, || asked.site())?)?;
        let target = origin.join(&format!("/oauth/{}", provider.id()))?;
        let given = [
            ("code", &query.code),
            ("state", &query.state),
            ("error", &query.error),
            ("error_description", &query.error_description),
        ];
        let given: Vec<(&str, &str)> = given
            .into_iter()
            .filter_map(|(name, value)| Some((name, value.as_deref()?)))
            .collect();
        return redirect(with_params(target, &given).as_str());
    }
    let given = |value: Option<String>| value.filter(|value| !value.is_empty());
    if let Some(error) = given(query.error) {
        return Err(bad_request(given(query.error_description).unwrap_or(error)));
    }
    let (Some(code), Some(state)) = (given(query.code), given(query.state)) else {
        return Err(bad_request("Missing OAuth code or state"));
    };
    let id = provider.id();
    let state = control_plane.call(move |repo| {
        let now = iso_string(repo.now_ms());
        let state = repo.oauth_states().consume(&state, id, &now)?;
        state.ok_or_else(|| bad_request("OAuth state is invalid or has expired"))
    });
    let redirect_uri = state.await?.redirect_uri;
    let external = &*control_plane.external;
    let profile = async {
        let access_token = provider.exchange_code(external, &code, &redirect_uri).await?;
        provider.fetch_profile(external, &access_token).await
    };
    let profile = profile
        .await
        .map_err(|error| refused(StatusCode::BAD_GATEWAY, error.to_string()))?;
    let policy = SignupPolicy::read(&control_plane.env)?;
    let answer = control_plane.call(move |repo| {
        let user = match find_user(repo, id, &profile)? {
            Some(user) => user,
            None => {
                policy.check()?;
                let is_needed = needs_code(repo)?;
                // Nobody is asked for a code that nobody can have.
                if is_needed || repo.invitation_codes().can_register(&repo.now_iso())? {
                    return Err(ask_for_code(repo, id, &profile, is_needed)?);
                }
                create_user(repo, id, &profile, &admit(repo, None)?, &policy)?
            }
        };
        Ok(complete_login_response(repo, &user, false)?)
    });
    ok(&answer.await?)
}

/// Goes on where `callback` asked for an invitation code.
pub async fn register(State(control_plane): Service, Body(body): Body<Register>) -> Answer {
    let policy = SignupPolicy::read(&control_plane.env)?;
    let answer = control_plane.call(move |repo| {
        atomically(repo, || {
            let challenge = repo
                .auth_challenges()
                .consume(&body.challenge_token, REGISTRATION, &repo.now_iso())?;
            let challenge = challenge.ok_or_else(sign_in_expired)?;
            let PendingAccount { provider, profile } = serde_json::from_str(&challenge.payload)?;
            // They may have registered in another tab by now, which costs no use.
            if let Some(user) = find_user(repo, &provider, &profile)? {
                return Ok(complete_login_response(repo, &user, false)?);
            }
            policy.check()?;
            let admission = admit(repo, body.invitation_code.as_deref())?;
            let user = create_user(repo, &provider, &profile, &admission, &policy)?;
            Ok(complete_login_response(repo, &user, false)?)
        })
    });
    created(&answer.await?)
}
