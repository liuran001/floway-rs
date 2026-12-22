//! When stored Responses state expires. Port of
//! `gateway/repo/src/openai-responses/retention.ts` and the expiry queries of
//! `state-sql.ts`.

use floway_gateway_contracts::client_settings::{
    OPENAI_RESPONSES_RETENTION_MAX_SECONDS, OPENAI_RESPONSES_RETENTION_MIN_SECONDS,
    is_openai_responses_retention_seconds,
};
use rusqlite::params;

use crate::ctx::Ctx;

pub const OPENAI_RESPONSES_REFRESH_GRANULARITY_MS: i64 = 86_400_000;

/// `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

/// The start of the UTC day `timestamp` falls in, which is what rows store.
pub fn quantize_openai_responses_refreshed_at(timestamp: i64) -> anyhow::Result<i64> {
    anyhow::ensure!(
        (0..=MAX_SAFE_INTEGER).contains(&timestamp),
        "OpenAI Responses refresh timestamp must be a non-negative safe integer"
    );
    Ok(timestamp - timestamp % OPENAI_RESPONSES_REFRESH_GRANULARITY_MS)
}

/// The oldest stored refresh time still visible at `evaluated_at`.
pub fn openai_responses_state_cutoff(evaluated_at: i64, retention_seconds: i64) -> anyhow::Result<i64> {
    anyhow::ensure!(
        retention_seconds != 0 && is_openai_responses_retention_seconds(retention_seconds as f64),
        "OpenAI Responses retention must be a whole-day integer from {OPENAI_RESPONSES_RETENTION_MIN_SECONDS} \
         to {OPENAI_RESPONSES_RETENTION_MAX_SECONDS} seconds"
    );
    // Stored refresh times are floored to UTC day boundaries. Extending the
    // cutoff by that same bucket prevents quantization from expiring state
    // before its exact last access plus the configured retention.
    Ok(evaluated_at - retention_seconds * 1000 - OPENAI_RESPONSES_REFRESH_GRANULARITY_MS)
}

/// The retention that applies to the key in `api_keys`: its own setting, its
/// user's, the global one, or none.
const EFFECTIVE_RETENTION_SQL: &str = "COALESCE(
  (SELECT CAST(json_extract(settings_json, '$.openaiResponsesRetentionSeconds') AS INTEGER)
   FROM client_settings WHERE scope = 'key' AND scope_id = api_keys.id),
  (SELECT CAST(json_extract(settings_json, '$.openaiResponsesRetentionSeconds') AS INTEGER)
   FROM client_settings WHERE scope = 'user' AND scope_id = CAST(api_keys.user_id AS TEXT)),
  (SELECT CAST(json_extract(settings_json, '$.openaiResponsesRetentionSeconds') AS INTEGER)
   FROM client_settings WHERE scope = 'global' AND scope_id = 'global'),
  0
)";

/// A table of stored state keyed by API key and refresh day.
#[derive(Clone, Copy)]
pub(super) enum StateTable {
    Items,
    Snapshots,
}

impl StateTable {
    fn name(self) -> &'static str {
        match self {
            Self::Items => "responses_items",
            Self::Snapshots => "responses_snapshots",
        }
    }

    /// Deletes up to `limit` of the key's rows that outlived its retention, or
    /// any of them when the key is gone or stores nothing. The number deleted.
    pub(super) fn delete_expired_batch(
        self,
        ctx: Ctx<'_>,
        api_key_id: &str,
        now: i64,
        limit: i64,
    ) -> anyhow::Result<i64> {
        let table = self.name();
        let active = ctx.run(
            &format!(
                "DELETE FROM {table} WHERE rowid IN (
                   SELECT stored.rowid
                   FROM api_keys
                   CROSS JOIN {table} AS stored
                   WHERE api_keys.id = ?
                     AND api_keys.deleted_at IS NULL
                     AND ({EFFECTIVE_RETENTION_SQL}) > 0
                     AND stored.api_key_id = api_keys.id
                     AND stored.refreshed_at < ? - ({EFFECTIVE_RETENTION_SQL}) * 1000
                   ORDER BY stored.refreshed_at, stored.rowid
                   LIMIT ?
                 )"
            ),
            params![api_key_id, now - OPENAI_RESPONSES_REFRESH_GRANULARITY_MS, limit],
        )?;
        if active >= limit {
            return Ok(active);
        }
        let inactive = ctx.run(
            &format!(
                "DELETE FROM {table} WHERE rowid IN (
                   SELECT stored.rowid FROM {table} AS stored
                   WHERE stored.api_key_id = ?
                     AND NOT EXISTS (
                       SELECT 1 FROM api_keys
                       WHERE api_keys.id = stored.api_key_id
                         AND api_keys.deleted_at IS NULL
                         AND ({EFFECTIVE_RETENTION_SQL}) > 0
                     )
                   ORDER BY stored.refreshed_at, stored.rowid
                   LIMIT ?
                 )"
            ),
            params![api_key_id, limit - active],
        )?;
        Ok(active + inactive)
    }

    pub(super) fn find_oldest_refreshed_at(self, ctx: Ctx<'_>, api_key_id: &str) -> anyhow::Result<Option<i64>> {
        ctx.first(
            &format!(
                "SELECT refreshed_at FROM {} WHERE api_key_id = ? ORDER BY refreshed_at LIMIT 1",
                self.name()
            ),
            [api_key_id],
            |row| row.get(0),
        )
    }

    pub(super) fn delete_all(self, ctx: Ctx<'_>) -> anyhow::Result<()> {
        ctx.run(&format!("DELETE FROM {}", self.name()), [])?;
        Ok(())
    }
}
