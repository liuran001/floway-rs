//! The items each stored response chain consists of. Port of
//! `SqlOpenAIResponsesSnapshotsRepo` in
//! `gateway/repo/src/openai-responses/state-sql.ts`.

use anyhow::Context as _;
use rusqlite::params;
use serde::{Deserialize, Serialize};

use super::retention::{StateTable, quantize_openai_responses_refreshed_at};
use crate::ctx::Ctx;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredOpenAIResponsesSnapshot {
    pub id: String,
    pub api_key_id: String,
    pub item_ids: Vec<String>,
    pub refreshed_at: i64,
}

pub struct OpenAIResponsesSnapshots<'c>(pub(crate) Ctx<'c>);

impl OpenAIResponsesSnapshots<'_> {
    pub fn lookup(
        &self,
        api_key_id: &str,
        id: &str,
        earliest_visible_cutoff: i64,
    ) -> anyhow::Result<Option<StoredOpenAIResponsesSnapshot>> {
        let row = self.0.first(
            "SELECT id, api_key_id, item_ids_json, refreshed_at FROM responses_snapshots
             WHERE id = ? AND api_key_id = ? AND refreshed_at >= ?",
            params![id, api_key_id, earliest_visible_cutoff],
            |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?, row.get(3)?)),
        )?;
        let Some((id, api_key_id, item_ids_json, refreshed_at)) = row else {
            return Ok(None);
        };
        let item_ids = serde_json::from_str(&item_ids_json).with_context(|| {
            format!("responses_snapshots.item_ids_json is malformed for id={id}, api_key_id={api_key_id}")
        })?;
        Ok(Some(StoredOpenAIResponsesSnapshot {
            id,
            api_key_id,
            item_ids,
            refreshed_at,
        }))
    }

    /// Stores the snapshot unless one refreshed the same day or later exists.
    pub fn insert(&self, snapshot: &StoredOpenAIResponsesSnapshot) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO responses_snapshots (id, api_key_id, item_ids_json, refreshed_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT (id, api_key_id) DO UPDATE SET
               item_ids_json = excluded.item_ids_json,
               refreshed_at = excluded.refreshed_at
             WHERE responses_snapshots.refreshed_at < excluded.refreshed_at",
            params![
                snapshot.id,
                snapshot.api_key_id,
                serde_json::to_string(&snapshot.item_ids)?,
                quantize_openai_responses_refreshed_at(snapshot.refreshed_at)?,
            ],
        )?;
        Ok(())
    }

    pub fn delete_expired_batch(&self, api_key_id: &str, now: i64, limit: i64) -> anyhow::Result<i64> {
        StateTable::Snapshots.delete_expired_batch(self.0, api_key_id, now, limit)
    }

    pub fn find_oldest_refreshed_at(&self, api_key_id: &str) -> anyhow::Result<Option<i64>> {
        StateTable::Snapshots.find_oldest_refreshed_at(self.0, api_key_id)
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        StateTable::Snapshots.delete_all(self.0)
    }
}
