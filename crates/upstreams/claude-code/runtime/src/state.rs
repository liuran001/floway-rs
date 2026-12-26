//! Gateway-managed Claude Code credential state and upstream metrics. Port of
//! `upstreams/claude-code/shared/src/state.ts` and `upstream-metrics.ts`.

use floway_json::{js_number_string, read_finite};
use floway_pricing::{decimal_string_to_number, multiply_decimal_strings};
use floway_upstream_runtime::client_profiles::claude_code::ClaudeCodeDeviceProfile;
use floway_upstream_runtime::services::UpstreamMetricObservation;
use floway_upstream_shared::ValidationError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::quota::{ClaudeCodeQuotaSnapshot, assert_claude_code_quota_snapshot};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeCodeAccessTokenEntry {
    pub token: String,
    pub expires_at: f64,
    pub refreshed_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeCodeQuotaSnapshotEntry {
    pub fetched_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    pub data: ClaudeCodeQuotaSnapshot,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeCodeUsageProbeSnapshotEntry {
    pub fetched_at: f64,
    pub data: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TokenKind {
    #[serde(rename = "oauth")]
    OAuth,
    #[serde(rename = "setup-token")]
    SetupToken,
}

impl TokenKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OAuth => "oauth",
            Self::SetupToken => "setup-token",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountHealth {
    #[serde(rename = "active")]
    Active,
    #[serde(rename = "session_terminated")]
    SessionTerminated,
    #[serde(rename = "refresh_failed")]
    RefreshFailed,
}

impl AccountHealth {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::SessionTerminated => "session_terminated",
            Self::RefreshFailed => "refresh_failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeCodeAccountCredential {
    pub account_uuid: String,
    pub token_kind: TokenKind,
    pub refresh_token: Option<String>,
    pub state: AccountHealth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_message: Option<String>,
    pub state_updated_at: String,
    pub access_token: Option<ClaudeCodeAccessTokenEntry>,
    pub quota_snapshot: Option<ClaudeCodeQuotaSnapshotEntry>,
    pub usage_probe_snapshot: Option<ClaudeCodeUsageProbeSnapshotEntry>,
    /// Optional per-account persisted HTTP/device fingerprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_fingerprint: Option<ClaudeCodeDeviceProfile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClaudeCodeUpstreamState {
    pub accounts: [ClaudeCodeAccountCredential; 1],
}

impl ClaudeCodeUpstreamState {
    pub fn sole(&self) -> &ClaudeCodeAccountCredential {
        &self.accounts[0]
    }

    pub fn sole_mut(&mut self) -> &mut ClaudeCodeAccountCredential {
        &mut self.accounts[0]
    }

    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("ClaudeCodeUpstreamState serializes")
    }
}

fn assert_only_keys(obj: &Map<String, Value>, allowed: &[&str], where_label: &str) -> Result<(), ValidationError> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ValidationError(format!("{where_label} has unexpected key '{key}'")));
        }
    }
    Ok(())
}

const ACCESS_TOKEN_KEYS: &[&str] = &["token", "expiresAt", "refreshedAt"];
const QUOTA_SNAPSHOT_KEYS: &[&str] = &["fetchedAt", "modelId", "data"];
const USAGE_PROBE_SNAPSHOT_KEYS: &[&str] = &["fetchedAt", "data"];
const CREDENTIAL_KEYS: &[&str] = &[
    "accountUuid",
    "tokenKind",
    "refreshToken",
    "state",
    "stateMessage",
    "stateUpdatedAt",
    "accessToken",
    "quotaSnapshot",
    "usageProbeSnapshot",
    "deviceFingerprint",
];
const STATE_KEYS: &[&str] = &["accounts"];

fn assert_access_token_entry(value: &Value, where_label: &str) -> Result<ClaudeCodeAccessTokenEntry, ValidationError> {
    let Some(obj) = value.as_object() else {
        return Err(ValidationError(format!("{where_label} must be a plain object")));
    };
    assert_only_keys(obj, ACCESS_TOKEN_KEYS, where_label)?;
    let token = match obj.get("token") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => {
            return Err(ValidationError(format!(
                "{where_label}.token must be a non-empty string"
            )));
        }
    };
    let Some(expires_at) = obj.get("expiresAt").and_then(read_finite) else {
        return Err(ValidationError(format!(
            "{where_label}.expiresAt must be a finite number"
        )));
    };
    let refreshed_at = match obj.get("refreshedAt") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => {
            return Err(ValidationError(format!(
                "{where_label}.refreshedAt must be a non-empty string"
            )));
        }
    };
    Ok(ClaudeCodeAccessTokenEntry {
        token,
        expires_at,
        refreshed_at,
    })
}

fn assert_quota_snapshot_entry(
    value: &Value,
    where_label: &str,
) -> Result<ClaudeCodeQuotaSnapshotEntry, ValidationError> {
    let Some(obj) = value.as_object() else {
        return Err(ValidationError(format!("{where_label} must be a plain object")));
    };
    assert_only_keys(obj, QUOTA_SNAPSHOT_KEYS, where_label)?;
    let Some(fetched_at) = obj.get("fetchedAt").and_then(read_finite) else {
        return Err(ValidationError(format!(
            "{where_label}.fetchedAt must be a finite number"
        )));
    };
    let model_id = match obj.get("modelId") {
        None => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(_) => {
            return Err(ValidationError(format!(
                "{where_label}.modelId must be a non-empty string"
            )));
        }
    };
    let data = match obj.get("data") {
        Some(data) => assert_claude_code_quota_snapshot(data, &format!("{where_label}.data"))?,
        None => return Err(ValidationError(format!("{where_label}.data must be a plain object"))),
    };
    Ok(ClaudeCodeQuotaSnapshotEntry {
        fetched_at,
        model_id,
        data,
    })
}

fn assert_usage_probe_snapshot_entry(
    value: &Value,
    where_label: &str,
) -> Result<ClaudeCodeUsageProbeSnapshotEntry, ValidationError> {
    let Some(obj) = value.as_object() else {
        return Err(ValidationError(format!("{where_label} must be a plain object")));
    };
    assert_only_keys(obj, USAGE_PROBE_SNAPSHOT_KEYS, where_label)?;
    let Some(fetched_at) = obj.get("fetchedAt").and_then(read_finite) else {
        return Err(ValidationError(format!(
            "{where_label}.fetchedAt must be a finite number"
        )));
    };
    let Some(data) = obj.get("data").and_then(Value::as_object) else {
        return Err(ValidationError(format!("{where_label}.data must be a plain object")));
    };
    Ok(ClaudeCodeUsageProbeSnapshotEntry {
        fetched_at,
        data: data.clone(),
    })
}

fn assert_account_credential(value: &Value, where_label: &str) -> Result<ClaudeCodeAccountCredential, ValidationError> {
    let Some(obj) = value.as_object() else {
        return Err(ValidationError(format!("{where_label} must be a plain object")));
    };
    assert_only_keys(obj, CREDENTIAL_KEYS, where_label)?;
    let account_uuid = match obj.get("accountUuid") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => {
            return Err(ValidationError(format!(
                "{where_label}.accountUuid must be a non-empty string"
            )));
        }
    };
    let token_kind = match obj.get("tokenKind").and_then(Value::as_str) {
        Some("oauth") => TokenKind::OAuth,
        Some("setup-token") => TokenKind::SetupToken,
        _ => {
            return Err(ValidationError(format!(
                "{where_label}.tokenKind must be one of 'oauth' | 'setup-token', got {}",
                obj.get("tokenKind")
                    .map_or_else(|| "undefined".to_owned(), Value::to_string)
            )));
        }
    };
    let refresh_token = match token_kind {
        TokenKind::SetupToken => match obj.get("refreshToken") {
            Some(Value::Null) => None,
            _ => {
                return Err(ValidationError(format!(
                    "{where_label}.refreshToken must be null for setup-token"
                )));
            }
        },
        TokenKind::OAuth => match obj.get("refreshToken") {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => {
                return Err(ValidationError(format!(
                    "{where_label}.refreshToken must be a non-empty string for oauth"
                )));
            }
        },
    };
    let state = match obj.get("state").and_then(Value::as_str) {
        Some("active") => AccountHealth::Active,
        Some("session_terminated") => AccountHealth::SessionTerminated,
        Some("refresh_failed") => AccountHealth::RefreshFailed,
        _ => {
            return Err(ValidationError(format!(
                "{where_label}.state must be one of 'active' | 'session_terminated' | 'refresh_failed', got {}",
                obj.get("state")
                    .map_or_else(|| "undefined".to_owned(), Value::to_string)
            )));
        }
    };
    let state_message = match state {
        AccountHealth::Active => {
            if obj.contains_key("stateMessage") {
                return Err(ValidationError(format!(
                    "{where_label}.stateMessage must be absent on active state"
                )));
            }
            None
        }
        AccountHealth::SessionTerminated | AccountHealth::RefreshFailed => match obj.get("stateMessage") {
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => {
                return Err(ValidationError(format!(
                    "{where_label}.stateMessage must be a non-empty string on terminal state"
                )));
            }
        },
    };
    let state_updated_at = match obj.get("stateUpdatedAt") {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => {
            return Err(ValidationError(format!(
                "{where_label}.stateUpdatedAt must be a non-empty ISO string"
            )));
        }
    };
    let access_token = match obj.get("accessToken") {
        Some(Value::Null) => None,
        Some(v) => Some(assert_access_token_entry(v, &format!("{where_label}.accessToken"))?),
        None => {
            return Err(ValidationError(format!(
                "{where_label}.accessToken must be a plain object"
            )));
        }
    };
    let quota_snapshot = match obj.get("quotaSnapshot") {
        Some(Value::Null) => None,
        Some(v) => Some(assert_quota_snapshot_entry(v, &format!("{where_label}.quotaSnapshot"))?),
        None => {
            return Err(ValidationError(format!(
                "{where_label}.quotaSnapshot must be a plain object"
            )));
        }
    };
    let usage_probe_snapshot = match obj.get("usageProbeSnapshot") {
        Some(Value::Null) => None,
        Some(v) => Some(assert_usage_probe_snapshot_entry(
            v,
            &format!("{where_label}.usageProbeSnapshot"),
        )?),
        None => {
            return Err(ValidationError(format!(
                "{where_label}.usageProbeSnapshot must be a plain object"
            )));
        }
    };

    let device_fingerprint = match obj.get("deviceFingerprint") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            serde_json::from_value::<ClaudeCodeDeviceProfile>(v.clone())
                .map_err(|err| ValidationError(format!("{where_label}.deviceFingerprint is invalid: {err}")))?,
        ),
    };

    Ok(ClaudeCodeAccountCredential {
        account_uuid,
        token_kind,
        refresh_token,
        state,
        state_message,
        state_updated_at,
        access_token,
        quota_snapshot,
        usage_probe_snapshot,
        device_fingerprint,
    })
}

/// `assertClaudeCodeUpstreamState` / `readClaudeCodeUpstreamState`.
pub fn read_claude_code_upstream_state(raw: &Value) -> Result<ClaudeCodeUpstreamState, ValidationError> {
    let Some(obj) = raw.as_object() else {
        return Err(ValidationError(
            "ClaudeCodeUpstreamState must be a plain object".to_owned(),
        ));
    };
    assert_only_keys(obj, STATE_KEYS, "ClaudeCodeUpstreamState")?;
    let Some(accounts) = obj.get("accounts").and_then(Value::as_array) else {
        return Err(ValidationError(
            "ClaudeCodeUpstreamState.accounts must be an array".to_owned(),
        ));
    };
    if accounts.len() != 1 {
        return Err(ValidationError(format!(
            "ClaudeCodeUpstreamState.accounts must hold exactly one account (got {})",
            accounts.len()
        )));
    }
    let account = assert_account_credential(&accounts[0], "ClaudeCodeUpstreamState.accounts[0]")?;
    Ok(ClaudeCodeUpstreamState { accounts: [account] })
}

/// `replaceSoleAccount`.
pub fn replace_sole_account(
    mut state: ClaudeCodeUpstreamState,
    patch: impl FnOnce(ClaudeCodeAccountCredential) -> ClaudeCodeAccountCredential,
) -> ClaudeCodeUpstreamState {
    let [account] = state.accounts;
    state.accounts = [patch(account)];
    state
}

/// Headers report fractions while OAuth usage reports percentages; both are
/// stored as percentages. Scaled in decimal so binary multiplication does not
/// turn `0.07` into `7.000000000000001`.
/// <https://registry.npmjs.org/@anthropic-ai/claude-code-darwin-arm64/-/claude-code-darwin-arm64-2.1.288.tgz>
fn fraction_to_percent(fraction: f64) -> Option<f64> {
    let text = js_number_string(fraction)?;
    let scaled = multiply_decimal_strings(&text, "100").ok()?;
    decimal_string_to_number(scaled.as_str()).ok()
}

/// `claudeCodeQuotaMetrics`.
pub fn claude_code_quota_metrics(snapshot: &ClaudeCodeQuotaSnapshot) -> Vec<UpstreamMetricObservation> {
    let mut metrics = Vec::new();
    let entries = [
        ("five_hour", snapshot.five_hour.as_ref().and_then(|w| w.utilization)),
        ("seven_day", snapshot.seven_day.as_ref().and_then(|w| w.utilization)),
        (
            "seven_day_oi",
            snapshot.seven_day_oi.as_ref().and_then(|w| w.utilization),
        ),
        ("extra_usage", snapshot.overage.as_ref().and_then(|w| w.utilization)),
    ];
    for (key, utilization) in entries {
        if let Some(fraction) = utilization
            && let Some(value) = fraction_to_percent(fraction)
        {
            metrics.push(UpstreamMetricObservation {
                name: "quota.utilization".to_owned(),
                labels: json!({ "quota": key }),
                value,
            });
        }
    }
    metrics
}

/// `claudeCodeProbeMetrics`.
pub fn claude_code_probe_metrics(body: &Map<String, Value>) -> Vec<UpstreamMetricObservation> {
    let mut metrics = Vec::new();
    for (key, value) in body {
        if let Some(utilization) = value
            .as_object()
            .and_then(|obj| obj.get("utilization"))
            .and_then(read_finite)
        {
            metrics.push(UpstreamMetricObservation {
                name: "quota.utilization".to_owned(),
                labels: json!({ "quota": key }),
                value: utilization,
            });
        }
    }
    metrics
}
