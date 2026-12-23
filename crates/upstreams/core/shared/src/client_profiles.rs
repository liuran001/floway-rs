//! Shared client-emulation wire profiles. Port of
//! `upstreams/core/shared/src/client-profiles.ts`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::options::UpstreamOptionOverrides;

/// The shared wire profile is opt-in for third-party relays that enforce
/// Claude Code's client shape.
/// <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/gateway_service.go#L421-L444>
pub const CLIENT_PROFILES: &[&str] = &["claude-code"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientProfile {
    #[serde(rename = "claude-code")]
    ClaudeCode,
}

impl ClientProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "claude-code" => Some(Self::ClaudeCode),
            _ => None,
        }
    }
}

pub fn is_client_profile(value: &str) -> bool {
    ClientProfile::from_name(value).is_some()
}

/// `CLAUDE_CODE_CLIENT_PROFILE_OPTIONS`.
pub fn claude_code_client_profile_options() -> UpstreamOptionOverrides {
    let mut map = Map::new();
    map.insert(
        "anthropicMessagesStripBillingAttribution".to_owned(),
        Value::Bool(false),
    );
    map.insert(
        "inlineSystem".to_owned(),
        Value::String("rewrite-disallowed".to_owned()),
    );
    UpstreamOptionOverrides(map)
}
