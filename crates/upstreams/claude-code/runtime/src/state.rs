//! What Floway keeps of a Claude Code account: its tokens, whether they still
//! work, and the quota it was last told of. Port of
//! `upstreams/claude-code/shared/src/state.ts`.
//!
//! There are two kinds of credentials. Those of OAuth are a token of short life
//! and a refresh token, of which every refresh makes a new one. A setup token
//! lasts a year, only allows inference and cannot be refreshed: once it ended,
//! the operator has to import another.

use serde_json::{Map, Value, json};

use crate::quota::assert_quota_snapshot;
use crate::validation::{Checked, closed_object, finite, is_null, plain_object, refuse, shown, sole_account, text};

const LABEL: &str = "ClaudeCodeUpstreamState";

#[derive(Debug, Clone, PartialEq)]
pub struct AccessToken {
    pub token: String,
    pub expires_at: f64,
    pub refreshed_at: String,
}

impl AccessToken {
    pub fn to_value(&self) -> Value {
        json!({
            "token": self.token,
            "expiresAt": floway_json::js_number(self.expires_at),
            "refreshedAt": self.refreshed_at,
        })
    }
}

/// `ClaudeCodeAccountCredential`, checked. Its fields stay as they are stored,
/// so writing it back changes only what is meant to.
#[derive(Debug, Clone, PartialEq)]
pub struct Account(pub Map<String, Value>);

impl Account {
    /// `readClaudeCodeUpstreamState`, whose pool has one account.
    pub fn read(state: &Value) -> Checked<Self> {
        let account = sole_account(state, LABEL)?;
        assert_account(account, &format!("{LABEL}.accounts[0]"))?;
        Ok(Self(account.as_object().cloned().unwrap_or_default()))
    }

    /// The state with this account.
    pub fn into_state(self) -> Value {
        json!({ "accounts": [self.0] })
    }

    fn text(&self, key: &str) -> &str {
        text(&self.0, key).unwrap_or_default()
    }

    pub fn uuid(&self) -> &str {
        self.text("accountUuid")
    }

    pub fn is_active(&self) -> bool {
        self.health() == "active"
    }

    /// `active`, `session_terminated` or `refresh_failed`.
    pub fn health(&self) -> &str {
        self.text("state")
    }

    /// Why the account is not active.
    pub fn message(&self) -> &str {
        self.text("stateMessage")
    }

    pub fn is_oauth(&self) -> bool {
        self.text("tokenKind") == "oauth"
    }

    pub fn refresh_token(&self) -> Option<&str> {
        text(&self.0, "refreshToken")
    }

    pub fn access_token(&self) -> Option<AccessToken> {
        let token = self.0.get("accessToken")?.as_object()?;
        Some(AccessToken {
            token: text(token, "token")?.to_owned(),
            expires_at: finite(token, "expiresAt")?,
            refreshed_at: text(token, "refreshedAt")?.to_owned(),
        })
    }

    pub fn quota_snapshot(&self) -> Option<&Map<String, Value>> {
        self.0.get("quotaSnapshot")?.as_object()
    }

    pub fn usage_observed_at(&self) -> Option<f64> {
        finite(self.0.get("usageProbeSnapshot")?.as_object()?, "fetchedAt")
    }

    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.0.insert(key.to_owned(), value.into());
    }

    /// An account that only a new import makes work again.
    pub fn end(&mut self, message: &str, at: &str) {
        self.set("state", "refresh_failed");
        self.set("stateMessage", message);
        self.set("stateUpdatedAt", at);
        self.set("accessToken", Value::Null);
    }
}

fn assert_access_token(value: Option<&Value>, path: &str) -> Checked<()> {
    let token = closed_object(value, path, &["token", "expiresAt", "refreshedAt"])?;
    if text(token, "token").is_none() {
        return refuse(&format!("{path}.token"), "must be a non-empty string");
    }
    if finite(token, "expiresAt").is_none() {
        return refuse(&format!("{path}.expiresAt"), "must be a finite number");
    }
    if text(token, "refreshedAt").is_none() {
        return refuse(&format!("{path}.refreshedAt"), "must be a non-empty string");
    }
    Ok(())
}

fn assert_quota(value: Option<&Value>, path: &str) -> Checked<()> {
    let entry = closed_object(value, path, &["fetchedAt", "modelId", "data"])?;
    if finite(entry, "fetchedAt").is_none() {
        return refuse(&format!("{path}.fetchedAt"), "must be a finite number");
    }
    if entry.contains_key("modelId") && text(entry, "modelId").is_none() {
        return refuse(&format!("{path}.modelId"), "must be a non-empty string");
    }
    assert_quota_snapshot(entry.get("data"), &format!("{path}.data"))
}

/// The usage stays as Anthropic told it, which adds fields as it likes.
fn assert_usage(value: Option<&Value>, path: &str) -> Checked<()> {
    let entry = closed_object(value, path, &["fetchedAt", "data"])?;
    if finite(entry, "fetchedAt").is_none() {
        return refuse(&format!("{path}.fetchedAt"), "must be a finite number");
    }
    plain_object(entry.get("data"), &format!("{path}.data"))?;
    Ok(())
}

/// Of a part of an account, which may be missing, by where it is.
type Check = fn(Option<&Value>, &str) -> Checked<()>;

fn assert_account(value: &Value, path: &str) -> Checked<()> {
    let keys = [
        "accountUuid",
        "tokenKind",
        "refreshToken",
        "state",
        "stateMessage",
        "stateUpdatedAt",
        "accessToken",
        "quotaSnapshot",
        "usageProbeSnapshot",
    ];
    let account = closed_object(Some(value), path, &keys)?;
    let field = |key: &str| format!("{path}.{key}");
    if text(account, "accountUuid").is_none() {
        return refuse(&field("accountUuid"), "must be a non-empty string");
    }
    match text(account, "tokenKind") {
        Some("setup-token") if !is_null(account, "refreshToken") => {
            return refuse(&field("refreshToken"), "must be null for setup-token");
        }
        Some("oauth") if text(account, "refreshToken").is_none() => {
            return refuse(&field("refreshToken"), "must be a non-empty string for oauth");
        }
        Some("oauth" | "setup-token") => {}
        _ => {
            let got = shown(account.get("tokenKind"));
            return refuse(
                &field("tokenKind"),
                &format!("must be one of 'oauth' | 'setup-token', got {got}"),
            );
        }
    }
    match text(account, "state") {
        Some("active") if account.contains_key("stateMessage") => {
            return refuse(&field("stateMessage"), "must be absent on active state");
        }
        Some("session_terminated" | "refresh_failed") if text(account, "stateMessage").is_none() => {
            return refuse(&field("stateMessage"), "must be a non-empty string on terminal state");
        }
        Some("active" | "session_terminated" | "refresh_failed") => {}
        _ => {
            let got = shown(account.get("state"));
            return refuse(
                &field("state"),
                &format!("must be one of 'active' | 'session_terminated' | 'refresh_failed', got {got}"),
            );
        }
    }
    if text(account, "stateUpdatedAt").is_none() {
        return refuse(&field("stateUpdatedAt"), "must be a non-empty ISO string");
    }
    let checks: [(&str, Check); 3] = [
        ("accessToken", assert_access_token),
        ("quotaSnapshot", assert_quota),
        ("usageProbeSnapshot", assert_usage),
    ];
    for (key, check) in checks {
        if !is_null(account, key) {
            check(account.get(key), &field(key))?;
        }
    }
    Ok(())
}
