//! Port of `upstreams/claude-code/runtime/src/config.ts`.

use floway_upstream_shared::record::UpstreamRecord;
use serde_json::Value;

use crate::KIND;
use crate::validation::{Checked, closed_object, is_null, refuse, shown, sole_account, text};

const LABEL: &str = "ClaudeCodeUpstreamConfig";

/// `assertClaudeCodeUpstreamConfig`: who the account is, as the profile told
/// when it was imported. What changes afterwards is in the state.
pub fn assert_config(config: &Value) -> Checked<()> {
    let account = sole_account(config, LABEL)?;
    let path = format!("{LABEL}.accounts[0]");
    let keys = [
        "email",
        "accountUuid",
        "organizationUuid",
        "subscriptionType",
        "rateLimitTier",
    ];
    let account = closed_object(Some(account), &path, &keys)?;
    let nullable = |key: &str| {
        if is_null(account, key) || text(account, key).is_some() {
            return Ok(());
        }
        refuse(&format!("{path}.{key}"), "must be null or a non-empty string")
    };
    // Tokens without the scope `user:profile` do not tell the email.
    nullable("email")?;
    if text(account, "accountUuid").is_none() {
        return refuse(&format!("{path}.accountUuid"), "must be a non-empty string");
    }
    nullable("organizationUuid")?;
    let is_plan = matches!(
        text(account, "subscriptionType"),
        Some("pro" | "max" | "team" | "enterprise")
    );
    if !is_null(account, "subscriptionType") && !is_plan {
        let got = shown(account.get("subscriptionType"));
        return refuse(
            &format!("{path}.subscriptionType"),
            &format!("must be null or one of 'pro' | 'max' | 'team' | 'enterprise', got {got}"),
        );
    }
    nullable("rateLimitTier")
}

/// `assertClaudeCodeUpstreamRecord`.
pub fn assert_record(record: &UpstreamRecord) -> Checked<()> {
    if record.kind != KIND {
        return refuse(
            "Expected upstream kind 'claude-code',",
            &format!("got '{}'", record.kind),
        );
    }
    assert_config(&record.config)
}
