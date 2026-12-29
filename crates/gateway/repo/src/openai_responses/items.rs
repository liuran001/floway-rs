//! The input and output items of stored responses. Port of
//! `SqlOpenAIResponsesItemsRepo` in
//! `gateway/repo/src/openai-responses/state-sql.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Context as _;
use floway_json::Json;
use rusqlite::params;

use super::payload::{self, PreparedPayload};
use super::retention::{StateTable, quantize_openai_responses_refreshed_at};
use crate::ctx::{Ctx, Repo};
use crate::row::Row;
use crate::server_secret::parse_server_secret;
use crate::spilled_files::SPILLED_FILE_STAGE_GRACE_MS;
use floway_protocols::openai_responses::content_hash::OpenAIResponsesHasher;

/// Hash lookups return each group of this many hashes newest first.
const LOOKUP_CHUNK_SIZE: usize = 80;

#[derive(Debug, Clone, PartialEq)]
pub struct StoredOpenAIResponsesItem {
    pub id: String,
    pub api_key_id: String,
    /// `payload.item`; large texts in it may be spilled.
    pub item: Json,
    pub item_hash: String,
    pub refreshed_at: i64,
}

/// The rows, for sweeps.
pub struct OpenAIResponsesItems<'c>(pub(crate) Ctx<'c>);

impl OpenAIResponsesItems<'_> {
    pub fn delete_expired_batch(&self, api_key_id: &str, now: i64, limit: i64) -> anyhow::Result<i64> {
        StateTable::Items.delete_expired_batch(self.0, api_key_id, now, limit)
    }

    pub fn find_oldest_refreshed_at(&self, api_key_id: &str) -> anyhow::Result<Option<i64>> {
        StateTable::Items.find_oldest_refreshed_at(self.0, api_key_id)
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        StateTable::Items.delete_all(self.0)
    }
}

/// The items with their files. Every method reads and writes files, hashes and
/// compresses on the calling thread, and takes the connection only for its
/// statements; async callers go through [`Repo::blocking`].
pub struct OpenAIResponsesItemStore<'r>(pub(crate) &'r Repo);

struct ItemRow {
    id: String,
    api_key_id: String,
    payload_json: String,
    item_hash: String,
    payload_file_key: Option<String>,
    refreshed_at: i64,
}

impl ItemRow {
    const COLUMNS: &str = "id, api_key_id, payload_json, item_hash, payload_file_key, refreshed_at";

    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            api_key_id: row.get(1)?,
            payload_json: row.get(2)?,
            item_hash: row.get(3)?,
            payload_file_key: row.get(4)?,
            refreshed_at: row.get(5)?,
        })
    }
}

/// An item with the hash its row stores.
struct HashedItem<'i> {
    item: &'i StoredOpenAIResponsesItem,
    payload_hash: String,
    refreshed_at: i64,
}

impl HashedItem<'_> {
    fn assert_same(&self, item_hash: &str, payload_hash: &str) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.item.item_hash == item_hash && self.payload_hash == payload_hash,
            "OpenAI Responses item id collision: {}",
            self.item.id
        );
        Ok(())
    }

    /// When the item's row was last refreshed, or `None` when there is no
    /// visible row in a layout this version reads. Fails when the row holds
    /// another item.
    fn stored(&self, ctx: Ctx<'_>, earliest_visible_cutoff: i64) -> anyhow::Result<Option<i64>> {
        let row = ctx.first(
            "SELECT item_hash, payload_hash, refreshed_at FROM responses_items
             WHERE id = ? AND api_key_id = ? AND refreshed_at >= ?
               AND json_extract(payload_json, '$.version') = 3",
            params![self.item.id, self.item.api_key_id, earliest_visible_cutoff],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get(2)?)),
        )?;
        let Some((item_hash, payload_hash, refreshed_at)) = row else {
            return Ok(None);
        };
        self.assert_same(&item_hash, &payload_hash)?;
        Ok(Some(refreshed_at))
    }

    fn refresh(&self, ctx: Ctx<'_>, refreshed_at: i64, earliest_visible_cutoff: i64) -> anyhow::Result<()> {
        ctx.run(
            "UPDATE responses_items SET refreshed_at = ?1
             WHERE id = ?2 AND api_key_id = ?3 AND payload_hash = ?4
               AND refreshed_at >= ?5
               AND refreshed_at < ?1
               AND json_extract(payload_json, '$.version') = 3",
            params![
                refreshed_at,
                self.item.id,
                self.item.api_key_id,
                self.payload_hash,
                earliest_visible_cutoff
            ],
        )?;
        Ok(())
    }

    /// Writes the row over an expired or unreadable one, and hands it its
    /// files. Does nothing when the API key is gone or a live row exists.
    fn insert(&self, ctx: Ctx<'_>, payload: &PreparedPayload, earliest_visible_cutoff: i64) -> anyhow::Result<()> {
        let written = ctx.run(
            "INSERT INTO responses_items
               (id, api_key_id, payload_json, item_hash, payload_hash, payload_file_key, refreshed_at)
             SELECT ?1, api_keys.id, ?3, ?4, ?5, ?6, ?7 FROM api_keys WHERE api_keys.id = ?2
             ON CONFLICT (id, api_key_id) DO UPDATE SET
               payload_json = excluded.payload_json,
               item_hash = excluded.item_hash,
               payload_hash = excluded.payload_hash,
               payload_file_key = excluded.payload_file_key,
               refreshed_at = excluded.refreshed_at
             WHERE responses_items.refreshed_at < ?8
                OR json_extract(responses_items.payload_json, '$.version') IS NOT 3",
            params![
                self.item.id,
                self.item.api_key_id,
                payload.payload_json,
                self.item.item_hash,
                self.payload_hash,
                payload.file.as_ref().map(|file| &file.key),
                self.refreshed_at,
                earliest_visible_cutoff,
            ],
        )?;
        if written == 0 {
            return Ok(());
        }
        for (index, blob) in (0i64..).zip(&payload.blobs) {
            ctx.run(
                "INSERT INTO responses_item_blobs (api_key_id, item_id, blob_index, file_key) VALUES (?, ?, ?, ?)",
                params![self.item.api_key_id, self.item.id, index, blob.key],
            )?;
        }
        Ok(())
    }

    /// Announces the files about to be written, so that a crash before the row
    /// is stored leaves nothing uncollected.
    fn stage_files(&self, ctx: Ctx<'_>, payload: &PreparedPayload) -> anyhow::Result<()> {
        let collect_after = ctx.now_ms() + SPILLED_FILE_STAGE_GRACE_MS;
        if let Some(file) = &payload.file {
            ctx.run(
                "INSERT INTO spilled_files (file_key, owner_kind, owner_key, state, collect_after)
                 VALUES (?, 'responses-item', json_array(?, ?), 'staged', ?)",
                params![file.key, self.item.api_key_id, self.item.id, collect_after],
            )?;
        }
        for (index, blob) in (0i64..).zip(&payload.blobs) {
            ctx.run(
                "INSERT INTO spilled_files (file_key, owner_kind, owner_key, state, collect_after)
                 VALUES (?, 'responses-item-blob', json_array(?, ?, ?), 'staged', ?)",
                params![blob.key, self.item.api_key_id, self.item.id, index, collect_after],
            )?;
        }
        Ok(())
    }
}

fn unique<'v>(values: impl IntoIterator<Item = &'v str>) -> Vec<&'v str> {
    let mut seen = HashSet::new();
    values.into_iter().filter(|value| seen.insert(*value)).collect()
}

impl OpenAIResponsesItemStore<'_> {
    /// The visible items with these ids, in the order asked for.
    pub fn lookup_many(
        &self,
        api_key_id: &str,
        ids: &[String],
        earliest_visible_cutoff: i64,
    ) -> anyhow::Result<Vec<StoredOpenAIResponsesItem>> {
        let ids = unique(ids.iter().map(String::as_str));
        let mut items = self.lookup_by("id", "", api_key_id, &ids, earliest_visible_cutoff)?;
        let order: HashMap<&str, usize> = ids.iter().enumerate().map(|(at, id)| (*id, at)).collect();
        items.sort_by_key(|item| order[item.id.as_str()]);
        Ok(items)
    }

    /// The visible items with these content hashes, newest first.
    pub fn lookup_many_by_item_hash(
        &self,
        api_key_id: &str,
        hashes: &[String],
        earliest_visible_cutoff: i64,
    ) -> anyhow::Result<Vec<StoredOpenAIResponsesItem>> {
        let hashes = unique(hashes.iter().map(String::as_str));
        let mut items = self.lookup_by(
            "item_hash",
            "ORDER BY refreshed_at DESC, id ASC",
            api_key_id,
            &hashes,
            earliest_visible_cutoff,
        )?;
        // A row replaced while its files were read may hold another item.
        items.retain(|item| hashes.contains(&item.item_hash.as_str()));
        Ok(items)
    }

    fn lookup_by(
        &self,
        column: &str,
        order: &str,
        api_key_id: &str,
        values: &[&str],
        earliest_visible_cutoff: i64,
    ) -> anyhow::Result<Vec<StoredOpenAIResponsesItem>> {
        if values.is_empty() {
            return Ok(Vec::new());
        }
        let rows = self.0.call_blocking(|ctx| {
            let mut rows = Vec::new();
            for chunk in values.chunks(LOOKUP_CHUNK_SIZE) {
                rows.extend(ctx.all(
                    &format!(
                        "SELECT {} FROM responses_items
                         WHERE api_key_id = ?
                           AND refreshed_at >= ?
                           AND json_extract(payload_json, '$.version') = 3
                           AND {column} IN (SELECT value FROM json_each(?)) {order}",
                        ItemRow::COLUMNS
                    ),
                    params![api_key_id, earliest_visible_cutoff, serde_json::to_string(chunk)?],
                    ItemRow::read,
                )?);
            }
            Ok(rows)
        })?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            items.extend(self.hydrate(row, earliest_visible_cutoff)?);
        }
        Ok(items)
    }

    /// The item `row` stores. A row whose payload cannot be read is read
    /// again, since a writer may have replaced it and its files meanwhile.
    fn hydrate(
        &self,
        mut row: ItemRow,
        earliest_visible_cutoff: i64,
    ) -> anyhow::Result<Option<StoredOpenAIResponsesItem>> {
        loop {
            let read = payload::read(
                &row.id,
                &row.payload_json,
                row.payload_file_key.as_deref(),
                self.0.files(),
            );
            let error = match read {
                Ok(item) => {
                    return Ok(item.map(|item| StoredOpenAIResponsesItem {
                        id: row.id,
                        api_key_id: row.api_key_id,
                        item,
                        item_hash: row.item_hash,
                        refreshed_at: row.refreshed_at,
                    }));
                }
                Err(error) => error,
            };
            let current = self.0.call_blocking(|ctx| {
                ctx.first(
                    &format!(
                        "SELECT {} FROM responses_items
                         WHERE id = ? AND api_key_id = ? AND refreshed_at >= ?
                           AND json_extract(payload_json, '$.version') = 3",
                        ItemRow::COLUMNS
                    ),
                    params![row.id, row.api_key_id, earliest_visible_cutoff],
                    ItemRow::read,
                )
            })?;
            let Some(current) = current else { return Ok(None) };
            if current.payload_json == row.payload_json && current.payload_file_key == row.payload_file_key {
                return Err(error);
            }
            row = current;
        }
    }

    fn load_hashers(
        &self,
        items: &[StoredOpenAIResponsesItem],
    ) -> anyhow::Result<HashMap<String, Arc<OpenAIResponsesHasher>>> {
        let api_key_ids = unique(items.iter().map(|item| item.api_key_id.as_str()));
        let secrets = self.0.call_blocking(|ctx| {
            ctx.all(
                "SELECT id, server_secret FROM api_keys WHERE id IN (SELECT value FROM json_each(?))",
                [serde_json::to_string(&api_key_ids)?],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
        })?;
        secrets
            .into_iter()
            .map(|(id, secret)| {
                parse_server_secret(&secret, &format!("api_keys.server_secret for id={id}"))?;
                Ok((id, self.0.state().responses_hashers.get(&secret)?))
            })
            .collect()
    }

    /// Each distinct item with its hash. `lost` names what went wrong when an
    /// item's API key is gone.
    fn hash_items<'i>(
        hashers: &HashMap<String, Arc<OpenAIResponsesHasher>>,
        items: &'i [StoredOpenAIResponsesItem],
        lost: &str,
    ) -> anyhow::Result<Vec<HashedItem<'i>>> {
        let mut unique: Vec<HashedItem<'i>> = Vec::with_capacity(items.len());
        let mut seen: HashMap<(&str, &str), usize> = HashMap::new();
        for item in items {
            let hasher = hashers
                .get(&item.api_key_id)
                .with_context(|| format!("OpenAI Responses item disappeared {lost}: {}", item.id))?;
            let hashed = HashedItem {
                item,
                payload_hash: hasher.hash_payload(&item.item)?,
                refreshed_at: quantize_openai_responses_refreshed_at(item.refreshed_at)?,
            };
            match seen.entry((&item.api_key_id, &item.id)) {
                std::collections::hash_map::Entry::Occupied(first) => {
                    let first = &mut unique[*first.get()];
                    hashed.assert_same(&first.item.item_hash, &first.payload_hash)?;
                    first.refreshed_at = first.refreshed_at.max(hashed.refreshed_at);
                }
                std::collections::hash_map::Entry::Vacant(first) => {
                    first.insert(unique.len());
                    unique.push(hashed);
                }
            }
        }
        Ok(unique)
    }

    /// Stores the items that are not visible yet and refreshes the others.
    /// Fails when a visible item has the same id and other content.
    pub fn insert_many(&self, items: &[StoredOpenAIResponsesItem], earliest_visible_cutoff: i64) -> anyhow::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let hashers = self.load_hashers(items)?;
        let items = Self::hash_items(&hashers, items, "after insert")?;
        let stored = self.0.call_blocking(|ctx| {
            items
                .iter()
                .map(|item| item.stored(ctx, earliest_visible_cutoff))
                .collect::<anyhow::Result<Vec<_>>>()
        })?;

        let mut pending = Vec::new();
        for (item, stored) in items.iter().zip(&stored) {
            if stored.is_none() {
                let StoredOpenAIResponsesItem {
                    id,
                    api_key_id,
                    item: value,
                    ..
                } = item.item;
                let payload = payload::prepare(
                    id,
                    api_key_id,
                    value,
                    &hashers[api_key_id],
                    self.0.files(),
                    self.0.env(),
                )?;
                pending.push((item, payload));
            }
        }
        if pending
            .iter()
            .any(|(_, payload)| payload.file.is_some() || !payload.blobs.is_empty())
        {
            self.0.call_blocking(|ctx| {
                ctx.atomic(|| {
                    pending
                        .iter()
                        .try_for_each(|(item, payload)| item.stage_files(ctx, payload))
                })
            })?;
            for (_, payload) in &pending {
                for file in payload.file.iter().chain(&payload.blobs) {
                    self.0.files().put_blocking(&file.key, &file.body)?;
                }
            }
        }

        self.0.call_blocking(|ctx| {
            ctx.atomic(|| {
                pending
                    .iter()
                    .try_for_each(|(item, payload)| item.insert(ctx, payload, earliest_visible_cutoff))
            })?;
            for (item, stored) in items.iter().zip(stored) {
                // Another writer may have stored a pending one first.
                let refreshed_at = match stored {
                    Some(refreshed_at) => refreshed_at,
                    None => item
                        .stored(ctx, earliest_visible_cutoff)?
                        .with_context(|| format!("OpenAI Responses item disappeared after insert: {}", item.item.id))?,
                };
                if refreshed_at < item.refreshed_at {
                    item.refresh(ctx, item.refreshed_at, earliest_visible_cutoff)?;
                }
            }
            Ok(())
        })
    }

    /// Marks visible items as used at `refreshed_at`. Fails when one is gone
    /// or holds other content.
    pub fn refresh_many(
        &self,
        items: &[StoredOpenAIResponsesItem],
        refreshed_at: i64,
        earliest_visible_cutoff: i64,
    ) -> anyhow::Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let hashers = self.load_hashers(items)?;
        let refreshed_at = quantize_openai_responses_refreshed_at(refreshed_at)?;
        let lost = "before retention refresh";
        let items = Self::hash_items(&hashers, items, lost)?;
        self.0.call_blocking(|ctx| {
            ctx.atomic(|| {
                items
                    .iter()
                    .try_for_each(|item| item.refresh(ctx, refreshed_at, earliest_visible_cutoff))
            })?;
            for item in &items {
                item.stored(ctx, earliest_visible_cutoff)?
                    .with_context(|| format!("OpenAI Responses item disappeared {lost}: {}", item.item.id))?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::{MigrationSource, apply_migrations};
    use crate::{SqlDatabase, SystemRepoEnv};

    /// The TypeScript store reads its skeletons with a plain `JSON.parse`,
    /// which loses such a token, and then rejects the item it read when that is
    /// to be refreshed.
    #[test]
    fn keeps_number_tokens() {
        let db = SqlDatabase::open_in_memory().unwrap();
        db.call_blocking(|conn| {
            apply_migrations(conn, &MigrationSource::Embedded)?;
            conn.execute(
                "INSERT INTO api_keys (id, user_id, name, key, created_at, server_secret)
                 VALUES ('k', 1, 'k', 'sk', '2026', ?)",
                ["01".repeat(32)],
            )?;
            Ok(())
        })
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let files = floway_platform::FileStore::open(root.path()).unwrap();
        let repo = Repo::new(db, files, Arc::new(SystemRepoEnv));
        let item = StoredOpenAIResponsesItem {
            id: "i".into(),
            api_key_id: "k".into(),
            item: floway_json::parse(r#"{"n":[1.0,1E2,12345678901234567890]}"#).unwrap(),
            item_hash: "h".into(),
            refreshed_at: 0,
        };
        let store = repo.openai_responses_items();
        store.insert_many(std::slice::from_ref(&item), 0).unwrap();
        store.insert_many(std::slice::from_ref(&item), 0).unwrap();
        assert_eq!(store.lookup_many("k", &["i".into()], 0).unwrap(), [item]);
    }
}
