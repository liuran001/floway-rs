//! Claude Code upstream configuration validation. Port of
//! `upstreams/claude-code/runtime/src/config.ts`.

use floway_upstream_shared::ValidationError;
use floway_upstream_shared::record::UpstreamRecord;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::KIND;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubscriptionType {
    Pro,
    Max,
    Team,
    Enterprise,
}

impl SubscriptionType {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "pro" => Some(Self::Pro),
            "max" => Some(Self::Max),
            "team" => Some(Self::Team),
            "enterprise" => Some(Self::Enterprise),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pro => "pro",
            Self::Max => "max",
            Self::Team => "team",
            Self::Enterprise => "enterprise",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeCodeAccountIdentity {
    pub email: Option<String>,
    pub account_uuid: String,
    pub organization_uuid: Option<String>,
    pub subscription_type: Option<SubscriptionType>,
    pub rate_limit_tier: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeCodeUpstreamConfig {
    pub accounts: [ClaudeCodeAccountIdentity; 1],
}

type Checked<T> = Result<T, ValidationError>;

fn assert_account_identity(value: &Value, where_label: &str) -> Checked<ClaudeCodeAccountIdentity> {
    const ALLOWED: &[&str] = &[
        "email",
        "accountUuid",
        "organizationUuid",
        "subscriptionType",
        "rateLimitTier",
    ];
    let Some(obj) = value.as_object() else {
        return Err(ValidationError(format!("{where_label} must be a plain object")));
    };
    for key in obj.keys() {
        if !ALLOWED.contains(&key.as_str()) {
            return Err(ValidationError(format!("{where_label} has unexpected key '{key}'")));
        }
    }
    let email = match obj.get("email") {
        Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => {
            return Err(ValidationError(format!(
                "{where_label}.email must be null or a non-empty string"
            )));
        }
    };
    let account_uuid = match obj.get("accountUuid") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => {
            return Err(ValidationError(format!(
                "{where_label}.accountUuid must be a non-empty string"
            )));
        }
    };
    let organization_uuid = match obj.get("organizationUuid") {
        Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => {
            return Err(ValidationError(format!(
                "{where_label}.organizationUuid must be null or a non-empty string"
            )));
        }
    };
    let subscription_type = match obj.get("subscriptionType") {
        Some(Value::Null) => None,
        Some(Value::String(s)) => match SubscriptionType::from_name(s) {
            Some(kind) => Some(kind),
            None => {
                return Err(ValidationError(format!(
                    "{where_label}.subscriptionType must be null or one of 'pro' | 'max' | 'team' | 'enterprise', got {s}"
                )));
            }
        },
        other => {
            return Err(ValidationError(format!(
                "{where_label}.subscriptionType must be null or one of 'pro' | 'max' | 'team' | 'enterprise', got {}",
                other.map_or_else(|| "undefined".to_owned(), Value::to_string)
            )));
        }
    };
    let rate_limit_tier = match obj.get("rateLimitTier") {
        Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        _ => {
            return Err(ValidationError(format!(
                "{where_label}.rateLimitTier must be null or a non-empty string"
            )));
        }
    };
    Ok(ClaudeCodeAccountIdentity {
        email,
        account_uuid,
        organization_uuid,
        subscription_type,
        rate_limit_tier,
    })
}

pub fn assert_claude_code_upstream_config(value: &Value) -> Checked<ClaudeCodeUpstreamConfig> {
    let Some(obj) = value.as_object() else {
        return Err(ValidationError(
            "ClaudeCodeUpstreamConfig must be a plain object".to_owned(),
        ));
    };
    for key in obj.keys() {
        if key != "accounts" {
            return Err(ValidationError(format!(
                "ClaudeCodeUpstreamConfig has unexpected key '{key}'"
            )));
        }
    }
    let Some(accounts) = obj.get("accounts").and_then(Value::as_array) else {
        return Err(ValidationError(
            "ClaudeCodeUpstreamConfig.accounts must be an array".to_owned(),
        ));
    };
    if accounts.len() != 1 {
        return Err(ValidationError(format!(
            "ClaudeCodeUpstreamConfig.accounts must hold exactly one account (got {})",
            accounts.len()
        )));
    }
    let account = assert_account_identity(&accounts[0], "ClaudeCodeUpstreamConfig.accounts[0]")?;
    Ok(ClaudeCodeUpstreamConfig { accounts: [account] })
}

/// `assertClaudeCodeUpstreamRecord`.
pub fn assert_claude_code_upstream_record(record: &UpstreamRecord) -> Checked<ClaudeCodeUpstreamConfig> {
    if record.kind != KIND {
        return Err(ValidationError(format!(
            "Expected upstream kind 'claude-code', got '{}'",
            record.kind
        )));
    }
    assert_claude_code_upstream_config(&record.config)
}
