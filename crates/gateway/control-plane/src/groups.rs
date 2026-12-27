//! Port of `gateway/control-plane/src/groups/routes.ts`.

use std::collections::HashMap;

use axum::extract::State;
use floway_gateway_access_control::{AccessPrincipal, ModelLimit};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::delegation::GroupOwner;
use floway_gateway_repo::users::{Group, GroupWithMembers};
use serde::{Deserialize, Serialize};

use crate::http::{Answer, Body, Fault, Params, Service, bad_request, checked, created, done, not_found, ok};
use crate::impact::Impact;
use crate::schemas;

const TAKEN: &str = "That group name is already taken (names are case-insensitive).";
const INVALID_ID: &str = "Invalid group ID";
const NOT_FOUND: &str = "Group not found";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateGroup {
    name: String,
    hue: i64,
    member_ids: Option<Vec<i64>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateGroup {
    name: Option<String>,
    hue: Option<i64>,
    member_ids: Option<Vec<i64>>,
}

checked! {
    CreateGroup: schemas::create_group_body(),
    UpdateGroup: schemas::update_group_body(),
}

fn check_members(repo: Ctx<'_>, ids: &[i64]) -> Result<(), Fault> {
    let known = repo.users().list()?;
    let missing: Vec<String> = ids
        .iter()
        .filter(|id| !known.iter().any(|user| user.id == **id))
        .map(i64::to_string)
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(bad_request(format!("Unknown user ids: {}", missing.join(", "))))
}

/// A group as administrators see it.
#[derive(Serialize)]
pub struct GroupWire {
    #[serde(flatten)]
    group: GroupWithMembers,
    /// The account that keeps it for those below itself, and what it lets them
    /// use. Left out of the groups that administrators keep.
    #[serde(skip_serializing_if = "Option::is_none")]
    owner: Option<OwnerWire>,
}

#[derive(Serialize)]
struct OwnerWire {
    id: i64,
    limit: Option<ModelLimit>,
}

impl OwnerWire {
    fn new(owner: GroupOwner) -> Self {
        Self {
            id: owner.owner_id,
            limit: owner.limit,
        }
    }
}

fn wire(repo: Ctx<'_>, group: Group) -> anyhow::Result<GroupWire> {
    let member_ids = repo.groups().list_member_ids(group.id)?;
    let owner = repo.delegation().group_owner(group.id)?;
    Ok(GroupWire {
        group: GroupWithMembers { group, member_ids },
        owner: owner.map(OwnerWire::new),
    })
}

/// Refuses a name that another group than `id` has.
pub fn check_name(repo: Ctx<'_>, name: &str, id: Option<i64>) -> Result<(), Fault> {
    match repo.groups().find_by_name(name)? {
        Some(other) if Some(other.id) != id => Err(bad_request(TAKEN)),
        _ => Ok(()),
    }
}

/// Deletes a group with what is said of it.
pub fn remove(repo: Ctx<'_>, id: i64) -> anyhow::Result<()> {
    let principal = AccessPrincipal::Group { id };
    repo.access_records().delete_by_principal(&principal)?;
    repo.delegation().delete_grant(&principal)?;
    repo.groups().soft_delete(id)?;
    Ok(())
}

pub async fn list(State(control_plane): Service) -> Answer {
    let groups = control_plane.call(|repo| {
        let groups = repo.groups().list()?;
        let mut memberships: HashMap<i64, Vec<i64>> = repo.groups().list_memberships()?.into_iter().collect();
        let owners = repo.delegation().group_owners()?.into_iter();
        let mut owners: HashMap<i64, GroupOwner> = owners.map(|owner| (owner.group_id, owner)).collect();
        let groups = groups.into_iter().map(|group| GroupWire {
            owner: owners.remove(&group.id).map(OwnerWire::new),
            group: GroupWithMembers {
                member_ids: memberships.remove(&group.id).unwrap_or_default(),
                group,
            },
        });
        Ok(groups.collect::<Vec<_>>())
    });
    ok(&groups.await?)
}

pub async fn create(State(control_plane): Service, Body(body): Body<CreateGroup>) -> Answer {
    let group = control_plane.call(move |repo| {
        check_name(repo, &body.name, None)?;
        let members = body.member_ids.unwrap_or_default();
        check_members(repo, &members)?;
        let group = repo.groups().create(&body.name, body.hue)?;
        repo.groups().replace_members(group.id, &members)?;
        Ok(wire(repo, group)?)
    });
    created(&group.await?)
}

pub async fn update(
    State(control_plane): Service,
    params: Params,
    impact: Impact,
    Body(body): Body<UpdateGroup>,
) -> Answer {
    let id = params.id("id").ok_or_else(|| bad_request(INVALID_ID))?;
    let group = control_plane.call(move |repo| {
        impact.watch(repo, || {
            let existing = repo.groups().get_by_id(id)?;
            let mut group = existing.ok_or_else(|| not_found(NOT_FOUND))?;
            if let Some(name) = body.name.filter(|name| *name != group.name) {
                check_name(repo, &name, Some(id))?;
                group.name = name;
            }
            if let Some(members) = &body.member_ids {
                check_members(repo, members)?;
            }
            group.hue = body.hue.unwrap_or(group.hue);
            repo.groups().save(&group)?;
            if let Some(members) = &body.member_ids {
                repo.groups().replace_members(id, members)?;
            }
            Ok(wire(repo, group)?)
        })
    });
    ok(&group.await?)
}

pub async fn delete(State(control_plane): Service, params: Params, impact: Impact) -> Answer {
    let id = params.id("id").ok_or_else(|| bad_request(INVALID_ID))?;
    let deleted = control_plane.call(move |repo| {
        impact.watch(repo, || match repo.groups().get_by_id(id)? {
            Some(_) => Ok(remove(repo, id)?),
            None => Err(not_found(NOT_FOUND)),
        })
    });
    deleted.await?;
    done()
}

async fn set_member(State(control_plane): Service, params: Params, impact: Impact, included: bool) -> Answer {
    let (Some(id), Some(user_id)) = (params.id("id"), params.id("userId")) else {
        return Err(bad_request("Invalid group or user ID"));
    };
    let set = control_plane.call(move |repo| {
        impact.watch(repo, || {
            if repo.groups().get_by_id(id)?.is_none() {
                return Err(not_found(NOT_FOUND));
            }
            if repo.users().get_by_id(user_id)?.is_none() {
                return Err(not_found("User not found"));
            }
            Ok(repo.groups().set_member(id, user_id, included)?)
        })
    });
    set.await?;
    done()
}

pub async fn add_member(control_plane: Service, params: Params, impact: Impact) -> Answer {
    set_member(control_plane, params, impact, true).await
}

pub async fn remove_member(control_plane: Service, params: Params, impact: Impact) -> Answer {
    set_member(control_plane, params, impact, false).await
}
