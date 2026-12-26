//! Invitation codes, what they were used for, and who may register. Of this server only: the
//! TypeScript one has the tables and does not read them.

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::ctx::Ctx;
use crate::row::Row;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InvitationCode {
    pub id: String,
    /// Compared without regard to case.
    pub code: String,
    /// `None`: any number of times.
    pub max_uses: Option<i64>,
    /// `None`: never.
    pub expires_at: Option<String>,
    /// Whether it also re-enables an account that was disabled.
    pub allows_reactivation: bool,
    pub created_at: String,
    /// How often it was used, for whatever.
    pub use_count: i64,
    /// How many accounts used it.
    pub user_count: i64,
}

impl InvitationCode {
    pub fn is_expired(&self, now: &str) -> bool {
        self.expires_at.as_deref().is_some_and(|expires_at| expires_at <= now)
    }

    pub fn is_used_up(&self) -> bool {
        self.max_uses.is_some_and(|max_uses| self.use_count >= max_uses)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvitationUse {
    Registration,
    Reactivation,
}

impl InvitationUse {
    fn name(self) -> &'static str {
        match self {
            Self::Registration => "registration",
            Self::Reactivation => "reactivation",
        }
    }
}

/// How visitors register by themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistrationSettings {
    pub enabled: bool,
    pub invitation_required: bool,
}

impl Default for RegistrationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            invitation_required: true,
        }
    }
}

const SELECT: &str = "SELECT id, code, max_uses, expires_at, allows_reactivation, created_at,
       (SELECT COUNT(*) FROM invitation_code_uses WHERE invitation_code_id = invitation_codes.id) AS use_count,
       (SELECT COUNT(DISTINCT user_id) FROM invitation_code_uses WHERE invitation_code_id = invitation_codes.id) AS user_count
     FROM invitation_codes";

fn to_code(row: &Row<'_>) -> rusqlite::Result<InvitationCode> {
    Ok(InvitationCode {
        id: row.get("id")?,
        code: row.get("code")?,
        max_uses: row.get("max_uses")?,
        expires_at: row.get("expires_at")?,
        allows_reactivation: row.get::<_, i64>("allows_reactivation")? == 1,
        created_at: row.get("created_at")?,
        use_count: row.get("use_count")?,
        user_count: row.get("user_count")?,
    })
}

pub struct InvitationCodes<'c>(pub(crate) Ctx<'c>);

impl InvitationCodes<'_> {
    pub fn registration(&self) -> anyhow::Result<RegistrationSettings> {
        let stored = self.0.first(
            "SELECT enabled, invitation_required FROM registration_settings WHERE id = 1",
            [],
            |row| {
                Ok(RegistrationSettings {
                    enabled: row.get::<_, i64>("enabled")? == 1,
                    invitation_required: row.get::<_, i64>("invitation_required")? == 1,
                })
            },
        )?;
        Ok(stored.unwrap_or_default())
    }

    pub fn save_registration(&self, settings: RegistrationSettings) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO registration_settings (id, enabled, invitation_required) VALUES (1, ?, ?)
             ON CONFLICT (id) DO UPDATE SET
               enabled = excluded.enabled,
               invitation_required = excluded.invitation_required",
            [i64::from(settings.enabled), i64::from(settings.invitation_required)],
        )?;
        Ok(())
    }

    /// The newest first.
    pub fn list(&self) -> anyhow::Result<Vec<InvitationCode>> {
        self.0
            .all(&format!("{SELECT} ORDER BY created_at DESC, id"), [], to_code)
    }

    pub fn get(&self, id: &str) -> anyhow::Result<Option<InvitationCode>> {
        self.0.first(&format!("{SELECT} WHERE id = ?"), [id], to_code)
    }

    pub fn find_by_code(&self, code: &str) -> anyhow::Result<Option<InvitationCode>> {
        self.0.first(&format!("{SELECT} WHERE code = ?"), [code], to_code)
    }

    /// Fails when another one has the same code.
    pub fn save(&self, code: &InvitationCode) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO invitation_codes (id, code, max_uses, expires_at, allows_reactivation, created_at)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT (id) DO UPDATE SET
               max_uses = excluded.max_uses,
               expires_at = excluded.expires_at,
               allows_reactivation = excluded.allows_reactivation",
            params![
                code.id,
                code.code,
                code.max_uses,
                code.expires_at,
                i64::from(code.allows_reactivation),
                code.created_at,
            ],
        )?;
        Ok(())
    }

    /// Forgets what it was used for, too.
    pub fn delete(&self, id: &str) -> anyhow::Result<bool> {
        Ok(self.0.run("DELETE FROM invitation_codes WHERE id = ?", [id])? > 0)
    }

    /// Whether there is any code that `user_id` could re-enable their account with.
    pub fn can_reactivate(&self, user_id: i64, now: &str) -> anyhow::Result<bool> {
        for code in self.list()? {
            if code.allows_reactivation
                && !code.is_expired(now)
                && !code.is_used_up()
                && !self.has_reactivated(&code.id, user_id)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn has_reactivated(&self, id: &str, user_id: i64) -> anyhow::Result<bool> {
        let found = self.0.first(
            "SELECT 1 AS found FROM invitation_code_uses
             WHERE invitation_code_id = ? AND user_id = ? AND kind = 'reactivation'",
            params![id, user_id],
            |row| row.get::<_, i64>("found"),
        )?;
        Ok(found.is_some())
    }

    pub fn record_use(&self, id: &str, user_id: i64, kind: InvitationUse) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO invitation_code_uses (invitation_code_id, user_id, kind, used_at) VALUES (?, ?, ?, ?)",
            params![id, user_id, kind.name(), self.0.now_iso()],
        )?;
        Ok(())
    }
}
