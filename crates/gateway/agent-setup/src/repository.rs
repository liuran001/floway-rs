//! The Agent Setup persistence contract. Port of
//! `gateway/agent-setup/shared/src/repository.ts`. Times are Unix
//! milliseconds.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSetupRecord {
    /// The lease token, embedded in the public setup-script URL and unique
    /// across users. A user may own many concurrent records.
    pub token: String,
    pub user_id: i64,
    pub configuration_json: String,
    /// Optimistic-concurrency counter: 1 when inserted, bumped by each
    /// configuration write, never by a lease renewal.
    pub configuration_revision: i64,
    pub expires_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Outcome of a conditional write against one token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum AgentSetupMutation {
    Ok {
        record: AgentSetupRecord,
    },
    /// No record with that (userId, token) exists. Terminal for the page.
    Missing,
    /// The record exists but the edit was against a stale revision.
    RevisionConflict {
        record: AgentSetupRecord,
    },
}

/// Renewal only extends expiry, so it never conflicts on a revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum AgentSetupRenewal {
    Ok { record: AgentSetupRecord },
    Missing,
}

/// `insertForUser` found the generated token already taken.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Agent Setup token collided with an existing lease")]
pub struct AgentSetupTokenCollisionError;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSetupInsert {
    pub user_id: i64,
    pub token: String,
    pub configuration_json: String,
    pub now: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSetupConfigurationUpdate {
    pub user_id: i64,
    pub token: String,
    pub expected_revision: i64,
    pub configuration_json: String,
    pub now: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSetupLeaseRenewal {
    pub user_id: i64,
    pub token: String,
    pub expires_at: i64,
}
