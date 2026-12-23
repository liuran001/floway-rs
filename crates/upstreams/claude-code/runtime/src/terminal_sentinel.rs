//! Credential-class terminal sentinels on the data-plane response body. Port of
//! `upstreams/claude-code/runtime/src/terminal-sentinel.ts`.
//! <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/ratelimit_service.go#L208-L214>

use floway_json::string::truncated;
use serde_json::Value;

const ORG_DISABLED_400_SENTINEL: &str = "organization has been disabled";
const ORG_BANNED_403_SENTINEL: &str = "oauth authentication is currently not allowed";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeCodeTerminalSentinel {
    pub reason: &'static str,
    pub message: String,
}

/// `detectClaudeCodeTerminalSentinel`.
pub fn detect_terminal_sentinel(status: u16, body_text: &str) -> Option<ClaudeCodeTerminalSentinel> {
    if status != 400 && status != 403 {
        return None;
    }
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
    let error_type = error.get("type")?.as_str()?;
    let message = error.get("message")?.as_str()?;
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
    None
}
