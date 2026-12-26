//! Registration and invitation codes: how administrators keep the codes and say
//! who may register, how a visitor does, and how a disabled account is
//! re-enabled with one. Of this server only; the TypeScript one has no
//! registration by password and lets everyone register by OAuth.

use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::invitation_codes::{InvitationCode, InvitationUse, RegistrationSettings};
use floway_gateway_repo::users::{NewUser, User};
use floway_json::date::{self, iso_string};
use serde::Deserialize;
use serde_json::json;

use crate::auth::DISABLED;
use crate::auth::security::keep_challenge;
use crate::auth::session::{complete_login_response, issue_session_response};
use crate::http::{
    Answer, Body, Fault, Params, Service, atomically, checked, created, done, not_found, ok, present, refused,
};
use crate::oauth::SignupPolicy;
use crate::schemas;
use crate::shared::ids::short_id;
use crate::shared::passwords::hash_password;
use crate::users::{TAKEN, create_account};

const NOT_FOUND: &str = "Invitation code not found";
pub const CODE_REQUIRED: &str = "invitation_code_required";
pub const CODE_REQUIRED_TEXT: &str = "An invitation code is required to register.";

/// Without those that are easily taken for one another.
const CODE_LETTERS: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// The kind of challenge that stands for a disabled account whose owner has
/// proved who they are.
const REACTIVATION: &str = "reactivation";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCode {
    /// Drawn when it is not given.
    code: Option<String>,
    max_uses: Option<i64>,
    valid_for_seconds: Option<i64>,
    allows_reactivation: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCode {
    #[serde(default, deserialize_with = "present")]
    max_uses: Option<Option<i64>>,
    /// Counted from when the code was made.
    #[serde(default, deserialize_with = "present")]
    valid_for_seconds: Option<Option<i64>>,
    allows_reactivation: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Register {
    username: String,
    password: String,
    invitation_code: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reactivate {
    challenge_token: String,
    invitation_code: String,
}

checked! {
    RegistrationSettings: schemas::registration_settings_body(),
    CreateCode: schemas::create_invitation_code_body(),
    UpdateCode: schemas::update_invitation_code_body(),
    Register: schemas::auth_register_body(),
    Reactivate: schemas::auth_invited_body(),
}

/// A refusal that the dashboard has words of its own for.
pub fn coded(status: StatusCode, code: &str, error: &str) -> Fault {
    Fault::Refused(status, json!({ "error": error, "code": code }))
}

fn draw_code(repo: Ctx<'_>) -> String {
    let letters = repo.random_bytes::<12>();
    let letters = letters.map(|byte| char::from(CODE_LETTERS[usize::from(byte) % CODE_LETTERS.len()]));
    let groups: Vec<String> = letters.chunks(4).map(|group| group.iter().collect()).collect();
    groups.join("-")
}

fn expiry(created_at: &str, valid_for_seconds: Option<i64>) -> anyhow::Result<Option<String>> {
    let Some(seconds) = valid_for_seconds else {
        return Ok(None);
    };
    let created_at = date::parse(created_at)
        .ok_or_else(|| anyhow::anyhow!("An invitation code was stored with the time {created_at:?}"))?;
    Ok(Some(iso_string(created_at + seconds * 1000)))
}

/// For everyone: the login page asks whether there is anything to offer.
pub async fn get_registration(State(control_plane): Service) -> Answer {
    ok(&control_plane
        .call(|repo| Ok(repo.invitation_codes().registration()?))
        .await?)
}

pub async fn put_registration(State(control_plane): Service, Body(settings): Body<RegistrationSettings>) -> Answer {
    control_plane
        .call(move |repo| Ok(repo.invitation_codes().save_registration(settings)?))
        .await?;
    ok(&settings)
}

pub async fn list(State(control_plane): Service) -> Answer {
    ok(&control_plane.call(|repo| Ok(repo.invitation_codes().list()?)).await?)
}

pub async fn create(State(control_plane): Service, Body(body): Body<CreateCode>) -> Answer {
    let code = control_plane.call(move |repo| {
        let created_at = repo.now_iso();
        let code = InvitationCode {
            id: short_id(&repo, "invite"),
            code: body.code.unwrap_or_else(|| draw_code(repo)),
            max_uses: body.max_uses,
            expires_at: expiry(&created_at, body.valid_for_seconds)?,
            allows_reactivation: body.allows_reactivation,
            created_at,
            use_count: 0,
            user_count: 0,
        };
        if repo.invitation_codes().find_by_code(&code.code)?.is_some() {
            return Err(coded(
                StatusCode::BAD_REQUEST,
                "invitation_code_taken",
                "That invitation code already exists (codes are case-insensitive).",
            ));
        }
        repo.invitation_codes().save(&code)?;
        Ok(code)
    });
    created(&code.await?)
}

pub async fn update(State(control_plane): Service, params: Params, Body(body): Body<UpdateCode>) -> Answer {
    let id = params.get("id").to_owned();
    let code = control_plane.call(move |repo| {
        let existing = repo.invitation_codes().get(&id)?;
        let mut code = existing.ok_or_else(|| not_found(NOT_FOUND))?;
        if let Some(max_uses) = body.max_uses {
            code.max_uses = max_uses;
        }
        if let Some(valid_for_seconds) = body.valid_for_seconds {
            code.expires_at = expiry(&code.created_at, valid_for_seconds)?;
        }
        if let Some(allows_reactivation) = body.allows_reactivation {
            code.allows_reactivation = allows_reactivation;
        }
        repo.invitation_codes().save(&code)?;
        Ok(code)
    });
    ok(&code.await?)
}

pub async fn delete(State(control_plane): Service, params: Params) -> Answer {
    let id = params.get("id").to_owned();
    let is_deleted = control_plane.call(move |repo| Ok(repo.invitation_codes().delete(&id)?));
    if !is_deleted.await? {
        return Err(not_found(NOT_FOUND));
    }
    done()
}

/// The code a visitor typed, if it is good for anything now.
fn find_usable(repo: Ctx<'_>, typed: &str) -> Result<InvitationCode, Fault> {
    let refuse = |code, error| coded(StatusCode::BAD_REQUEST, code, error);
    let found = repo.invitation_codes().find_by_code(typed)?;
    let code = found.ok_or_else(|| refuse("invitation_code_invalid", "This invitation code does not exist."))?;
    if code.is_expired(&repo.now_iso()) {
        return Err(refuse("invitation_code_expired", "This invitation code has expired."));
    }
    if code.is_used_up() {
        return Err(refuse(
            "invitation_code_used_up",
            "This invitation code has been used up.",
        ));
    }
    Ok(code)
}

/// Whether a new account needs a code, if there may be new ones at all.
pub fn needs_code(repo: Ctx<'_>) -> Result<bool, Fault> {
    let settings = repo.invitation_codes().registration()?;
    if !settings.enabled {
        return Err(coded(
            StatusCode::FORBIDDEN,
            "registration_closed",
            "Registration is closed.",
        ));
    }
    Ok(settings.invitation_required)
}

/// The code that a new account is made with, where it needs one.
pub fn code_to_register(repo: Ctx<'_>, typed: Option<&str>) -> Result<Option<InvitationCode>, Fault> {
    if !needs_code(repo)? {
        return Ok(None);
    }
    let typed = typed.ok_or_else(|| coded(StatusCode::BAD_REQUEST, CODE_REQUIRED, CODE_REQUIRED_TEXT))?;
    find_usable(repo, typed).map(Some)
}

/// Whether `register` may go on, and with which code. The code comes first, so
/// that where one is needed only someone who has one learns which usernames
/// there are.
fn check_registration(repo: Ctx<'_>, body: &Register) -> Result<Option<InvitationCode>, Fault> {
    let code = code_to_register(repo, body.invitation_code.as_deref())?;
    match repo.users().find_by_username(&body.username)? {
        Some(_) => Err(coded(StatusCode::BAD_REQUEST, "username_taken", TAKEN)),
        None => Ok(code),
    }
}

pub async fn register(State(control_plane): Service, Body(body): Body<Register>) -> Answer {
    let policy = SignupPolicy::read(&control_plane.env)?;
    let session = control_plane.blocking(move |database| {
        database.call(|repo| check_registration(repo, &body).map(drop))?;
        let password_hash = hash_password(&body.password, database.0.random_bytes());
        // Others may have used the code or taken the name while that ran.
        database.call(|repo| {
            atomically(repo, || {
                let code = check_registration(repo, &body)?;
                let user = create_account(
                    repo,
                    &NewUser {
                        username: body.username.clone(),
                        password_hash: Some(password_hash),
                        is_admin: false,
                        enabled: Some(true),
                        created_at: repo.now_iso(),
                        deleted_at: None,
                        password_change_required: None,
                    },
                )?;
                policy.assign_default_group(repo, user.id)?;
                if let Some(code) = code {
                    repo.invitation_codes()
                        .record_use(&code.id, user.id, InvitationUse::Registration)?;
                }
                Ok(issue_session_response(repo, &user)?)
            })
        })
    });
    created(&session.await?)
}

/// Whether a code could re-enable the account. Not that of an administrator: a
/// code that goes around must not give anyone control of the server back.
pub fn can_reactivate(repo: Ctx<'_>, user: &User) -> anyhow::Result<bool> {
    Ok(!user.is_admin && repo.invitation_codes().can_reactivate(user.id, &repo.now_iso())?)
}

/// What someone hears who has proved to be the owner of a disabled account: if
/// a code could re-enable it, also how to go on with one.
pub fn account_disabled(repo: Ctx<'_>, user: &User, skip_two_factor: bool) -> anyhow::Result<Fault> {
    if !can_reactivate(repo, user)? {
        return Ok(refused(StatusCode::FORBIDDEN, DISABLED));
    }
    repo.auth_challenges().delete_expired(&repo.now_iso())?;
    let payload = json!({ "skipTwoFactor": skip_two_factor });
    let challenge_token = keep_challenge(repo, REACTIVATION, Some(user.id), &payload)?;
    Ok(Fault::Refused(
        StatusCode::FORBIDDEN,
        json!({ "error": DISABLED, "code": "account_disabled", "challengeToken": challenge_token }),
    ))
}

/// Whoever signed in and was asked for a code took too long to type it.
pub fn sign_in_expired() -> Fault {
    coded(
        StatusCode::BAD_REQUEST,
        "sign_in_expired",
        "This took too long; sign in again.",
    )
}

pub async fn reactivate(State(control_plane): Service, Body(body): Body<Reactivate>) -> Answer {
    let response = control_plane.call(move |repo| {
        atomically(repo, || {
            let refuse = |code, error| coded(StatusCode::BAD_REQUEST, code, error);
            let challenge = repo
                .auth_challenges()
                .consume(&body.challenge_token, REACTIVATION, &repo.now_iso())?;
            let challenge = challenge.ok_or_else(sign_in_expired)?;
            let user = repo.users().get_by_id(challenge.user_id.unwrap_or_default())?;
            let mut user = user.ok_or_else(sign_in_expired)?;
            // Someone else may have re-enabled it by now, which costs no use.
            if user.enabled == Some(false) {
                if user.is_admin {
                    return Err(refused(StatusCode::FORBIDDEN, DISABLED));
                }
                let code = find_usable(repo, &body.invitation_code)?;
                if !code.allows_reactivation {
                    return Err(refuse(
                        "invitation_code_not_for_reactivation",
                        "This invitation code cannot re-enable an account.",
                    ));
                }
                if repo.invitation_codes().has_reactivated(&code.id, user.id)? {
                    return Err(refuse(
                        "invitation_code_already_used",
                        "This invitation code has already re-enabled your account once.",
                    ));
                }
                user.enabled = Some(true);
                repo.users().save(&user, None)?;
                repo.invitation_codes()
                    .record_use(&code.id, user.id, InvitationUse::Reactivation)?;
            }
            let payload: serde_json::Value = serde_json::from_str(&challenge.payload)?;
            let skip_two_factor = payload["skipTwoFactor"] == true;
            Ok(complete_login_response(repo, &user, skip_two_factor)?)
        })
    });
    ok(&response.await?)
}
