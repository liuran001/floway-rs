//! Proxies and per-(proxy, upstream) dial backoff. Port of `SqlProxyRepo` and
//! `SqlProxyBackoffRepo` in `gateway/repo/src/sql.ts`.

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::ctx::Ctx;
use crate::row::Row;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyRecord {
    pub id: String,
    pub name: String,
    pub url: String,
    pub created_at: String,
    pub updated_at: String,
    /// Operator-set per-proxy override of the dial-stage deadline (seconds).
    /// `None` falls back to the gateway-wide dial-stage default.
    pub dial_timeout_seconds: Option<i64>,
}

/// The configurable columns `insert` and `save` write.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyInput {
    pub id: String,
    pub name: String,
    pub url: String,
    pub dial_timeout_seconds: Option<i64>,
}

/// `patch`'s argument: an absent field keeps its stored value; a present
/// `dialTimeoutSeconds: null` clears the override.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyPatch {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub dial_timeout_seconds: Option<Option<i64>>,
}

fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// The patched record, and whether this patch actually changed `url`, so
/// callers that react to URL edits (wiping outstanding backoff rows) need no
/// second read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyPatchResult {
    pub record: ProxyRecord,
    pub url_changed: bool,
}

const PROXY_COLUMNS: &str = "id, name, url, created_at, updated_at, dial_timeout_seconds";

fn to_proxy_record(row: &Row<'_>) -> rusqlite::Result<ProxyRecord> {
    Ok(ProxyRecord {
        id: row.get("id")?,
        name: row.get("name")?,
        url: row.get("url")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        dial_timeout_seconds: row.get("dial_timeout_seconds")?,
    })
}

pub struct Proxies<'c>(pub(crate) Ctx<'c>);

impl Proxies<'_> {
    pub fn list(&self) -> anyhow::Result<Vec<ProxyRecord>> {
        self.0.all(
            &format!("SELECT {PROXY_COLUMNS} FROM proxies ORDER BY created_at"),
            [],
            to_proxy_record,
        )
    }

    pub fn get_by_id(&self, id: &str) -> anyhow::Result<Option<ProxyRecord>> {
        self.0.first(
            &format!("SELECT {PROXY_COLUMNS} FROM proxies WHERE id = ?"),
            [id],
            to_proxy_record,
        )
    }

    pub fn insert(&self, input: &ProxyInput) -> anyhow::Result<ProxyRecord> {
        let now = self.0.now_iso();
        self.0.run(
            "INSERT INTO proxies (id, name, url, created_at, updated_at, dial_timeout_seconds) VALUES (?, ?, ?, ?, ?, ?)",
            params![input.id, input.name, input.url, now, now, input.dial_timeout_seconds],
        )?;
        Ok(ProxyRecord {
            id: input.id.clone(),
            name: input.name.clone(),
            url: input.url.clone(),
            created_at: now.clone(),
            updated_at: now,
            dial_timeout_seconds: input.dial_timeout_seconds,
        })
    }

    pub fn patch(&self, id: &str, patch: &ProxyPatch) -> anyhow::Result<Option<ProxyPatchResult>> {
        let Some(existing) = self.get_by_id(id)? else {
            return Ok(None);
        };
        let name = patch.name.clone().unwrap_or_else(|| existing.name.clone());
        let url = patch.url.clone().unwrap_or_else(|| existing.url.clone());
        let dial_timeout_seconds = patch.dial_timeout_seconds.unwrap_or(existing.dial_timeout_seconds);
        let url_changed = patch.url.as_ref().is_some_and(|next| *next != existing.url);
        let updated_at = self.0.now_iso();
        self.0.run(
            "UPDATE proxies SET name = ?, url = ?, dial_timeout_seconds = ?, updated_at = ? WHERE id = ?",
            params![name, url, dial_timeout_seconds, updated_at, id],
        )?;
        Ok(Some(ProxyPatchResult {
            record: ProxyRecord {
                name,
                url,
                dial_timeout_seconds,
                updated_at,
                ..existing
            },
            url_changed,
        }))
    }

    /// Refuses to drop a row any upstream's fallback list references. The
    /// route reads `find_upstreams_referencing` first to report the ids;
    /// folding the same predicate into the DELETE closes the window where an
    /// admin adds the reference between that read and this delete.
    pub fn delete(&self, id: &str) -> anyhow::Result<bool> {
        let changes = self.0.run(
            "DELETE FROM proxies
         WHERE id = ?
           AND NOT EXISTS (
             SELECT 1 FROM upstreams u, json_each(u.proxy_fallback_list_json) j
             WHERE json_extract(j.value, '$.id') = proxies.id
           )",
            [id],
        )?;
        Ok(changes > 0)
    }

    pub fn delete_all(&self) -> anyhow::Result<()> {
        self.0.run("DELETE FROM proxies", [])?;
        Ok(())
    }

    /// Upsert: an id collision overwrites the configurable columns and
    /// refreshes `updated_at`; `created_at` belongs to the local deployment
    /// and is kept.
    pub fn save(&self, record: &ProxyInput) -> anyhow::Result<()> {
        let now = self.0.now_iso();
        self.0.run(
            "INSERT INTO proxies (id, name, url, created_at, updated_at, dial_timeout_seconds) VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (id) DO UPDATE SET
           name = excluded.name,
           url = excluded.url,
           updated_at = excluded.updated_at,
           dial_timeout_seconds = excluded.dial_timeout_seconds",
            params![record.id, record.name, record.url, now, now, record.dial_timeout_seconds],
        )?;
        Ok(())
    }

    /// The upstreams whose fallback list names `proxy_id`.
    pub fn find_upstreams_referencing(&self, proxy_id: &str) -> anyhow::Result<Vec<String>> {
        self.0.all(
            "SELECT DISTINCT u.id FROM upstreams u, json_each(u.proxy_fallback_list_json) j WHERE json_extract(j.value, '$.id') = ?",
            [proxy_id],
            |row| row.get(0),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackoffRow {
    pub proxy_id: String,
    pub upstream_id: String,
    pub fail_count: i64,
    /// Unix seconds.
    pub expires_at: i64,
    pub last_error: Option<String>,
    pub last_error_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyDialBackoffPolicy {
    pub initial_delay_seconds: i64,
    pub max_delay_seconds: i64,
}

/// `proxyDialBackoffMaxShift`: the doubling count after which the delay
/// reaches `max_delay_seconds`.
pub fn proxy_dial_backoff_max_shift(policy: ProxyDialBackoffPolicy) -> i64 {
    // Exact for the integer policies the gateway uses: log2 of a ratio of
    // integers below 2^53 rounds the same way in f64 as in V8.
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "Math.ceil(Math.log2(...))"
    )]
    let shift = (policy.max_delay_seconds as f64 / policy.initial_delay_seconds as f64)
        .log2()
        .ceil() as i64;
    shift
}

const BACKOFF_COLUMNS: &str = "proxy_id, upstream_id, fail_count, expires_at, last_error, last_error_at";

fn to_backoff_row(row: &Row<'_>) -> rusqlite::Result<BackoffRow> {
    Ok(BackoffRow {
        proxy_id: row.get("proxy_id")?,
        upstream_id: row.get("upstream_id")?,
        fail_count: row.get("fail_count")?,
        expires_at: row.get("expires_at")?,
        last_error: row.get("last_error")?,
        last_error_at: row.get("last_error_at")?,
    })
}

pub struct ProxyBackoffs<'c>(pub(crate) Ctx<'c>);

impl ProxyBackoffs<'_> {
    pub fn record_dial_failure(
        &self,
        proxy_id: &str,
        upstream_id: &str,
        error_message: &str,
        policy: ProxyDialBackoffPolicy,
    ) -> anyhow::Result<()> {
        let max_shift = proxy_dial_backoff_max_shift(policy);
        let now = self.0.now_ms().div_euclid(1000);
        // SQLite reads RHS column references before the UPDATE applies, so
        // `1 << min(fail_count, maxShift)` sees the pre-increment count: the
        // n-th consecutive failure waits `initial * 2^(n-1)`, capped at `max`.
        // Clamping the shift keeps SQLite's signed 64-bit shift from wrapping
        // (`1 << 63` is negative, `1 << 64` is 0) after many failures.
        self.0.run(
            "INSERT INTO proxy_upstream_backoffs
           (proxy_id, upstream_id, fail_count, expires_at, last_error, last_error_at)
         VALUES (?, ?, 1, ? + ?, ?, ?)
         ON CONFLICT (proxy_id, upstream_id) DO UPDATE SET
           fail_count = fail_count + 1,
           expires_at = ? + min(? * (1 << min(fail_count, ?)), ?),
           last_error = excluded.last_error,
           last_error_at = excluded.last_error_at",
            params![
                proxy_id,
                upstream_id,
                now,
                policy.initial_delay_seconds,
                error_message,
                now,
                now,
                policy.initial_delay_seconds,
                max_shift,
                policy.max_delay_seconds,
            ],
        )?;
        Ok(())
    }

    pub fn record_dial_success(&self, proxy_id: &str, upstream_id: &str) -> anyhow::Result<()> {
        self.reset(proxy_id, upstream_id)
    }

    pub fn list_for_upstream(&self, upstream_id: &str) -> anyhow::Result<Vec<BackoffRow>> {
        self.0.all(
            &format!("SELECT {BACKOFF_COLUMNS} FROM proxy_upstream_backoffs WHERE upstream_id = ?"),
            [upstream_id],
            to_backoff_row,
        )
    }

    pub fn list_for_proxy(&self, proxy_id: &str) -> anyhow::Result<Vec<BackoffRow>> {
        self.0.all(
            &format!("SELECT {BACKOFF_COLUMNS} FROM proxy_upstream_backoffs WHERE proxy_id = ?"),
            [proxy_id],
            to_backoff_row,
        )
    }

    pub fn list_all(&self) -> anyhow::Result<Vec<BackoffRow>> {
        self.0.all(
            &format!("SELECT {BACKOFF_COLUMNS} FROM proxy_upstream_backoffs"),
            [],
            to_backoff_row,
        )
    }

    pub fn reset_for_proxy(&self, proxy_id: &str) -> anyhow::Result<()> {
        self.0
            .run("DELETE FROM proxy_upstream_backoffs WHERE proxy_id = ?", [proxy_id])?;
        Ok(())
    }

    pub fn reset(&self, proxy_id: &str, upstream_id: &str) -> anyhow::Result<()> {
        self.0.run(
            "DELETE FROM proxy_upstream_backoffs WHERE proxy_id = ? AND upstream_id = ?",
            [proxy_id, upstream_id],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_shift_is_the_ceiling_doubling_count() {
        let shift = |initial, max| {
            proxy_dial_backoff_max_shift(ProxyDialBackoffPolicy {
                initial_delay_seconds: initial,
                max_delay_seconds: max,
            })
        };
        assert_eq!(shift(60, 3600), 6);
        assert_eq!(shift(1, 1024), 10);
        assert_eq!(shift(1, 1025), 11);
        assert_eq!(shift(5, 5), 0);
    }
}
