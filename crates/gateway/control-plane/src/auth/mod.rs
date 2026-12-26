//! Signing in and out. Port of `gateway/control-plane/src/auth/routes.ts`.

pub mod security;
pub mod session;
pub mod totp;

use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::accounts::UserTotp;
use floway_gateway_runtime::{AuthMethod, Caller};
use floway_json::date::iso_string;
use floway_json::string::trim;
use serde::Deserialize;
use serde_json::json;

use crate::http::{Answer, Body, Fault, Service, bad_request, checked, done, ok, refused};
use crate::invitation_codes::account_disabled;
use crate::schemas;
use crate::shared::passwords::{burn_password_check, verify_password};
use session::{MAX_TWO_FACTOR_ATTEMPTS, complete_login_response, issue_session_response, session_wire};
use totp::{is_totp_code, verify_recovery_code, verify_totp_code};

pub const DISABLED: &str = "This account has been disabled.";

#[derive(Deserialize)]
pub struct Login {
    username: String,
    password: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TwoFactorLogin {
    challenge_token: String,
    code: String,
}

checked! {
    Login: schemas::auth_login_body(),
    TwoFactorLogin: schemas::auth_login_two_factor_body(),
}

pub async fn login(State(control_plane): Service, Body(login): Body<Login>) -> Answer {
    let invalid = || refused(StatusCode::UNAUTHORIZED, "Invalid username or password");
    if login.username.is_empty() {
        let admin = control_plane.auth.admin(&login.password).await?.ok_or_else(invalid)?;
        if admin.enabled == Some(false) {
            return Err(refused(StatusCode::FORBIDDEN, DISABLED));
        }
        let response = control_plane.call(move |repo| Ok(complete_login_response(repo, &admin, true)?));
        return ok(&response.await?);
    }
    let response = control_plane.blocking(move |database| {
        let user = database.call(|repo| Ok(repo.users().find_by_username(&login.username)?))?;
        let Some((user, hash)) = user.and_then(|user| user.password_hash.clone().map(|hash| (user, hash))) else {
            burn_password_check(&login.password)?;
            return Err(invalid());
        };
        if !verify_password(&login.password, &hash)? {
            return Err(invalid());
        }
        if user.enabled == Some(false) {
            return database.call(|repo| Err(account_disabled(repo, &user, false)?));
        }
        database.call(|repo| Ok(complete_login_response(repo, &user, false)?))
    });
    ok(&response.await?)
}

fn challenge_expired(error: &str) -> Fault {
    Fault::Refused(
        StatusCode::BAD_REQUEST,
        json!({ "error": error, "code": "two_factor_challenge_expired" }),
    )
}

/// Checks a code of an app, which is good for one login only, or uses up a
/// recovery code.
fn use_code(repo: Ctx<'_>, totp: UserTotp, code: &str, now: i64) -> anyhow::Result<bool> {
    if is_totp_code(trim(code)) {
        let step = verify_totp_code(&totp.secret, code, now).filter(|step| *step > totp.last_used_step);
        if let Some(last_used_step) = step {
            repo.user_totp().save(&UserTotp { last_used_step, ..totp })?;
        }
        return Ok(step.is_some());
    }
    let codes = repo.user_recovery_codes();
    for item in codes.list_by_user_id(totp.user_id)? {
        if item.used_at.is_none()
            && verify_recovery_code(&item.code_hash, code)
            && codes.mark_used(item.id, &iso_string(now))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub async fn login_two_factor(State(control_plane): Service, Body(login): Body<TwoFactorLogin>) -> Answer {
    let TwoFactorLogin { challenge_token, code } = login;
    let response = control_plane.call(move |repo| {
        let now = repo.now_ms();
        let challenges = || repo.auth_challenges();
        let challenge = challenges()
            .get(&challenge_token, "login-2fa", &iso_string(now))?
            .ok_or_else(|| challenge_expired("Two-factor challenge expired; sign in again."))?;
        let user = repo.users().get_by_id(challenge.user_id.unwrap_or_default())?;
        if user.as_ref().is_some_and(|user| user.enabled == Some(false)) {
            challenges().delete(&challenge_token)?;
            return Err(refused(StatusCode::FORBIDDEN, DISABLED));
        }
        let totp = match &user {
            Some(user) => repo.user_totp().get(user.id)?,
            None => None,
        };
        let (Some(user), Some(totp)) = (user, totp.filter(|totp| totp.confirmed_at.is_some())) else {
            challenges().delete(&challenge_token)?;
            return Err(challenge_expired("Two-factor authentication is not configured."));
        };
        if !use_code(repo, totp, &code, now)? {
            let attempts = challenges().increment_attempts(&challenge_token)?;
            if attempts >= MAX_TWO_FACTOR_ATTEMPTS {
                challenges().delete(&challenge_token)?;
                return Err(challenge_expired(
                    "Too many invalid two-factor attempts; sign in again.",
                ));
            }
            return Err(Fault::Refused(
                StatusCode::BAD_REQUEST,
                json!({
                    "error": "Invalid two-factor code.",
                    "code": "invalid_two_factor_code",
                    "remainingAttempts": MAX_TWO_FACTOR_ATTEMPTS - attempts,
                }),
            ));
        }
        challenges().delete(&challenge_token)?;
        Ok(issue_session_response(repo, &user)?)
    });
    ok(&response.await?)
}

pub async fn logout(State(control_plane): Service, caller: Caller) -> Answer {
    if let Some(session) = caller.session_id().map(str::to_owned) {
        control_plane
            .call(move |repo| Ok(repo.sessions().delete_by_id(&session)?))
            .await?;
    }
    done()
}

pub async fn me(State(control_plane): Service, caller: Caller) -> Answer {
    let user = caller.user.clone();
    let user = control_plane.call(move |repo| Ok(session_wire(repo, &user)?)).await?;
    ok(&json!({
        "user": user,
        "viaApiKey": caller.method() == AuthMethod::ApiKey,
        "apiKey": caller.api_key().map(|key| json!({ "id": key.id, "name": key.name })),
    }))
}

/// What only a signed-in session may do.
fn session_of(caller: &Caller) -> Result<&str, Fault> {
    caller.session_id().ok_or_else(|| {
        refused(
            StatusCode::UNAUTHORIZED,
            "This action requires a signed-in dashboard session.",
        )
    })
}

fn invalid_code() -> Fault {
    bad_request("Invalid authenticator code.")
}
