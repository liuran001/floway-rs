//! Request logs. Port of `gateway/repo/src/request-logs-sql.ts`.

use std::sync::Mutex;

use anyhow::Context as _;
use floway_gateway_contracts::dump::DumpUpstreamRef;
use floway_gateway_contracts::request_log::{
    CLIENT_LEFT_STREAM, CLIENT_LEFT_WEB_SOCKET, REFUSED_REQUEST_STATUSES, RequestLogRecord, RequestLogStats,
    nanodollars_to_decimal_usd,
};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ctx::Ctx;
use crate::row::{Columns, Row};
use crate::upstreams::{read_hue_column, read_kind_column};

/// `HydratedRequestLog`: a log with the names behind its ids.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HydratedRequestLog {
    #[serde(flatten)]
    pub record: RequestLogRecord,
    pub username: Option<String>,
    pub key_name: Option<String>,
    pub key_deleted: bool,
    /// `None` once the upstream is gone.
    pub upstream: Option<DumpUpstreamRef>,
    /// Whether the request's dump can still be opened.
    pub dump_alive: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RequestLogFilter {
    /// `None` = every user.
    pub allowed_user_ids: Option<Vec<i64>>,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub user_id: Option<i64>,
    pub key_id: Option<String>,
    pub upstream_id: Option<String>,
    pub model: Option<String>,
    pub operation: Option<String>,
    pub outcome: Option<String>,
    pub failures_only: bool,
    pub q: Option<String>,
    pub include_upstream_in_search: bool,
    pub include_admin_meta_in_search: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RequestLogQuery {
    pub filter: RequestLogFilter,
    /// The id the page follows. Overrides `offset`.
    pub before: Option<String>,
    pub offset: i64,
    pub limit: usize,
    /// `None` = the repository's clock.
    pub now_ms: Option<i64>,
    pub include_usage_detail: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogListPage {
    pub records: Vec<HydratedRequestLog>,
    pub has_more: bool,
    pub next_before: Option<String>,
}

fn select_hydrated(include_usage_detail: bool) -> String {
    let usage_detail = if include_usage_detail {
        "r.usage_detail_json"
    } else {
        "NULL AS usage_detail_json"
    };
    format!(
        "SELECT
           r.id, r.started_at, r.created_at, r.user_id, r.key_id, r.upstream_id,
           r.method, r.path, r.operation, r.requested_model, r.model, r.target_api,
           r.is_stream, r.status, r.outcome, r.duration_ms, r.ttft_ms, r.tpot_us,
           r.input_tokens, r.output_tokens, r.cache_read_tokens, r.cache_write_tokens, r.cache_write_1h_tokens,
           r.cost_nanodollars, r.cost_usd, {usage_detail}, r.error_summary, r.admin_meta_json, r.has_dump,
           usr.username AS username,
           k.name AS key_name,
           k.deleted_at AS key_deleted_at,
           u.name AS upstream_name,
           u.kind AS upstream_kind,
           u.hue AS upstream_hue,
           CASE
             WHEN r.has_dump = 1
               AND k.deleted_at IS NULL
               AND k.dump_retention_seconds IS NOT NULL
               AND r.created_at >= ? - k.dump_retention_seconds * 1000
               AND EXISTS (SELECT 1 FROM dump_records d WHERE d.key_id = r.key_id AND d.id = r.id)
             THEN 1
             ELSE 0
           END AS dump_alive
         FROM request_logs r
         LEFT JOIN users usr ON usr.id = r.user_id
         LEFT JOIN api_keys k ON k.id = r.key_id
         LEFT JOIN upstreams u ON u.id = r.upstream_id"
    )
}

/// `parseOptionalJson`. The error names the row; the TypeScript one is the
/// bare `JSON.parse` message.
fn read_json(row: &Row<'_>, column: &'static str, id: &str) -> anyhow::Result<Option<Value>> {
    row.get::<_, Option<String>>(column)?
        .filter(|raw| !raw.is_empty())
        .map(|raw| floway_json::parse_as_js(&raw).with_context(|| format!("Malformed request log {column} for {id}")))
        .transpose()
}

fn hydrate(row: &Row<'_>) -> anyhow::Result<HydratedRequestLog> {
    let id: String = row.get("id")?;
    let upstream_id: Option<String> = row.get("upstream_id")?;
    let record = RequestLogRecord {
        started_at: row.get("started_at")?,
        created_at: row.get("created_at")?,
        user_id: row.get("user_id")?,
        key_id: row.get("key_id")?,
        upstream_id: upstream_id.clone(),
        method: row.get("method")?,
        path: row.get("path")?,
        operation: row.get("operation")?,
        requested_model: row.get("requested_model")?,
        model: row.get("model")?,
        target_api: row.get("target_api")?,
        is_stream: row.get("is_stream")?,
        status: row.get("status")?,
        outcome: row.get("outcome")?,
        duration_ms: row.get("duration_ms")?,
        ttft_ms: row.get("ttft_ms")?,
        tpot_us: row.get("tpot_us")?,
        input_tokens: row.get("input_tokens")?,
        output_tokens: row.get("output_tokens")?,
        cache_read_tokens: row.get("cache_read_tokens")?,
        cache_write_tokens: row.get("cache_write_tokens")?,
        cache_write_1h_tokens: row.get("cache_write_1h_tokens")?,
        cost_nanodollars: row.get("cost_nanodollars")?,
        cost_usd: row.get("cost_usd")?,
        usage_detail: read_json(row, "usage_detail_json", &id)?,
        error_summary: row.get("error_summary")?,
        admin_meta: read_json(row, "admin_meta_json", &id)?,
        has_dump: row.get("has_dump")?,
        id,
    };
    let upstream = match (upstream_id, row.get::<_, Option<String>>("upstream_name")?) {
        (Some(id), Some(name)) => Some(DumpUpstreamRef {
            name,
            kind: read_kind_column(row, "upstream_kind", &id)?,
            hue: read_hue_column(row, "upstream_hue", &id)?,
            id,
        }),
        _ => None,
    };
    Ok(HydratedRequestLog {
        record,
        username: row.get("username")?,
        key_name: row.get("key_name")?,
        key_deleted: row.get::<_, Option<String>>("key_deleted_at")?.is_some(),
        upstream,
        dump_alive: row.get("dump_alive")?,
    })
}

/// `buildFilterClauses`; `None` when nothing can match.
fn filter_clauses(filter: &RequestLogFilter, include_time_range: bool) -> Option<(Vec<String>, Vec<SqlValue>)> {
    let mut conditions = Vec::new();
    let mut params: Vec<SqlValue> = Vec::new();
    let mut add = |condition: &str, param: SqlValue| {
        conditions.push(condition.to_owned());
        params.push(param);
    };
    match filter.allowed_user_ids.as_deref() {
        None => {}
        Some([]) => return None,
        Some([id]) => add("r.user_id = ?", (*id).into()),
        Some(ids) => add(
            "r.user_id IN (SELECT value FROM json_each(?))",
            serde_json::to_string(ids).expect("ids serialize").into(),
        ),
    }
    if include_time_range {
        if let Some(start) = filter.start_ms {
            add("r.created_at >= ?", start.into());
        }
        if let Some(end) = filter.end_ms {
            add("r.created_at <= ?", end.into());
        }
    }
    if let Some(user_id) = filter.user_id {
        add("r.user_id = ?", user_id.into());
    }
    if let Some(key_id) = &filter.key_id {
        add("r.key_id = ?", key_id.clone().into());
    }
    if let Some(upstream_id) = &filter.upstream_id {
        add("r.upstream_id = ?", upstream_id.clone().into());
    }
    if let Some(model) = filter.model.as_ref().filter(|model| !model.is_empty()) {
        add(
            "instr(lower(coalesce(r.model, '') || ' ' || coalesce(r.requested_model, '')), lower(?)) > 0",
            model.clone().into(),
        );
    }
    if let Some(operation) = &filter.operation {
        add("r.operation = ?", operation.clone().into());
    }
    if let Some(outcome) = &filter.outcome {
        add("r.outcome = ?", outcome.clone().into());
    }
    if let Some(q) = filter.q.as_ref().filter(|q| !q.is_empty()) {
        let upstream = if filter.include_upstream_in_search {
            " || ' ' || coalesce(u.name, '')"
        } else {
            ""
        };
        let admin_meta = if filter.include_admin_meta_in_search {
            " || ' ' || coalesce(json_extract(r.admin_meta_json, '$.clientIp'), '') || ' ' || coalesce(json_extract(r.admin_meta_json, '$.upstreamRequestId'), '')"
        } else {
            ""
        };
        add(
            &format!(
                "instr(lower(r.id || ' ' || r.path || ' ' || coalesce(r.model, '') || ' ' || coalesce(r.requested_model, '') || ' ' || coalesce(r.error_summary, '') || ' ' || coalesce(k.name, '') || ' ' || coalesce(usr.username, '') || ' ' || coalesce(CAST(r.status AS TEXT), ''){upstream}{admin_meta}), lower(?)) > 0"
            ),
            q.clone().into(),
        );
    }
    if filter.failures_only {
        conditions.push("r.outcome != 'ok'".to_owned());
    }
    Some((conditions, params))
}

fn where_sql(conditions: &[String]) -> String {
    if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    }
}

const STATS_CACHE_TTL_MS: i64 = 30_000;
/// Smaller ranges are cheap enough to count again.
const STATS_CACHE_MIN_ROWS: i64 = 50_000;
const STATS_CACHE_MAX_ENTRIES: usize = 64;
const STATS_CACHE_BUCKET_MS: i64 = 30_000;

/// Whether a request failed because of the client. A client that leaves before
/// its answer is `aborted`, one that leaves during it `failed` with a summary
/// of its own.
fn is_client_error_sql() -> String {
    let refused = REFUSED_REQUEST_STATUSES.map(|status| status.to_string()).join(", ");
    format!(
        "(r.outcome = 'aborted'
          OR (r.outcome = 'failed' AND r.error_summary IN ('{CLIENT_LEFT_STREAM}', '{CLIENT_LEFT_WEB_SOCKET}'))
          OR (r.outcome = 'gateway_error' AND r.status BETWEEN 400 AND 499)
          OR (r.outcome = 'upstream_error' AND r.status IN ({refused})))"
    )
}

/// The range totals of [`RequestLogs::stats`].
#[derive(Debug, Clone, Copy)]
struct RangeTotals {
    requests: i64,
    errors: i64,
    client_errors: i64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    cost_nanodollars: i64,
}

#[derive(Debug)]
struct CachedTotals {
    key: RequestLogFilter,
    expires_at: i64,
    totals: RangeTotals,
}

/// `SqlRequestLogsRepo.statsCache`: range totals of large ranges, oldest
/// first, keyed by the filter with its times rounded to 30 s.
#[derive(Debug, Default)]
pub struct RequestLogStatsCache(Mutex<Vec<CachedTotals>>);

impl RequestLogStatsCache {
    fn entries(&self) -> std::sync::MutexGuard<'_, Vec<CachedTotals>> {
        self.0.lock().expect("request log stats cache poisoned")
    }

    fn key(filter: &RequestLogFilter) -> RequestLogFilter {
        let round = |at: i64| at.div_euclid(STATS_CACHE_BUCKET_MS) * STATS_CACHE_BUCKET_MS;
        RequestLogFilter {
            start_ms: filter.start_ms.map(round),
            end_ms: filter.end_ms.map(round),
            ..filter.clone()
        }
    }

    fn get(&self, key: &RequestLogFilter, now: i64) -> Option<RangeTotals> {
        self.entries()
            .iter()
            .find(|entry| entry.key == *key && entry.expires_at > now)
            .map(|entry| entry.totals)
    }

    fn set(&self, key: RequestLogFilter, expires_at: i64, totals: RangeTotals) {
        let mut entries = self.entries();
        if entries.len() >= STATS_CACHE_MAX_ENTRIES {
            entries.remove(0);
        }
        let entry = CachedTotals {
            key,
            expires_at,
            totals,
        };
        match entries.iter_mut().find(|existing| existing.key == entry.key) {
            Some(existing) => *existing = entry,
            None => entries.push(entry),
        }
    }
}

pub struct RequestLogs<'c>(pub(crate) Ctx<'c>);

impl RequestLogs<'_> {
    pub fn insert(&self, record: &RequestLogRecord) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO request_logs (
               id, started_at, created_at, user_id, key_id, upstream_id,
               method, path, operation, requested_model, model, target_api,
               is_stream, status, outcome, duration_ms, ttft_ms, tpot_us,
               input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cache_write_1h_tokens,
               cost_nanodollars, cost_usd, usage_detail_json, error_summary, admin_meta_json, has_dump
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                record.id,
                record.started_at,
                record.created_at,
                record.user_id,
                record.key_id,
                record.upstream_id,
                record.method,
                record.path,
                record.operation,
                record.requested_model,
                record.model,
                record.target_api,
                record.is_stream,
                record.status,
                record.outcome,
                record.duration_ms,
                record.ttft_ms,
                record.tpot_us,
                record.input_tokens,
                record.output_tokens,
                record.cache_read_tokens,
                record.cache_write_tokens,
                record.cache_write_1h_tokens,
                record.cost_nanodollars,
                record.cost_usd,
                record.usage_detail.as_ref().map(Value::to_string),
                record.error_summary,
                record.admin_meta.as_ref().map(Value::to_string),
                record.has_dump,
            ],
        )?;
        Ok(())
    }

    /// One page, newest first.
    pub fn list(&self, query: &RequestLogQuery) -> anyhow::Result<RequestLogListPage> {
        let Some((mut conditions, params)) = filter_clauses(&query.filter, true) else {
            return Ok(RequestLogListPage::default());
        };
        let mut binds = vec![query.now_ms.unwrap_or_else(|| self.0.now_ms()).into()];
        binds.extend(params);
        if let Some(before) = &query.before {
            let cursor = self
                .0
                .first("SELECT created_at FROM request_logs WHERE id = ?", [before], |row| {
                    row.get::<_, i64>(0)
                })?;
            let Some(created_at) = cursor else {
                return Ok(RequestLogListPage::default());
            };
            conditions.push("(r.created_at < ? OR (r.created_at = ? AND r.id < ?))".to_owned());
            binds.extend([created_at.into(), created_at.into(), before.clone().into()]);
        }
        binds.push(i64::try_from(query.limit)?.saturating_add(1).into());
        let offset_sql = if query.before.is_none() && query.offset > 0 {
            binds.push(query.offset.into());
            " OFFSET ?"
        } else {
            ""
        };

        let mut stmt = self.0.conn.prepare_cached(&format!(
            "{}{} ORDER BY r.created_at DESC, r.id DESC LIMIT ?{offset_sql}",
            select_hydrated(query.include_usage_detail),
            where_sql(&conditions)
        ))?;
        let mut rows = stmt.query(params_from_iter(binds))?;
        let mut page = RequestLogListPage::default();
        let columns = Columns::default();
        while let Some(row) = rows.next()?.map(|row| columns.row(row)) {
            if page.records.len() == query.limit {
                page.has_more = true;
                page.next_before = page.records.last().map(|last| last.record.id.clone());
                break;
            }
            page.records.push(hydrate(&row)?);
        }
        Ok(page)
    }

    /// `now_ms: None` = the repository's clock.
    pub fn get_by_id(&self, id: &str, now_ms: Option<i64>) -> anyhow::Result<Option<HydratedRequestLog>> {
        let mut stmt = self
            .0
            .conn
            .prepare_cached(&format!("{} WHERE r.id = ?", select_hydrated(true)))?;
        let mut rows = stmt.query(params![now_ms.unwrap_or_else(|| self.0.now_ms()), id])?;
        let columns = Columns::default();
        rows.next()?.map(|row| hydrate(&columns.row(row))).transpose()
    }

    /// Totals over the filter's range, and the rates of the last minute
    /// whatever the range.
    pub fn stats(&self, filter: &RequestLogFilter, now_ms: Option<i64>) -> anyhow::Result<RequestLogStats> {
        let now = now_ms.unwrap_or_else(|| self.0.now_ms());
        let (Some((range_conditions, range_params)), Some((mut rate_conditions, mut rate_params))) =
            (filter_clauses(filter, true), filter_clauses(filter, false))
        else {
            return Ok(RequestLogStats {
                total_requests: 0,
                error_requests: 0,
                client_error_requests: 0,
                total_input_tokens: 0,
                total_output_tokens: 0,
                total_cache_read_tokens: 0,
                total_cache_write_tokens: 0,
                total_cost_nanodollars: 0,
                total_cost_usd: "0".to_owned(),
                rpm: 0,
                tpm: 0,
            });
        };
        let joins = if filter.q.as_ref().is_some_and(|q| !q.is_empty()) {
            " LEFT JOIN users usr ON usr.id = r.user_id LEFT JOIN api_keys k ON k.id = r.key_id LEFT JOIN upstreams u ON u.id = r.upstream_id"
        } else {
            ""
        };

        let cache = &self.0.state.request_log_stats;
        let key = RequestLogStatsCache::key(filter);
        let totals = match cache.get(&key, now) {
            Some(totals) => totals,
            None => {
                let totals = self.range_totals(joins, &where_sql(&range_conditions), &range_params)?;
                if totals.requests >= STATS_CACHE_MIN_ROWS {
                    cache.set(key, now + STATS_CACHE_TTL_MS, totals);
                }
                totals
            }
        };

        rate_conditions.push("r.created_at >= ?".to_owned());
        rate_params.push((now - 60_000).into());
        let (rpm, tpm) = self
            .0
            .first(
                &format!(
                    "SELECT COUNT(*), COALESCE(SUM(r.input_tokens + r.output_tokens), 0) FROM request_logs r{joins}{}",
                    where_sql(&rate_conditions)
                ),
                params_from_iter(&rate_params),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .expect("an aggregate returns one row");
        Ok(RequestLogStats {
            total_requests: totals.requests,
            error_requests: totals.errors,
            client_error_requests: totals.client_errors,
            total_input_tokens: totals.input_tokens,
            total_output_tokens: totals.output_tokens,
            total_cache_read_tokens: totals.cache_read_tokens,
            total_cache_write_tokens: totals.cache_write_tokens,
            total_cost_nanodollars: totals.cost_nanodollars,
            total_cost_usd: nanodollars_to_decimal_usd(totals.cost_nanodollars),
            rpm,
            tpm,
        })
    }

    fn range_totals(&self, joins: &str, where_sql: &str, params: &[SqlValue]) -> anyhow::Result<RangeTotals> {
        let client_error = is_client_error_sql();
        let totals = self.0.first(
            &format!(
                "SELECT
                   COUNT(*),
                   COALESCE(SUM(CASE WHEN r.outcome != 'ok' THEN 1 ELSE 0 END), 0),
                   COALESCE(SUM(CASE WHEN {client_error} THEN 1 ELSE 0 END), 0),
                   COALESCE(SUM(r.input_tokens), 0),
                   COALESCE(SUM(r.output_tokens), 0),
                   COALESCE(SUM(r.cache_read_tokens), 0),
                   COALESCE(SUM(r.cache_write_tokens + r.cache_write_1h_tokens), 0),
                   COALESCE(SUM(COALESCE(r.cost_nanodollars, 0)), 0)
                 FROM request_logs r{joins}{where_sql}"
            ),
            params_from_iter(params),
            |row| {
                Ok(RangeTotals {
                    requests: row.get(0)?,
                    errors: row.get(1)?,
                    client_errors: row.get(2)?,
                    input_tokens: row.get(3)?,
                    output_tokens: row.get(4)?,
                    cache_read_tokens: row.get(5)?,
                    cache_write_tokens: row.get(6)?,
                    cost_nanodollars: row.get(7)?,
                })
            },
        )?;
        Ok(totals.expect("an aggregate returns one row"))
    }

    /// Deletes the oldest `limit` logs created before `cutoff_ms`. The number
    /// deleted.
    pub fn delete_before_batch(&self, cutoff_ms: i64, limit: i64) -> anyhow::Result<i64> {
        let deleted = self.0.run(
            "DELETE FROM request_logs WHERE rowid IN (
               SELECT rowid FROM request_logs
               WHERE created_at < ?
               ORDER BY created_at, rowid
               LIMIT ?
             )",
            [cutoff_ms, limit],
        )?;
        if deleted > 0 {
            self.0.state.request_log_stats.entries().clear();
        }
        Ok(deleted)
    }

    pub fn count_before(&self, cutoff_ms: i64) -> anyhow::Result<i64> {
        Ok(self
            .0
            .first(
                "SELECT COUNT(*) FROM request_logs WHERE created_at < ?",
                [cutoff_ms],
                |row| row.get(0),
            )?
            .expect("an aggregate returns one row"))
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM request_logs", [])?;
        self.0.state.request_log_stats.entries().clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOTALS: RangeTotals = RangeTotals {
        requests: 0,
        errors: 0,
        client_errors: 0,
        input_tokens: 0,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        cost_nanodollars: 0,
    };

    #[test]
    fn a_full_stats_cache_drops_its_oldest_entry() {
        let cache = RequestLogStatsCache::default();
        let key = |user| RequestLogFilter {
            user_id: Some(user),
            ..Default::default()
        };
        for user in 0..64 {
            cache.set(key(user), 10, TOTALS);
        }
        // A key set again keeps its age.
        cache.entries().remove(63);
        cache.set(key(0), 20, TOTALS);
        assert!(cache.get(&key(0), 15).is_some());
        cache.set(key(63), 10, TOTALS);
        assert_eq!(cache.entries().len(), 64);
        cache.set(key(64), 10, TOTALS);
        assert_eq!(cache.entries().len(), 64);
        assert!(cache.get(&key(0), 5).is_none());
        assert!(cache.get(&key(1), 5).is_some());
    }
}
