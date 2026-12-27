//! Invitation codes, what they were used for, and who may register. Of this server only: the
//! TypeScript one has the tables and does not read them.

use floway_gateway_access_control::{AccessScope, AccessValues};
use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::ctx::Ctx;
use crate::row::Row;

/// A permission rule of an account that is still to be made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRule {
    pub scope: AccessScope,
    pub values: AccessValues,
}

/// What an account that registers starts with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewAccountAccess {
    /// The groups it joins.
    pub group_ids: Vec<i64>,
    /// The rules of its own, those for models in the order they are tried.
    pub rules: Vec<AccessRule>,
}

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
    /// Whether it serves to register.
    pub allows_registration: bool,
    /// Whether it re-enables an account that was disabled.
    pub allows_reactivation: bool,
    /// Of the accounts registered with it. `None`: as `OAUTH_DEFAULT_GROUP` says.
    pub access: Option<NewAccountAccess>,
    /// For administrators only.
    pub note: String,
    pub created_at: String,
    /// How often it was used, for whatever.
    pub use_count: i64,
    /// How many accounts used it.
    pub user_count: i64,
    /// The account that made it, for those who will be under it. `None`: an
    /// administrator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<i64>,
    /// The group of that account to join. `None`: those that it is in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<i64>,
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

/// What has become of an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UserStatus {
    Enabled,
    Disabled,
    Deleted,
}

/// One use of a code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InvitationCodeUse {
    pub user_id: i64,
    /// As it is now, or was when the account was deleted. `None`: nothing is
    /// left of the account.
    pub username: Option<String>,
    pub user_status: UserStatus,
    pub kind: String,
    pub used_at: String,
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

const SELECT: &str = "SELECT id, code, max_uses, expires_at, allows_registration, allows_reactivation, access_json, note, created_at,
       (SELECT COUNT(*) FROM invitation_code_uses WHERE invitation_code_id = invitation_codes.id) AS use_count,
       (SELECT COUNT(DISTINCT user_id) FROM invitation_code_uses WHERE invitation_code_id = invitation_codes.id) AS user_count,
       invitation_code_owners.user_id AS created_by, invitation_code_owners.group_id
     FROM invitation_codes LEFT JOIN invitation_code_owners ON invitation_code_id = invitation_codes.id";

/// The code, and its access as it is stored.
fn read_code(row: &Row<'_>) -> rusqlite::Result<(InvitationCode, Option<String>)> {
    let code = InvitationCode {
        id: row.get("id")?,
        code: row.get("code")?,
        max_uses: row.get("max_uses")?,
        expires_at: row.get("expires_at")?,
        allows_registration: row.get::<_, i64>("allows_registration")? == 1,
        allows_reactivation: row.get::<_, i64>("allows_reactivation")? == 1,
        created_at: row.get("created_at")?,
        use_count: row.get("use_count")?,
        user_count: row.get("user_count")?,
        access: None,
        note: row.get("note")?,
        created_by: row.get("created_by")?,
        group_id: row.get("group_id")?,
    };
    Ok((code, row.get("access_json")?))
}

fn to_json(access: Option<&NewAccountAccess>) -> serde_json::Result<Option<String>> {
    access.map(serde_json::to_string).transpose()
}

pub struct InvitationCodes<'c>(pub(crate) Ctx<'c>);

impl InvitationCodes<'_> {
    /// Without the groups that were deleted since: who was to join one joins
    /// nothing in its place.
    fn parse_access(&self, stored: Option<String>) -> anyhow::Result<Option<NewAccountAccess>> {
        let Some(stored) = stored else { return Ok(None) };
        let mut access: NewAccountAccess = serde_json::from_str(&stored)?;
        if !access.group_ids.is_empty() {
            let groups = self.0.groups().list()?;
            access.group_ids.retain(|id| groups.iter().any(|group| group.id == *id));
        }
        Ok(Some(access))
    }

    fn with_access(&self, (code, access): (InvitationCode, Option<String>)) -> anyhow::Result<InvitationCode> {
        Ok(InvitationCode {
            access: self.parse_access(access)?,
            ..code
        })
    }

    /// What accounts start with that register without a code. `None`: as
    /// `OAUTH_DEFAULT_GROUP` says.
    pub fn open_access(&self) -> anyhow::Result<Option<NewAccountAccess>> {
        let stored = self.0.first(
            "SELECT access_json FROM registration_settings WHERE id = 1",
            [],
            |row| row.get::<_, Option<String>>("access_json"),
        )?;
        self.parse_access(stored.flatten())
    }

    pub fn save_open_access(&self, access: Option<&NewAccountAccess>) -> anyhow::Result<()> {
        let settings = self.registration()?;
        self.0.run(
            "INSERT INTO registration_settings (id, enabled, invitation_required, access_json) VALUES (1, ?, ?, ?)
             ON CONFLICT (id) DO UPDATE SET access_json = excluded.access_json",
            params![
                i64::from(settings.enabled),
                i64::from(settings.invitation_required),
                to_json(access)?,
            ],
        )?;
        Ok(())
    }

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
        let codes = self
            .0
            .all(&format!("{SELECT} ORDER BY created_at DESC, id"), [], read_code)?;
        codes.into_iter().map(|code| self.with_access(code)).collect()
    }

    pub fn get(&self, id: &str) -> anyhow::Result<Option<InvitationCode>> {
        let code = self.0.first(&format!("{SELECT} WHERE id = ?"), [id], read_code)?;
        code.map(|code| self.with_access(code)).transpose()
    }

    pub fn find_by_code(&self, code: &str) -> anyhow::Result<Option<InvitationCode>> {
        let code = self.0.first(&format!("{SELECT} WHERE code = ?"), [code], read_code)?;
        code.map(|code| self.with_access(code)).transpose()
    }

    /// Fails when another one has the same code.
    pub fn save(&self, code: &InvitationCode) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO invitation_codes
               (id, code, max_uses, expires_at, allows_registration, allows_reactivation, access_json, note, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (id) DO UPDATE SET
               max_uses = excluded.max_uses,
               expires_at = excluded.expires_at,
               allows_registration = excluded.allows_registration,
               allows_reactivation = excluded.allows_reactivation,
               access_json = excluded.access_json,
               note = excluded.note",
            params![
                code.id,
                code.code,
                code.max_uses,
                code.expires_at,
                i64::from(code.allows_registration),
                i64::from(code.allows_reactivation),
                to_json(code.access.as_ref())?,
                code.note,
                code.created_at,
            ],
        )?;
        if let Some(created_by) = code.created_by {
            self.0.run(
                "INSERT INTO invitation_code_owners (invitation_code_id, user_id, group_id) VALUES (?, ?, ?)
                 ON CONFLICT (invitation_code_id) DO UPDATE SET group_id = excluded.group_id",
                params![code.id, created_by, code.group_id],
            )?;
        }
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

    /// The newest first.
    pub fn list_uses(&self, id: &str) -> anyhow::Result<Vec<InvitationCodeUse>> {
        self.0.all(
            "SELECT uses.user_id, uses.kind, uses.used_at, users.username,
               CASE WHEN users.id IS NULL OR users.deleted_at IS NOT NULL THEN 'deleted'
                    WHEN users.enabled = 0 THEN 'disabled'
                    ELSE 'enabled' END AS user_status
             FROM invitation_code_uses AS uses
             LEFT JOIN users ON users.id = uses.user_id
             WHERE uses.invitation_code_id = ?
             ORDER BY uses.id DESC",
            [id],
            |row| {
                Ok(InvitationCodeUse {
                    user_id: row.get("user_id")?,
                    username: row.get("username")?,
                    user_status: match row.get::<_, String>("user_status")?.as_str() {
                        "deleted" => UserStatus::Deleted,
                        "disabled" => UserStatus::Disabled,
                        _ => UserStatus::Enabled,
                    },
                    kind: row.get("kind")?,
                    used_at: row.get("used_at")?,
                })
            },
        )
    }

    pub fn record_use(&self, id: &str, user_id: i64, kind: InvitationUse) -> anyhow::Result<()> {
        self.0.run(
            "INSERT INTO invitation_code_uses (invitation_code_id, user_id, kind, used_at) VALUES (?, ?, ?, ?)",
            params![id, user_id, kind.name(), self.0.now_iso()],
        )?;
        Ok(())
    }
}
