//! The lease that keeps one maintenance run active at a time. Port of
//! `gateway/repo/src/scheduled-maintenance-sql.ts`.

use rusqlite::params;

use crate::ctx::Ctx;

pub struct ScheduledMaintenance<'c>(pub(crate) Ctx<'c>);

impl ScheduledMaintenance<'_> {
    /// Takes the lease when it is free or was last renewed before
    /// `stale_claimed_before`.
    pub fn try_claim(&self, token: &str, now: i64, stale_claimed_before: i64) -> anyhow::Result<bool> {
        Ok(self.0.run(
            "UPDATE scheduled_maintenance
             SET claim_token = ?, claimed_at = ?
             WHERE singleton = 1
               AND (claim_token IS NULL OR claimed_at < ?)",
            params![token, now, stale_claimed_before],
        )? > 0)
    }

    pub fn renew(&self, token: &str, now: i64) -> anyhow::Result<()> {
        let renewed = self.0.run(
            "UPDATE scheduled_maintenance SET claimed_at = ? WHERE singleton = 1 AND claim_token = ?",
            params![now, token],
        )?;
        anyhow::ensure!(renewed > 0, "Scheduled maintenance lease was lost before renewal");
        Ok(())
    }

    /// Does nothing when the lease has moved on.
    pub fn release(&self, token: &str) -> anyhow::Result<()> {
        self.0.run(
            "UPDATE scheduled_maintenance
             SET claim_token = NULL, claimed_at = NULL
             WHERE singleton = 1 AND claim_token = ?",
            [token],
        )?;
        Ok(())
    }
}
