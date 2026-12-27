//! The accounts under the caller: whom it invites, the groups it keeps for them
//! and what it lets them use of what it may use itself. Of this server only.

use std::collections::BTreeSet;

use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_access_control::ModelLimit;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::delegation::{GroupOwner, Hold, InvitationAllowance, Sponsorship};
use floway_gateway_repo::invitation_codes::{InvitationCode, NewAccountAccess};
use floway_gateway_repo::users::{Group, User};
use floway_gateway_runtime::{AuthMethod, Caller};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::delegation::{has_room_below, is_enabled, is_held_back, is_offered, resumed, suspended};
use crate::groups;
use crate::http::{
    Answer, Body, Fault, Params, Service, atomically, bad_request, checked, created, done, forbidden, not_found, ok,
    present, refused,
};
use crate::impact::usable_models;
use crate::invitation_codes::{draw_code, expiry};
use crate::schemas;
use crate::shared::ids::short_id;

const MAX_GROUPS: usize = 100;
const NO_CODE: &str = "Invitation code not found";
const NO_GROUP: &str = "Group not found";
const NO_MEMBER: &str = "Account not found";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMember {
    /// Of those that the caller may give.
    group_ids: Option<Vec<i64>>,
    enabled: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    limit: Option<Option<ModelLimit>>,
}

#[derive(Deserialize)]
pub struct CreateGroup {
    name: String,
    hue: i64,
    limit: Option<ModelLimit>,
}

#[derive(Deserialize)]
pub struct UpdateGroup {
    name: Option<String>,
    hue: Option<i64>,
    #[serde(default, deserialize_with = "present")]
    limit: Option<Option<ModelLimit>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCode {
    max_uses: Option<i64>,
    valid_for_seconds: Option<i64>,
    /// `None`: the groups that the caller is in when someone registers.
    group_id: Option<i64>,
    #[serde(default)]
    note: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCode {
    #[serde(default, deserialize_with = "present")]
    max_uses: Option<Option<i64>>,
    #[serde(default, deserialize_with = "present")]
    valid_for_seconds: Option<Option<i64>>,
    #[serde(default, deserialize_with = "present")]
    group_id: Option<Option<i64>>,
    note: Option<String>,
}

checked! {
    UpdateMember: schemas::update_team_member_body(),
    CreateGroup: schemas::create_team_group_body(),
    UpdateGroup: schemas::update_team_group_body(),
    CreateCode: schemas::create_team_code_body(),
    UpdateCode: schemas::update_team_code_body(),
}

/// Whether the page about these accounts has anything to offer.
pub fn has_team(repo: Ctx<'_>, user: &User) -> anyhow::Result<bool> {
    let delegation = repo.delegation();
    let owns_group = || -> anyhow::Result<bool> { Ok(!owned_groups(repo, user.id)?.is_empty()) };
    Ok(delegation.allowance(user.id)?.is_some() || !delegation.directly_below(user.id)?.is_empty() || owns_group()?)
}

fn owned_groups(repo: Ctx<'_>, user_id: i64) -> anyhow::Result<Vec<GroupOwner>> {
    let mut owned = repo.delegation().group_owners()?;
    owned.retain(|owner| owner.owner_id == user_id);
    Ok(owned)
}

/// An API key stands for no one at a dashboard.
fn check_session(caller: &Caller) -> Result<(), Fault> {
    match caller.method() {
        AuthMethod::ApiKey => Err(refused(
            StatusCode::UNAUTHORIZED,
            "Managing accounts requires a signed-in dashboard session",
        )),
        _ => Ok(()),
    }
}

fn check_allowance(repo: Ctx<'_>, user: &User) -> Result<InvitationAllowance, Fault> {
    let allowance = repo.delegation().allowance(user.id)?;
    allowance.ok_or_else(|| forbidden("You may not invite others."))
}

/// Only those who may use the page may keep groups.
fn check_team(repo: Ctx<'_>, user: &User) -> Result<(), Fault> {
    match has_team(repo, user)? {
        true => Ok(()),
        false => Err(forbidden("You may not invite others.")),
    }
}

fn check_owned(repo: Ctx<'_>, user_id: i64, group_id: i64) -> Result<GroupOwner, Fault> {
    let owner = repo.delegation().group_owner(group_id)?;
    let owner = owner.filter(|owner| owner.owner_id == user_id);
    owner.ok_or_else(|| not_found(NO_GROUP))
}

/// The groups that the caller may put accounts into: those it keeps for them
/// and those that it is in itself.
fn given_groups(repo: Ctx<'_>, user_id: i64) -> anyhow::Result<Vec<i64>> {
    let mut groups = repo.groups().list_ids_by_user_id(user_id)?;
    groups.extend(owned_groups(repo, user_id)?.iter().map(|owner| owner.group_id));
    Ok(groups)
}

fn group_wire(owner: &GroupOwner, group: &Group) -> Value {
    json!({
        "id": group.id,
        "name": group.name,
        "hue": group.hue,
        "limit": owner.limit,
        "createdAt": group.created_at,
    })
}

fn code_wire(repo: Ctx<'_>, code: &InvitationCode) -> anyhow::Result<Value> {
    let is_usable = !code.is_expired(&repo.now_iso()) && !code.is_used_up() && is_offered(repo, code)?;
    Ok(json!({
        "id": code.id,
        "code": code.code,
        "maxUses": code.max_uses,
        "expiresAt": code.expires_at,
        "groupId": code.group_id,
        "note": code.note,
        "createdAt": code.created_at,
        "useCount": code.use_count,
        "usable": is_usable,
    }))
}

pub async fn get(State(control_plane): Service, caller: Caller) -> Answer {
    check_session(&caller)?;
    let team = control_plane.call(move |repo| {
        let user = &caller.user;
        let delegation = repo.delegation();
        let groups = repo.groups().list()?;
        let given = given_groups(repo, user.id)?;
        let mut members = Vec::new();
        for id in delegation.below(user.id)? {
            let member = repo.users().get_by_id(id)?;
            let Some((member, sponsorship)) = member.zip(delegation.sponsorship(id)?) else {
                continue;
            };
            let mut group_ids = repo.groups().list_ids_by_user_id(id)?;
            // What an administrator put it into beyond that is not the caller's to know.
            group_ids.retain(|id| given.contains(id));
            let is_direct = sponsorship.sponsor_id == user.id;
            members.push(json!({
                "id": id,
                "username": member.username,
                "enabled": is_enabled(&member),
                "hold": sponsorship.hold,
                "sponsorId": sponsorship.sponsor_id,
                "joinedAt": sponsorship.created_at,
                "groupIds": if is_direct { group_ids } else { Vec::new() },
                "limit": sponsorship.limit.filter(|_| is_direct),
            }));
        }
        let owned = owned_groups(repo, user.id)?;
        let find = |id: i64| groups.iter().find(|group| group.id == id);
        let own_groups = repo.groups().list_ids_by_user_id(user.id)?;
        let own_groups = own_groups.into_iter().filter_map(find);
        let mut codes = repo.invitation_codes().list()?;
        codes.retain(|code| code.created_by == Some(user.id));
        let codes: anyhow::Result<Vec<Value>> = codes.iter().map(|code| code_wire(repo, code)).collect();
        Ok(json!({
            "allowance": delegation.allowance(user.id)?,
            "members": members,
            "groups": owned
                .iter()
                .filter_map(|owner| Some(group_wire(owner, find(owner.group_id)?)))
                .collect::<Vec<_>>(),
            "ownGroups": own_groups
                .map(|group| json!({ "id": group.id, "name": group.name, "hue": group.hue }))
                .collect::<Vec<_>>(),
            "codes": codes?,
            "models": usable_models(repo, user)?,
        }))
    });
    ok(&team.await?)
}

// --- Members ---

pub async fn update_member(
    State(control_plane): Service,
    caller: Caller,
    params: Params,
    Body(body): Body<UpdateMember>,
) -> Answer {
    check_session(&caller)?;
    let id = params.id("id").ok_or_else(|| not_found(NO_MEMBER))?;
    let keys = control_plane.call(move |repo| {
        atomically(repo, || {
            let delegation = repo.delegation();
            let owner = caller.user.id;
            if !delegation.below(owner)?.contains(&id) {
                return Err(not_found(NO_MEMBER));
            }
            let member = repo.users().get_by_id(id)?.ok_or_else(|| not_found(NO_MEMBER))?;
            let sponsorship = delegation.sponsorship(id)?.ok_or_else(|| not_found(NO_MEMBER))?;
            if (body.group_ids.is_some() || body.limit.is_some()) && sponsorship.sponsor_id != owner {
                return Err(forbidden(
                    "Only the account directly above this one sets what it may use.",
                ));
            }
            if let Some(group_ids) = &body.group_ids {
                let given: BTreeSet<i64> = given_groups(repo, owner)?.into_iter().collect();
                if let Some(other) = group_ids.iter().find(|id| !given.contains(id)) {
                    return Err(bad_request(format!("Unknown group ids: {other}")));
                }
                for group in given {
                    repo.groups().set_member(group, id, group_ids.contains(&group))?;
                }
            }
            let hold = sponsorship.hold;
            if let Some(limit) = body.limit {
                delegation.save_sponsorship(&Sponsorship { limit, ..sponsorship })?;
            }
            let keys = match body.enabled {
                Some(enabled) if enabled != is_enabled(&member) => {
                    if enabled && is_held_back(repo, id)? {
                        return Err(bad_request("The account above this one is disabled."));
                    }
                    if enabled && hold != Hold::ByAbove {
                        return Err(forbidden("Only an administrator can enable this account again."));
                    }
                    repo.users().save(
                        &User {
                            enabled: Some(enabled),
                            ..member
                        },
                        None,
                    )?;
                    match enabled {
                        true => resumed(repo, id).map(|()| Vec::new())?,
                        false => suspended(repo, id, Hold::ByAbove)?,
                    }
                }
                _ => Vec::new(),
            };
            Ok(keys)
        })
    });
    for key in keys.await? {
        control_plane.dumps.broker.close(&key);
    }
    done()
}

// --- Groups ---

pub async fn create_group(State(control_plane): Service, caller: Caller, Body(body): Body<CreateGroup>) -> Answer {
    check_session(&caller)?;
    let group = control_plane.call(move |repo| {
        atomically(repo, || {
            check_team(repo, &caller.user)?;
            if owned_groups(repo, caller.user.id)?.len() >= MAX_GROUPS {
                return Err(bad_request(format!("You cannot have more than {MAX_GROUPS} groups.")));
            }
            groups::check_name(repo, &body.name, None)?;
            let group = repo.groups().create(&body.name, body.hue)?;
            let owner = GroupOwner {
                group_id: group.id,
                owner_id: caller.user.id,
                limit: body.limit,
            };
            repo.delegation().save_group_owner(&owner)?;
            Ok(group_wire(&owner, &group))
        })
    });
    created(&group.await?)
}

pub async fn update_group(
    State(control_plane): Service,
    caller: Caller,
    params: Params,
    Body(body): Body<UpdateGroup>,
) -> Answer {
    check_session(&caller)?;
    let id = params.id("id").ok_or_else(|| not_found(NO_GROUP))?;
    let group = control_plane.call(move |repo| {
        atomically(repo, || {
            let mut owner = check_owned(repo, caller.user.id, id)?;
            let mut group = repo.groups().get_by_id(id)?.ok_or_else(|| not_found(NO_GROUP))?;
            if let Some(name) = body.name {
                groups::check_name(repo, &name, Some(id))?;
                group.name = name;
            }
            group.hue = body.hue.unwrap_or(group.hue);
            repo.groups().save(&group)?;
            if let Some(limit) = body.limit {
                owner.limit = limit;
                repo.delegation().save_group_owner(&owner)?;
            }
            Ok(group_wire(&owner, &group))
        })
    });
    ok(&group.await?)
}

pub async fn delete_group(State(control_plane): Service, caller: Caller, params: Params) -> Answer {
    check_session(&caller)?;
    let id = params.id("id").ok_or_else(|| not_found(NO_GROUP))?;
    let deleted = control_plane.call(move |repo| {
        atomically(repo, || {
            check_owned(repo, caller.user.id, id)?;
            Ok(groups::remove(repo, id)?)
        })
    });
    deleted.await?;
    done()
}

// --- Invitation codes ---

fn check_code(repo: Ctx<'_>, user: &User, code: &InvitationCode) -> Result<(), Fault> {
    let allowance = check_allowance(repo, user)?;
    if let Some(most) = allowance.max_uses
        && code.max_uses.is_none_or(|max_uses| max_uses > most)
    {
        return Err(bad_request(format!(
            "A code of yours may be used {most} times at most."
        )));
    }
    if let Some(group_id) = code.group_id {
        check_owned(repo, user.id, group_id)?;
    }
    Ok(())
}

pub async fn create_code(State(control_plane): Service, caller: Caller, Body(body): Body<CreateCode>) -> Answer {
    check_session(&caller)?;
    let code = control_plane.call(move |repo| {
        atomically(repo, || {
            let user = &caller.user;
            let allowance = check_allowance(repo, user)?;
            if !has_room_below(repo, user.id)? {
                return Err(forbidden("There are too many accounts above you to invite others."));
            }
            let created_at = repo.now_iso();
            if let Some(max_codes) = allowance.max_codes {
                let mut codes = repo.invitation_codes().list()?;
                codes.retain(|code| {
                    code.created_by == Some(user.id) && !code.is_expired(&created_at) && !code.is_used_up()
                });
                if codes.len() as i64 >= max_codes {
                    return Err(bad_request(format!(
                        "You cannot have more than {max_codes} usable codes at a time."
                    )));
                }
            }
            let code = InvitationCode {
                id: short_id(&repo, "invite"),
                code: draw_code(repo),
                max_uses: body.max_uses,
                expires_at: expiry(&created_at, body.valid_for_seconds)?,
                allows_registration: true,
                allows_reactivation: false,
                // What the account that made it gives comes on top, and nothing
                // where that is no longer known.
                access: Some(NewAccountAccess::default()),
                note: body.note,
                created_at,
                use_count: 0,
                user_count: 0,
                created_by: Some(user.id),
                group_id: body.group_id,
            };
            check_code(repo, user, &code)?;
            repo.invitation_codes().save(&code)?;
            Ok(code_wire(repo, &code)?)
        })
    });
    created(&code.await?)
}

fn own_code(repo: Ctx<'_>, user_id: i64, id: &str) -> Result<InvitationCode, Fault> {
    let code = repo.invitation_codes().get(id)?;
    let code = code.filter(|code| code.created_by == Some(user_id));
    code.ok_or_else(|| not_found(NO_CODE))
}

pub async fn update_code(
    State(control_plane): Service,
    caller: Caller,
    params: Params,
    Body(body): Body<UpdateCode>,
) -> Answer {
    check_session(&caller)?;
    let id = params.get("id").to_owned();
    let code = control_plane.call(move |repo| {
        atomically(repo, || {
            let mut code = own_code(repo, caller.user.id, &id)?;
            if let Some(max_uses) = body.max_uses {
                code.max_uses = max_uses;
            }
            if let Some(valid_for_seconds) = body.valid_for_seconds {
                code.expires_at = expiry(&code.created_at, valid_for_seconds)?;
            }
            if let Some(group_id) = body.group_id {
                code.group_id = group_id;
            }
            if let Some(note) = body.note {
                code.note = note;
            }
            check_code(repo, &caller.user, &code)?;
            repo.invitation_codes().save(&code)?;
            Ok(code_wire(repo, &code)?)
        })
    });
    ok(&code.await?)
}

pub async fn delete_code(State(control_plane): Service, caller: Caller, params: Params) -> Answer {
    check_session(&caller)?;
    let id = params.get("id").to_owned();
    let deleted = control_plane.call(move |repo| {
        own_code(repo, caller.user.id, &id)?;
        Ok(repo.invitation_codes().delete(&id)?)
    });
    deleted.await?;
    done()
}

/// Who registered with the code, and when.
pub async fn list_uses(State(control_plane): Service, caller: Caller, params: Params) -> Answer {
    check_session(&caller)?;
    let id = params.get("id").to_owned();
    let uses = control_plane.call(move |repo| {
        own_code(repo, caller.user.id, &id)?;
        Ok(repo.invitation_codes().list_uses(&id)?)
    });
    ok(&uses.await?)
}
