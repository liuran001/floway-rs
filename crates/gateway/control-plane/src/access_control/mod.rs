//! The rules of who may do what. Port of
//! `gateway/control-plane/src/access-control/routes.ts`.

pub mod check;
pub mod permission_view;
pub mod upstream_edit;

use std::collections::{HashMap, HashSet};

use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_access_control::{
    AccessEvaluation, AccessPermission, AccessPrincipal, AccessRecord, AccessRecordConflictError, AccessRecordInput,
    AccessResolution, AccessScope, Cap, PermissionDecision, shown_assignments,
};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::delegation::DEFAULT_RULE_ID;
use floway_gateway_repo::upstream_groups::UpstreamGroupWithMembers;
use floway_gateway_repo::upstreams::StoredUpstreamMeta;
use floway_gateway_repo::users::{GroupWithMembers, User};
use floway_gateway_runtime::Caller;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::http::{Answer, Body, Fault, Params, Service, bad_request, checked, created, done, not_found, ok, refused};
use crate::impact::Impact;
use crate::schemas;
use crate::users::preferences_by_user;
use crate::users::wire::{AdminWire, DirectoryWire};
pub use check::check_many;
use permission_view::{PermissionViewContext, can_view_principal, load_permission_view_context, members_by_group};
pub use upstream_edit::{
    UpstreamAccess, check_full_upstream_action, groups_to_create_in, may_create_upstreams, resolve_upstream_accesses,
    resolve_upstream_edit_level, seen_upstream_ids,
};

/// Whether `subject` may read an upstream or change something of it. There is
/// no difference for others between that and one that does not exist.
pub fn is_upstream_visible(repo: Ctx<'_>, subject: &User, upstream_id: &str) -> anyhow::Result<bool> {
    let ids = [upstream_id.to_owned()];
    let accesses = resolve_upstream_accesses(repo, subject, &ids)?;
    Ok(accesses.into_iter().any(UpstreamAccess::is_seen) && !repo.upstreams().get_meta_by_ids(&ids)?.is_empty())
}

const INVALID_ID: &str = "Invalid permission rule ID";
const NOT_FOUND: &str = "Permission rule not found";

#[derive(Deserialize)]
pub struct RecordBody(AccessRecordInput);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolveBody {
    principal: AccessPrincipal,
    scope: AccessScope,
    exclude_record_id: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReorderBody {
    expected_ids: Vec<i64>,
    ids: Vec<i64>,
}

checked! {
    RecordBody: schemas::access_record_body(),
    ResolveBody: schemas::resolve_access_body(),
    ReorderBody: schemas::reorder_access_records_body(),
}

pub fn check_principal(repo: Ctx<'_>, principal: &AccessPrincipal) -> Result<(), Fault> {
    let exists = match principal {
        AccessPrincipal::User { id } => repo.users().get_by_id(*id)?.is_some(),
        AccessPrincipal::Group { id } => repo.groups().get_by_id(*id)?.is_some(),
    };
    if exists {
        return Ok(());
    }
    Err(bad_request(format!(
        "Unknown {} principal {}",
        principal.kind(),
        principal.id()
    )))
}

fn check_scope(repo: Ctx<'_>, scope: &AccessScope) -> Result<(), Fault> {
    match scope.upstream_group_id() {
        Some(id) if repo.upstream_groups().get(id)?.is_none() => {
            Err(bad_request(format!("Unknown upstream group {id}")))
        }
        _ => Ok(()),
    }
}

struct PermissionSnapshot {
    context: PermissionViewContext,
    visible_records: Vec<AccessRecord>,
}

fn load_permission_snapshot(repo: Ctx<'_>, viewer: &User) -> Result<PermissionSnapshot, Fault> {
    let context = load_permission_view_context(repo, viewer)?;
    if !context.has_target() {
        return Err(refused(StatusCode::FORBIDDEN, "Permission view access required"));
    }
    let visible_records = repo
        .access_records()
        .list_by_principals(&context.visible_principals())?;
    Ok(PermissionSnapshot {
        context,
        visible_records,
    })
}

/// The accounts and groups that the visible rules speak of.
fn project_permission_directory(repo: Ctx<'_>, snapshot: &PermissionSnapshot, admin: bool) -> anyhow::Result<Value> {
    let PermissionViewContext {
        directory,
        user_ids,
        group_ids,
    } = &snapshot.context;
    let mut rendered_users: HashSet<i64> = user_ids.iter().copied().collect();
    let mut rendered_groups: HashSet<i64> = group_ids.iter().copied().collect();
    if !admin {
        for record in &snapshot.visible_records {
            match record.scope {
                AccessScope::User { user_id } => {
                    rendered_users.insert(user_id);
                }
                AccessScope::Group { group_id } => {
                    rendered_groups.insert(group_id);
                }
                _ => {}
            }
        }
    }
    let mut members = members_by_group(directory);
    let groups: Vec<GroupWithMembers> = directory
        .groups
        .iter()
        .filter(|group| rendered_groups.contains(&group.id))
        .map(|group| {
            let mut member_ids = members.remove(&group.id).unwrap_or_default();
            member_ids.retain(|user_id| admin || user_ids.contains(user_id));
            GroupWithMembers {
                group: group.clone(),
                member_ids,
            }
        })
        .collect();
    let mut groups_by_user: HashMap<i64, Vec<i64>> = HashMap::new();
    for group in &groups {
        for user_id in &group.member_ids {
            groups_by_user.entry(*user_id).or_default().push(group.group.id);
        }
    }
    let mut preferences = preferences_by_user(repo)?;
    let users = directory
        .users
        .iter()
        .filter(|user| rendered_users.contains(&user.id))
        .map(|user| AdminWire {
            user: DirectoryWire::new(user.clone(), preferences.remove(&user.id).unwrap_or_default()),
            sponsor: None,
            group_ids: groups_by_user.remove(&user.id).unwrap_or_default(),
        });
    // In the order of the directory, which `group_ids` need not be in.
    let shown_groups = directory.groups.iter().map(|group| group.id);
    let principal_group_ids: Vec<i64> = shown_groups.filter(|id| group_ids.contains(id)).collect();
    Ok(json!({
        "users": users.collect::<Vec<_>>(),
        "groups": groups,
        "principalUserIds": user_ids.iter().collect::<Vec<_>>(),
        "principalGroupIds": principal_group_ids,
    }))
}

fn permission_upstream_options(
    repo: Ctx<'_>,
    visible_records: &[AccessRecord],
    admin: bool,
) -> anyhow::Result<Vec<Value>> {
    let scopes = || visible_records.iter().map(|record| &record.scope);
    let all = admin || scopes().any(|scope| *scope == AccessScope::Upstreams);
    let ids: HashSet<&String> = scopes()
        .filter_map(|scope| match scope {
            AccessScope::Upstream { upstream_id } | AccessScope::UpstreamModel { upstream_id, .. } => Some(upstream_id),
            _ => None,
        })
        .collect();
    let mut visible = repo.upstreams().list_meta()?;
    visible.retain(|upstream| all || ids.contains(&upstream.id));
    let visible_ids: Vec<String> = visible.iter().map(|upstream| upstream.id.clone()).collect();
    let counts = repo.upstream_models().count_active_by_upstream(Some(&visible_ids))?;
    let counts: HashMap<String, Option<i64>> = counts.into_iter().collect();
    let option = |upstream: &StoredUpstreamMeta| {
        json!({
            "id": upstream.id,
            "name": upstream.name,
            "kind": upstream.kind,
            "enabled": upstream.enabled,
            "hue": upstream.hue,
            "modelCount": counts.get(&upstream.id).copied().flatten(),
        })
    };
    Ok(visible.iter().map(option).collect())
}

/// The groups of upstreams that the visible rules speak of, for an
/// administrator all, with those of their upstreams that are named anyway.
fn permission_upstream_groups(
    repo: Ctx<'_>,
    visible_records: &[AccessRecord],
    upstreams: &[Value],
    admin: bool,
) -> anyhow::Result<Vec<Value>> {
    let spoken_of = visible_records.iter();
    let spoken_of: HashSet<&str> = spoken_of
        .filter_map(|record| record.scope.upstream_group_id())
        .collect();
    let named: HashSet<&str> = upstreams
        .iter()
        .filter_map(|upstream| upstream["id"].as_str())
        .collect();
    let mut groups = repo.upstream_groups().list_with_members()?;
    groups.retain(|group| admin || spoken_of.contains(&*group.group.id));
    let wire = |group: &UpstreamGroupWithMembers| {
        let members = group.members.iter().map(|member| &*member.upstream_id);
        json!({
            "id": group.group.id,
            "name": group.group.name,
            "hue": group.group.hue,
            "upstreamIds": members.filter(|id| named.contains(id)).collect::<Vec<_>>(),
        })
    };
    Ok(groups.iter().map(wire).collect())
}

pub async fn list(State(control_plane): Service, caller: Caller) -> Answer {
    let records = control_plane.call(move |repo| {
        let snapshot = load_permission_snapshot(repo, &caller.user)?;
        Ok(snapshot.visible_records)
    });
    ok(&records.await?)
}

pub async fn permissions(State(control_plane): Service, caller: Caller) -> Answer {
    let data = control_plane.call(move |repo| {
        let snapshot = load_permission_snapshot(repo, &caller.user)?;
        let admin = caller.user.is_admin;
        let upstreams = permission_upstream_options(repo, &snapshot.visible_records, admin)?;
        let upstream_groups = permission_upstream_groups(repo, &snapshot.visible_records, &upstreams, admin)?;
        let directory = project_permission_directory(repo, &snapshot, admin)?;
        let mut data = json!({
            "records": snapshot.visible_records,
            "directory": directory,
            "upstreams": upstreams,
        });
        if !upstream_groups.is_empty() {
            data["upstreamGroups"] = upstream_groups.into();
        }
        Ok(data)
    });
    ok(&data.await?)
}

/// A rule that another one stands in the way of.
fn conflict(error: anyhow::Error) -> Fault {
    match error.downcast::<AccessRecordConflictError>() {
        Ok(conflict) => refused(StatusCode::CONFLICT, conflict.0),
        Err(error) => Fault::Internal(error),
    }
}

pub async fn create(
    State(control_plane): Service,
    impact: Impact,
    Body(RecordBody(input)): Body<RecordBody>,
) -> Answer {
    let record = control_plane.call(move |repo| {
        impact.watch(repo, || {
            check_principal(repo, &input.principal)?;
            check_scope(repo, &input.scope)?;
            repo.access_records().save(&input).map_err(conflict)
        })
    });
    created(&record.await?)
}

pub async fn update(
    State(control_plane): Service,
    params: Params,
    impact: Impact,
    Body(RecordBody(input)): Body<RecordBody>,
) -> Answer {
    let id = params.id("id").ok_or_else(|| bad_request(INVALID_ID))?;
    let record = control_plane.call(move |repo| {
        impact.watch(repo, || {
            check_principal(repo, &input.principal)?;
            check_scope(repo, &input.scope)?;
            let record = repo.access_records().replace(id, &input).map_err(conflict)?;
            record.ok_or_else(|| not_found(NOT_FOUND))
        })
    });
    ok(&record.await?)
}

pub async fn delete(State(control_plane): Service, params: Params, impact: Impact) -> Answer {
    let id = params.id("id").ok_or_else(|| bad_request(INVALID_ID))?;
    let deleted = control_plane.call(move |repo| impact.watch(repo, || Ok(repo.access_records().delete(id)?)));
    if deleted.await? {
        done()
    } else {
        Err(not_found(NOT_FOUND))
    }
}

fn resolution_wire(resolution: &AccessResolution, caps: &[(AccessPermission, Cap)]) -> Value {
    let decision = |decision: &PermissionDecision| match decision {
        PermissionDecision::Effective => json!({ "kind": "effective" }),
        PermissionDecision::Overridden { by } => json!({ "kind": "overridden", "by": **by }),
    };
    let stored = resolution.decisions.iter();
    let decisions = stored
        .filter(|decisions| decisions.record_id != DEFAULT_RULE_ID)
        .map(|decisions| {
            let permissions = decisions.permissions.iter();
            let permissions: Map<_, _> = permissions
                .map(|(permission, value)| (permission.name().to_owned(), decision(value)))
                .collect();
            json!({ "recordId": decisions.record_id, "permissions": permissions })
        });
    let records = resolution.records.iter().map(|record| &**record);
    let records = records.filter(|record| record.id != DEFAULT_RULE_ID);
    let mut wire = json!({
        "values": resolution.values,
        "records": records.collect::<Vec<_>>(),
        "decisions": decisions.collect::<Vec<_>>(),
    });
    if !caps.is_empty() {
        let cap = |cap: &Cap| match cap {
            Cap::Limit => json!({ "kind": "limit" }),
            Cap::Sponsor(user_id) => json!({ "kind": "sponsor", "userId": user_id }),
        };
        let caps = caps.iter();
        let caps: Map<_, _> = caps
            .map(|(permission, by)| (permission.name().to_owned(), cap(by)))
            .collect();
        wire["caps"] = caps.into();
    }
    wire
}

/// What an account or a group may do with something, and by which rules.
pub async fn resolve(State(control_plane): Service, caller: Caller, Body(body): Body<ResolveBody>) -> Answer {
    let ResolveBody {
        principal,
        scope,
        exclude_record_id,
    } = body;
    let resolution = control_plane.call(move |repo| {
        if !can_view_principal(repo, &caller.user, &principal)? {
            return Err(not_found("Principal not found"));
        }
        let (is_admin, group_ids, subject_user_id) = match principal {
            AccessPrincipal::User { id } => {
                let user = repo.users().get_by_id(id)?;
                let user = user.ok_or_else(|| not_found("user not found"))?;
                (user.is_admin, repo.groups().list_ids_by_user_id(id)?, Some(id))
            }
            AccessPrincipal::Group { id } => {
                let group = repo.groups().get_by_id(id)?;
                group.ok_or_else(|| not_found("group not found"))?;
                (false, Vec::new(), None)
            }
        };
        let is_own = matches!(scope, AccessScope::User { user_id } if Some(user_id) == subject_user_id);
        let evaluation = AccessEvaluation {
            target_groups: if is_own {
                group_ids.into_iter().collect()
            } else {
                HashSet::new()
            },
            subject_user_id,
        };
        let authority = match principal {
            AccessPrincipal::User { id } => repo.delegation().authority_without(id, exclude_record_id)?,
            AccessPrincipal::Group { id } => repo.delegation().authority_of_group(id, exclude_record_id)?,
        };
        let (resolution, caps) = authority.resolve(&scope, &evaluation);
        let resolution = shown_assignments(resolution, &scope, &evaluation, is_admin);
        Ok(resolution_wire(&resolution, if is_admin { &[] } else { &caps }))
    });
    ok(&resolution.await?)
}

pub async fn reorder(State(control_plane): Service, Body(body): Body<ReorderBody>) -> Answer {
    let records = control_plane.call(move |repo| {
        let first = match body.expected_ids.first() {
            Some(id) => repo.access_records().get_by_id(*id)?,
            None => None,
        };
        let first = first.map(|record| record.scope);
        let Some(boundary) = first.filter(|scope| scope.model().is_some()) else {
            return Err(refused(
                StatusCode::CONFLICT,
                "Only model-level rules within the same upstream can be reordered.",
            ));
        };
        let records = repo
            .access_records()
            .reorder_model(&boundary, &body.expected_ids, &body.ids)?;
        records.ok_or_else(|| {
            refused(
                StatusCode::CONFLICT,
                "Rules changed since last load. Refresh and try reordering again.",
            )
        })
    });
    ok(&json!({ "records": records.await? }))
}
