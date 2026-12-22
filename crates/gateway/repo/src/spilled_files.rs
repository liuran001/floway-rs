//! Files written outside the database on behalf of its rows. Port of
//! `gateway/repo/src/spilled-files-sql.ts` and its policy.

use rusqlite::params;

use crate::ctx::Ctx;

/// How long a staged file may wait for its row before it is collected.
pub const SPILLED_FILE_STAGE_GRACE_MS: i64 = 60 * 60 * 1000;

pub struct SpilledFiles<'c>(pub(crate) Ctx<'c>);

impl SpilledFiles<'_> {
    /// Claims up to `limit` files no row owns that are due for collection. The
    /// keys of every file `token` holds.
    pub fn claim_collectible(
        &self,
        token: &str,
        now: i64,
        stale_claimed_before: i64,
        limit: i64,
    ) -> anyhow::Result<Vec<String>> {
        self.0.run(
            "UPDATE spilled_files
             SET claim_token = ?, claimed_at = ?
             WHERE file_key IN (
               SELECT file_key FROM spilled_files
               WHERE state != 'owned'
                 AND collect_after <= ?
                 AND (claim_token IS NULL OR claimed_at < ?)
               ORDER BY collect_after, file_key
               LIMIT ?
             )",
            params![token, now, now, stale_claimed_before, limit],
        )?;
        self.0.all(
            "SELECT file_key FROM spilled_files WHERE claim_token = ? ORDER BY file_key",
            [token],
            |row| row.get(0),
        )
    }

    /// Forgets the files `token` holds, once they are deleted.
    pub fn acknowledge(&self, token: &str) -> anyhow::Result<i64> {
        self.0.run("DELETE FROM spilled_files WHERE claim_token = ?", [token])
    }
}
