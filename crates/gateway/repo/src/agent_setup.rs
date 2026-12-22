//! Agent Setup leases. Port of `SqlAgentSetupRepo` in `gateway/repo/src/sql.ts`.

use floway_gateway_agent_setup::{
    AgentSetupConfigurationUpdate, AgentSetupInsert, AgentSetupLeaseRenewal, AgentSetupMutation, AgentSetupRecord,
    AgentSetupRenewal, AgentSetupTokenCollisionError,
};
use rusqlite::params;

use crate::ctx::Ctx;
use crate::row::Row;

const AGENT_SETUP_COLUMNS: &str =
    "token, user_id, configuration_json, configuration_revision, expires_at, created_at, updated_at";
const AGENT_SETUP_LATEST_ORDER: &str = "updated_at DESC, created_at DESC, token DESC";

fn to_record(row: &Row<'_>) -> rusqlite::Result<AgentSetupRecord> {
    Ok(AgentSetupRecord {
        token: row.get("token")?,
        user_id: row.get("user_id")?,
        configuration_json: row.get("configuration_json")?,
        configuration_revision: row.get("configuration_revision")?,
        expires_at: row.get("expires_at")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

/// The token primary key's uniqueness message; matching it lets the route
/// retry with a fresh token while any unrelated failure propagates.
fn is_token_collision(error: &anyhow::Error) -> bool {
    error
        .to_string()
        .to_ascii_lowercase()
        .contains("unique constraint failed: agent_setup.token")
}

pub struct AgentSetups<'c>(pub(crate) Ctx<'c>);

impl AgentSetups<'_> {
    pub fn find_by_token(&self, token: &str) -> anyhow::Result<Option<AgentSetupRecord>> {
        self.0.first(
            &format!("SELECT {AGENT_SETUP_COLUMNS} FROM agent_setup WHERE token = ?"),
            [token],
            to_record,
        )
    }

    pub fn latest_by_user_id(&self, user_id: i64) -> anyhow::Result<Option<AgentSetupRecord>> {
        self.0.first(
            &format!(
                "SELECT {AGENT_SETUP_COLUMNS} FROM agent_setup WHERE user_id = ? ORDER BY {AGENT_SETUP_LATEST_ORDER} LIMIT 1"
            ),
            [user_id],
            to_record,
        )
    }

    /// Fails with [`AgentSetupTokenCollisionError`] when the token exists.
    pub fn insert_for_user(&self, input: &AgentSetupInsert) -> anyhow::Result<AgentSetupRecord> {
        let inserted = self
            .0
            .first(
                &format!(
                    "INSERT INTO agent_setup ({AGENT_SETUP_COLUMNS})
           VALUES (?, ?, ?, 1, ?, ?, ?)
           RETURNING {AGENT_SETUP_COLUMNS}"
                ),
                params![
                    input.token,
                    input.user_id,
                    input.configuration_json,
                    input.expires_at,
                    input.now,
                    input.now
                ],
                to_record,
            )
            .and_then(|row| row.ok_or_else(|| anyhow::anyhow!("insertForUser: insert returned no rows")));
        match inserted {
            Err(error) if is_token_collision(&error) => Err(AgentSetupTokenCollisionError.into()),
            other => other,
        }
    }

    /// One compare-and-swap statement on (user, token, revision); a miss reads
    /// the live row to tell a missing lease from a stale revision.
    pub fn update_configuration(&self, input: &AgentSetupConfigurationUpdate) -> anyhow::Result<AgentSetupMutation> {
        let row = self.0.first(
            &format!(
                "UPDATE agent_setup SET
           configuration_json = ?,
           configuration_revision = configuration_revision + 1,
           expires_at = ?,
           updated_at = ?
         WHERE user_id = ? AND token = ? AND configuration_revision = ?
         RETURNING {AGENT_SETUP_COLUMNS}"
            ),
            params![
                input.configuration_json,
                input.expires_at,
                input.now,
                input.user_id,
                input.token,
                input.expected_revision
            ],
            to_record,
        )?;
        if let Some(record) = row {
            return Ok(AgentSetupMutation::Ok { record });
        }
        match self.find_by_token(&input.token)? {
            Some(record) if record.user_id == input.user_id => Ok(AgentSetupMutation::RevisionConflict { record }),
            _ => Ok(AgentSetupMutation::Missing),
        }
    }

    /// Extends only the expiry: a heartbeat never reorders the restore
    /// selection nor collides with an edit.
    pub fn renew_lease(&self, input: &AgentSetupLeaseRenewal) -> anyhow::Result<AgentSetupRenewal> {
        let row = self.0.first(
            &format!(
                "UPDATE agent_setup SET expires_at = ?
         WHERE user_id = ? AND token = ?
         RETURNING {AGENT_SETUP_COLUMNS}"
            ),
            params![input.expires_at, input.user_id, input.token],
            to_record,
        )?;
        Ok(match row {
            Some(record) => AgentSetupRenewal::Ok { record },
            None => AgentSetupRenewal::Missing,
        })
    }
}
