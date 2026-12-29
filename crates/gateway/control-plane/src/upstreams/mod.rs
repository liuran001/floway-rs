//! Port of `gateway/control-plane/src/upstreams`.

mod actions;
mod list_models;
mod serialize;
mod trial;

use std::collections::{HashMap, HashSet};

use axum::extract::{Request, State};
use axum::http::{StatusCode, Uri};
use floway_gateway_access_control::{
    AccessPermission, AccessRequirement, AccessScope, ModelPattern, UpstreamEditLevel,
};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::upstreams::UpstreamSortOrder;
use floway_gateway_runtime::Caller;
use floway_json::date::iso_string;
use floway_upstream_control_plane::{ManualModelsValidator, Secrets, UpstreamControlPlane};
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::model_prefix::{ModelPrefixConfig, normalize_model_prefix};
use floway_upstream_shared::options::UpstreamOptionOverrides;
use floway_upstream_shared::proxy_fallback_list::{ProxyFallbackEntry, normalize_proxy_fallback_list};
use floway_upstream_shared::record::UpstreamRecord;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::access_control::{
    UpstreamAccess, check_many, groups_to_create_in, may_create_upstreams, resolve_upstream_accesses,
    resolve_upstream_edit_level,
};
use crate::http::{
    Answer, Body, ControlPlane, Fault, Params, Query, Service, atomically, bad_request, checked, created, done,
    forbidden, json_body, not_found, ok, refused,
};
use crate::schemas;
use crate::shared::ids::short_id;
use crate::shared::save_upstreams::{Place, insert_upstream, replace_upstream};
use crate::upstream_groups::{group_wire, groups_of_upstreams, join, pass_on};

pub use actions::action_routes;
pub use list_models::list_models;
use serialize::Shown;
pub use serialize::{Vendors, is_known_egress, known_proxy_ids};
pub use trial::{trial_models, try_model};

impl ControlPlane {
    pub fn vendors(&self) -> Vendors<'_> {
        Vendors {
            runtime: &self.models.registry,
            control_planes: &self.vendor_control_planes,
        }
    }
}

const NOT_FOUND: &str = "Upstream not found";
const ADMIN_ONLY: &str = "Admin privileges required";

fn conflict(error: impl Into<String>) -> Fault {
    refused(StatusCode::CONFLICT, error)
}

fn unavailable(kind: &str) -> String {
    format!("Plugin for upstream kind \"{kind}\" is unavailable")
}

/// `errorMessage` of what a vendor finds wrong with a field.
fn invalid(error: impl std::fmt::Display) -> Fault {
    bad_request(error.to_string())
}

/// The models of `id` that can be served.
fn active_count(repo: Ctx<'_>, id: &str) -> anyhow::Result<Option<i64>> {
    let counts = repo
        .upstream_models()
        .count_active_by_upstream(Some(&[id.to_owned()]))?;
    Ok(counts.into_iter().find_map(|(of, count)| count.filter(|_| of == id)))
}

/// What the caller's Model.Use rules leave of an upstream.
struct ModelUse {
    allowed: bool,
    /// Only where rules on models narrow it.
    allowed_models: Option<i64>,
}

/// `inspectModelUse` for `(id, enabled)` of each upstream. `None` for an
/// administrator, who may use all.
fn inspect_model_use(
    repo: Ctx<'_>,
    caller: &Caller,
    upstreams: &[(&str, bool)],
) -> anyhow::Result<Option<HashMap<String, ModelUse>>> {
    let subject = &caller.user;
    if subject.is_admin {
        return Ok(None);
    }
    if upstreams.is_empty() {
        return Ok(Some(HashMap::new()));
    }
    let authority = repo.delegation().authority(subject.id)?;
    let may_use = |scope: &AccessScope| {
        let requirement = AccessRequirement::Flag(AccessPermission::ModelUse);
        authority.satisfies(scope, requirement, HashSet::new())
    };
    let plan = authority.plan_model_use();
    let scope = caller.upstream_ids();
    let in_scope = |id: &str| scope.is_none_or(|ids| ids.iter().any(|allowed| allowed == id));

    let mut uses = HashMap::new();
    let mut narrowed = Vec::new();
    for &(id, enabled) in upstreams {
        let allowed = may_use(&AccessScope::Upstream {
            upstream_id: id.to_owned(),
        });
        let has_grants = plan.upstreams_with_model_grants.contains(id) && in_scope(id);
        let is_narrowed = match authority.narrows_models() {
            true => plan.admits(id) && in_scope(id),
            false => plan.upstreams_with_model_rules.contains(id) && (allowed || has_grants),
        };
        if enabled && is_narrowed {
            narrowed.push(id.to_owned());
        }
        let model_use = ModelUse {
            allowed,
            allowed_models: None,
        };
        uses.insert(id.to_owned(), model_use);
    }
    let mut models: HashMap<String, HashSet<String>> = HashMap::new();
    for entry in repo.upstream_models().list_addressable_ids_for_upstreams(&narrowed)? {
        let allowed = models.entry(entry.upstream_id.clone()).or_default();
        let target = AccessScope::UpstreamModel {
            upstream_id: entry.upstream_id,
            model: ModelPattern::Exact {
                value: entry.addressable_id,
            },
        };
        if !allowed.contains(&entry.model_id) && may_use(&target) {
            allowed.insert(entry.model_id);
        }
    }
    for id in narrowed {
        let count = models.get(&id).map_or(0, HashSet::len);
        if let Some(model_use) = uses.get_mut(&id) {
            model_use.allowed = count > 0 || (model_use.allowed && !authority.narrows_models());
            model_use.allowed_models = Some(count as i64);
        }
    }
    Ok(Some(uses))
}

fn accesses_by_id(repo: Ctx<'_>, caller: &Caller, ids: Vec<String>) -> anyhow::Result<Vec<UpstreamAccess>> {
    resolve_upstream_accesses(repo, &caller.user, &ids)
}

fn access_to(repo: Ctx<'_>, caller: &Caller, id: &str) -> anyhow::Result<UpstreamAccess> {
    let accesses = accesses_by_id(repo, caller, vec![id.to_owned()])?;
    let access = accesses.first().copied();
    Ok(access.unwrap_or(UpstreamAccess {
        view: false,
        edit: UpstreamEditLevel::Off,
    }))
}

/// `serializeForAccess`: only those who may edit all of an upstream see its
/// credentials.
fn shown_to(access: UpstreamAccess) -> Shown {
    let is_full = access.edit == UpstreamEditLevel::Full;
    Shown {
        secrets: if is_full { Secrets::Shown } else { Secrets::Hidden },
        quota: access.view || is_full,
    }
}

const REDACTED: Shown = Shown {
    secrets: Secrets::Hidden,
    quota: true,
};

pub async fn list(State(control_plane): Service, caller: Caller) -> Answer {
    let all = move |repo: Ctx<'_>, vendors: Vendors<'_>| -> Result<Vec<Value>, Fault> {
        let records = repo.upstreams().list()?;
        let proxies = known_proxy_ids(repo)?;
        let counts = repo.upstream_models().count_active_by_upstream(None)?;
        let counts: HashMap<String, Option<i64>> = counts.into_iter().collect();
        let ids = records.iter().map(|record| record.id.clone()).collect();
        let accesses = accesses_by_id(repo, &caller, ids)?;

        let visible = records.iter().zip(&accesses).filter(|(_, access)| access.is_seen());
        let visible: Vec<String> = visible.map(|(record, _)| record.id.clone()).collect();
        let manual_models = repo.upstream_models().list_manual_models_by_upstreams(&visible)?;
        let manual_models: HashMap<String, Vec<UpstreamModelConfig>> = manual_models.into_iter().collect();

        let groups = groups_of_upstreams(repo)?;
        let mut rows = Vec::new();
        // Upstreams can be moved among neighbours that the caller may edit
        // wholly. The first of them names the group.
        let mut group: Option<&str> = None;
        for (record, access) in records.iter().zip(&accesses) {
            group = match access.edit {
                UpstreamEditLevel::Full => group.or(Some(&record.id)),
                _ => None,
            };
            if !access.is_seen() {
                continue;
            }
            let manual_models = manual_models.get(&record.id).map(Vec::as_slice).unwrap_or_default();
            let count = counts.get(&record.id).copied().flatten();
            let mut row = vendors.respond(record, manual_models, count, &proxies, REDACTED)?;
            row.insert("editLevel".to_owned(), serde_json::to_value(access.edit)?);
            row.insert("view".to_owned(), access.view.into());
            row.insert("reorderGroup".to_owned(), group.into());
            if let Some(group) = groups.get(&record.id) {
                row.insert("group".to_owned(), group_wire(group, &record.kind));
            }
            rows.push(Value::Object(row));
        }
        Ok(rows)
    };
    let shared = control_plane.clone();
    ok(&control_plane.call(move |repo| all(repo, shared.vendors())).await?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReorderBody {
    expected_ids: Vec<String>,
    ids: Vec<String>,
}

/// Any part of an edit. What a vendor reads of it stays as it is.
#[derive(Deserialize)]
pub struct UpdateBody(Map<String, Value>);

#[derive(Deserialize)]
pub struct OptionsQuery {
    view: Option<String>,
}

checked! {
    ReorderBody: schemas::reorder_upstreams_body(),
    UpdateBody: schemas::update_upstream_body(),
    OptionsQuery: schemas::upstream_options_query(),
    CreateQuery: schemas::create_upstream_query(),
}

pub async fn reorder(State(control_plane): Service, caller: Caller, Body(body): Body<ReorderBody>) -> Answer {
    const CHANGED: &str = "Upstreams changed since last load. Refresh and try reordering again.";
    let reorder = move |repo: Ctx<'_>| -> Result<(), Fault> {
        let upstreams = repo.upstreams().list_meta()?;
        let ids: Vec<String> = upstreams.iter().map(|upstream| upstream.id.clone()).collect();
        let accesses = accesses_by_id(repo, &caller, ids.clone())?;
        let is_full = |index: usize| accesses[index].edit == UpstreamEditLevel::Full;
        let anchor = ids.iter().position(|id| Some(id) == body.expected_ids.first());
        let anchor = anchor.filter(|&anchor| is_full(anchor));
        let anchor = anchor.ok_or_else(|| conflict(CHANGED))?;
        // The neighbours that the caller may move, which must be those that
        // they saw.
        let start = (0..anchor).rev().take_while(|&index| is_full(index)).last();
        let end = (anchor..ids.len()).take_while(|&index| is_full(index)).last();
        let segment = start.unwrap_or(anchor)..=end.unwrap_or(anchor);
        if ids[segment.clone()] != body.expected_ids {
            return Err(conflict(
                "Upstreams changed or cross a Full-access boundary. Refresh before reordering.",
            ));
        }
        let places = upstreams[segment].iter().map(|upstream| upstream.sort_order);
        let assignments = body.ids.into_iter().zip(places);
        let assignments: Vec<_> = assignments
            .map(|(id, sort_order)| UpstreamSortOrder { id, sort_order })
            .collect();
        let reordered = repo.upstreams().reorder(&ids, &assignments)?;
        reordered.map(drop).ok_or_else(|| conflict(CHANGED))
    };
    control_plane.call(reorder).await?;
    done()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpstreamOption {
    id: String,
    name: String,
    kind: String,
    enabled: bool,
    hue: i64,
    model_count: Option<i64>,
    /// The group it is in, which may be picked in its place.
    #[serde(skip_serializing_if = "Option::is_none")]
    group: Option<GroupOption>,
}

#[derive(Serialize)]
struct GroupOption {
    id: String,
    name: String,
    hue: i64,
}

/// The upstreams to pick from, for example those that a key may be limited to.
pub async fn options(State(control_plane): Service, caller: Caller, Query(query): Query<OptionsQuery>) -> Answer {
    let is_admin = caller.user.is_admin;
    let view = query.view.unwrap_or_else(|| "key".to_owned());
    if view == "all" && !is_admin {
        return Err(forbidden(ADMIN_ONLY));
    }
    let options = move |repo: Ctx<'_>| -> Result<Vec<UpstreamOption>, Fault> {
        let mut upstreams = repo.upstreams().list_meta()?;
        let mut uses = None;
        if !is_admin && view == "view" {
            let requirement = AccessRequirement::Flag(AccessPermission::UpstreamView);
            let target = |id: &String| AccessScope::Upstream {
                upstream_id: id.clone(),
            };
            let checks: Vec<_> = upstreams
                .iter()
                .map(|upstream| (target(&upstream.id), requirement))
                .collect();
            let mut allowed = check_many(repo, &caller.user, &checks)?.into_iter();
            upstreams.retain(|_| allowed.next().unwrap_or(false));
        } else {
            let asked: Vec<_> = upstreams
                .iter()
                .map(|upstream| (&*upstream.id, upstream.enabled))
                .collect();
            uses = inspect_model_use(repo, &caller, &asked)?;
            if let Some(uses) = &uses {
                upstreams.retain(|upstream| uses.get(&upstream.id).is_some_and(|model_use| model_use.allowed));
                // To use an upstream is not to know of it.
                let ids: Vec<_> = upstreams.iter().map(|upstream| upstream.id.clone()).collect();
                let mut accesses = resolve_upstream_accesses(repo, &caller.user, &ids)?.into_iter();
                upstreams.retain(|_| accesses.next().is_some_and(UpstreamAccess::is_seen));
            }
        }
        upstreams.sort_by_key(|upstream| upstream.sort_order);
        let ids: Vec<String> = upstreams.iter().map(|upstream| upstream.id.clone()).collect();
        let counts = repo.upstream_models().count_active_by_upstream(Some(&ids))?;
        let counts: HashMap<String, Option<i64>> = counts.into_iter().collect();
        let mut groups = groups_of_upstreams(repo)?;
        let options = upstreams.into_iter().map(|upstream| {
            let group = groups.remove(&upstream.id).map(|(group, _)| GroupOption {
                id: group.id,
                name: group.name,
                hue: group.hue,
            });
            let active = counts.get(&upstream.id).copied().flatten();
            let narrowed = uses.as_ref().and_then(|uses| uses.get(&upstream.id)?.allowed_models);
            UpstreamOption {
                model_count: active.map(|active| narrowed.unwrap_or(active)),
                id: upstream.id,
                name: upstream.name,
                kind: upstream.kind,
                enabled: upstream.enabled,
                hue: upstream.hue,
                group,
            }
        });
        Ok(options.collect())
    };
    ok(&control_plane.call(options).await?)
}

pub async fn blueprint(State(control_plane): Service, caller: Caller, uri: Uri) -> Answer {
    let may_create = control_plane.call(move |repo| Ok(may_create_upstreams(repo, &caller.user)?));
    if !may_create.await? {
        return Err(forbidden(ADMIN_ONLY));
    }
    let vendors = control_plane.vendors();
    let mut query = url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes());
    let kind = query.find(|(name, _)| name == "kind").map(|(_, kind)| kind);
    let vendor = kind.and_then(|kind| vendors.find(&kind));
    let vendor = vendor.ok_or_else(|| bad_request(control_plane.vendor_control_planes.unknown_kind()))?;
    ok(&vendors.blueprint(vendor)?)
}

pub async fn get(State(control_plane): Service, caller: Caller, params: Params) -> Answer {
    let id = params.get("id").to_owned();
    let get = move |repo: Ctx<'_>, vendors: Vendors<'_>| -> Result<Map<String, Value>, Fault> {
        let access = access_to(repo, &caller, &id)?;
        if !access.is_seen() {
            return Err(not_found(NOT_FOUND));
        }
        let record = repo.upstreams().get_by_id(&id)?;
        let record = record.ok_or_else(|| not_found(NOT_FOUND))?;
        let manual_models = stored_manual_models(repo, vendors, &record)?;
        let uses = inspect_model_use(repo, &caller, &[(&id, record.enabled)])?;
        let may_use = uses.is_none_or(|uses| uses.get(&id).is_some_and(|model_use| model_use.allowed));
        let cached_models = match may_use {
            true => vendors.listed_models(repo, &record)?,
            false => Value::Null,
        };
        let (count, proxies) = (active_count(repo, &id)?, known_proxy_ids(repo)?);
        let mut fields = vendors.respond(&record, &manual_models, count, &proxies, shown_to(access))?;
        fields.insert("cachedModels".to_owned(), cached_models);
        fields.insert("editLevel".to_owned(), serde_json::to_value(access.edit)?);
        fields.insert("view".to_owned(), access.view.into());
        tell_group(repo, &record, &mut fields)?;
        Ok(fields)
    };
    let shared = control_plane.clone();
    ok(&control_plane.call(move |repo| get(repo, shared.vendors())).await?)
}

fn tell_group(repo: Ctx<'_>, record: &UpstreamRecord, fields: &mut Map<String, Value>) -> anyhow::Result<()> {
    if let Some(group) = repo.upstream_groups().of_upstream(&record.id)? {
        fields.insert("group".to_owned(), group_wire(&group, &record.kind));
    }
    Ok(())
}

pub fn stored_manual_models(
    repo: Ctx<'_>,
    vendors: Vendors<'_>,
    record: &UpstreamRecord,
) -> anyhow::Result<Vec<UpstreamModelConfig>> {
    match vendors.has_manual_models(&record.kind) {
        true => repo.upstream_models().list_manual_models(&record.id),
        false => Ok(Vec::new()),
    }
}

fn checked_proxy_list(entries: Value, proxies: &HashSet<String>) -> Result<Vec<ProxyFallbackEntry>, Fault> {
    let entries: Vec<ProxyFallbackEntry> = serde_json::from_value(entries)?;
    let entries = normalize_proxy_fallback_list(&entries);
    match entries.iter().find(|entry| !is_known_egress(entry, proxies)) {
        Some(entry) => Err(bad_request(format!("unknown proxy id in fallback list: {}", entry.id))),
        None => Ok(entries),
    }
}

fn checked_prefix(prefix: &Value) -> Result<Option<ModelPrefixConfig>, Fault> {
    normalize_model_prefix(prefix).map_err(invalid)
}

/// The fields of a new upstream that all kinds have.
#[derive(Deserialize)]
struct CreateBody {
    kind: String,
    name: String,
    enabled: Option<bool>,
    usage_refresh_interval_minutes: Option<i64>,
    #[serde(default)]
    option_overrides: Option<UpstreamOptionOverrides>,
    #[serde(default)]
    disabled_public_model_ids: Vec<String>,
    proxy_fallback_list: Option<Value>,
    #[serde(default)]
    model_prefix: Value,
    hue: i64,
    #[serde(default)]
    config: Value,
    manual_models: Option<Value>,
    state: Option<Value>,
}

#[derive(Deserialize)]
pub struct CreateQuery {
    /// The group that the upstream is made in. Of this server only.
    group: Option<String>,
}

/// Editing upstreams, however many, is no right to add one.
pub fn check_may_create(repo: Ctx<'_>, caller: &Caller, group: Option<&str>) -> Result<(), Fault> {
    if caller.user.is_admin {
        return Ok(());
    }
    let Some(group) = group else {
        return Err(forbidden(ADMIN_ONLY));
    };
    let groups = groups_to_create_in(repo, &caller.user)?;
    match groups.iter().any(|allowed| allowed.id == group) {
        true => Ok(()),
        false => Err(forbidden("You may not add upstreams to this group.")),
    }
}

pub async fn create(
    State(control_plane): Service,
    caller: Caller,
    Query(query): Query<CreateQuery>,
    request: Request,
) -> Answer {
    let group = query.group;
    let (asking, asked) = (caller.clone(), group.clone());
    control_plane
        .call(move |repo| check_may_create(repo, &asking, asked.as_deref()))
        .await?;
    let body = json_body(request).await?;
    let body = control_plane.vendor_control_planes.validate_create_body(body);
    let body: CreateBody = serde_json::from_value(body.map_err(bad_request)?)?;
    let shared = control_plane.clone();
    let create = move |repo: Ctx<'_>| {
        let vendors = shared.vendors();
        let vendor = vendors.find(&body.kind);
        let vendor = vendor.ok_or_else(|| conflict(unavailable(&body.kind)))?;
        let proxies = known_proxy_ids(repo)?;
        let proxy_fallback_list = checked_proxy_list(body.proxy_fallback_list.unwrap_or_else(|| json!([])), &proxies)?;
        let model_prefix = checked_prefix(&body.model_prefix)?;
        let manual_models = match vendor.manual_models_validator() {
            Some(validate) => Some(validate(body.manual_models.as_ref()).map_err(invalid)?),
            None => None,
        };
        let kind = body.kind;
        let state = vendor.validate_create_state(body.state);
        let state = state.map_err(|error| bad_request(format!("Invalid state for {kind}: {error}")))?;
        let now = iso_string(repo.now_ms());
        let mut next = UpstreamRecord {
            id: short_id(&repo, "up"),
            kind,
            name: body.name,
            enabled: body.enabled.unwrap_or(true),
            usage_refresh_interval_minutes: body.usage_refresh_interval_minutes.unwrap_or(0),
            sort_order: 0,
            created_at: now.clone(),
            updated_at: now,
            config: body.config,
            state,
            option_overrides: body.option_overrides.unwrap_or_default(),
            disabled_public_model_ids: body.disabled_public_model_ids,
            proxy_fallback_list,
            model_prefix,
            hue: body.hue,
        };
        next.config = vendor.normalize_config(&next).map_err(invalid)?;
        let shown = manual_models.clone().unwrap_or_default();
        vendor.check_manual_models(&next.config, &shown).map_err(invalid)?;
        let Some(group) = group else {
            let saved = insert_upstream(repo, vendors.runtime, Place::End, next, manual_models)?;
            let count = active_count(repo, &saved.record.id)?;
            let fields = vendors.respond(&saved.record, &shown, count, &proxies, REDACTED)?;
            return Ok((vec![saved], fields));
        };
        atomically(repo, || {
            // The right to it may be gone since the body was read.
            check_may_create(repo, &caller, Some(&group))?;
            let first = insert_upstream(repo, vendors.runtime, Place::End, next, manual_models)?;
            let id = first.record.id.clone();
            let (mut saved, _) = join(repo, vendors, &group, id.clone())?;
            // What the group shares was written over the upstream.
            match saved.iter().position(|saved| saved.record.id == id) {
                Some(at) => {
                    let last = saved.swap_remove(at).after(&first);
                    saved.insert(0, last);
                }
                None => saved.insert(0, first),
            }
            let record = &saved[0].record;
            let shown = stored_manual_models(repo, vendors, record)?;
            let mut fields = vendors.respond(record, &shown, active_count(repo, &id)?, &proxies, REDACTED)?;
            let access = access_to(repo, &caller, &id)?;
            fields.insert("editLevel".to_owned(), serde_json::to_value(access.edit)?);
            fields.insert("view".to_owned(), access.view.into());
            tell_group(repo, record, &mut fields)?;
            Ok((saved, fields))
        })
    };
    let (saved, fields) = control_plane.call(create).await?;
    for upstream in saved {
        upstream.refresh_models(&control_plane.models)?;
    }
    created(&fields)
}

/// `Models-only edit access`: what it leaves to change.
fn check_models_only(body: &Map<String, Value>, kind: &str, has_manual_models: bool) -> Result<(), Fault> {
    let blocked = body.keys().map(String::as_str);
    let blocked: Vec<_> = blocked
        .filter(|key| !["disabled_public_model_ids", "manual_models"].contains(key))
        .collect();
    if !blocked.is_empty() {
        let blocked = blocked.join(", ");
        return Err(forbidden(format!("Models-only edit access cannot change: {blocked}")));
    }
    if body.contains_key("manual_models") && !has_manual_models {
        return Err(forbidden(format!(
            "Models-only edit access cannot change {kind} manual models"
        )));
    }
    Ok(())
}

/// The upstream with an edit applied, and its models if that states them.
pub fn edited(
    vendor: Option<&dyn UpstreamControlPlane>,
    existing: &UpstreamRecord,
    mut body: Map<String, Value>,
    proxies: &HashSet<String>,
    now: i64,
) -> Result<(UpstreamRecord, Option<Vec<UpstreamModelConfig>>), Fault> {
    let config = match (vendor, body.remove("config")) {
        (Some(vendor), Some(Value::Object(patch))) => {
            Some(vendor.merge_config_patch(existing, &patch).map_err(invalid)?)
        }
        (Some(_), Some(_)) => return Err(bad_request("config must be an object")),
        _ => None,
    };
    let mut next = UpstreamRecord {
        updated_at: iso_string(now),
        ..existing.clone()
    };
    if let Some(name) = body.remove("name") {
        next.name = serde_json::from_value(name)?;
    }
    if let Some(enabled) = body.remove("enabled") {
        next.enabled = serde_json::from_value(enabled)?;
    }
    if let Some(minutes) = body.remove("usage_refresh_interval_minutes") {
        next.usage_refresh_interval_minutes = serde_json::from_value(minutes)?;
    }
    if let Some(overrides) = body.remove("option_overrides") {
        next.option_overrides = serde_json::from_value(overrides)?;
    }
    if let Some(ids) = body.remove("disabled_public_model_ids") {
        next.disabled_public_model_ids = serde_json::from_value(ids)?;
    }
    if let Some(entries) = body.remove("proxy_fallback_list") {
        next.proxy_fallback_list = checked_proxy_list(entries, proxies)?;
    }
    if let Some(prefix) = body.remove("model_prefix") {
        next.model_prefix = checked_prefix(&prefix)?;
    }
    if let Some(hue) = body.remove("hue") {
        next.hue = serde_json::from_value(hue)?;
    }
    let validate = vendor.and_then(UpstreamControlPlane::manual_models_validator);
    let manual_models = match (validate, body.remove("manual_models")) {
        (Some(validate), Some(models)) => Some((validate as ManualModelsValidator)(Some(&models)).map_err(invalid)?),
        _ => None,
    };
    if let Some(vendor) = vendor {
        if let Some(config) = config {
            next.config = config;
        }
        next.config = vendor.normalize_config(&next).map_err(invalid)?;
        if let Some(models) = &manual_models {
            vendor.check_manual_models(&next.config, models).map_err(invalid)?;
        }
        // Such as the tokens of another account.
        if !vendor.state_survives_config_change(&existing.config, &next.config)? {
            next.state = Value::Null;
        }
    }
    Ok((next, manual_models))
}

pub async fn update(
    State(control_plane): Service,
    caller: Caller,
    params: Params,
    Body(UpdateBody(body)): Body<UpdateBody>,
) -> Answer {
    let id = params.get("id").to_owned();
    let shared = control_plane.clone();
    let update = move |repo: Ctx<'_>| {
        let vendors = shared.vendors();
        let edit_level = resolve_upstream_edit_level(repo, &caller.user, &id)?;
        let existing = match edit_level {
            UpstreamEditLevel::Off => None,
            _ => repo.upstreams().get_by_id(&id)?,
        };
        let existing = existing.ok_or_else(|| not_found(NOT_FOUND))?;
        let kind = existing.kind.clone();
        let vendor = vendors.find(&kind);
        if vendor.is_none() && (body.contains_key("config") || body.contains_key("manual_models")) {
            let unavailable = unavailable(&kind);
            return Err(conflict(format!(
                "{unavailable}; config cannot be edited while the plugin is disabled or missing."
            )));
        }
        let has_manual_models = vendors.has_manual_models(&kind);
        if edit_level == UpstreamEditLevel::Models {
            check_models_only(&body, &kind, has_manual_models)?;
        }
        if body.get("kind").is_some_and(|stated| *stated != *kind) {
            return Err(bad_request("kind cannot be changed"));
        }
        if body.contains_key("manual_models") && !has_manual_models {
            return Err(bad_request(format!("{kind} upstream does not support manual_models")));
        }
        let proxies = known_proxy_ids(repo)?;
        let (next, manual_models) = edited(vendor, &existing, body, &proxies, repo.now_ms())?;
        let shown = match &manual_models {
            Some(models) => models.clone(),
            None => stored_manual_models(repo, vendors, &existing)?,
        };
        let known = stored_manual_models(repo, vendors, &existing)?;
        let (saved, others) = atomically(repo, || {
            let saved = replace_upstream(repo, vendors.runtime, existing.clone(), next, manual_models)?;
            let edit = (&saved.record, &*shown);
            let others = pass_on(repo, vendors, &caller.user, (&existing, &known), edit)?;
            Ok((saved, others))
        })?;
        let access = access_to(repo, &caller, &id)?;
        let count = active_count(repo, &id)?;
        let mut fields = vendors.respond(&saved.record, &shown, count, &proxies, shown_to(access))?;
        fields.insert("editLevel".to_owned(), serde_json::to_value(edit_level)?);
        fields.insert("view".to_owned(), access.view.into());
        tell_group(repo, &saved.record, &mut fields)?;
        Ok((saved, others, fields))
    };
    let (saved, others, fields) = control_plane.call(update).await?;
    saved.refresh_models(&control_plane.models)?;
    for other in others {
        other.refresh_models(&control_plane.models)?;
    }
    ok(&fields)
}

pub async fn delete(State(control_plane): Service, params: Params) -> Answer {
    let id = params.get("id").to_owned();
    let is_deleted = control_plane
        .call(move |repo| Ok(repo.upstreams().delete(&id)?))
        .await?;
    if is_deleted { done() } else { Err(not_found(NOT_FOUND)) }
}
