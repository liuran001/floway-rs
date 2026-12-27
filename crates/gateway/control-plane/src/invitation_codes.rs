//! Registration and invitation codes: how administrators keep the codes and say
//! who may register, how a visitor does, and how a disabled account is
//! re-enabled with one. Of this server only; the TypeScript one has no
//! registration by password and lets everyone register by OAuth.

use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_access_control::{AccessPrincipal, AccessRecordInput};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::delegation::{Hold, Sponsorship};
use floway_gateway_repo::invitation_codes::{InvitationCode, InvitationUse, NewAccountAccess, RegistrationSettings};
use floway_gateway_repo::users::{NewUser, User};
use floway_json::date::{self, iso_string};
use serde::Deserialize;
use serde_json::json;

use crate::auth::DISABLED;
use crate::auth::security::keep_challenge;
use crate::auth::session::{complete_login_response, issue_session_response};
use crate::delegation::{is_held_back, is_offered, resumed};
use crate::http::{
    Answer, Body, Fault, Params, Service, atomically, bad_request, checked, created, done, not_found, ok, present,
    refused,
};
use crate::oauth::SignupPolicy;
use crate::schemas;
use crate::shared::ids::short_id;
use crate::shared::passwords::hash_password;
use crate::users::{TAKEN, check_groups, create_account};

const NOT_FOUND: &str = "Invitation code not found";
pub const CODE_REQUIRED: &str = "invitation_code_required";
pub const CODE_REQUIRED_TEXT: &str = "An invitation code is required to register.";

/// Without those that are easily taken for one another.
const CODE_LETTERS: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// The kind of challenge that stands for a disabled account whose owner has
/// proved who they are.
const REACTIVATION: &str = "reactivation";

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCode {
    /// Drawn when it is not given.
    code: Option<String>,
    max_uses: Option<i64>,
    valid_for_seconds: Option<i64>,
    #[serde(default = "yes")]
    allows_registration: bool,
    allows_reactivation: bool,
    access: Option<NewAccountAccess>,
    #[serde(default)]
    note: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCode {
    #[serde(default, deserialize_with = "present")]
    max_uses: Option<Option<i64>>,
    /// Counted from when the code was made.
    #[serde(default, deserialize_with = "present")]
    valid_for_seconds: Option<Option<i64>>,
    allows_registration: Option<bool>,
    allows_reactivation: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    access: Option<Option<NewAccountAccess>>,
    note: Option<String>,
}

#[derive(Deserialize)]
pub struct OpenAccess {
    access: Option<NewAccountAccess>,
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
    OpenAccess: schemas::open_access_body(),
    CreateCode: schemas::create_invitation_code_body(),
    UpdateCode: schemas::update_invitation_code_body(),
    Register: schemas::auth_register_body(),
    Reactivate: schemas::auth_invited_body(),
}

/// A refusal that the dashboard has words of its own for.
pub fn coded(status: StatusCode, code: &str, error: &str) -> Fault {
    Fault::Refused(status, json!({ "error": error, "code": code }))
}

pub fn draw_code(repo: Ctx<'_>) -> String {
    let letters = repo.random_bytes::<12>();
    let letters = letters.map(|byte| char::from(CODE_LETTERS[usize::from(byte) % CODE_LETTERS.len()]));
    let groups: Vec<String> = letters.chunks(4).map(|group| group.iter().collect()).collect();
    groups.join("-")
}

pub fn expiry(created_at: &str, valid_for_seconds: Option<i64>) -> anyhow::Result<Option<String>> {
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

fn check_access(repo: Ctx<'_>, access: Option<&NewAccountAccess>) -> Result<(), Fault> {
    check_groups(repo, access.map(|access| &*access.group_ids))
}

/// What accounts start with that register without a code, and the group they
/// join while that is not said.
pub async fn get_open_access(State(control_plane): Service) -> Answer {
    let policy = SignupPolicy::read(&control_plane.env)?;
    let answer = control_plane.call(move |repo| {
        Ok(json!({
            "access": repo.invitation_codes().open_access()?,
            "defaultGroupId": policy.default_group(repo)?.map(|group| group.id),
        }))
    });
    ok(&answer.await?)
}

pub async fn put_open_access(state: Service, Body(OpenAccess { access }): Body<OpenAccess>) -> Answer {
    let save = state.0.call(move |repo| {
        check_access(repo, access.as_ref())?;
        Ok(repo.invitation_codes().save_open_access(access.as_ref())?)
    });
    save.await?;
    get_open_access(state).await
}

pub async fn list(State(control_plane): Service) -> Answer {
    ok(&control_plane.call(|repo| Ok(repo.invitation_codes().list()?)).await?)
}

fn save_code(repo: Ctx<'_>, mut code: InvitationCode) -> Result<InvitationCode, Fault> {
    if !code.allows_registration {
        if !code.allows_reactivation {
            return Err(bad_request(
                "An invitation code must allow registration, re-enabling, or both.",
            ));
        }
        // It makes no accounts that could start with anything.
        code.access = None;
    }
    repo.invitation_codes().save(&code)?;
    Ok(code)
}

pub async fn create(State(control_plane): Service, Body(body): Body<CreateCode>) -> Answer {
    let code = control_plane.call(move |repo| {
        check_access(repo, body.access.as_ref())?;
        let created_at = repo.now_iso();
        let code = InvitationCode {
            id: short_id(&repo, "invite"),
            code: body.code.unwrap_or_else(|| draw_code(repo)),
            max_uses: body.max_uses,
            expires_at: expiry(&created_at, body.valid_for_seconds)?,
            allows_registration: body.allows_registration,
            allows_reactivation: body.allows_reactivation,
            access: body.access,
            note: body.note,
            created_at,
            use_count: 0,
            user_count: 0,
            created_by: None,
            group_id: None,
        };
        if repo.invitation_codes().find_by_code(&code.code)?.is_some() {
            return Err(coded(
                StatusCode::BAD_REQUEST,
                "invitation_code_taken",
                "That invitation code already exists (codes are case-insensitive).",
            ));
        }
        save_code(repo, code)
    });
    created(&code.await?)
}

pub async fn update(State(control_plane): Service, params: Params, Body(body): Body<UpdateCode>) -> Answer {
    let id = params.get("id").to_owned();
    let code = control_plane.call(move |repo| {
        let existing = repo.invitation_codes().get(&id)?;
        let mut code = existing.ok_or_else(|| not_found(NOT_FOUND))?;
        let is_other = body.allows_registration == Some(false)
            || body.allows_reactivation == Some(true)
            || matches!(body.access, Some(Some(_)));
        if code.created_by.is_some() && is_other {
            return Err(bad_request(
                "What a code of an account gives is what that account has. It cannot be changed.",
            ));
        }
        if let Some(max_uses) = body.max_uses {
            code.max_uses = max_uses;
        }
        if let Some(valid_for_seconds) = body.valid_for_seconds {
            code.expires_at = expiry(&code.created_at, valid_for_seconds)?;
        }
        if let Some(allows_registration) = body.allows_registration {
            code.allows_registration = allows_registration;
        }
        if let Some(allows_reactivation) = body.allows_reactivation {
            code.allows_reactivation = allows_reactivation;
        }
        if let Some(access) = body.access {
            check_access(repo, access.as_ref())?;
            if code.created_by.is_none() {
                code.access = access;
            }
        }
        if let Some(note) = body.note {
            code.note = note;
        }
        save_code(repo, code)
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

/// Who used the code, for what and when.
pub async fn list_uses(State(control_plane): Service, params: Params) -> Answer {
    let id = params.get("id").to_owned();
    let uses = control_plane.call(move |repo| {
        let codes = repo.invitation_codes();
        codes.get(&id)?.ok_or_else(|| not_found(NOT_FOUND))?;
        Ok(codes.list_uses(&id)?)
    });
    ok(&uses.await?)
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
    if !is_offered(repo, &code)? {
        return Err(refuse(
            "invitation_code_withdrawn",
            "Whoever made this invitation code can invite nobody at the moment.",
        ));
    }
    Ok(code)
}

/// Whether there is any code that someone could register with.
pub fn can_register(repo: Ctx<'_>) -> anyhow::Result<bool> {
    let now = repo.now_iso();
    for code in repo.invitation_codes().list()? {
        let is_usable = code.allows_registration && !code.is_expired(&now) && !code.is_used_up();
        if is_usable && is_offered(repo, &code)? {
            return Ok(true);
        }
    }
    Ok(false)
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

/// By which right someone gets an account, and what it starts with.
pub struct Admission {
    code: Option<InvitationCode>,
    access: Option<NewAccountAccess>,
}

/// Lets someone register with the code they typed or, where none is needed,
/// without one.
pub fn admit(repo: Ctx<'_>, typed: Option<&str>) -> Result<Admission, Fault> {
    let is_code_needed = needs_code(repo)?;
    match typed {
        Some(typed) => {
            let mut code = find_usable(repo, typed)?;
            if !code.allows_registration {
                return Err(coded(
                    StatusCode::BAD_REQUEST,
                    "invitation_code_not_for_registration",
                    "This invitation code only re-enables a disabled account.",
                ));
            }
            Ok(Admission {
                access: code.access.take(),
                code: Some(code),
            })
        }
        None if is_code_needed => Err(coded(StatusCode::BAD_REQUEST, CODE_REQUIRED, CODE_REQUIRED_TEXT)),
        None => Ok(Admission {
            code: None,
            access: repo.invitation_codes().open_access()?,
        }),
    }
}

impl Admission {
    /// Gives the new account what it starts with and counts the use of the code.
    pub fn settle(&self, repo: Ctx<'_>, user_id: i64, policy: &SignupPolicy) -> anyhow::Result<()> {
        let sponsored = self
            .code
            .as_ref()
            .and_then(|code| Some((code.created_by?, code.group_id)));
        if let Some((sponsor_id, group_id)) = sponsored {
            let groups = match group_id {
                Some(group_id) => vec![group_id],
                None => repo.groups().list_ids_by_user_id(sponsor_id)?,
            };
            repo.groups().replace_user_groups(user_id, &groups)?;
            repo.delegation().save_sponsorship(&Sponsorship {
                user_id,
                sponsor_id,
                hold: Hold::None,
                limit: None,
                created_at: repo.now_iso(),
            })?;
        } else if let Some(access) = &self.access {
            repo.groups().replace_user_groups(user_id, &access.group_ids)?;
            let first = repo.access_records().next_sort_order()?;
            for (rule, sort_order) in access.rules.iter().zip(first..) {
                repo.access_records().save(&AccessRecordInput {
                    principal: AccessPrincipal::User { id: user_id },
                    scope: rule.scope.clone(),
                    sort_order,
                    values: rule.values.clone(),
                })?;
            }
        } else if let Some(group) = policy.default_group(repo)? {
            repo.groups().replace_user_groups(user_id, &[group.id])?;
        }
        if let Some(code) = &self.code {
            repo.invitation_codes()
                .record_use(&code.id, user_id, InvitationUse::Registration)?;
        }
        Ok(())
    }
}

/// Whether `register` may go on, and by which right. The code comes first, so
/// that where one is needed only someone who has one learns which usernames
/// there are.
fn check_registration(repo: Ctx<'_>, body: &Register) -> Result<Admission, Fault> {
    let admission = admit(repo, body.invitation_code.as_deref())?;
    match repo.users().find_by_username(&body.username)? {
        Some(_) => Err(coded(StatusCode::BAD_REQUEST, "username_taken", TAKEN)),
        None => Ok(admission),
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
                let admission = check_registration(repo, &body)?;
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
                admission.settle(repo, user.id, &policy)?;
                Ok(issue_session_response(repo, &user)?)
            })
        })
    });
    created(&session.await?)
}

/// Whether a code could re-enable the account. Not that of an administrator: a
/// code that goes around must not give anyone control of the server back. Nor
/// one that is under a disabled account.
pub fn can_reactivate(repo: Ctx<'_>, user: &User) -> anyhow::Result<bool> {
    Ok(!user.is_admin
        && !is_held_back(repo, user.id)?
        && repo.invitation_codes().can_reactivate(user.id, &repo.now_iso())?)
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
                if user.is_admin || is_held_back(repo, user.id)? {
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
                resumed(repo, user.id)?;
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
