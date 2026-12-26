//! Two-factor authentication and passkeys. Port of
//! `gateway/control-plane/src/auth/security.ts`, and of the options that
//! `@simplewebauthn/server` makes for browsers.
//!
//! <https://github.com/MasterKale/SimpleWebAuthn/tree/master/packages/server>

use anyhow::{Context as _, anyhow};
use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::accounts::{AuthChallenge, UserPasskey, UserPasskeyInput, UserTotp};
use floway_gateway_runtime::Caller;
use floway_json::date::iso_string;
use floway_json::string::trim;
use floway_json::{decode_forgiving_base64url, encode_base64url};
use floway_platform::Env;
use floway_webauthn::{Credential, Expected, SUPPORTED_ALGORITHMS, verify_authentication, verify_registration};
use serde::Deserialize;
use serde_json::{Value, json};

use super::session::{CHALLENGE_TTL_MS, complete_login_response};
use super::totp::{
    generate_recovery_codes, generate_totp_secret, hash_recovery_code, is_totp_code, totp_auth_url,
    verify_recovery_code, verify_totp_code,
};
use super::{DISABLED, invalid_code, session_of};
use crate::http::{
    Answer, Asked, Body, Fault, Params, Service, bad_request, checked, created, done, not_found, ok, refused,
};
use crate::invitation_codes::{account_disabled, can_reactivate};
use crate::schemas;
use crate::shared::ids::random_token;
use crate::shared::passwords::verify_password;

#[derive(Deserialize)]
pub struct TotpEnable {
    code: String,
}

#[derive(Deserialize)]
pub struct TotpDisable {
    code: Option<String>,
    password: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyRegistration {
    challenge_key: String,
    response: Value,
    name: Option<String>,
}

#[derive(Deserialize)]
pub struct PasskeyLogin {
    username: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PasskeyAssertion {
    challenge_key: String,
    response: Value,
}

checked! {
    TotpEnable: schemas::totp_enable_body(),
    TotpDisable: schemas::totp_disable_body(),
    PasskeyRegistration: schemas::passkey_register_verify_body(),
    PasskeyLogin: schemas::passkey_auth_options_body(),
    PasskeyAssertion: schemas::passkey_auth_verify_body(),
}

fn passkey_metadata(passkey: &UserPasskey) -> Value {
    json!({
        "id": passkey.id,
        "name": passkey.name,
        "createdAt": passkey.created_at,
        "lastUsedAt": passkey.last_used_at,
        "aaguid": passkey.aaguid,
    })
}

fn passkeys_metadata(passkeys: &[UserPasskey]) -> Vec<Value> {
    passkeys.iter().map(passkey_metadata).collect()
}

pub async fn own_security(State(control_plane): Service, caller: Caller) -> Answer {
    session_of(&caller)?;
    let id = caller.user.id;
    let security = control_plane.call(move |repo| {
        let totp = repo.user_totp().get(id)?;
        let codes = repo.user_recovery_codes().list_by_user_id(id)?;
        let passkeys = repo.user_passkeys().list_by_user_id(id)?;
        Ok(json!({
            "totpEnabled": totp.is_some_and(|totp| totp.confirmed_at.is_some()),
            "recoveryCodesRemaining": codes.iter().filter(|code| code.used_at.is_none()).count(),
            "passkeys": passkeys_metadata(&passkeys),
        }))
    });
    ok(&security.await?)
}

// --- two-factor authentication ---

fn already_enabled() -> Fault {
    refused(StatusCode::CONFLICT, "Two-factor authentication is already enabled.")
}

pub async fn totp_setup(State(control_plane): Service, caller: Caller) -> Answer {
    session_of(&caller)?;
    let user = caller.user.clone();
    let setup = control_plane.call(move |repo| {
        let existing = repo.user_totp().get(user.id)?;
        if existing.is_some_and(|totp| totp.confirmed_at.is_some()) {
            return Err(already_enabled());
        }
        let secret = generate_totp_secret(&repo);
        repo.user_totp().save(&UserTotp {
            user_id: user.id,
            secret: secret.clone(),
            confirmed_at: None,
            last_used_step: 0,
            created_at: repo.now_iso(),
        })?;
        let url = totp_auth_url("Floway", &user.username, &secret);
        Ok(json!({ "secret": secret, "otpauthUrl": url }))
    });
    ok(&setup.await?)
}

pub async fn totp_enable(State(control_plane): Service, caller: Caller, Body(body): Body<TotpEnable>) -> Answer {
    session_of(&caller)?;
    let id = caller.user.id;
    let recovery_codes = control_plane.call(move |repo| {
        let totp = repo.user_totp().get(id)?;
        let totp = totp.ok_or_else(|| bad_request("Start two-factor setup first."))?;
        if totp.confirmed_at.is_some() {
            return Err(already_enabled());
        }
        let step = verify_totp_code(&totp.secret, &body.code, repo.now_ms()).ok_or_else(invalid_code)?;
        let now = repo.now_iso();
        let recovery_codes = generate_recovery_codes(&repo);
        let hashes: Vec<String> = recovery_codes.iter().map(|code| hash_recovery_code(code)).collect();
        repo.user_recovery_codes().replace_for_user(id, &hashes, &now)?;
        repo.user_totp().save(&UserTotp {
            confirmed_at: Some(now),
            last_used_step: step,
            ..totp
        })?;
        Ok(recovery_codes)
    });
    ok(&json!({ "recoveryCodes": recovery_codes.await? }))
}

pub async fn totp_disable(State(control_plane): Service, caller: Caller, Body(body): Body<TotpDisable>) -> Answer {
    session_of(&caller)?;
    let user = caller.user.clone();
    let disabled = control_plane.blocking(move |database| {
        let totp = database.call(|repo| Ok(repo.user_totp().get(user.id)?))?;
        let totp = totp
            .filter(|totp| totp.confirmed_at.is_some())
            .ok_or_else(|| bad_request("Two-factor authentication is not enabled."))?;
        let is_verified = match (&body.password, &body.code) {
            (Some(password), _) => match &user.password_hash {
                Some(hash) => verify_password(password, hash)?,
                None => false,
            },
            (None, Some(code)) if is_totp_code(trim(code)) => {
                let step = verify_totp_code(&totp.secret, code, database.0.now_ms());
                step.is_some_and(|step| step > totp.last_used_step)
            }
            (None, Some(code)) => {
                let codes = database.call(|repo| Ok(repo.user_recovery_codes().list_by_user_id(user.id)?))?;
                codes
                    .iter()
                    .any(|item| item.used_at.is_none() && verify_recovery_code(&item.code_hash, code))
            }
            (None, None) => false,
        };
        if !is_verified {
            return Err(bad_request("Invalid password or two-factor code."));
        }
        database.call(|repo| {
            repo.user_totp().delete(user.id)?;
            Ok(repo.user_recovery_codes().delete_by_user_id(user.id)?)
        })
    });
    disabled.await?;
    done()
}

// --- passkeys ---

/// Who the passkeys are for: what the operator configured, else what the
/// request was sent to.
struct RelyingParty {
    name: String,
    id: String,
    origin: String,
}

impl RelyingParty {
    fn new(env: &Env, asked: &Asked) -> Result<Self, Fault> {
        let site = asked.site()?;
        let host = asked
            .header("x-forwarded-host")
            .or_else(|| asked.header("host"))
            .unwrap_or_else(|| site.authority().to_owned());
        let scheme = asked
            .header("x-forwarded-proto")
            .unwrap_or_else(|| site.scheme().to_owned());
        let configured = |name: &str, default: String| {
            let value = env.optional(name, "")?;
            Ok::<_, Fault>(if value.is_empty() { default } else { value })
        };
        Ok(Self {
            name: env.optional("WEBAUTHN_RP_NAME", "Floway")?,
            id: configured("WEBAUTHN_RP_ID", host.split(':').next().unwrap_or_default().to_owned())?,
            origin: configured("WEBAUTHN_ORIGIN", format!("{scheme}://{host}"))?,
        })
    }
}

/// `{ id, transports?, type }` of each passkey.
fn descriptors(passkeys: &[UserPasskey], what: &str) -> anyhow::Result<Vec<Value>> {
    let descriptor = |passkey: &UserPasskey| {
        let id = &passkey.credential_id;
        let is_part = |byte: u8| byte.is_ascii_alphanumeric() || b"-_=".contains(&byte);
        if !id.bytes().all(is_part) {
            return Err(anyhow!("{what} id \"{id}\" is not a valid base64url string"));
        }
        let mut descriptor = json!({ "id": id.replace('=', "") });
        let transports = passkey.transports.as_deref().filter(|raw| !raw.is_empty());
        if let Some(Ok(Value::Array(transports))) = transports.map(serde_json::from_str) {
            descriptor["transports"] = transports.into_iter().filter(Value::is_string).collect();
        }
        descriptor["type"] = json!("public-key");
        Ok(descriptor)
    };
    passkeys.iter().map(descriptor).collect()
}

/// Stores the challenge of `options`, under the key it returns.
pub fn keep_challenge(repo: Ctx<'_>, kind: &str, user_id: Option<i64>, payload: &Value) -> anyhow::Result<String> {
    let challenge_key = random_token(&repo);
    let now = repo.now_ms();
    repo.auth_challenges().create(&AuthChallenge {
        challenge_key: challenge_key.clone(),
        kind: kind.to_owned(),
        user_id,
        payload: payload.to_string(),
        expires_at: iso_string(now + CHALLENGE_TTL_MS),
        created_at: iso_string(now),
        attempts: 0,
    })?;
    Ok(challenge_key)
}

pub async fn passkey_register_options(State(control_plane): Service, caller: Caller, asked: Asked) -> Answer {
    session_of(&caller)?;
    let user = caller.user.clone();
    let party = RelyingParty::new(&control_plane.env, &asked)?;
    let response = control_plane.call(move |repo| {
        let existing = repo.user_passkeys().list_by_user_id(user.id)?;
        let challenge = encode_base64url(&repo.random_bytes::<32>());
        let exclude = descriptors(&existing, "excludeCredential")?;
        let algorithms = SUPPORTED_ALGORITHMS.map(|alg| json!({ "alg": alg, "type": "public-key" }));
        let options = json!({
            "challenge": challenge,
            "rp": { "name": party.name, "id": party.id },
            "user": {
                "id": encode_base64url(user.id.to_string().as_bytes()),
                "name": user.username,
                "displayName": user.username,
            },
            "pubKeyCredParams": algorithms,
            "timeout": 60_000,
            "attestation": "none",
            "excludeCredentials": exclude,
            "authenticatorSelection": {
                "residentKey": "preferred",
                "userVerification": "preferred",
                "requireResidentKey": false,
            },
            "extensions": { "credProps": true },
            "hints": [],
        });
        let payload = json!({ "challenge": challenge });
        let challenge_key = keep_challenge(repo, "passkey-register", Some(user.id), &payload)?;
        Ok(json!({ "options": options, "challengeKey": challenge_key }))
    });
    ok(&response.await?)
}

/// The challenge that was kept, if there is one.
fn challenge_of(payload: &str) -> Option<String> {
    let payload: Value = serde_json::from_str(payload).ok()?;
    let challenge = payload["challenge"].as_str()?;
    (!challenge.is_empty()).then(|| challenge.to_owned())
}

/// As its message says at the bottom.
fn reason(error: &anyhow::Error) -> Fault {
    bad_request(error.root_cause().to_string())
}

pub async fn passkey_register_verify(
    State(control_plane): Service,
    caller: Caller,
    asked: Asked,
    Body(body): Body<PasskeyRegistration>,
) -> Answer {
    session_of(&caller)?;
    let user_id = caller.user.id;
    let party = RelyingParty::new(&control_plane.env, &asked)?;
    let passkey = control_plane.call(move |repo| {
        let now = repo.now_iso();
        let challenge = repo
            .auth_challenges()
            .get(&body.challenge_key, "passkey-register", &now)?
            .filter(|challenge| challenge.user_id == Some(user_id))
            .ok_or_else(|| bad_request("Passkey registration challenge expired; try again."))?;
        let register = || {
            let expected = Expected {
                challenge: &challenge_of(&challenge.payload).context("missing challenge")?,
                origin: &party.origin,
                rp_id: &party.id,
            };
            let registration = verify_registration(&body.response, &expected)?;
            repo.auth_challenges().delete(&body.challenge_key)?;
            repo.user_passkeys().create(&UserPasskeyInput {
                user_id,
                credential_id: registration.credential_id,
                public_key: encode_base64url(&registration.public_key),
                counter: registration.counter.into(),
                transports: registration.transports.map(|transports| transports.to_string()),
                aaguid: Some(registration.aaguid),
                name: body.name.unwrap_or_else(|| "Passkey".into()),
                rp_id: party.id.clone(),
                created_at: now,
                last_used_at: None,
                deleted_at: None,
            })
        };
        let registered: anyhow::Result<UserPasskey> = register();
        if registered.is_err() {
            repo.auth_challenges().delete(&body.challenge_key)?;
        }
        registered.map_err(|error| reason(&error))
    });
    created(&json!({ "passkey": passkey_metadata(&passkey.await?) }))
}

pub async fn own_passkeys(State(control_plane): Service, caller: Caller) -> Answer {
    session_of(&caller)?;
    let id = caller.user.id;
    let passkeys = control_plane
        .call(move |repo| Ok(repo.user_passkeys().list_by_user_id(id)?))
        .await?;
    ok(&passkeys_metadata(&passkeys))
}

pub async fn delete_own_passkey(State(control_plane): Service, caller: Caller, params: Params) -> Answer {
    session_of(&caller)?;
    let id = params.id("id").ok_or_else(|| bad_request("Invalid passkey id."))?;
    let user_id = caller.user.id;
    let is_deleted = control_plane.call(move |repo| Ok(repo.user_passkeys().delete_by_id(user_id, id)?));
    if !is_deleted.await? {
        return Err(not_found("Passkey not found."));
    }
    done()
}

pub async fn passkey_login_options(
    State(control_plane): Service,
    asked: Asked,
    Body(body): Body<PasskeyLogin>,
) -> Answer {
    let party = RelyingParty::new(&control_plane.env, &asked)?;
    let response = control_plane.call(move |repo| {
        let username = body.username.as_deref().map(trim).filter(|name| !name.is_empty());
        let user = match username {
            Some(username) => repo.users().find_by_username(username)?,
            None => None,
        };
        let passkeys = match &user {
            Some(user) => repo.user_passkeys().list_by_user_id(user.id)?,
            None => Vec::new(),
        };
        let user_id = user.map(|user| user.id);
        let challenge = encode_base64url(&repo.random_bytes::<32>());
        let mut options = json!({ "rpId": party.id, "challenge": challenge });
        if !passkeys.is_empty() {
            options["allowCredentials"] = descriptors(&passkeys, "allowCredential")?.into();
        }
        options["timeout"] = json!(60_000);
        options["userVerification"] = json!("preferred");
        let payload = json!({ "challenge": challenge, "userId": user_id });
        let challenge_key = keep_challenge(repo, "passkey-login", user_id, &payload)?;
        Ok(json!({ "options": options, "challengeKey": challenge_key }))
    });
    ok(&response.await?)
}

pub async fn passkey_login_verify(
    State(control_plane): Service,
    asked: Asked,
    Body(body): Body<PasskeyAssertion>,
) -> Answer {
    let party = RelyingParty::new(&control_plane.env, &asked)?;
    let response = control_plane.call(move |repo| {
        let now = repo.now_iso();
        let challenges = || repo.auth_challenges();
        let challenge = challenges()
            .get(&body.challenge_key, "passkey-login", &now)?
            .ok_or_else(|| bad_request("Passkey challenge expired; try again."))?;
        // It is good for one attempt, however that ends.
        challenges().delete(&body.challenge_key)?;
        let id = body.response["id"].as_str();
        let id = id.ok_or_else(|| bad_request("Invalid passkey response."))?;
        let passkey = repo.user_passkeys().find_by_credential_id(id)?;
        let is_theirs = |passkey: &UserPasskey| challenge.user_id.is_none_or(|user| user == passkey.user_id);
        let given = passkey.filter(is_theirs).zip(challenge_of(&challenge.payload));
        let (passkey, expected) = given.ok_or_else(|| bad_request("Passkey is not registered."))?;
        let user = repo.users().get_by_id(passkey.user_id)?;
        let user = user.ok_or_else(|| bad_request("Account not found."))?;
        let is_disabled = user.enabled == Some(false);
        if is_disabled && !can_reactivate(repo, &user)? {
            return Err(refused(StatusCode::FORBIDDEN, DISABLED));
        }
        let expected = Expected {
            challenge: &expected,
            origin: &party.origin,
            rp_id: &party.id,
        };
        let verify = || {
            let credential = Credential {
                public_key: &decode_forgiving_base64url(&passkey.public_key)?,
                counter: passkey.counter,
            };
            Ok::<_, anyhow::Error>(verify_authentication(&body.response, &expected, credential)?)
        };
        let verification = verify().map_err(|error| reason(&error))?;
        if !verification.verified {
            return Err(bad_request("Passkey could not be verified."));
        }
        repo.user_passkeys()
            .update_counter(passkey.id, verification.new_counter.into(), &now)?;
        if is_disabled {
            return Err(account_disabled(repo, &user, verification.user_verified)?);
        }
        // An authenticator that checked who holds it (by finger or PIN) is two
        // factors already; any other is one, and the code is asked for.
        Ok(complete_login_response(repo, &user, verification.user_verified)?)
    });
    ok(&response.await?)
}
