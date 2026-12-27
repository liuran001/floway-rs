//! Port of `gateway/control-plane/src/users/routes.ts`.

pub mod wire;

use std::collections::HashMap;

use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_access_control::AccessPrincipal;
use floway_gateway_contracts::preferences::UserPreferences;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::api_keys::ApiKey;
use floway_gateway_repo::delegation::Hold;
use floway_gateway_repo::server_secret::generate_server_secret;
use floway_gateway_repo::users::{NewUser, SEED_ADMIN_USER_ID, User, read_user_directory};
use floway_gateway_runtime::{AuthMethod, Caller};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::delegation::{is_enabled, is_held_back, resumed, sponsors, suspended};
use crate::http::{
    Answer, Body, Fault, Params, Service, Statements, bad_request, checked, created, done, not_found, ok, refused,
};
use crate::impact::Impact;
use crate::schemas;
use crate::shared::ids::{generate_api_key_token, random_uuid};
use crate::shared::passwords::{hash_password, verify_password};
use wire::{AdminWire, DirectoryWire};

pub const TAKEN: &str = "That username is already taken (usernames are case-insensitive).";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateUser {
    username: String,
    password: String,
    is_admin: Option<bool>,
    enabled: Option<bool>,
    group_ids: Option<Vec<i64>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateUser {
    username: Option<String>,
    password: Option<String>,
    is_admin: Option<bool>,
    enabled: Option<bool>,
    group_ids: Option<Vec<i64>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangePassword {
    current_password: String,
    new_password: String,
}

/// The preferences that a body gives; what it leaves out stays.
#[derive(Deserialize)]
pub struct PreferencesPatch(Value);

checked! {
    CreateUser: schemas::create_user_body(),
    UpdateUser: schemas::update_user_body(),
    ChangePassword: schemas::change_own_password_body(),
    PreferencesPatch: schemas::update_own_preferences_body(),
}

/// The preferences of everyone who has saved any.
pub fn preferences_by_user(repo: Ctx<'_>) -> anyhow::Result<HashMap<i64, UserPreferences>> {
    let rows = repo.user_preferences().list_all()?;
    Ok(rows.into_iter().map(|row| (row.user_id, row.preferences)).collect())
}

fn admin_wire(repo: Ctx<'_>, user: User) -> anyhow::Result<AdminWire> {
    let id = user.id;
    Ok(AdminWire {
        user: DirectoryWire::new(user, repo.user_preferences().get(id)?),
        group_ids: repo.groups().list_ids_by_user_id(id)?,
        sponsor: sponsors(repo)?.remove(&id),
    })
}

pub fn check_groups(repo: Ctx<'_>, ids: Option<&[i64]>) -> Result<(), Fault> {
    let Some(ids) = ids else { return Ok(()) };
    let known = repo.groups().list()?;
    let missing: Vec<String> = ids
        .iter()
        .filter(|id| !known.iter().any(|group| group.id == **id))
        .map(i64::to_string)
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(bad_request(format!("Unknown group ids: {}", missing.join(", "))))
}

pub async fn list(State(control_plane): Service) -> Answer {
    let users = control_plane.call(|repo| {
        let users = repo.users().list()?;
        let ids: Vec<i64> = users.iter().map(|user| user.id).collect();
        let mut groups: HashMap<i64, Vec<i64>> = repo.groups().list_ids_by_user_ids(&ids)?.into_iter().collect();
        let mut preferences = preferences_by_user(repo)?;
        let mut sponsors = sponsors(repo)?;
        let wire = |user: User| AdminWire {
            group_ids: groups.remove(&user.id).unwrap_or_default(),
            sponsor: sponsors.remove(&user.id),
            user: {
                let preferences = preferences.remove(&user.id).unwrap_or_default();
                DirectoryWire::new(user, preferences)
            },
        };
        Ok(users.into_iter().map(wire).collect::<Vec<_>>())
    });
    ok(&users.await?)
}

pub async fn directory(State(control_plane): Service) -> Answer {
    let directory = control_plane.call(|repo| {
        let directory = read_user_directory(&repo)?;
        let mut preferences = preferences_by_user(repo)?;
        let wire = |user: User| {
            let preferences = preferences.remove(&user.id).unwrap_or_default();
            DirectoryWire::new(user, preferences)
        };
        let mut told = json!({
            "users": directory.users.into_iter().map(wire).collect::<Vec<_>>(),
            "groups": directory.groups,
            "memberships": directory.memberships,
        });
        // Of this server only, and left out where there is nothing to tell.
        let sponsors = sponsors(repo)?;
        if !sponsors.is_empty() {
            told["sponsors"] = json!(sponsors.values().collect::<Vec<_>>());
        }
        let owners = repo.delegation().group_owners()?;
        if !owners.is_empty() {
            told["groupOwners"] = json!(owners);
        }
        Ok(told)
    });
    ok(&directory.await?)
}

/// Adds an account that signs in with a password, with a first API key.
pub fn create_account(repo: Ctx<'_>, template: &NewUser) -> anyhow::Result<User> {
    let user = repo.users().create_new_user(template)?;
    // Access comes from the groups picked here and from rules that an
    // operator writes, never from a grant nobody chose.
    repo.api_keys().save(&ApiKey {
        id: random_uuid(&repo),
        user_id: user.id,
        name: "Default".into(),
        key: generate_api_key_token(&repo),
        server_secret: generate_server_secret(&repo),
        created_at: repo.now_iso(),
        last_used_at: None,
        enabled: true,
        upstream_ids: None,
        deleted_at: None,
        dump_retention_seconds: None,
    })?;
    Ok(user)
}

pub async fn create(State(control_plane): Service, Body(body): Body<CreateUser>) -> Answer {
    let user = control_plane.blocking(move |database| {
        database.call(|repo| {
            check_groups(repo, body.group_ids.as_deref())?;
            match repo.users().find_by_username(&body.username)? {
                Some(_) => Err(bad_request(TAKEN)),
                None => Ok(()),
            }
        })?;
        let password_hash = hash_password(&body.password, database.0.random_bytes());
        database.call(|repo| {
            let user = create_account(
                repo,
                &NewUser {
                    username: body.username.clone(),
                    password_hash: Some(password_hash),
                    is_admin: body.is_admin.unwrap_or(false),
                    enabled: Some(body.enabled.unwrap_or(true)),
                    created_at: repo.now_iso(),
                    deleted_at: None,
                    password_change_required: None,
                },
            )?;
            if let Some(groups) = &body.group_ids {
                repo.groups().replace_user_groups(user.id, groups)?;
            }
            Ok(admin_wire(repo, user)?)
        })
    });
    created(&json!({ "user": user.await? }))
}

/// Refuses what would lock an administrator out, then a name that is taken.
fn check_update(repo: Ctx<'_>, existing: &User, actor: i64, body: &UpdateUser) -> Result<(), Fault> {
    let id = existing.id;
    check_groups(repo, body.group_ids.as_deref())?;
    let refusal = if id == SEED_ADMIN_USER_ID && body.is_admin == Some(false) {
        "Cannot remove administrator access from the primary administrator."
    } else if id == actor && body.is_admin == Some(false) {
        "You cannot remove your own administrator access."
    } else if id == SEED_ADMIN_USER_ID && body.enabled == Some(false) {
        "The primary administrator cannot be disabled."
    } else if id == actor && body.enabled == Some(false) {
        "You cannot disable your own account."
    } else if body.enabled == Some(true) && !is_enabled(existing) && is_held_back(repo, id)? {
        "The account above this one is disabled or deleted. Move this one away from it first."
    } else {
        let Some(username) = body.username.as_ref().filter(|name| **name != existing.username) else {
            return Ok(());
        };
        match repo.users().find_by_username(username)? {
            Some(other) if other.id != id => TAKEN,
            _ => return Ok(()),
        }
    };
    Err(bad_request(refusal))
}

pub async fn update(
    State(control_plane): Service,
    caller: Caller,
    params: Params,
    impact: Impact,
    Body(body): Body<UpdateUser>,
) -> Answer {
    let id = params.id("id").ok_or_else(|| bad_request("Invalid user ID"))?;
    let user = control_plane.blocking(move |database: &Statements<'_>| {
        let existing = database.call(|repo| {
            let existing = repo.users().get_by_id(id)?;
            let existing = existing.ok_or_else(|| not_found("User not found"))?;
            check_update(repo, &existing, caller.user.id, &body)?;
            Ok(existing)
        })?;
        let was_enabled = is_enabled(&existing);
        let mut next = existing;
        if let Some(username) = body.username {
            next.username = username;
        }
        if let Some(password) = &body.password {
            next.password_hash = Some(hash_password(password, database.0.random_bytes()));
            next.password_change_required = Some(false);
        }
        if let Some(is_admin) = body.is_admin {
            next.is_admin = is_admin;
        }
        if let Some(enabled) = body.enabled {
            next.enabled = Some(enabled);
        }
        database.call(|repo| {
            impact.watch(repo, || {
                repo.users().save(&next, body.group_ids.as_deref())?;
                let mut stopped = Vec::new();
                if body.enabled == Some(false) {
                    if was_enabled {
                        stopped = suspended(repo, id, Hold::None)?;
                    }
                } else if body.password.is_some() {
                    match caller.session_id() {
                        Some(session) => repo.sessions().delete_by_user_id_except(id, session)?,
                        None => repo.sessions().delete_by_user_id(id)?,
                    };
                }
                if body.enabled == Some(true) && !was_enabled {
                    resumed(repo, id)?;
                }
                Ok((admin_wire(repo, next)?, stopped))
            })
        })
    });
    let (user, stopped) = user.await?;
    for key in stopped {
        control_plane.dumps.broker.close(&key);
    }
    ok(&user)
}

pub async fn delete(State(control_plane): Service, caller: Caller, params: Params, impact: Impact) -> Answer {
    let id = params.id("id").ok_or_else(|| bad_request("Invalid user ID"))?;
    if id == SEED_ADMIN_USER_ID {
        return Err(bad_request("The default administrator cannot be deleted."));
    }
    if id == caller.user.id {
        return Err(bad_request("You cannot delete yourself."));
    }
    let stopped = control_plane.call(move |repo| {
        impact.watch(repo, || {
            let stopped = suspended(repo, id, Hold::None)?;
            repo.api_keys().soft_delete_by_user_id(id)?;
            repo.groups().delete_memberships_by_user_id(id)?;
            let principal = AccessPrincipal::User { id };
            repo.access_records().delete_by_principal(&principal)?;
            repo.delegation().delete_grant(&principal)?;
            repo.oauth_identities().delete_by_user_id(id)?;
            repo.user_totp().delete(id)?;
            repo.user_recovery_codes().delete_by_user_id(id)?;
            repo.user_passkeys().delete_by_user_id(id)?;
            match repo.users().soft_delete(id)? {
                true => Ok(stopped),
                false => Err(not_found("User not found")),
            }
        })
    });
    for key in stopped.await? {
        control_plane.dumps.broker.close(&key);
    }
    done()
}

pub async fn update_own_preferences(
    State(control_plane): Service,
    caller: Caller,
    Body(PreferencesPatch(patch)): Body<PreferencesPatch>,
) -> Answer {
    if caller.method() == AuthMethod::ApiKey {
        return Err(refused(
            StatusCode::UNAUTHORIZED,
            "Preferences require a signed-in dashboard session or admin key",
        ));
    }
    let id = caller.user.id;
    let preferences = control_plane.call(move |repo| {
        let mut next = serde_json::to_value(repo.user_preferences().get(id)?)?;
        if let (Value::Object(next), Value::Object(patch)) = (&mut next, patch) {
            next.extend(patch);
        }
        let next: UserPreferences = serde_json::from_value(next)?;
        repo.user_preferences().save(id, &next)?;
        Ok(next)
    });
    ok(&json!({ "preferences": preferences.await? }))
}

/// Refusals are 400s: the session is fine, and the dashboard takes a 401 for
/// one that has expired.
pub async fn change_own_password(
    State(control_plane): Service,
    caller: Caller,
    Body(body): Body<ChangePassword>,
) -> Answer {
    if caller.session_id().is_none() {
        return Err(refused(
            StatusCode::UNAUTHORIZED,
            "Changing your password requires a signed-in dashboard session",
        ));
    }
    let changed = control_plane.blocking(move |database| {
        let user = &*caller.user;
        let hash = user
            .password_hash
            .as_ref()
            .ok_or_else(|| bad_request("This account has no password set; ask an admin to reset it."))?;
        if !verify_password(&body.current_password, hash)? {
            return Err(bad_request("Current password is incorrect"));
        }
        if body.new_password == body.current_password {
            return Err(bad_request(
                "New password must be different from your current password.",
            ));
        }
        let next = User {
            password_hash: Some(hash_password(&body.new_password, database.0.random_bytes())),
            password_change_required: Some(false),
            ..user.clone()
        };
        database.call(|repo| {
            repo.users().save(&next, None)?;
            let session = caller.session_id().unwrap_or_default();
            Ok(repo.sessions().delete_by_user_id_except(user.id, session)?)
        })
    });
    changed.await?;
    done()
}
