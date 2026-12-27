//! Backups: everything an operator manages as one JSON file. Port of
//! `gateway/control-plane/src/data-transfer/routes.ts`.
//!
//! A backup holds every credential: API keys and their server secrets, password
//! hashes, tokens of vendors, URIs of proxies. What clients can make again,
//! such as stored responses, is left out and cleared by a replacing import.

mod import_schema;

use std::collections::{HashMap, HashSet};

use axum::extract::State;
use floway_gateway_access_control::AccessRecordInput;
use floway_gateway_contracts::locale_compare;
use floway_gateway_contracts::performance::PerformanceMetricsRecord;
use floway_gateway_contracts::usage_metrics::{UsageRecord, WebSearchUsageRecord};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::accounts::{OAuthIdentity, StoredUserPreferences, UserPasskey, UserRecoveryCode, UserTotp};
use floway_gateway_repo::api_keys::ApiKey;
use floway_gateway_repo::delegation::{GroupOwner, InvitationGrant, Sponsorship};
use floway_gateway_repo::settings::{ClientSettingsRecord, SiteSettings, WebSearchConfig};
use floway_gateway_repo::upstream_groups::UpstreamGroupWithMembers;
use floway_gateway_repo::upstreams::UpstreamMetricRecord;
use floway_gateway_repo::users::{Group, GroupWithMembers, User};
use floway_gateway_web_search::config::parse_web_search_config;
use floway_json::date::iso_string;
use floway_upstream_runtime::registry::UpstreamRegistry;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use self::import_schema::{ImportData, ImportedUpstream, parse_import_data};
use crate::http::{Answer, Body, Fault, Query, Service, atomically, bad_request, checked, ok};
use crate::schemas::{self, EXPORT_VERSION};
use crate::shared::save_upstreams::{Place, Saved, insert_upstream, replace_upstream};
use crate::upstreams::{Vendors, is_known_egress, known_proxy_ids};

#[derive(Deserialize)]
pub struct ExportQuery {
    include_performance: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    Merge,
    Replace,
}

#[derive(Deserialize)]
pub struct ImportBody {
    mode: Mode,
    data: Option<Value>,
}

checked! {
    ExportQuery: schemas::export_query(),
    ImportBody: schemas::import_body(),
}

#[derive(Serialize)]
struct Proxy {
    id: String,
    name: String,
    url: String,
    dial_timeout_seconds: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportData {
    users: Vec<User>,
    oauth_identities: Vec<OAuthIdentity>,
    user_totp: Vec<UserTotp>,
    user_recovery_codes: Vec<UserRecoveryCode>,
    user_passkeys: Vec<UserPasskey>,
    user_preferences: Vec<StoredUserPreferences>,
    groups: Vec<GroupWithMembers>,
    access_records: Vec<AccessRecordInput>,
    /// Left out where there are none, as the TypeScript server knows none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    upstream_groups: Vec<UpstreamGroupWithMembers>,
    /// Who is under whom, likewise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sponsorships: Vec<Sponsorship>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    group_owners: Vec<GroupOwner>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    invitation_grants: Vec<InvitationGrant>,
    api_keys: Vec<ApiKey>,
    upstreams: Vec<Map<String, Value>>,
    proxies: Vec<Proxy>,
    usage: Vec<UsageRecord>,
    search_usage: Vec<WebSearchUsageRecord>,
    upstream_metrics: Vec<UpstreamMetricRecord>,
    performance_included: bool,
    search_config: WebSearchConfig,
    site_settings: SiteSettings,
    client_settings: Vec<ClientSettingsRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    performance: Option<Vec<PerformanceMetricsRecord>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportPayload {
    version: u32,
    exported_at: String,
    data: ExportData,
}

fn export_from(repo: Ctx<'_>, vendors: Vendors<'_>, with_performance: bool) -> Result<ExportPayload, Fault> {
    let mut members: HashMap<i64, Vec<i64>> = repo.groups().list_memberships()?.into_iter().collect();
    let groups = repo.groups().list_including_deleted()?;
    let groups = groups.into_iter().map(|group: Group| GroupWithMembers {
        member_ids: members.remove(&group.id).unwrap_or_default(),
        group,
    });
    let access_records = repo.access_records().list()?;
    let upstreams = repo.upstreams().list()?;
    let ids: Vec<String> = upstreams.iter().map(|upstream| upstream.id.clone()).collect();
    let manual_models = repo.upstream_models().list_manual_models_by_upstreams(&ids)?;
    let mut manual_models: HashMap<_, _> = manual_models.into_iter().collect();
    let upstreams = upstreams.iter().map(|upstream| {
        let models = manual_models.remove(&upstream.id).unwrap_or_default();
        vendors.export(upstream, &models)
    });
    let proxies = repo.proxies().list()?.into_iter().map(|proxy| Proxy {
        id: proxy.id,
        name: proxy.name,
        url: proxy.url,
        dial_timeout_seconds: proxy.dial_timeout_seconds,
    });
    Ok(ExportPayload {
        version: EXPORT_VERSION,
        exported_at: iso_string(repo.now_ms()),
        data: ExportData {
            users: repo.users().list_including_deleted()?,
            oauth_identities: repo.oauth_identities().list_all()?,
            user_totp: repo.user_totp().list_all()?,
            user_recovery_codes: repo.user_recovery_codes().list_all()?,
            user_passkeys: repo.user_passkeys().list_all()?,
            user_preferences: repo.user_preferences().list_all()?,
            groups: groups.collect(),
            access_records: access_records.iter().map(|record| record.input()).collect(),
            upstream_groups: repo.upstream_groups().list_with_members()?,
            sponsorships: repo.delegation().sponsorships()?,
            group_owners: repo.delegation().group_owners()?,
            invitation_grants: repo.delegation().grants()?,
            api_keys: repo.api_keys().list_including_deleted()?,
            upstreams: upstreams.collect::<anyhow::Result<_>>()?,
            proxies: proxies.collect(),
            usage: repo.usage().list_all()?,
            search_usage: repo.web_search_usage().list_all()?,
            upstream_metrics: repo.upstream_metrics().list_all()?,
            performance_included: with_performance,
            search_config: parse_web_search_config(&repo.web_search_config().get()?)?,
            site_settings: repo.site_settings().get()?,
            client_settings: repo.client_settings().list_all()?,
            performance: with_performance.then(|| repo.performance().list_all()).transpose()?,
        },
    })
}

pub async fn export(State(control_plane): Service, Query(query): Query<ExportQuery>) -> Answer {
    let with_performance = query.include_performance.as_deref() == Some("1");
    let services = control_plane.clone();
    let payload = control_plane.call(move |repo| export_from(repo, services.vendors(), with_performance));
    ok(&payload.await?)
}

// --- Import ---

/// `groupNameKey`: names that the database takes for one, which compares them
/// up to a NUL and without regard to the case of ASCII letters.
fn group_name_key(name: &str) -> (String, usize) {
    let compared = name.split('\0').next().unwrap_or_default();
    (compared.to_ascii_lowercase(), name.len())
}

/// `validateApiKeyIdentities`: no two keys may share an id or a secret.
fn check_api_keys(records: &[ApiKey], existing: &[ApiKey]) -> Result<(), String> {
    let mut ids = HashMap::new();
    let mut keys = HashMap::new();
    let mut secrets = HashMap::new();
    for (index, record) in records.iter().enumerate() {
        let id = &*record.id;
        if let Some(prior) = ids.insert(id, index) {
            return Err(format!("duplicate apiKeys id {id} at indexes {prior} and {index}"));
        }
        if let Some(prior) = keys.insert(&*record.key, id) {
            return Err(format!("duplicate apiKeys raw key used by {prior} and {id}"));
        }
        if let Some(prior) = secrets.insert(&*record.server_secret, id) {
            return Err(format!("duplicate apiKeys server secret used by {prior} and {id}"));
        }
    }
    let keys: HashMap<_, _> = existing.iter().map(|record| (&*record.key, &*record.id)).collect();
    let secrets: HashMap<_, _> = existing
        .iter()
        .map(|record| (&*record.server_secret, &*record.id))
        .collect();
    for record in records {
        let id = &*record.id;
        if let Some(other) = keys.get(&*record.key).filter(|other| **other != id) {
            return Err(format!(
                "apiKeys raw key for {id} conflicts with existing api key {other}"
            ));
        }
        if let Some(other) = secrets.get(&*record.server_secret).filter(|other| **other != id) {
            return Err(format!(
                "apiKeys server secret for {id} conflicts with existing api key {other}"
            ));
        }
    }
    Ok(())
}

/// Whether what is merged belongs to somebody else here.
fn check_owners(repo: Ctx<'_>, data: &ImportData) -> Result<(), Fault> {
    let existing = repo.oauth_identities().list_all()?;
    let owners: HashMap<_, _> = existing
        .iter()
        .map(|identity| ((&*identity.provider, &*identity.provider_user_id), identity.user_id))
        .collect();
    for identity in &data.oauth_identities {
        let account = (&*identity.provider, &*identity.provider_user_id);
        if let Some(owner) = owners.get(&account).filter(|owner| **owner != identity.user_id) {
            return Err(bad_request(format!(
                "invalid oauthIdentities: {} account {} is linked to existing user {owner}",
                account.0, account.1
            )));
        }
    }
    let existing = repo.user_passkeys().list_all()?;
    let owners: HashMap<_, _> = existing
        .iter()
        .map(|passkey| (&*passkey.credential_id, passkey.user_id))
        .collect();
    for passkey in &data.user_passkeys {
        let credential = &*passkey.credential_id;
        if let Some(owner) = owners.get(credential).filter(|owner| **owner != passkey.user_id) {
            return Err(bad_request(format!(
                "invalid userPasskeys: passkey {credential} is registered to existing user {owner}"
            )));
        }
    }
    Ok(())
}

fn check_group_names(retained: &[Group], imported: &[GroupWithMembers]) -> Result<(), String> {
    let mut names = HashMap::new();
    for group in retained.iter().chain(imported.iter().map(|group| &group.group)) {
        if group.deleted_at.is_some() {
            continue;
        }
        if let Some(prior) = names.insert(group_name_key(&group.name), group.id) {
            return Err(format!(
                "invalid groups: active group names conflict for ids {prior} and {}",
                group.id
            ));
        }
    }
    Ok(())
}

fn check_upstream_group_names(repo: Ctx<'_>, imported: &[UpstreamGroupWithMembers]) -> Result<(), Fault> {
    for UpstreamGroupWithMembers { group, .. } in imported {
        let known = repo.upstream_groups().find_by_name(&group.name)?;
        if let Some(known) = known.filter(|known| known.id != group.id) {
            return Err(bad_request(format!(
                "invalid upstreamGroups: names conflict for ids {} and {}",
                known.id, group.id
            )));
        }
    }
    Ok(())
}

/// `validateProxyFallbackReferences`: every proxy that an upstream names must
/// be there after the import.
fn check_proxies(data: &ImportData, mut known: HashSet<String>) -> Result<(), String> {
    known.extend(data.proxies.iter().map(|proxy| proxy.id.clone()));
    for upstream in &data.upstreams {
        let mut entries = upstream.record.proxy_fallback_list.iter();
        if let Some(entry) = entries.find(|entry| !is_known_egress(entry, &known)) {
            return Err(format!(
                "invalid upstreams: upstream {} references unknown proxy {}",
                upstream.record.id, entry.id
            ));
        }
    }
    Ok(())
}

/// `normalizeUpstreamOrder`.
fn in_order(mut upstreams: Vec<ImportedUpstream>) -> Vec<ImportedUpstream> {
    upstreams.sort_by(|left, right| {
        let (left, right) = (&left.record, &right.record);
        left.sort_order
            .cmp(&right.sort_order)
            .then_with(|| locale_compare(&left.created_at, &right.created_at))
            .then_with(|| locale_compare(&left.id, &right.id))
    });
    for (place, upstream) in upstreams.iter_mut().enumerate() {
        upstream.record.sort_order = place as i64;
    }
    upstreams
}

/// What is left to do when a backup is in the database.
struct Imported {
    counts: Value,
    /// The keys whose requests are recorded no longer.
    stopped: Vec<String>,
    upstreams: Vec<Saved>,
}

fn clear(repo: Ctx<'_>, with_performance: bool) -> anyhow::Result<()> {
    repo.sessions().delete_all()?;
    repo.delegation().delete_all()?;
    repo.oauth_identities().delete_all()?;
    repo.oauth_states().delete_all()?;
    repo.user_totp().delete_all()?;
    repo.user_recovery_codes().delete_all()?;
    repo.user_passkeys().delete_all()?;
    repo.auth_challenges().delete_all()?;
    repo.api_keys().delete_all()?;
    repo.usage().delete_all()?;
    repo.web_search_usage().delete_all()?;
    repo.upstream_metrics().delete_all()?;
    repo.upstream_groups().delete_all()?;
    repo.upstreams().delete_all()?;
    repo.proxies().delete_all()?;
    repo.openai_responses_snapshots().delete_all()?;
    repo.openai_responses_items().delete_all()?;
    repo.user_preferences().delete_all()?;
    repo.client_settings().delete_all()?;
    repo.access_records().delete_all()?;
    repo.groups().delete_all()?;
    repo.users().delete_all()?;
    if with_performance {
        repo.performance().delete_all()?;
    }
    Ok(())
}

fn import_into(repo: Ctx<'_>, registry: &UpstreamRegistry, mode: Mode, data: ImportData) -> Result<Imported, Fault> {
    let is_merge = mode == Mode::Merge;
    let existing_keys = repo.api_keys().list_including_deleted()?;
    check_api_keys(&data.api_keys, if is_merge { &existing_keys } else { &[] })
        .map_err(|error| bad_request(format!("invalid apiKeys: {error}")))?;
    let mut retained_groups = Vec::new();
    let mut known_proxies = HashSet::new();
    let mut upstreams = Vec::new();
    if is_merge {
        check_owners(repo, &data)?;
        check_upstream_group_names(repo, &data.upstream_groups)?;
        let imported: HashSet<i64> = data.groups.iter().map(|group| group.group.id).collect();
        retained_groups = repo.groups().list()?;
        retained_groups.retain(|group| !imported.contains(&group.id));
        known_proxies = known_proxy_ids(repo)?;
        let imported: HashSet<&str> = data.upstreams.iter().map(|upstream| &*upstream.record.id).collect();
        let existing = repo.upstreams().list()?.into_iter();
        let retained = existing.filter(|upstream| !imported.contains(&*upstream.id));
        upstreams.extend(retained.map(|upstream| ImportedUpstream {
            record: upstream.record,
            manual_models: None,
        }));
    }
    check_group_names(&retained_groups, &data.groups).map_err(bad_request)?;
    check_proxies(&data, known_proxies).map_err(bad_request)?;

    let counts = json!({
        "users": data.users.len(),
        "oauthIdentities": data.oauth_identities.len(),
        "userTotp": data.user_totp.len(),
        "userRecoveryCodes": data.user_recovery_codes.len(),
        "userPasskeys": data.user_passkeys.len(),
        "userPreferences": data.user_preferences.len(),
        "groups": data.groups.len(),
        "accessRecords": data.access_records.len(),
        "apiKeys": data.api_keys.len(),
        "upstreams": data.upstreams.len(),
        "proxies": data.proxies.len(),
        "usage": data.usage.len(),
        "searchUsage": data.search_usage.len(),
        "upstreamMetrics": data.upstream_metrics.len(),
        "performance": data.performance.as_ref().map_or(0, Vec::len),
    });
    let stopped = existing_keys.into_iter().filter(|existing| {
        let is_stopped = |key: &&ApiKey| key.id == existing.id && key.dump_retention_seconds.is_none();
        !is_merge || existing.dump_retention_seconds.is_some() && data.api_keys.iter().any(|key| is_stopped(&key))
    });
    let stopped = stopped.map(|key| key.id).collect();
    if !is_merge {
        clear(repo, data.performance.is_some())?;
    }

    // Users come before what belongs to them, proxies before the upstreams that
    // name them.
    for user in &data.users {
        repo.users().save(user, None)?;
    }
    for identity in &data.oauth_identities {
        repo.oauth_identities().upsert(identity)?;
    }
    for totp in &data.user_totp {
        repo.user_totp().save(totp)?;
    }
    if is_merge {
        let owners: HashSet<i64> = data.user_recovery_codes.iter().map(|code| code.user_id).collect();
        for owner in owners {
            repo.user_recovery_codes().delete_by_user_id(owner)?;
        }
    }
    for code in &data.user_recovery_codes {
        repo.user_recovery_codes().insert(code)?;
    }
    for passkey in &data.user_passkeys {
        repo.user_passkeys().upsert(passkey)?;
    }
    for stored in &data.user_preferences {
        repo.user_preferences().save(stored.user_id, &stored.preferences)?;
    }
    repo.groups().restore(&data.groups)?;
    if !data.sponsorships.is_empty() {
        // What they were under before could close a circle with what they are
        // under in the backup.
        for user in &data.users {
            repo.delegation().delete_sponsorship(user.id)?;
        }
    }
    for sponsorship in &data.sponsorships {
        repo.delegation().save_sponsorship(sponsorship)?;
    }
    for owner in &data.group_owners {
        repo.delegation().save_group_owner(owner)?;
    }
    for grant in &data.invitation_grants {
        repo.delegation().save_grant(grant)?;
    }
    for UpstreamGroupWithMembers { group, members } in &data.upstream_groups {
        repo.upstream_groups().save(group)?;
        repo.upstream_groups().replace_members(&group.id, members)?;
    }
    for record in &data.access_records {
        repo.access_records().save(record)?;
    }
    for proxy in &data.proxies {
        repo.proxies().save(proxy)?;
    }
    for key in &data.api_keys {
        repo.api_keys().save(key)?;
    }
    for record in &data.usage {
        repo.usage().set(record)?;
    }
    for record in &data.search_usage {
        repo.web_search_usage().set(record)?;
    }
    for record in &data.upstream_metrics {
        repo.upstream_metrics().set(record)?;
    }
    upstreams.extend(data.upstreams);
    let saved = in_order(upstreams).into_iter().map(|upstream| {
        let ImportedUpstream { record, manual_models } = upstream;
        match repo.upstreams().get_by_id(&record.id)? {
            Some(previous) => replace_upstream(repo, registry, previous, record, manual_models),
            None => insert_upstream(repo, registry, Place::Stated, record, manual_models),
        }
    });
    let saved = saved.collect::<Result<_, _>>()?;
    for record in data.performance.iter().flatten() {
        repo.performance().set(record)?;
    }
    for record in &data.client_settings {
        repo.client_settings()
            .save(record.scope, &record.scope_id, &record.settings)?;
    }
    repo.web_search_config().save(&data.search_config)?;
    // Last, since these are remembered outside the database too.
    repo.site_settings().save(&data.site_settings)?;
    Ok(Imported {
        counts,
        stopped,
        upstreams: saved,
    })
}

/// Takes a backup in as a whole or not at all.
pub async fn import(State(control_plane): Service, Body(body): Body<ImportBody>) -> Answer {
    let services = control_plane.clone();
    let imported = control_plane.blocking(move |statements| {
        let data = parse_import_data(body.data, services.vendors().control_planes).map_err(bad_request)?;
        let registry = services.vendors().runtime;
        statements.call(|repo| atomically(repo, || import_into(repo, registry, body.mode, data)))
    });
    let Imported {
        counts,
        stopped,
        upstreams,
    } = imported.await?;
    for key in stopped {
        control_plane.dumps.broker.close(&key);
    }
    for upstream in upstreams {
        upstream.refresh_models(&control_plane.models)?;
    }
    ok(&json!({ "ok": true, "imported": counts }))
}
