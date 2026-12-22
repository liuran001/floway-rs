//! Port of `gateway/control-plane/src/request-logs/routes.ts`.

use std::sync::Arc;

use axum::body::{Body as ResponseBody, Bytes};
use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::response::IntoResponse as _;
use floway_gateway_contracts::locale_compare;
use floway_gateway_contracts::retention::MILLISECONDS_PER_DAY;
use floway_gateway_repo::request_logs::{HydratedRequestLog, RequestLogFilter, RequestLogQuery};
use floway_gateway_repo::settings::RequestLogSettings;
use floway_gateway_repo::{Ctx, Repo};
use floway_gateway_runtime::Caller;
use floway_json::js_number;
use futures_util::stream::try_unfold;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::http::{Answer, Body, Fault, Params, Query, Service, bad_request, checked, forbidden, not_found, ok};
use crate::schemas;
use crate::shared::monitoring::Identity;

const DEFAULT_LIST_LIMIT: usize = 50;
const EXPORT_BATCH_SIZE: usize = 200;
const EXPORT_MAX_ROWS: usize = 50_000;

#[derive(Deserialize)]
pub struct ListQuery {
    view: Option<String>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    user_id: Option<i64>,
    key_id: Option<String>,
    upstream_id: Option<String>,
    model: Option<String>,
    operation: Option<String>,
    outcome: Option<String>,
    failures: Option<String>,
    q: Option<String>,
    before: Option<String>,
    page: Option<i64>,
    limit: Option<usize>,
    include_facets: Option<String>,
}

#[derive(Deserialize)]
pub struct CleanupBody {
    before_ms: i64,
    limit: Option<i64>,
}

checked! {
    ListQuery: schemas::request_logs_list_query(),
    CleanupBody: schemas::request_logs_cleanup_body(),
}

fn list_item(row: &HydratedRequestLog, identity: &Identity) -> Value {
    let is_admin = identity.actor.is_admin;
    let record = &row.record;
    json!({
        "id": record.id,
        "startedAt": record.started_at,
        "createdAt": record.created_at,
        "userId": record.user_id,
        "username": row.username,
        "keyId": record.key_id,
        "keyName": row.key_name,
        "keyDeleted": row.key_deleted,
        // Others do not learn which upstream answered them.
        "upstream": row.upstream.as_ref().filter(|_| is_admin),
        "method": record.method,
        "path": record.path,
        "operation": record.operation,
        "requestedModel": record.requested_model,
        "model": record.model,
        "targetApi": record.target_api,
        "isStream": record.is_stream,
        "status": record.status,
        "outcome": record.outcome,
        "durationMs": record.duration_ms,
        "ttftMs": record.ttft_ms.map(js_number),
        "tpotUs": record.tpot_us.map(js_number),
        "inputTokens": record.input_tokens,
        "outputTokens": record.output_tokens,
        "cacheReadTokens": record.cache_read_tokens,
        "cacheWriteTokens": record.cache_write_tokens,
        "cacheWrite1hTokens": record.cache_write_1h_tokens,
        "costUsd": record.cost_usd,
        "errorSummary": record.error_summary,
        "hasDump": record.has_dump,
        // A dump is only for its owner, whoever else sees the entry.
        "dumpAvailable": row.dump_alive && record.user_id == identity.actor.id,
        "adminMeta": record.admin_meta.as_ref().filter(|_| is_admin),
    })
}

fn detail_wire(row: &HydratedRequestLog, identity: &Identity) -> Value {
    let mut detail = list_item(row, identity);
    detail["usageDetail"] = json!(row.record.usage_detail);
    detail
}

/// What a request may see of what it asks for.
struct Scope {
    identity: Identity,
    settings: RequestLogSettings,
    filter: RequestLogFilter,
    can_view_all: bool,
    now_ms: i64,
}

/// The time that is asked for. Those who are bound to a longest range get the
/// latest one if they do not say where theirs starts.
fn time_range(
    query: &ListQuery,
    settings: &RequestLogSettings,
    is_bound: bool,
    now_ms: i64,
) -> Result<Option<i64>, Fault> {
    let (start_ms, end_ms) = (query.start_ms, query.end_ms);
    if start_ms.zip(end_ms).is_some_and(|(start, end)| start > end) {
        return Err(bad_request("start_ms must be less than or equal to end_ms"));
    }
    if !is_bound {
        return Ok(start_ms);
    }
    let longest = settings.user_max_range_days * MILLISECONDS_PER_DAY;
    let end = end_ms.map_or(now_ms, |end| end.min(now_ms));
    match start_ms {
        None => Ok(Some(end - longest)),
        Some(start) if end - start > longest => Err(bad_request(format!(
            "Time range cannot exceed {} days",
            settings.user_max_range_days
        ))),
        Some(start) => Ok(Some(start)),
    }
}

impl Scope {
    fn resolve(repo: Ctx<'_>, caller: Caller, query: &ListQuery, binds_admins: bool) -> Result<Self, Fault> {
        let now_ms = repo.now_ms();
        let identity = Identity::load(repo, caller.user)?;
        let settings = repo.site_settings().get()?.request_logs;
        let (actor_id, is_admin) = (identity.actor.id, identity.actor.is_admin);
        let can_view_all = is_admin || identity.visible_user_ids.iter().any(|id| *id != actor_id);
        let allowed_user_ids = match query.view.as_deref() == Some("self") || !can_view_all {
            true => Some(vec![actor_id]),
            false if is_admin => None,
            false => {
                let mut ids = identity.sorted_user_ids();
                if !ids.contains(&actor_id) {
                    ids.push(actor_id);
                }
                Some(ids)
            }
        };
        let start_ms = time_range(query, &settings, binds_admins || !is_admin, now_ms)?;
        let is_allowed = |id: i64| allowed_user_ids.as_ref().is_none_or(|ids| ids.contains(&id));
        let refuse = |what: &str| Err(forbidden(format!("You do not have permission to {what}.")));
        if query.user_id.is_some_and(|id| !is_allowed(id)) {
            return refuse("view request logs for this user");
        }
        if let Some(key_id) = query.key_id.as_deref().filter(|_| !is_admin) {
            let key = repo.api_keys().get_by_id(key_id)?;
            if !key.is_some_and(|key| is_allowed(key.user_id)) {
                return refuse("view request logs for this API key");
            }
        }
        if query.upstream_id.is_some() && !is_admin {
            return refuse("filter by upstream");
        }
        let filter = RequestLogFilter {
            allowed_user_ids,
            start_ms,
            end_ms: query.end_ms,
            user_id: query.user_id,
            key_id: query.key_id.clone(),
            upstream_id: query.upstream_id.clone(),
            model: query.model.clone(),
            operation: query.operation.clone(),
            outcome: query.outcome.clone(),
            failures_only: query.failures.as_deref() == Some("true"),
            q: query.q.clone().filter(|q| !q.is_empty()),
            include_upstream_in_search: is_admin,
            include_admin_meta_in_search: is_admin,
        };
        Ok(Self {
            identity,
            settings,
            filter,
            can_view_all,
            now_ms,
        })
    }

    /// What the filters of the page offer.
    fn facets(&self, repo: Ctx<'_>) -> anyhow::Result<Value> {
        let allowed = self.filter.allowed_user_ids.as_ref();
        let is_allowed = |id: i64| allowed.is_none_or(|ids| ids.contains(&id));
        let mut users: Vec<_> = self.identity.users.iter().filter(|user| is_allowed(user.id)).collect();
        users.sort_by(|left, right| locale_compare(&left.username, &right.username));
        let mut keys = repo.api_keys().list_including_deleted()?;
        keys.retain(|key| is_allowed(key.user_id));
        keys.sort_by(|left, right| locale_compare(&left.name, &right.name));
        let mut upstreams: Vec<_> = self.identity.upstreams.iter().collect();
        upstreams.retain(|_| self.identity.actor.is_admin);
        upstreams.sort_by(|left, right| locale_compare(&left.name, &right.name));
        let user = |id: i64, username: &str| json!({ "id": id, "username": username });
        Ok(json!({
            "users": users.iter().map(|known| user(known.id, &known.username)).collect::<Vec<_>>(),
            "keys": keys.iter().map(|key| json!({
                "id": key.id,
                "name": key.name,
                "userId": key.user_id,
                "deleted": key.deleted_at.is_some(),
            })).collect::<Vec<_>>(),
            "upstreams": upstreams.iter().map(|upstream| json!({
                "id": upstream.id,
                "name": upstream.name,
                "hue": upstream.hue,
            })).collect::<Vec<_>>(),
        }))
    }
}

pub async fn list(State(control_plane): Service, caller: Caller, Query(query): Query<ListQuery>) -> Answer {
    let response = control_plane.call(move |repo| {
        let scope = Scope::resolve(repo, caller, &query, false)?;
        let limit = query.limit.unwrap_or(DEFAULT_LIST_LIMIT);
        let page = query.page.filter(|_| query.before.is_none()).unwrap_or(1);
        let found = repo.request_logs().list(&RequestLogQuery {
            filter: scope.filter.clone(),
            before: query.before.clone(),
            offset: (page - 1).saturating_mul(limit as i64),
            limit,
            now_ms: Some(scope.now_ms),
            include_usage_detail: false,
        })?;
        let identity = &scope.identity;
        let mut response = json!({
            "records": found.records.iter().map(|row| list_item(row, identity)).collect::<Vec<_>>(),
            "page": page,
            "limit": limit,
            "hasMore": found.has_more,
            "nextBefore": found.next_before,
            "canViewAll": scope.can_view_all,
            "isAdmin": identity.actor.is_admin,
            "userMaxRangeDays": scope.settings.user_max_range_days,
            "userExportEnabled": scope.settings.user_export_enabled,
        });
        if query.include_facets.as_deref() == Some("true") {
            response["facets"] = scope.facets(repo)?;
        }
        Ok(response)
    });
    ok(&response.await?)
}

pub async fn stats(State(control_plane): Service, caller: Caller, Query(query): Query<ListQuery>) -> Answer {
    let stats = control_plane.call(move |repo| {
        let scope = Scope::resolve(repo, caller, &query, false)?;
        Ok(repo.request_logs().stats(&scope.filter, Some(scope.now_ms))?)
    });
    ok(&stats.await?)
}

pub async fn detail(State(control_plane): Service, caller: Caller, params: Params) -> Answer {
    let id = params.get("id").to_owned();
    let detail = control_plane.call(move |repo| {
        let identity = Identity::load(repo, caller.user)?;
        let row = repo.request_logs().get_by_id(&id, None)?;
        let is_visible = |row: &HydratedRequestLog| {
            let user_id = row.record.user_id;
            identity.actor.is_admin || user_id == identity.actor.id || identity.visible_user_ids.contains(&user_id)
        };
        let row = row
            .filter(is_visible)
            .ok_or_else(|| not_found("Request log not found"))?;
        Ok(detail_wire(&row, &identity))
    });
    ok(&detail.await?)
}

/// Where an export is. The rows are read as the client takes them.
struct Export {
    repo: Repo,
    scope: Arc<Scope>,
    before: Option<String>,
    written: usize,
    is_over: bool,
}

impl Export {
    async fn next(mut self) -> anyhow::Result<Option<(Bytes, Self)>> {
        if self.is_over || self.written >= EXPORT_MAX_ROWS {
            return Ok(None);
        }
        let query = RequestLogQuery {
            filter: self.scope.filter.clone(),
            before: self.before.take(),
            offset: 0,
            limit: EXPORT_BATCH_SIZE.min(EXPORT_MAX_ROWS - self.written),
            now_ms: Some(self.scope.now_ms),
            include_usage_detail: true,
        };
        let page = self.repo.call(move |repo| repo.request_logs().list(&query)).await?;
        let mut lines = Vec::new();
        for row in &page.records {
            serde_json::to_writer(&mut lines, &detail_wire(row, &self.scope.identity))?;
            lines.push(b'\n');
        }
        self.written += page.records.len();
        self.before = page.next_before;
        self.is_over = !page.has_more || self.before.is_none();
        Ok((!lines.is_empty()).then(|| (lines.into(), self)))
    }
}

pub async fn export(State(control_plane): Service, caller: Caller, Query(query): Query<ListQuery>) -> Answer {
    let scope = control_plane.call(move |repo| Scope::resolve(repo, caller, &query, true));
    let scope = scope.await?;
    if !scope.identity.actor.is_admin && !scope.settings.user_export_enabled {
        return Err(forbidden("Request log export is disabled by the site administrator."));
    }
    let export = Export {
        repo: control_plane.repo.clone(),
        scope: Arc::new(scope),
        before: None,
        written: 0,
        is_over: false,
    };
    let headers = [
        (CONTENT_TYPE, "application/x-ndjson; charset=utf-8"),
        (
            CONTENT_DISPOSITION,
            "attachment; filename=\"floway-request-logs.ndjson\"",
        ),
        (CACHE_CONTROL, "no-store"),
    ];
    let lines = ResponseBody::from_stream(try_unfold(export, Export::next));
    Ok((headers, lines).into_response())
}

pub async fn cleanup(State(control_plane): Service, Body(body): Body<CleanupBody>) -> Answer {
    let limit = body.limit.unwrap_or(1000);
    let deleted = control_plane.call(move |repo| Ok(repo.request_logs().delete_before_batch(body.before_ms, limit)?));
    let deleted = deleted.await?;
    ok(&json!({ "deleted": deleted, "hasMore": deleted == limit }))
}
