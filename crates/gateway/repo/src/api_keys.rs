//! API keys. Port of `SqlApiKeyRepo` in `gateway/repo/src/sql.ts`.

use std::collections::HashSet;

use floway_gateway_contracts::compare_api_keys_by_name;
use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::ctx::{Ctx, changes};
use crate::row::{Columns, Row};
use crate::server_secret::parse_server_secret;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKey {
    pub id: String,
    pub user_id: i64,
    pub name: String,
    pub key: String,
    /// Hidden server-private key material. Normal CRUD never exposes it;
    /// admin data transfer preserves it across deployments.
    pub server_secret: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
    pub enabled: bool,
    /// `None` = do not narrow the user's Model.Use grants; a list limits them
    /// to these upstreams in this priority order. Groups of upstreams may be
    /// among them; see [`crate::key_limits`].
    pub upstream_ids: Option<Vec<String>>,
    pub deleted_at: Option<String>,
    /// `None` = dump capture disabled; a positive integer = seconds of retention.
    pub dump_retention_seconds: Option<i64>,
}

/// `ApiKeyUpdate`: absent fields keep their stored value. A present
/// `upstreamIds` or `dumpRetentionSeconds` may be `null`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyUpdate {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    pub upstream_ids: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "present")]
    pub dump_retention_seconds: Option<Option<i64>>,
}

/// Distinguishes a present `null` (`Some(None)`) from an absent field (`None`).
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

const API_KEY_COLUMNS: &str = "id, user_id, name, key, server_secret, created_at, last_used_at, enabled, upstream_ids, deleted_at, dump_retention_seconds";

fn serialize_upstream_ids(value: Option<&[String]>) -> Option<String> {
    value.map(|ids| serde_json::to_string(ids).expect("string list serializes"))
}

/// Throws on bad data: silently returning `None` would broaden the row's
/// upstream access beyond what the admin set.
pub(crate) fn parse_upstream_ids(raw: Option<&str>, label: &str) -> anyhow::Result<Option<Vec<String>>> {
    let Some(raw) = raw else { return Ok(None) };
    let parsed: serde_json::Value = serde_json::from_str(raw)
        .map_err(|cause| anyhow::anyhow!("upstream_ids JSON is malformed for {label}: {cause}"))?;
    let Some(items) = parsed.as_array() else {
        anyhow::bail!("upstream_ids is not an array for {label}");
    };
    items
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("upstream_ids contains non-string entries for {label}"))
}

fn to_api_key(row: &Row<'_>) -> anyhow::Result<ApiKey> {
    let id: String = row.get("id")?;
    let server_secret: String = row.get("server_secret")?;
    parse_server_secret(&server_secret, &format!("api_keys.server_secret for id={id}"))?;
    let upstream_ids: Option<String> = row.get("upstream_ids")?;
    let upstream_ids = parse_upstream_ids(upstream_ids.as_deref(), &format!("api_keys.id={id}"))?;
    Ok(ApiKey {
        user_id: row.get("user_id")?,
        name: row.get("name")?,
        key: row.get("key")?,
        server_secret,
        created_at: row.get("created_at")?,
        last_used_at: row.get("last_used_at")?,
        enabled: row.get::<_, i64>("enabled")? == 1,
        upstream_ids,
        deleted_at: row.get("deleted_at")?,
        dump_retention_seconds: row.get("dump_retention_seconds")?,
        id,
    })
}

pub struct ApiKeys<'c>(pub(crate) Ctx<'c>);

impl ApiKeys<'_> {
    fn query_sorted(&self, sql: &str, params: impl rusqlite::Params) -> anyhow::Result<Vec<ApiKey>> {
        let mut stmt = self.0.conn.prepare_cached(sql)?;
        let mut rows = stmt.query(params)?;
        let mut keys = Vec::new();
        let columns = Columns::default();
        while let Some(row) = rows.next()?.map(|row| columns.row(row)) {
            keys.push(to_api_key(&row)?);
        }
        keys.sort_by(|a, b| compare_api_keys_by_name(&a.name, &a.id, &b.name, &b.id));
        Ok(keys)
    }

    fn query_one(&self, sql: &str, params: impl rusqlite::Params) -> anyhow::Result<Option<ApiKey>> {
        let mut stmt = self.0.conn.prepare_cached(sql)?;
        let mut rows = stmt.query(params)?;
        let columns = Columns::default();
        rows.next()?.map(|row| to_api_key(&columns.row(row))).transpose()
    }

    pub fn list(&self) -> anyhow::Result<Vec<ApiKey>> {
        self.query_sorted(
            &format!("SELECT {API_KEY_COLUMNS} FROM api_keys WHERE deleted_at IS NULL"),
            [],
        )
    }

    /// Includes soft-deleted rows so the user behind a historical key stays
    /// resolvable after the owner rotates or deletes it.
    pub fn list_including_deleted(&self) -> anyhow::Result<Vec<ApiKey>> {
        self.query_sorted(&format!("SELECT {API_KEY_COLUMNS} FROM api_keys"), [])
    }

    pub fn list_by_user_id(&self, user_id: i64) -> anyhow::Result<Vec<ApiKey>> {
        self.query_sorted(
            &format!("SELECT {API_KEY_COLUMNS} FROM api_keys WHERE user_id = ? AND deleted_at IS NULL"),
            [user_id],
        )
    }

    /// Includes the user's own soft-deleted keys so a rotated key's name still
    /// resolves when attributing past usage.
    pub fn list_by_user_id_including_deleted(&self, user_id: i64) -> anyhow::Result<Vec<ApiKey>> {
        self.query_sorted(
            &format!("SELECT {API_KEY_COLUMNS} FROM api_keys WHERE user_id = ?"),
            [user_id],
        )
    }

    pub fn find_by_raw_key(&self, raw_key: &str) -> anyhow::Result<Option<ApiKey>> {
        self.query_one(
            &format!("SELECT {API_KEY_COLUMNS} FROM api_keys WHERE key = ? AND deleted_at IS NULL"),
            [raw_key],
        )
    }

    pub fn get_by_id(&self, id: &str) -> anyhow::Result<Option<ApiKey>> {
        self.query_one(
            &format!("SELECT {API_KEY_COLUMNS} FROM api_keys WHERE id = ? AND deleted_at IS NULL"),
            [id],
        )
    }

    /// Who has `raw_key`, also among the deleted keys.
    pub fn id_of_raw_key(&self, raw_key: &str) -> anyhow::Result<Option<String>> {
        self.0
            .first("SELECT id FROM api_keys WHERE key = ?", [raw_key], |row| row.get(0))
    }

    pub fn save(&self, key: &ApiKey) -> anyhow::Result<()> {
        self.0
            .conn
            .prepare_cached(&format!(
                "INSERT INTO api_keys ({API_KEY_COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (id) DO UPDATE SET
                   user_id = excluded.user_id,
                   name = excluded.name,
                   key = excluded.key,
                   server_secret = excluded.server_secret,
                   last_used_at = excluded.last_used_at,
                   enabled = excluded.enabled,
                   upstream_ids = excluded.upstream_ids,
                   deleted_at = excluded.deleted_at,
                   dump_retention_seconds = excluded.dump_retention_seconds"
            ))?
            .execute(params![
                key.id,
                key.user_id,
                key.name,
                key.key,
                key.server_secret,
                key.created_at,
                key.last_used_at,
                i64::from(key.enabled),
                serialize_upstream_ids(key.upstream_ids.as_deref()),
                key.deleted_at,
                key.dump_retention_seconds,
            ])?;
        Ok(())
    }

    pub fn update(&self, id: &str, patch: &ApiKeyUpdate) -> anyhow::Result<Option<ApiKey>> {
        let upstream_ids = patch
            .upstream_ids
            .as_ref()
            .and_then(|ids| serialize_upstream_ids(ids.as_deref()));
        self.query_one(
            &format!(
                "UPDATE api_keys
                 SET name = CASE WHEN ? THEN ? ELSE name END,
                     key = CASE WHEN ? THEN ? ELSE key END,
                     enabled = CASE WHEN ? THEN ? ELSE enabled END,
                     upstream_ids = CASE WHEN ? THEN ? ELSE upstream_ids END,
                     dump_retention_seconds = CASE WHEN ? THEN ? ELSE dump_retention_seconds END
                 WHERE id = ? AND deleted_at IS NULL
                 RETURNING {API_KEY_COLUMNS}"
            ),
            params![
                i64::from(patch.name.is_some()),
                patch.name,
                i64::from(patch.key.is_some()),
                patch.key,
                i64::from(patch.enabled.is_some()),
                i64::from(patch.enabled == Some(true)),
                i64::from(patch.upstream_ids.is_some()),
                upstream_ids,
                i64::from(patch.dump_retention_seconds.is_some()),
                patch.dump_retention_seconds.flatten(),
                id,
            ],
        )
    }

    /// Puts the upstreams of a group into the limits of keys that name it.
    pub(crate) fn replace_upstream_group(&self, group_id: &str) -> anyhow::Result<()> {
        let rows = self.0.all(
            "SELECT id, upstream_ids FROM api_keys
             WHERE EXISTS (SELECT 1 FROM json_each(api_keys.upstream_ids) WHERE value = ?)",
            [group_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )?;
        for (id, limit) in rows {
            let limit = parse_upstream_ids(limit.as_deref(), &format!("api_keys.id={id}"))?.unwrap_or_default();
            // Other groups in the limit stay what they are.
            let (mut kept, mut known) = (Vec::new(), HashSet::new());
            for named in limit {
                let ids = match named == group_id {
                    true => self.0.upstream_groups().expand(&[named])?,
                    false => vec![named],
                };
                kept.extend(ids.into_iter().filter(|id| id != group_id && known.insert(id.clone())));
            }
            self.0.run(
                "UPDATE api_keys SET upstream_ids = ? WHERE id = ?",
                params![serialize_upstream_ids(Some(&kept)), id],
            )?;
        }
        Ok(())
    }

    pub fn set_last_used_at(&self, id: &str, last_used_at: &str) -> anyhow::Result<()> {
        self.0
            .conn
            .prepare_cached("UPDATE api_keys SET last_used_at = ? WHERE id = ? AND deleted_at IS NULL")?
            .execute([last_used_at, id])?;
        Ok(())
    }

    pub fn soft_delete(&self, id: &str) -> anyhow::Result<bool> {
        let n = self
            .0
            .conn
            .prepare_cached("UPDATE api_keys SET deleted_at = ? WHERE id = ? AND deleted_at IS NULL")?
            .execute(params![self.0.now_iso(), id])?;
        Ok(n > 0)
    }

    pub fn soft_delete_by_user_id(&self, user_id: i64) -> anyhow::Result<i64> {
        let n = self
            .0
            .conn
            .prepare_cached("UPDATE api_keys SET deleted_at = ? WHERE user_id = ? AND deleted_at IS NULL")?
            .execute(params![self.0.now_iso(), user_id])?;
        Ok(changes(n))
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.conn.prepare_cached("DELETE FROM api_keys")?.execute([])?;
        Ok(())
    }
}
