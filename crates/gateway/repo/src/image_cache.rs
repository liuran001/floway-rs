//! Recompressed images. Port of `platforms/node/src/sqlite-image-cache-store.ts`
//! and the policy in `libs/platform/src/image-cache-store.ts`.

use rusqlite::params;

use crate::ctx::Ctx;

const TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// Reading an entry this old extends its life, so that a busy conversation does
/// not write on every hit.
const REFRESH_IF_OLDER_THAN_MS: i64 = 18 * 60 * 60 * 1000;

pub struct ImageCache<'c>(pub(crate) Ctx<'c>);

impl ImageCache<'_> {
    pub fn get(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let now = self.0.now_ms();
        let row = self.0.first(
            "SELECT value, last_refreshed_at FROM image_cache WHERE key = ? AND expires_at > ?",
            params![key, now],
            |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?)),
        )?;
        let Some((value, last_refreshed_at)) = row else {
            return Ok(None);
        };
        if now - last_refreshed_at >= REFRESH_IF_OLDER_THAN_MS {
            self.0.run(
                "UPDATE image_cache SET expires_at = ?, last_refreshed_at = ? WHERE key = ?",
                params![now + TTL_MS, now, key],
            )?;
        }
        Ok(Some(value))
    }

    pub fn put(&self, key: &str, value: &[u8]) -> anyhow::Result<()> {
        let now = self.0.now_ms();
        self.0.run(
            "INSERT INTO image_cache (key, value, expires_at, last_refreshed_at) VALUES (?, ?, ?, ?)
             ON CONFLICT (key) DO UPDATE SET
               value = excluded.value, expires_at = excluded.expires_at, last_refreshed_at = excluded.last_refreshed_at",
            params![key, value, now + TTL_MS, now],
        )?;
        Ok(())
    }

    pub fn sweep_expired(&self, now: i64) -> anyhow::Result<()> {
        self.0.run("DELETE FROM image_cache WHERE expires_at <= ?", [now])?;
        Ok(())
    }
}
