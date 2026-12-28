//! Maps a transcript's `<domain>.<method>` and JSON arguments onto the Rust
//! repository, and its return value back to JSON.

use floway_gateway_repo::Ctx;
use floway_gateway_repo::api_keys::{ApiKey, ApiKeyUpdate};
use floway_gateway_repo::model_aliases::ModelAliasRecord;
use floway_gateway_repo::monitoring::{
    OverviewBucket, OverviewBucketId, PerformanceOverviewQuery, PerformanceSliceQuery, UsageOverviewQuery,
};
use floway_gateway_repo::proxies::{ProxyDialBackoffPolicy, ProxyPatch};
use floway_gateway_repo::upstreams::{StoredUpstreamRecord, UpstreamCatalogFilter, UpstreamReplaceInput};
use floway_gateway_repo::usage::WebSearchUsageFilter;
use floway_gateway_repo::users::{Group, GroupWithMembers, NewUser, User};
use rusqlite::types::ValueRef;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{arg, opt_arg, out};

/// A stored record in the TypeScript key order: `version` follows
/// `updatedAt` and `modelsCache` comes last.
fn record_json(stored: &StoredUpstreamRecord) -> Value {
    let Value::Object(fields) = json!(stored.record) else {
        unreachable!("a record is an object")
    };
    let mut out = serde_json::Map::new();
    for (key, value) in fields {
        let last_before_version = key == "updatedAt";
        out.insert(key, value);
        if last_before_version {
            out.insert("version".into(), json!(stored.version));
        }
    }
    out.insert("modelsCache".into(), json!(stored.models_cache));
    Value::Object(out)
}

fn out_record(stored: Option<StoredUpstreamRecord>) -> anyhow::Result<Value> {
    Ok(stored.as_ref().map_or(Value::Null, record_json))
}

fn out_records(stored: Vec<StoredUpstreamRecord>) -> anyhow::Result<Value> {
    Ok(stored.iter().map(record_json).collect())
}

/// `{ ...stored, ...patch }`.
fn patched(stored: &StoredUpstreamRecord, patch: Option<&Value>) -> StoredUpstreamRecord {
    let mut fields = record_json(stored);
    for (key, value) in patch.and_then(Value::as_object).into_iter().flatten() {
        fields[key] = value.clone();
    }
    StoredUpstreamRecord {
        version: arg(std::slice::from_ref(&fields["version"]), 0),
        models_cache: stored.models_cache.clone(),
        record: arg(&[fields], 0),
    }
}

/// See `$replaceUpstream` in `scripts/golden/repo.mts`.
fn replace_upstream(ctx: Ctx<'_>, a: &[Value]) -> anyhow::Result<Value> {
    let stored = ctx
        .upstreams()
        .get_by_id(&arg::<String>(a, 0))?
        .expect("the scenario's upstream exists");
    let rest = a.get(2).cloned().unwrap_or_else(|| json!({}));
    let field = |name: &str| rest.get(name).cloned().unwrap_or(Value::Null);
    out_record(ctx.upstreams().replace(&UpstreamReplaceInput {
        previous: patched(&stored, rest.get("previousPatch")),
        upstream: patched(&stored, a.get(1)).record,
        replace_state: arg(&[field("replaceState")], 0),
        manual_models: arg(&[field("manualModels")], 0),
        models_write: arg(&[field("modelsWrite")], 0),
    })?)
}

/// See `$saveState` in `scripts/golden/repo.mts`.
fn save_state(ctx: Ctx<'_>, a: &[Value]) -> anyhow::Result<Value> {
    let op = &a[1];
    let mut seen = Vec::new();
    ctx.upstreams().save_state(&arg::<String>(a, 0), |current, version| {
        seen.push(json!([current, version]));
        if seen.len() as u64 <= op["races"].as_u64().unwrap_or(0) {
            let race = op["race"].as_str().unwrap().replace("$n", &seen.len().to_string());
            ctx.conn.execute_batch(&race)?;
        }
        if let Some(message) = op["fail"].as_str() {
            anyhow::bail!("{message}");
        }
        let Some(merge) = op.get("merge") else {
            return Ok(op["set"].clone());
        };
        let mut next = current.as_object().cloned().unwrap_or_default();
        next.extend(merge.as_object().unwrap().clone());
        Ok(Value::Object(next))
    })?;
    Ok(Value::Array(seen))
}

/// See `$rows` in `scripts/golden/repo.mts`.
fn rows(ctx: Ctx<'_>, sql: &str) -> anyhow::Result<Value> {
    let rows = ctx.all(sql, [], |row| {
        (0..row.column_count())
            .map(|at| {
                Ok(match row.get_ref(at)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(value) => json!(value),
                    ValueRef::Real(value) => json!(value),
                    ValueRef::Text(value) => json!(String::from_utf8_lossy(value)),
                    ValueRef::Blob(_) => unreachable!("no scenario selects a blob"),
                })
            })
            .collect::<rusqlite::Result<Value>>()
    })?;
    Ok(Value::Array(rows))
}

/// Field `name` of an options object.
fn field<T: DeserializeOwned>(options: &Value, name: &str) -> T {
    arg(&[options.get(name).cloned().unwrap_or(Value::Null)], 0)
}

fn overview_bucket(options: &Value) -> OverviewBucket {
    let bucket = &options["bucket"];
    if bucket == "all" {
        OverviewBucket::All
    } else if bucket.get("calendar").is_some() {
        OverviewBucket::Calendar {
            calendar: field(bucket, "calendar"),
            timezone_offset_minutes: field(bucket, "timezoneOffsetMinutes"),
        }
    } else {
        OverviewBucket::Grid {
            origin: field(bucket, "origin"),
            hours: field(bucket, "hours"),
        }
    }
}

fn usage_overview(ctx: Ctx<'_>, o: &Value) -> anyhow::Result<Value> {
    out(ctx.usage().query_overview(&UsageOverviewQuery {
        actor_user_id: field(o, "actorUserId"),
        is_admin: field(o, "isAdmin"),
        visible_user_ids: field(o, "visibleUserIds"),
        hides_upstreams: false,
        visible_upstreams: field(o, "visibleUpstreams"),
        start: field(o, "start"),
        end: field(o, "end"),
        owned_keys_only: field(o, "ownedKeysOnly"),
        filters: field(o, "filters"),
        bucket: overview_bucket(o),
        hourly_buckets: field::<Vec<OverviewBucketId>>(o, "hourlyBuckets"),
    })?)
}

/// See `$performanceOverview` in `scripts/golden/repo.mts`.
fn performance_overview(ctx: Ctx<'_>, o: &Value) -> anyhow::Result<Value> {
    let prefix: usize = field(o, "bucketPrefix");
    out(ctx.performance().query_overview(&PerformanceOverviewQuery {
        actor_user_id: field(o, "actorUserId"),
        is_admin: field(o, "isAdmin"),
        visible_user_ids: field(o, "visibleUserIds"),
        hides_upstreams: false,
        visible_upstreams: field(o, "visibleUpstreams"),
        start: field(o, "start"),
        end: field(o, "end"),
        group_by: field(o, "groupBy"),
        filters: field(o, "filters"),
        bucket_for_hour: |hour: &str| Ok(hour[..prefix].to_owned()),
    })?)
}

fn performance_slices(ctx: Ctx<'_>, o: &Value) -> anyhow::Result<Value> {
    out(ctx.performance().query_slices(&PerformanceSliceQuery {
        actor_user_id: field(o, "actorUserId"),
        is_admin: field(o, "isAdmin"),
        visible_user_ids: field(o, "visibleUserIds"),
        hides_upstreams: false,
        visible_upstreams: field(o, "visibleUpstreams"),
        start: field(o, "start"),
        end: field(o, "end"),
        filters: field(o, "filters"),
        dimension: field(o, "dimension"),
        owned_keys_only: field(o, "ownedKeysOnly"),
        bucket: overview_bucket(o),
        hourly_buckets: field(o, "hourlyBuckets"),
        include_totals: field(o, "includeTotals"),
        include_facets: field(o, "includeFacets"),
    })?)
}

/// `{ $version: id }` stands for that upstream's current row version.
fn resolve_versions(ctx: Ctx<'_>, value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(|item| resolve_versions(ctx, item)).collect(),
        Value::Object(map) => match map.get("$version") {
            Some(id) => ctx
                .conn
                .query_row("SELECT version FROM upstreams WHERE id = ?", [id.as_str()], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
                .into(),
            None => Value::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), resolve_versions(ctx, value)))
                    .collect(),
            ),
        },
        scalar => scalar.clone(),
    }
}

pub fn dispatch(ctx: Ctx<'_>, call: &str, args: &[Value]) -> anyhow::Result<Value> {
    let a: &[Value] = &args.iter().map(|arg| resolve_versions(ctx, arg)).collect::<Vec<_>>();
    match call {
        "apiKeys.list" => out(ctx.api_keys().list()?),
        "apiKeys.listIncludingDeleted" => out(ctx.api_keys().list_including_deleted()?),
        "apiKeys.listByUserId" => out(ctx.api_keys().list_by_user_id(arg(a, 0))?),
        "apiKeys.listByUserIdIncludingDeleted" => out(ctx.api_keys().list_by_user_id_including_deleted(arg(a, 0))?),
        "apiKeys.findByRawKey" => out(ctx.api_keys().find_by_raw_key(&arg::<String>(a, 0))?),
        "apiKeys.getById" => out(ctx.api_keys().get_by_id(&arg::<String>(a, 0))?),
        "apiKeys.save" => out(ctx.api_keys().save(&arg::<ApiKey>(a, 0))?),
        "apiKeys.update" => out(ctx
            .api_keys()
            .update(&arg::<String>(a, 0), &arg::<ApiKeyUpdate>(a, 1))?),
        "apiKeys.setLastUsedAt" => out(ctx
            .api_keys()
            .set_last_used_at(&arg::<String>(a, 0), &arg::<String>(a, 1))?),
        "apiKeys.softDelete" => out(ctx.api_keys().soft_delete(&arg::<String>(a, 0))?),
        "apiKeys.softDeleteByUserId" => out(ctx.api_keys().soft_delete_by_user_id(arg(a, 0))?),
        "apiKeys.deleteAll" => out(ctx.api_keys().delete_all()?),

        "users.list" => out(ctx.users().list()?),
        "users.listIncludingDeleted" => out(ctx.users().list_including_deleted()?),
        "users.getById" => out(ctx.users().get_by_id(arg(a, 0))?),
        "users.findByUsername" => out(ctx.users().find_by_username(&arg::<String>(a, 0))?),
        "users.createNewUser" => {
            // TS returns `{ ...template, enabled, id }`: key order follows the
            // caller's template, which a Rust struct does not carry.
            let created = out(ctx.users().create_new_user(&arg::<NewUser>(a, 0))?)?;
            let mut spread = a[0].as_object().cloned().unwrap_or_default();
            spread.insert("enabled".into(), created["enabled"].clone());
            spread.insert("id".into(), created["id"].clone());
            Ok(Value::Object(spread))
        }
        "users.save" => out(ctx
            .users()
            .save(&arg::<User>(a, 0), opt_arg::<Vec<i64>>(a, 1).as_deref())?),
        "users.softDelete" => out(ctx.users().soft_delete(arg(a, 0))?),
        "users.deleteAll" => out(ctx.users().delete_all()?),

        "groups.list" => out(ctx.groups().list()?),
        "groups.listIncludingDeleted" => out(ctx.groups().list_including_deleted()?),
        "groups.getById" => out(ctx.groups().get_by_id(arg(a, 0))?),
        "groups.findByName" => out(ctx.groups().find_by_name(&arg::<String>(a, 0))?),
        "groups.create" => out(ctx.groups().create(&arg::<String>(a, 0), arg(a, 1))?),
        "groups.save" => out(ctx.groups().save(&arg::<Group>(a, 0))?),
        "groups.restore" => out(ctx.groups().restore(&arg::<Vec<GroupWithMembers>>(a, 0))?),
        "groups.softDelete" => out(ctx.groups().soft_delete(arg(a, 0))?),
        "groups.listMemberships" => out(ctx.groups().list_memberships()?),
        "groups.setMember" => out(ctx.groups().set_member(arg(a, 0), arg(a, 1), arg(a, 2))?),
        "groups.replaceUserGroups" => out(ctx.groups().replace_user_groups(arg(a, 0), &arg::<Vec<i64>>(a, 1))?),
        "groups.listMemberIds" => out(ctx.groups().list_member_ids(arg(a, 0))?),
        "groups.listIdsByUserId" => out(ctx.groups().list_ids_by_user_id(arg(a, 0))?),
        "groups.listIdsByUserIds" => out(ctx.groups().list_ids_by_user_ids(&arg::<Vec<i64>>(a, 0))?),
        "groups.replaceMembers" => out(ctx.groups().replace_members(arg(a, 0), &arg::<Vec<i64>>(a, 1))?),
        "groups.deleteMembershipsByUserId" => out(ctx.groups().delete_memberships_by_user_id(arg(a, 0))?),
        "groups.deleteAll" => out(ctx.groups().delete_all()?),

        "accessRecords.list" => out(ctx.access_records().list()?),
        "accessRecords.getById" => out(ctx.access_records().get_by_id(arg(a, 0))?),
        "accessRecords.listByPrincipal" => out(ctx.access_records().list_by_principal(&arg(a, 0))?),
        "accessRecords.listByPrincipals" => out(ctx.access_records().list_by_principals(&arg::<Vec<_>>(a, 0))?),
        "accessRecords.save" => out(ctx.access_records().save(&arg(a, 0))?),
        "accessRecords.replace" => out(ctx.access_records().replace(arg(a, 0), &arg(a, 1))?),
        "accessRecords.reorderModel" => out(ctx.access_records().reorder_model(
            &serde_json::from_value(serde_json::json!({
                "kind": "upstreamModel",
                "upstreamId": arg::<String>(a, 0),
                "model": { "kind": "exact", "value": "any" },
            }))?,
            &arg::<Vec<i64>>(a, 1),
            &arg::<Vec<i64>>(a, 2),
        )?),
        "accessRecords.delete" => out(ctx.access_records().delete(arg(a, 0))?),
        "accessRecords.deleteByPrincipal" => out(ctx.access_records().delete_by_principal(&arg(a, 0))?),
        "accessRecords.deleteAll" => out(ctx.access_records().delete_all()?),

        "sessions.getByIdAndTouch" => out(ctx.sessions().get_by_id_and_touch(&arg::<String>(a, 0))?),
        "sessions.create" => out(ctx.sessions().create(arg(a, 0), opt_arg(a, 1).as_ref())?),
        "sessions.deleteById" => out(ctx.sessions().delete_by_id(&arg::<String>(a, 0))?),
        "sessions.deleteByUserId" => out(ctx.sessions().delete_by_user_id(arg(a, 0))?),
        "sessions.deleteByUserIdExcept" => out(ctx
            .sessions()
            .delete_by_user_id_except(arg(a, 0), &arg::<String>(a, 1))?),
        "sessions.deleteAll" => out(ctx.sessions().delete_all()?),

        "oauthIdentities.findByProviderUserId" => out(ctx
            .oauth_identities()
            .find_by_provider_user_id(&arg::<String>(a, 0), &arg::<String>(a, 1))?),
        "oauthIdentities.listByUserId" => out(ctx.oauth_identities().list_by_user_id(arg(a, 0))?),
        "oauthIdentities.listAll" => out(ctx.oauth_identities().list_all()?),
        "oauthIdentities.link" => out(ctx.oauth_identities().link(&arg(a, 0))?),
        "oauthIdentities.upsert" => out(ctx.oauth_identities().upsert(&arg(a, 0))?),
        "oauthIdentities.deleteByUserId" => out(ctx.oauth_identities().delete_by_user_id(arg(a, 0))?),
        "oauthIdentities.deleteAll" => out(ctx.oauth_identities().delete_all()?),
        "oauthStates.create" => out(ctx.oauth_states().create(&arg(a, 0))?),
        "oauthStates.consume" => {
            out(ctx
                .oauth_states()
                .consume(&arg::<String>(a, 0), &arg::<String>(a, 1), &arg::<String>(a, 2))?)
        }
        "oauthStates.deleteExpired" => out(ctx.oauth_states().delete_expired(&arg::<String>(a, 0))?),
        "oauthStates.deleteAll" => out(ctx.oauth_states().delete_all()?),

        "userTotp.get" => out(ctx.user_totp().get(arg(a, 0))?),
        "userTotp.listAll" => out(ctx.user_totp().list_all()?),
        "userTotp.save" => out(ctx.user_totp().save(&arg(a, 0))?),
        "userTotp.delete" => out(ctx.user_totp().delete(arg(a, 0))?),
        "userTotp.deleteAll" => out(ctx.user_totp().delete_all()?),
        "userRecoveryCodes.listByUserId" => out(ctx.user_recovery_codes().list_by_user_id(arg(a, 0))?),
        "userRecoveryCodes.listAll" => out(ctx.user_recovery_codes().list_all()?),
        "userRecoveryCodes.replaceForUser" => out(ctx.user_recovery_codes().replace_for_user(
            arg(a, 0),
            &arg::<Vec<String>>(a, 1),
            &arg::<String>(a, 2),
        )?),
        "userRecoveryCodes.insert" => out(ctx.user_recovery_codes().insert(&arg(a, 0))?),
        "userRecoveryCodes.markUsed" => out(ctx.user_recovery_codes().mark_used(arg(a, 0), &arg::<String>(a, 1))?),
        "userRecoveryCodes.deleteByUserId" => out(ctx.user_recovery_codes().delete_by_user_id(arg(a, 0))?),
        "userRecoveryCodes.deleteAll" => out(ctx.user_recovery_codes().delete_all()?),

        "userPasskeys.listByUserId" => out(ctx.user_passkeys().list_by_user_id(arg(a, 0))?),
        "userPasskeys.findById" => out(ctx.user_passkeys().find_by_id(arg(a, 0))?),
        "userPasskeys.findByCredentialId" => out(ctx.user_passkeys().find_by_credential_id(&arg::<String>(a, 0))?),
        "userPasskeys.create" => out(ctx.user_passkeys().create(&arg(a, 0))?),
        "userPasskeys.upsert" => out(ctx.user_passkeys().upsert(&arg(a, 0))?),
        "userPasskeys.updateCounter" => {
            out(ctx
                .user_passkeys()
                .update_counter(arg(a, 0), arg(a, 1), &arg::<String>(a, 2))?)
        }
        "userPasskeys.deleteById" => out(ctx.user_passkeys().delete_by_id(arg(a, 0), arg(a, 1))?),
        "userPasskeys.deleteByUserId" => out(ctx.user_passkeys().delete_by_user_id(arg(a, 0))?),
        "userPasskeys.listAll" => out(ctx.user_passkeys().list_all()?),
        "userPasskeys.deleteAll" => out(ctx.user_passkeys().delete_all()?),

        "authChallenges.create" => out(ctx.auth_challenges().create(&arg(a, 0))?),
        "authChallenges.get" => {
            out(ctx
                .auth_challenges()
                .get(&arg::<String>(a, 0), &arg::<String>(a, 1), &arg::<String>(a, 2))?)
        }
        "authChallenges.consume" => {
            out(ctx
                .auth_challenges()
                .consume(&arg::<String>(a, 0), &arg::<String>(a, 1), &arg::<String>(a, 2))?)
        }
        "authChallenges.incrementAttempts" => out(ctx.auth_challenges().increment_attempts(&arg::<String>(a, 0))?),
        "authChallenges.delete" => out(ctx.auth_challenges().delete(&arg::<String>(a, 0))?),
        "authChallenges.deleteExpired" => out(ctx.auth_challenges().delete_expired(&arg::<String>(a, 0))?),
        "authChallenges.deleteAll" => out(ctx.auth_challenges().delete_all()?),

        "readUserDirectory" => out(floway_gateway_repo::users::read_user_directory(&ctx)?),

        "userPreferences.get" => out(ctx.user_preferences().get(arg(a, 0))?),
        "userPreferences.save" => out(ctx.user_preferences().save(arg(a, 0), &arg(a, 1))?),
        "userPreferences.listAll" => out(ctx.user_preferences().list_all()?),
        "userPreferences.deleteAll" => out(ctx.user_preferences().delete_all()?),

        "agentSetup.findByToken" => out(ctx.agent_setup().find_by_token(&arg::<String>(a, 0))?),
        "agentSetup.latestByUserId" => out(ctx.agent_setup().latest_by_user_id(arg(a, 0))?),
        "agentSetup.insertForUser" => out(ctx.agent_setup().insert_for_user(&arg(a, 0))?),
        "agentSetup.updateConfiguration" => out(ctx.agent_setup().update_configuration(&arg(a, 0))?),
        "agentSetup.renewLease" => out(ctx.agent_setup().renew_lease(&arg(a, 0))?),

        "siteSettings.get" => out(ctx.site_settings().get()?),
        "siteSettings.save" => out(ctx.site_settings().save(&arg(a, 0))?),
        "clientSettings.get" => out(ctx.client_settings().get(arg(a, 0), &arg::<String>(a, 1))?),
        "clientSettings.getEffectiveLayers" => out(ctx
            .client_settings()
            .get_effective_layers(arg(a, 0), &arg::<String>(a, 1))?),
        "clientSettings.listByScope" => out(ctx
            .client_settings()
            .list_by_scope(arg(a, 0), &arg::<Vec<String>>(a, 1))?),
        "clientSettings.save" => out(ctx
            .client_settings()
            .save(arg(a, 0), &arg::<String>(a, 1), &arg(a, 2))?),
        "clientSettings.listAll" => out(ctx.client_settings().list_all()?),
        "clientSettings.deleteAll" => out(ctx.client_settings().delete_all()?),
        "webSearchConfig.get" => out(ctx.web_search_config().get()?),
        "webSearchConfig.save" => out(ctx.web_search_config().save(&arg(a, 0))?),

        "proxies.list" => out(ctx.proxies().list()?),
        "proxies.getById" => out(ctx.proxies().get_by_id(&arg::<String>(a, 0))?),
        "proxies.insert" => out(ctx.proxies().insert(&arg(a, 0))?),
        "proxies.patch" => out(ctx.proxies().patch(&arg::<String>(a, 0), &arg::<ProxyPatch>(a, 1))?),
        "proxies.delete" => out(ctx.proxies().delete(&arg::<String>(a, 0))?),
        "proxies.deleteAll" => out(ctx.proxies().delete_all()?),
        "proxies.save" => out(ctx.proxies().save(&arg(a, 0))?),
        "proxies.findUpstreamsReferencing" => out(ctx.proxies().find_upstreams_referencing(&arg::<String>(a, 0))?),

        "proxyBackoffs.recordDialFailure" => out(ctx.proxy_backoffs().record_dial_failure(
            &arg::<String>(a, 0),
            &arg::<String>(a, 1),
            &arg::<String>(a, 2),
            arg::<ProxyDialBackoffPolicy>(a, 3),
        )?),
        "proxyBackoffs.recordDialSuccess" => out(ctx
            .proxy_backoffs()
            .record_dial_success(&arg::<String>(a, 0), &arg::<String>(a, 1))?),
        "proxyBackoffs.listForUpstream" => out(ctx.proxy_backoffs().list_for_upstream(&arg::<String>(a, 0))?),
        "proxyBackoffs.listForProxy" => out(ctx.proxy_backoffs().list_for_proxy(&arg::<String>(a, 0))?),
        "proxyBackoffs.listAll" => out(ctx.proxy_backoffs().list_all()?),
        "proxyBackoffs.resetForProxy" => out(ctx.proxy_backoffs().reset_for_proxy(&arg::<String>(a, 0))?),
        "proxyBackoffs.reset" => out(ctx.proxy_backoffs().reset(&arg::<String>(a, 0), &arg::<String>(a, 1))?),

        "modelAliases.list" => out(ctx.model_aliases().list()?),
        "modelAliases.getByName" => out(ctx.model_aliases().get_by_name(&arg::<String>(a, 0))?),
        "modelAliases.getById" => out(ctx.model_aliases().get_by_id(&arg::<String>(a, 0))?),
        "modelAliases.insert" => out(ctx.model_aliases().insert(&arg::<ModelAliasRecord>(a, 0))?),
        "modelAliases.update" => out(ctx.model_aliases().update(&arg::<ModelAliasRecord>(a, 0))?),
        "modelAliases.delete" => out(ctx.model_aliases().delete(&arg::<String>(a, 0))?),
        "upstreams.list" => out_records(ctx.upstreams().list()?),
        "upstreams.listIds" => out(ctx.upstreams().list_ids()?),
        "upstreams.listMeta" => out(ctx.upstreams().list_meta()?),
        "upstreams.getMetaByIds" => out(ctx.upstreams().get_meta_by_ids(&arg::<Vec<String>>(a, 0))?),
        "upstreams.getById" => out_record(ctx.upstreams().get_by_id(&arg::<String>(a, 0))?),
        "upstreams.listEnabledModelsCacheRows" => out(ctx.upstreams().list_enabled_models_cache_rows()?),
        "upstreams.reorder" => out(ctx
            .upstreams()
            .reorder(&arg::<Vec<String>>(a, 0), &arg::<Vec<_>>(a, 1))?),
        "upstreams.insertAtEnd" => out_record(ctx.upstreams().insert_at_end(&arg(a, 0))?),
        "upstreams.insert" => out_record(ctx.upstreams().insert(&arg(a, 0))?),
        "$replaceUpstream" => replace_upstream(ctx, a),
        "upstreams.delete" => out(ctx.upstreams().delete(&arg::<String>(a, 0))?),
        "upstreams.deleteAll" => out(ctx.upstreams().delete_all()?),
        "$saveState" => save_state(ctx, a),
        "upstreams.publishModelsRefresh" => out(ctx.upstreams().publish_models_refresh(&arg(a, 0))?),
        "upstreams.recordModelsRefreshFailure" => out(ctx.upstreams().record_models_refresh_failure(&arg(a, 0))?),

        "upstreamModels.resolve" => {
            let matches = ctx.upstream_models().resolve(
                &arg::<Vec<String>>(std::slice::from_ref(&a[0]["modelIds"]), 0),
                arg::<Option<Vec<String>>>(std::slice::from_ref(&a[0]["upstreamIds"]), 0).as_deref(),
            )?;
            Ok(matches
                .into_iter()
                .map(|found| {
                    json!({
                        "matchedInputId": found.matched_input_id,
                        "matchedForm": found.matched_form,
                        "upstream": record_json(&found.upstream),
                        "model": found.model,
                    })
                })
                .collect())
        }
        "upstreamModels.listCatalog" => out(ctx
            .upstream_models()
            .list_catalog(&arg::<Option<UpstreamCatalogFilter>>(a, 0).unwrap_or_default())?),
        "upstreamModels.listAddressableIdsForUpstreams" => out(ctx
            .upstream_models()
            .list_addressable_ids_for_upstreams(&arg::<Vec<String>>(a, 0))?),
        "upstreamModels.countActiveByUpstream" => out(ctx
            .upstream_models()
            .count_active_by_upstream(opt_arg::<Vec<String>>(a, 0).as_deref())?),
        "upstreamModels.listByUpstream" => out(ctx.upstream_models().list_by_upstream(
            &arg::<String>(a, 0),
            a.get(1).map(|options| arg(std::slice::from_ref(&options["source"]), 0)),
        )?),
        "upstreamModels.getByKey" => {
            out(ctx
                .upstream_models()
                .get_by_key(&arg::<String>(a, 0), &arg::<String>(a, 1), arg(a, 2))?)
        }
        "upstreamModels.listManualModels" => out(ctx.upstream_models().list_manual_models(&arg::<String>(a, 0))?),
        "upstreamModels.listManualModelsByUpstreams" => out(ctx
            .upstream_models()
            .list_manual_models_by_upstreams(&arg::<Vec<String>>(a, 0))?),

        "upstreamMetrics.record" => out(ctx.upstream_metrics().record(&arg(a, 0))?),
        "upstreamMetrics.set" => out(ctx.upstream_metrics().set(&arg(a, 0))?),
        "upstreamMetrics.listAll" => out(ctx.upstream_metrics().list_all()?),
        "upstreamMetrics.deleteAll" => out(ctx.upstream_metrics().delete_all()?),
        "upstreamMetrics.query" => {
            out(ctx
                .upstream_metrics()
                .query(&arg::<String>(a, 0), arg(a, 1), arg(a, 2), arg(a, 3))?)
        }

        "usage.record" => out(ctx.usage().record(&arg(a, 0))?),
        "usage.set" => out(ctx.usage().set(&arg(a, 0))?),
        "usage.listAll" => out(ctx.usage().list_all()?),
        "usage.deleteAll" => out(ctx.usage().delete_all()?),
        "usage.query" => out(ctx.usage().query(
            field::<Option<Vec<String>>>(&a[0], "keyIds").as_deref(),
            &field::<String>(&a[0], "start"),
            &field::<String>(&a[0], "end"),
        )?),
        "usage.queryOverview" => usage_overview(ctx, &a[0]),

        "webSearchUsage.record" => out(ctx.web_search_usage().record(&arg(a, 0))?),
        "webSearchUsage.set" => out(ctx.web_search_usage().set(&arg(a, 0))?),
        "webSearchUsage.listAll" => out(ctx.web_search_usage().list_all()?),
        "webSearchUsage.deleteAll" => out(ctx.web_search_usage().delete_all()?),
        "webSearchUsage.query" => out(ctx.web_search_usage().query(
            &WebSearchUsageFilter {
                backend: field(&a[0], "backend"),
                key_id: field(&a[0], "keyId"),
                action: field(&a[0], "action"),
            },
            &field::<String>(&a[0], "start"),
            &field::<String>(&a[0], "end"),
        )?),

        "performance.recordSample" => out(ctx.performance().record_sample(&arg(a, 0))?),
        "performance.recordZeroOutputError" => out(ctx.performance().record_zero_output_error(&arg(a, 0))?),
        "performance.recordNeutral" => out(ctx.performance().record_neutral(&arg(a, 0))?),
        "performance.listAll" => out(ctx.performance().list_all()?),
        "performance.set" => out(ctx.performance().set(&arg(a, 0))?),
        "performance.deleteAll" => out(ctx.performance().delete_all()?),
        "performance.querySlices" => performance_slices(ctx, &a[0]),
        "$performanceOverview" => performance_overview(ctx, &a[0]),

        "requestLogs.insert" => out(ctx.request_logs().insert(&arg(a, 0))?),
        "requestLogs.list" => out(ctx.request_logs().list(&arg(a, 0))?),
        "requestLogs.getById" => out(ctx.request_logs().get_by_id(&arg::<String>(a, 0), arg(a, 1))?),
        "requestLogs.stats" => {
            let mut stats = out(ctx.request_logs().stats(&arg(a, 0), arg(a, 1))?)?;
            // Only this server tells it: `tests/request_log_stats.rs`.
            stats
                .as_object_mut()
                .unwrap()
                .shift_remove("clientErrorRequests")
                .unwrap();
            Ok(stats)
        }
        "requestLogs.deleteBeforeBatch" => out(ctx.request_logs().delete_before_batch(arg(a, 0), arg(a, 1))?),
        "requestLogs.countBefore" => out(ctx.request_logs().count_before(arg(a, 0))?),
        "requestLogs.deleteAll" => out(ctx.request_logs().delete_all()?),

        "openaiResponsesItems.deleteExpiredBatch" => {
            out(ctx
                .openai_responses_items()
                .delete_expired_batch(&arg::<String>(a, 0), arg(a, 1), arg(a, 2))?)
        }
        "openaiResponsesItems.findOldestRefreshedAt" => out(ctx
            .openai_responses_items()
            .find_oldest_refreshed_at(&arg::<String>(a, 0))?),
        "openaiResponsesItems.deleteAll" => out(ctx.openai_responses_items().delete_all()?),

        "openaiResponsesSnapshots.lookup" => {
            out(ctx
                .openai_responses_snapshots()
                .lookup(&arg::<String>(a, 0), &arg::<String>(a, 1), arg(a, 2))?)
        }
        "openaiResponsesSnapshots.insert" => out(ctx.openai_responses_snapshots().insert(&arg(a, 0))?),
        "openaiResponsesSnapshots.deleteExpiredBatch" => {
            out(ctx
                .openai_responses_snapshots()
                .delete_expired_batch(&arg::<String>(a, 0), arg(a, 1), arg(a, 2))?)
        }
        "openaiResponsesSnapshots.findOldestRefreshedAt" => out(ctx
            .openai_responses_snapshots()
            .find_oldest_refreshed_at(&arg::<String>(a, 0))?),
        "openaiResponsesSnapshots.deleteAll" => out(ctx.openai_responses_snapshots().delete_all()?),

        "upstreamResponsesState.lookupLongestPrefix" => out(ctx.upstream_responses_state().lookup_longest_prefix(
            &arg::<String>(a, 0),
            &arg::<String>(a, 1),
            &arg::<Vec<String>>(a, 2),
            arg(a, 3),
        )?),
        "upstreamResponsesState.upsert" => out(ctx.upstream_responses_state().upsert(&arg(a, 0))?),
        "upstreamResponsesState.deleteAncestors" => out(ctx.upstream_responses_state().delete_ancestors(
            &arg::<String>(a, 0),
            &arg::<String>(a, 1),
            &arg::<String>(a, 2),
        )?),
        "upstreamResponsesState.deleteExpiredBatch" => out(ctx
            .upstream_responses_state()
            .delete_expired_batch(arg(a, 0), arg(a, 1))?),

        "spilledFiles.claimCollectible" => {
            out(ctx
                .spilled_files()
                .claim_collectible(&arg::<String>(a, 0), arg(a, 1), arg(a, 2), arg(a, 3))?)
        }
        "spilledFiles.acknowledge" => out(ctx.spilled_files().acknowledge(&arg::<String>(a, 0))?),

        "expirationSweeps.backfillCleanupTracking" => {
            out(ctx.expiration_sweeps().backfill_cleanup_tracking(arg(a, 0))?)
        }
        "expirationSweeps.schedule" => {
            out(ctx
                .expiration_sweeps()
                .schedule(arg(a, 0), &arg::<String>(a, 1), arg(a, 2))?)
        }
        "expirationSweeps.claim" => out(ctx
            .expiration_sweeps()
            .claim(&arg::<String>(a, 0), arg(a, 1), arg(a, 2))?),
        "expirationSweeps.complete" => {
            out(ctx
                .expiration_sweeps()
                .complete(&arg::<String>(a, 0), arg(a, 1), arg(a, 2))?)
        }

        "scheduledMaintenance.tryClaim" => {
            out(ctx
                .scheduled_maintenance()
                .try_claim(&arg::<String>(a, 0), arg(a, 1), arg(a, 2))?)
        }
        "scheduledMaintenance.renew" => out(ctx.scheduled_maintenance().renew(&arg::<String>(a, 0), arg(a, 1))?),
        "scheduledMaintenance.release" => out(ctx.scheduled_maintenance().release(&arg::<String>(a, 0))?),

        "$rows" => rows(ctx, &arg::<String>(a, 0)),

        "modelAliases.deleteAll" => out(ctx.model_aliases().delete_all()?),

        _ => panic!("no dispatch for {call}"),
    }
}
