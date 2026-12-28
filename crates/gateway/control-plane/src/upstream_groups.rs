//! Groups of upstreams: rules speak of one as of a single upstream, and the
//! upstreams of one kind in it may share parts of their configuration. A group
//! may also spread requests over its upstreams at random. Of this server only.
//!
//! A shared part is stored with the group and written into each upstream that
//! takes it, so that a request reads the upstreams alone. It has no form of its
//! own: an edit of that part of any of these upstreams is one of them all.

use std::collections::{HashMap, HashSet};

use axum::extract::State;
use floway_gateway_access_control::UpstreamEditLevel;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::upstream_groups::{
    GroupRouting, SharedSection, UpstreamGroup, UpstreamGroupMember, UpstreamGroupWithMembers,
};
use floway_gateway_repo::upstreams::StoredUpstreamRecord;
use floway_gateway_repo::users::User;
use floway_gateway_runtime::Caller;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::record::UpstreamRecord;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::access_control::{groups_to_create_in, resolve_upstream_accesses};
use crate::http::{
    Answer, Body, Fault, Params, Service, atomically, bad_request, checked, created, done, forbidden, not_found, ok,
};
use crate::impact::Impact;
use crate::schemas;
use crate::shared::ids::short_id;
use crate::shared::save_upstreams::{Saved, replace_upstream};
use crate::upstreams::{Vendors, edited, is_known_egress, known_proxy_ids, stored_manual_models};

const NOT_FOUND: &str = "Upstream group not found";
const TAKEN: &str = "That upstream group name is already taken (names are case-insensitive).";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateGroup {
    name: String,
    hue: i64,
    #[serde(default)]
    members: Vec<UpstreamGroupMember>,
    #[serde(default)]
    sections: Vec<SharedSection>,
    #[serde(default)]
    routing: GroupRouting,
    source_upstream_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateGroup {
    name: Option<String>,
    hue: Option<i64>,
    members: Option<Vec<UpstreamGroupMember>>,
    sections: Option<Vec<SharedSection>>,
    routing: Option<GroupRouting>,
    /// Whose configuration the parts begin with that are shared from now on.
    source_upstream_id: Option<String>,
}

checked! {
    CreateGroup: schemas::create_upstream_group_body(),
    UpdateGroup: schemas::update_upstream_group_body(),
}

/// The parts that the group states.
pub fn sections_of(group: &UpstreamGroup) -> Vec<SharedSection> {
    let sections = SharedSection::ALL.into_iter();
    sections.filter(|section| group.shares(*section)).collect()
}

/// The parts that the upstream takes from the group.
pub fn sections_followed(group: &UpstreamGroup, member: &UpstreamGroupMember, kind: &str) -> Vec<SharedSection> {
    if group.kind.as_deref() != Some(kind) {
        return Vec::new();
    }
    let mut sections = sections_of(group);
    sections.retain(|section| !member.own_sections.contains(section));
    sections
}

fn wire(UpstreamGroupWithMembers { group, members }: &UpstreamGroupWithMembers) -> Value {
    json!({
        "id": group.id,
        "name": group.name,
        "hue": group.hue,
        "kind": group.kind,
        "sections": sections_of(group),
        "routing": group.routing,
        "members": members,
        "createdAt": group.created_at,
        "updatedAt": group.updated_at,
    })
}

/// What an upstream has for a part, as an edit states it. `None`: its vendor
/// has nothing there that several upstreams could share.
fn stated_by(
    vendors: Vendors<'_>,
    section: SharedSection,
    record: &UpstreamRecord,
    manual_models: &[UpstreamModelConfig],
    proxies: &HashSet<String>,
) -> anyhow::Result<Option<Map<String, Value>>> {
    let value = match section {
        SharedSection::Config => {
            let config = record.config.as_object();
            let config = vendors
                .find(&record.kind)
                .zip(config)
                .and_then(|(vendor, config)| vendor.shared_config(config));
            let Some(config) = config else { return Ok(None) };
            json!({ "config": config })
        }
        SharedSection::Models => {
            let mut models = json!({ "disabled_public_model_ids": record.disabled_public_model_ids });
            if vendors.has_manual_models(&record.kind) {
                models["manual_models"] = serde_json::to_value(manual_models)?;
            }
            models
        }
        SharedSection::Prefix => json!({ "model_prefix": record.model_prefix }),
        SharedSection::Options => json!({ "option_overrides": record.option_overrides }),
        SharedSection::Proxies => {
            let known = record.proxy_fallback_list.iter();
            let known: Vec<_> = known.filter(|entry| is_known_egress(entry, proxies)).collect();
            json!({ "proxy_fallback_list": known })
        }
    };
    Ok(value.as_object().cloned())
}

/// Writes what the group states into its upstreams, but for `except`, which has
/// it already.
fn write_to_members(
    repo: Ctx<'_>,
    vendors: Vendors<'_>,
    group: &UpstreamGroup,
    members: &[UpstreamGroupMember],
    except: Option<&str>,
) -> Result<Vec<Saved>, Fault> {
    let proxies = known_proxy_ids(repo)?;
    let mut saved = Vec::new();
    for member in members.iter().filter(|member| Some(&*member.upstream_id) != except) {
        let Some(previous) = repo.upstreams().get_by_id(&member.upstream_id)? else {
            continue;
        };
        if group.kind.as_ref() != Some(&previous.kind) {
            continue;
        }
        let mut shared = group.shared_with(member);
        // A proxy may be gone since.
        if let Some(Value::Array(entries)) = shared.get_mut("proxy_fallback_list") {
            entries.retain(|entry| {
                let entry = serde_json::from_value(entry.clone());
                entry.is_ok_and(|entry| is_known_egress(&entry, &proxies))
            });
        }
        let vendor = vendors.find(&previous.kind);
        let applied = edited(vendor, &previous, shared, &proxies, repo.now_ms());
        let (next, manual_models) = applied.map_err(|fault| match fault {
            Fault::Refused(status, body) => {
                let error = body["error"].as_str().unwrap_or_default();
                Fault::Refused(status, json!({ "error": format!("{}: {error}", previous.name) }))
            }
            fault => fault,
        })?;
        let known_models = stored_manual_models(repo, vendors, &previous)?;
        let is_same = UpstreamRecord {
            updated_at: previous.updated_at.clone(),
            ..next.clone()
        } == previous.record
            && manual_models.as_ref().is_none_or(|models| *models == known_models);
        if !is_same {
            saved.push(replace_upstream(repo, vendors.runtime, previous, next, manual_models)?);
        }
    }
    Ok(saved)
}

fn check_members(repo: Ctx<'_>, members: &[UpstreamGroupMember]) -> Result<(), Fault> {
    let known: HashSet<String> = repo.upstreams().list_ids()?.into_iter().collect();
    let missing = members.iter().map(|member| &*member.upstream_id);
    let missing: Vec<&str> = missing.filter(|id| !known.contains(*id)).collect();
    match missing.is_empty() {
        true => Ok(()),
        false => Err(bad_request(format!("Unknown upstream ids: {}", missing.join(", ")))),
    }
}

/// Makes the group share `sections`, those that are new as `source` has them.
fn share(
    repo: Ctx<'_>,
    vendors: Vendors<'_>,
    group: &mut UpstreamGroup,
    members: &[UpstreamGroupMember],
    sections: &[SharedSection],
    source: Option<&str>,
) -> Result<(), Fault> {
    for section in sections_of(group) {
        if !sections.contains(&section) {
            for field in section.fields() {
                group.shared.shift_remove(*field);
            }
        }
    }
    let added: Vec<_> = sections.iter().filter(|section| !group.shares(**section)).collect();
    if group.shared.is_empty() {
        group.kind = None;
    }
    if added.is_empty() {
        return Ok(());
    }
    let is_member = |id: &&str| members.iter().any(|member| member.upstream_id == *id);
    let source = source.filter(is_member);
    let source =
        source.ok_or_else(|| bad_request("Choose the upstream of the group whose configuration is shared."))?;
    let source = repo.upstreams().get_by_id(source)?;
    let source = source.ok_or_else(|| bad_request("Upstream not found"))?;
    if group.kind.as_ref().is_some_and(|kind| *kind != source.kind) {
        return Err(bad_request(
            "The upstreams of a group share the configuration of one kind of upstream.",
        ));
    }
    group.kind = Some(source.kind.clone());
    let manual_models = stored_manual_models(repo, vendors, &source)?;
    let proxies = known_proxy_ids(repo)?;
    for section in added {
        let stated = stated_by(vendors, *section, &source, &manual_models, &proxies)?;
        let stated = stated.ok_or_else(|| {
            bad_request(format!(
                "The connection of {} upstreams belongs to the account and cannot be shared.",
                source.kind
            ))
        })?;
        group.shared.extend(stated);
    }
    Ok(())
}

fn finish(
    repo: Ctx<'_>,
    vendors: Vendors<'_>,
    group: UpstreamGroup,
    members: Vec<UpstreamGroupMember>,
) -> Result<(Vec<Saved>, Value), Fault> {
    repo.upstream_groups().save(&group)?;
    repo.upstream_groups().replace_members(&group.id, &members)?;
    let saved = write_to_members(repo, vendors, &group, &members, None)?;
    let members = repo.upstream_groups().list_members(&group.id)?;
    Ok((saved, wire(&UpstreamGroupWithMembers { group, members })))
}

pub async fn list(State(control_plane): Service) -> Answer {
    let groups = control_plane.call(|repo| Ok(repo.upstream_groups().list_with_members()?));
    ok(&groups.await?.iter().map(wire).collect::<Vec<_>>())
}

/// The groups that the caller may add upstreams to.
pub async fn options(State(control_plane): Service, caller: Caller) -> Answer {
    let groups = control_plane.call(move |repo| Ok(groups_to_create_in(repo, &caller.user)?));
    let groups = groups.await?.into_iter();
    let options = groups.map(|group| json!({ "id": group.id, "name": group.name, "hue": group.hue }));
    ok(&options.collect::<Vec<_>>())
}

pub async fn create(State(control_plane): Service, Body(body): Body<CreateGroup>) -> Answer {
    let shared = control_plane.clone();
    let create = move |repo: Ctx<'_>| {
        atomically(repo, || {
            if repo.upstream_groups().find_by_name(&body.name)?.is_some() {
                return Err(bad_request(TAKEN));
            }
            check_members(repo, &body.members)?;
            let now = repo.now_iso();
            let mut group = UpstreamGroup {
                id: short_id(&repo, "ug"),
                name: body.name,
                hue: body.hue,
                kind: None,
                shared: Map::new(),
                routing: body.routing,
                created_at: now.clone(),
                updated_at: now,
            };
            let source = body.source_upstream_id.as_deref();
            let vendors = shared.vendors();
            share(repo, vendors, &mut group, &body.members, &body.sections, source)?;
            finish(repo, vendors, group, body.members)
        })
    };
    let (saved, group) = control_plane.call(create).await?;
    for upstream in saved {
        upstream.refresh_models(&control_plane.models)?;
    }
    created(&group)
}

pub async fn update(
    State(control_plane): Service,
    params: Params,
    impact: Impact,
    Body(body): Body<UpdateGroup>,
) -> Answer {
    let id = params.get("id").to_owned();
    let shared = control_plane.clone();
    let update = move |repo: Ctx<'_>| {
        impact.watch(repo, || {
            let groups = repo.upstream_groups();
            let mut group = groups.get(&id)?.ok_or_else(|| not_found(NOT_FOUND))?;
            if let Some(name) = body.name {
                if groups.find_by_name(&name)?.is_some_and(|other| other.id != id) {
                    return Err(bad_request(TAKEN));
                }
                group.name = name;
            }
            group.hue = body.hue.unwrap_or(group.hue);
            group.routing = body.routing.unwrap_or(group.routing);
            let members = match body.members {
                Some(members) => {
                    check_members(repo, &members)?;
                    members
                }
                None => groups.list_members(&id)?,
            };
            let vendors = shared.vendors();
            if let Some(sections) = &body.sections {
                let source = body.source_upstream_id.as_deref();
                share(repo, vendors, &mut group, &members, sections, source)?;
            }
            group.updated_at = repo.now_iso();
            finish(repo, vendors, group, members)
        })
    };
    let (saved, group) = control_plane.call(update).await?;
    for upstream in saved {
        upstream.refresh_models(&control_plane.models)?;
    }
    ok(&group)
}

/// Puts one upstream into the group, out of the one it was in.
pub fn join(repo: Ctx<'_>, vendors: Vendors<'_>, id: &str, upstream_id: String) -> Result<(Vec<Saved>, Value), Fault> {
    let groups = repo.upstream_groups();
    let mut group = groups.get(id)?.ok_or_else(|| not_found(NOT_FOUND))?;
    let mut members = groups.list_members(id)?;
    if !members.iter().any(|member| member.upstream_id == upstream_id) {
        members.push(UpstreamGroupMember {
            upstream_id,
            own_sections: Vec::new(),
        });
        check_members(repo, &members)?;
        group.updated_at = repo.now_iso();
    }
    finish(repo, vendors, group, members)
}

pub async fn add_member(State(control_plane): Service, params: Params, impact: Impact) -> Answer {
    let id = params.get("id").to_owned();
    let upstream_id = params.get("upstreamId").to_owned();
    let shared = control_plane.clone();
    let add = move |repo: Ctx<'_>| impact.watch(repo, || join(repo, shared.vendors(), &id, upstream_id));
    let (saved, group) = control_plane.call(add).await?;
    for upstream in saved {
        upstream.refresh_models(&control_plane.models)?;
    }
    ok(&group)
}

pub async fn delete(State(control_plane): Service, params: Params, impact: Impact) -> Answer {
    let id = params.get("id").to_owned();
    let is_deleted = control_plane.call(move |repo| impact.watch(repo, || Ok(repo.upstream_groups().delete(&id)?)));
    if !is_deleted.await? {
        return Err(not_found(NOT_FOUND));
    }
    done()
}

/// Which group each upstream is in, as rows of upstreams tell it.
pub fn groups_of_upstreams(repo: Ctx<'_>) -> anyhow::Result<HashMap<String, (UpstreamGroup, UpstreamGroupMember)>> {
    let mut known = HashMap::new();
    for UpstreamGroupWithMembers { group, members } in repo.upstream_groups().list_with_members()? {
        for member in members {
            known.insert(member.upstream_id.clone(), (group.clone(), member));
        }
    }
    Ok(known)
}

/// The group of an upstream, beside its other fields.
pub fn group_wire((group, member): &(UpstreamGroup, UpstreamGroupMember), kind: &str) -> Value {
    json!({
        "id": group.id,
        "name": group.name,
        "hue": group.hue,
        "sharedSections": sections_followed(group, member, kind),
    })
}

/// After an edit of an upstream: what it changed of the parts that the
/// upstream takes from its group becomes that of the group and of the others in
/// it. `subject` must be allowed to edit those too.
pub fn pass_on(
    repo: Ctx<'_>,
    vendors: Vendors<'_>,
    subject: &User,
    previous: (&StoredUpstreamRecord, &[UpstreamModelConfig]),
    next: (&StoredUpstreamRecord, &[UpstreamModelConfig]),
) -> Result<Vec<Saved>, Fault> {
    let Some((mut group, member)) = repo.upstream_groups().of_upstream(&next.0.id)? else {
        return Ok(Vec::new());
    };
    let proxies = known_proxy_ids(repo)?;
    let mut changed = Vec::new();
    for section in sections_followed(&group, &member, &next.0.kind) {
        let before = stated_by(vendors, section, previous.0, previous.1, &proxies)?;
        let after = stated_by(vendors, section, next.0, next.1, &proxies)?;
        if let Some(after) = after.filter(|after| Some(after) != before.as_ref()) {
            group.shared.extend(after);
            changed.push(section);
        }
    }
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let members = repo.upstream_groups().list_members(&group.id)?;
    let kinds: HashMap<String, String> = {
        let meta = repo.upstreams().list_meta()?.into_iter();
        meta.map(|upstream| (upstream.id, upstream.kind)).collect()
    };
    let is_reached = |member: &&UpstreamGroupMember| {
        let kind = kinds.get(&member.upstream_id).map(String::as_str).unwrap_or_default();
        let followed = sections_followed(&group, member, kind);
        changed.iter().any(|section| followed.contains(section))
    };
    let reached: Vec<String> = members
        .iter()
        .filter(is_reached)
        .map(|member| member.upstream_id.clone())
        .collect();
    let needed = match changed.iter().all(|section| *section == SharedSection::Models) {
        true => UpstreamEditLevel::Models,
        false => UpstreamEditLevel::Full,
    };
    let accesses = resolve_upstream_accesses(repo, subject, &reached)?;
    if accesses.iter().any(|access| access.edit.rank() < needed.rank()) {
        return Err(forbidden(
            "This part of the configuration is shared with upstreams that you may not edit.",
        ));
    }
    group.updated_at = repo.now_iso();
    repo.upstream_groups().save(&group)?;
    write_to_members(repo, vendors, &group, &members, Some(&next.0.id))
}
