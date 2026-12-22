//! Conversation prefixes a stateful upstream already holds. Port of
//! `gateway/repo/src/openai-responses/upstream-state-sql.ts`.

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::ctx::Ctx;

/// Stops the ancestor walk on a corrupted cycle, well above any realistic
/// number of turns between compactions.
const MAX_ANCESTOR_DELETE_DEPTH: i64 = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredUpstreamResponsesState {
    pub upstream_id: String,
    pub api_key_id: String,
    pub prefix_hash: String,
    pub response_id: String,
    pub parent_prefix_hash: Option<String>,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamResponsesStateMatch {
    pub prefix_hash: String,
    pub response_id: String,
    pub expires_at: i64,
}

pub struct UpstreamResponsesState<'c>(pub(crate) Ctx<'c>);

impl UpstreamResponsesState<'_> {
    /// The first of `candidate_hashes_desc`, given longest prefix first, that
    /// the upstream holds and has not expired.
    pub fn lookup_longest_prefix(
        &self,
        upstream_id: &str,
        api_key_id: &str,
        candidate_hashes_desc: &[String],
        now_ms: i64,
    ) -> anyhow::Result<Option<UpstreamResponsesStateMatch>> {
        if candidate_hashes_desc.is_empty() {
            return Ok(None);
        }
        // `CROSS JOIN` fixes `json_each` as the outer loop in candidate order,
        // so SQLite probes the primary key and stops at the first unexpired
        // hit via `LIMIT 1` without a sort.
        self.0.first(
            "SELECT s.prefix_hash, s.response_id, s.expires_at
             FROM json_each(?) AS c
             CROSS JOIN upstream_responses_state AS s
             WHERE s.upstream_id = ?
               AND s.api_key_id = ?
               AND s.prefix_hash = c.value
               AND s.expires_at > ?
             LIMIT 1",
            params![
                serde_json::to_string(candidate_hashes_desc)?,
                upstream_id,
                api_key_id,
                now_ms
            ],
            |row| {
                Ok(UpstreamResponsesStateMatch {
                    prefix_hash: row.get(0)?,
                    response_id: row.get(1)?,
                    expires_at: row.get(2)?,
                })
            },
        )
    }

    /// Stores the prefix unless one that expires later exists.
    pub fn upsert(&self, record: &StoredUpstreamResponsesState) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO upstream_responses_state (
               upstream_id, api_key_id, prefix_hash, response_id, parent_prefix_hash, expires_at
             )
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT (upstream_id, api_key_id, prefix_hash) DO UPDATE SET
               response_id = excluded.response_id,
               parent_prefix_hash = excluded.parent_prefix_hash,
               expires_at = excluded.expires_at
             WHERE excluded.expires_at >= upstream_responses_state.expires_at",
            params![
                record.upstream_id,
                record.api_key_id,
                record.prefix_hash,
                record.response_id,
                record.parent_prefix_hash,
                record.expires_at,
            ],
        )?;
        Ok(())
    }

    /// Deletes `prefix_hash` and every prefix it extends. The number deleted.
    pub fn delete_ancestors(&self, upstream_id: &str, api_key_id: &str, prefix_hash: &str) -> anyhow::Result<i64> {
        self.0.run(
            "WITH RECURSIVE ancestors(prefix_hash, parent_prefix_hash, depth) AS (
               SELECT prefix_hash, parent_prefix_hash, 0
               FROM upstream_responses_state
               WHERE upstream_id = ?1 AND api_key_id = ?2 AND prefix_hash = ?3
               UNION ALL
               SELECT s.prefix_hash, s.parent_prefix_hash, a.depth + 1
               FROM ancestors AS a
               JOIN upstream_responses_state AS s
                 ON s.upstream_id = ?1
                AND s.api_key_id = ?2
                AND s.prefix_hash = a.parent_prefix_hash
               WHERE a.depth < ?4
             )
             DELETE FROM upstream_responses_state
             WHERE upstream_id = ?1
               AND api_key_id = ?2
               AND prefix_hash IN (SELECT prefix_hash FROM ancestors)",
            params![upstream_id, api_key_id, prefix_hash, MAX_ANCESTOR_DELETE_DEPTH],
        )
    }

    pub fn delete_expired_batch(&self, now_ms: i64, limit: i64) -> anyhow::Result<i64> {
        self.0.run(
            "DELETE FROM upstream_responses_state
             WHERE (upstream_id, api_key_id, prefix_hash) IN (
               SELECT upstream_id, api_key_id, prefix_hash
               FROM upstream_responses_state
               WHERE expires_at <= ?
               ORDER BY expires_at ASC
               LIMIT ?
             )",
            params![now_ms, limit],
        )
    }
}
