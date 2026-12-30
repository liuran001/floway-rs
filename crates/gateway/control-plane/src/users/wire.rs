//! Port of `gateway/control-plane/src/users/wire.ts`.

use floway_gateway_contracts::preferences::UserPreferences;
use floway_gateway_repo::users::User;
use serde::Serialize;

use crate::delegation::SponsorWire;

/// The surfaces of the dashboard that an account may open.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCapabilities {
    pub can_view_permissions: bool,
    pub can_view_upstreams: bool,
    /// Whether it may invite others or has accounts below it. Left out where it
    /// is not so, as the TypeScript server does not know it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub can_manage_team: bool,
}

/// What an account learns about itself.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionWire {
    id: i64,
    username: String,
    is_admin: bool,
    preferences: UserPreferences,
    #[serde(flatten)]
    capabilities: SessionCapabilities,
}

impl SessionWire {
    pub fn new(user: &User, preferences: UserPreferences, capabilities: SessionCapabilities) -> Self {
        Self {
            id: user.id,
            username: user.username.clone(),
            is_admin: user.is_admin,
            preferences,
            capabilities,
        }
    }
}

/// An account as others see it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryWire {
    pub id: i64,
    username: String,
    is_admin: bool,
    enabled: bool,
    preferences: UserPreferences,
    created_at: String,
}

impl DirectoryWire {
    pub fn new(user: User, mut preferences: UserPreferences) -> Self {
        // Whose row on the leaderboard is whose is not for others to read.
        preferences.leaderboard = None;
        Self {
            id: user.id,
            username: user.username,
            is_admin: user.is_admin,
            enabled: user.enabled != Some(false),
            preferences,
            created_at: user.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminWire {
    #[serde(flatten)]
    pub user: DirectoryWire,
    pub group_ids: Vec<i64>,
    /// The account that it is under, if it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sponsor: Option<SponsorWire>,
}
