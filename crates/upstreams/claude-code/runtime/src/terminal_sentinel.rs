//! Credential-class terminal sentinels and request-scoped entitlement error
//! classifiers on the data-plane response body. Port of
//! `upstreams/claude-code/runtime/src/terminal-sentinel.ts`, extended with
//! sub2api / CLIProxyAPI rules.
//! <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/ratelimit_service.go#L208-L214>

use floway_json::string::truncated;
use serde_json::Value;

const ORG_DISABLED_400_SENTINEL: &str = "organization has been disabled";
const ORG_BANNED_403_SENTINEL: &str = "oauth authentication is currently not allowed";
const CREDIT_BALANCE_400_SENTINEL: &str = "credit balance is too low";
const IDENTITY_VERIFICATION_SENTINELS: &[&str] = &["identity verification", "verify your identity"];
const ACCOUNT_SUSPENDED_SENTINELS: &[&str] = &["account has been suspended", "account is suspended"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeCodeTerminalSentinel {
    pub reason: &'static str,
    pub message: String,
}

fn parse_anthropic_error_fields(status: u16, body_text: &str) -> Option<(String, String)> {
    let parsed: Value = match serde_json::from_str(body_text) {
        Ok(value) => value,
        Err(_) => {
            let snippet = truncated(body_text, 256).unwrap_or_else(|| body_text.to_owned());
            tracing::warn!(
                status,
                body_snippet = %snippet,
                "claude_code_unparseable_error_body"
            );
            return None;
        }
    };
    let error = parsed.as_object()?.get("error")?.as_object()?;
    let error_type = error.get("type")?.as_str()?.to_owned();
    let message = error.get("message")?.as_str()?.to_owned();
    Some((error_type, message))
}

/// Returns true when an upstream 4xx/429 refusal is a request-scoped fast-mode
/// entitlement / extra-usage credit error that should NOT cool down or disable
/// an otherwise healthy subscription credential (matching CLIProxyAPI).
pub fn is_fast_mode_entitlement_error(status: u16, body_text: &str) -> bool {
    if !matches!(status, 400 | 402 | 403 | 429) {
        return false;
    }
    let lowered = body_text.to_ascii_lowercase();
    (lowered.contains("fast mode") || lowered.contains("fast-mode") || lowered.contains("service_tier"))
        && (lowered.contains("credit")
            || lowered.contains("entitle")
            || lowered.contains("not available")
            || lowered.contains("extra usage")
            || lowered.contains("not enabled"))
}

/// `detectClaudeCodeTerminalSentinel`.
pub fn detect_terminal_sentinel(status: u16, body_text: &str) -> Option<ClaudeCodeTerminalSentinel> {
    if status != 400 && status != 403 {
        return None;
    }
    if is_fast_mode_entitlement_error(status, body_text) {
        return None;
    }
    let (error_type, message) = parse_anthropic_error_fields(status, body_text)?;
    let lowered = message.to_ascii_lowercase();

    if status == 400 && error_type == "invalid_request_error" && lowered.contains(ORG_DISABLED_400_SENTINEL) {
        return Some(ClaudeCodeTerminalSentinel {
            reason: "org_disabled_400_sentinel",
            message: format!(
                "Organization disabled by Anthropic — re-import will not recover; contact support: {message}"
            ),
        });
    }
    if status == 403 && error_type == "permission_error" && lowered.contains(ORG_BANNED_403_SENTINEL) {
        return Some(ClaudeCodeTerminalSentinel {
            reason: "org_banned_403_sentinel",
            message: format!(
                "Organization banned from OAuth by Anthropic — re-import will not recover; contact support: {message}"
            ),
        });
    }
    if status == 400 && lowered.contains(CREDIT_BALANCE_400_SENTINEL) {
        return Some(ClaudeCodeTerminalSentinel {
            reason: "credit_balance_exhausted_400_sentinel",
            message: format!("Anthropic account credit balance exhausted: {message}"),
        });
    }
    if IDENTITY_VERIFICATION_SENTINELS.iter().any(|s| lowered.contains(s)) {
        return Some(ClaudeCodeTerminalSentinel {
            reason: "identity_verification_required_sentinel",
            message: format!("Anthropic account requires identity verification: {message}"),
        });
    }
    if ACCOUNT_SUSPENDED_SENTINELS.iter().any(|s| lowered.contains(s)) {
        return Some(ClaudeCodeTerminalSentinel {
            reason: "account_suspended_sentinel",
            message: format!("Anthropic account suspended: {message}"),
        });
    }
    None
}
