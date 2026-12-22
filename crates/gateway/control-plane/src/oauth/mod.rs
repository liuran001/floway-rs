//! Port of `gateway/control-plane/src/oauth/routes.ts`.

pub mod providers;

use std::sync::LazyLock;

use axum::extract::State;
use axum::http::header::LOCATION;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse as _, Response};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::accounts::{OAuthIdentityInput, OAuthState};
use floway_gateway_repo::users::{NewUser, User};
use floway_json::date::iso_string;
use floway_json::encode_base64url;
use floway_json::string::trim;
use floway_platform::Env;
use floway_schema::{Schema, object, string};
use regress::Regex;
use serde::Deserialize;
use serde_json::json;
use url::Url;

use crate::auth::session::complete_login_response;
use crate::http::{Answer, Asked, Fault, Params, Query, Service, bad_request, checked, not_found, ok, refused};
use providers::{OAUTH_STATE_TTL_MS, OAuthProfile, OAuthProvider, site_origin, with_params};

const USERNAME_LENGTH: usize = 64;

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

checked! { CallbackQuery: callback_query() }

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

/// What the environment says about accounts that come by OAuth.
struct SignupPolicy {
    is_allowed: bool,
    default_group: String,
}

impl SignupPolicy {
    fn read(env: &Env) -> anyhow::Result<Self> {
        let allowed = env.optional("OAUTH_ALLOW_SIGNUP", "true")?;
        Ok(Self {
            is_allowed: !matches!(&*trim(&allowed).to_lowercase(), "false" | "0" | "no"),
            default_group: trim(&env.optional("OAUTH_DEFAULT_GROUP", "")?).to_owned(),
        })
    }

    fn assign_default_group(&self, repo: Ctx<'_>, user_id: i64) -> anyhow::Result<()> {
        let configured = &self.default_group;
        if configured.is_empty() {
            return Ok(());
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
        if let Some(group) = group.filter(|group| group.deleted_at.is_none()) {
            repo.groups().replace_user_groups(user_id, &[group.id])?;
        }
        Ok(())
    }
}

/// The account that belongs to an identity, a new one for a new identity.
fn resolve_user(repo: Ctx<'_>, provider: &str, profile: &OAuthProfile, policy: &SignupPolicy) -> Result<User, Fault> {
    let forbidden = |error: &str| refused(StatusCode::FORBIDDEN, error);
    let provider_user_id = &profile.provider_user_id;
    let existing = repo
        .oauth_identities()
        .find_by_provider_user_id(provider, provider_user_id)?;
    if let Some(identity) = existing {
        let user = repo.users().get_by_id(identity.user_id)?;
        let user = user.ok_or_else(|| forbidden("This account has been deleted."))?;
        if user.enabled == Some(false) {
            return Err(forbidden("This account has been disabled."));
        }
        return Ok(user);
    }
    if !policy.is_allowed {
        return Err(forbidden("New account registration via OAuth is disabled."));
    }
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
        provider_user_id: provider_user_id.clone(),
        created_at,
    })?;
    policy.assign_default_group(repo, user.id)?;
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
        let user = resolve_user(repo, id, &profile, &policy)?;
        Ok(complete_login_response(repo, &user, false)?)
    });
    ok(&answer.await?)
}
