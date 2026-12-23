//! Pinned Claude Code mimicry header surface and inbound allowlist. Port of
//! `upstreams/core/runtime/src/client-profiles/claude-code/headers.ts`.

use std::collections::HashSet;

use floway_http::HttpHeaders;
use floway_json::string::trim;

/// <https://github.com/decolua/9router/issues/4739>
pub const CLAUDE_CODE_BILLING_BETA: &str = "claude-code-20250219";

/// Verified from `@anthropic-ai/claude-code-linux-x64@2.1.333`.
pub const CLAUDE_CLI_VERSION: &str = "2.1.333";

/// Curated inbound header allowlist forwarded when an incoming request already
/// matches genuine Claude Code traffic.
/// <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/gateway_service.go#L421-L444>
pub const ALLOWED_PASSTHROUGH_HEADER_NAMES: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-language",
    "anthropic-dangerous-direct-browser-access",
    "anthropic-version",
    "content-type",
    "sec-fetch-mode",
    "user-agent",
    "x-app",
    "x-claude-code-session-id",
    "x-client-request-id",
];

/// Matches `ALLOWED_STAINLESS_HEADER_RE`.
const ALLOWED_STAINLESS_HEADER_NAMES: &[&str] = &[
    "x-stainless-retry-count",
    "x-stainless-timeout",
    "x-stainless-lang",
    "x-stainless-package-version",
    "x-stainless-os",
    "x-stainless-arch",
    "x-stainless-runtime",
    "x-stainless-runtime-version",
    "x-stainless-helper-method",
];

/// Whether a lowercased inbound header name is in
/// `CLAUDE_CODE_INBOUND_HEADER_ALLOWLIST`.
pub fn is_allowed_claude_code_inbound_header(lower_name: &str) -> bool {
    ALLOWED_PASSTHROUGH_HEADER_NAMES.contains(&lower_name) || ALLOWED_STAINLESS_HEADER_NAMES.contains(&lower_name)
}

/// The bundled SDK version surfaces as `X-Stainless-Package-Version`.
/// <https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-2.1.333.tgz>
const STAINLESS_PACKAGE_VERSION: &str = "0.128.0";

/// Stable `X-Stainless-*` headers aligned with live `claude-cli/2.1.333`
/// traffic (`v26.12.1`).
/// <https://github.com/router-for-me/CLIProxyAPI/blob/main/config.example.yaml>
/// <https://github.com/router-for-me/CLIProxyAPI/pull/1750>
const ANTHROPIC_BETA_SONNET_OPUS: &str = "claude-code-20250219,interleaved-thinking-2025-05-14,prompt-caching-scope-2026-01-05,effort-2025-11-24,context-management-2025-06-27,extended-cache-ttl-2025-04-11,mid-conversation-system-2026-04-07";

const ANTHROPIC_BETA_HAIKU: &str = "claude-code-20250219,fine-grained-tool-streaming-2025-05-14";

pub const CLAUDE_CODE_HEADERS_SONNET_OPUS: &[(&str, &str)] = &[
    ("User-Agent", "claude-cli/2.1.333 (external, cli)"),
    ("x-app", "cli"),
    ("anthropic-dangerous-direct-browser-access", "true"),
    ("anthropic-version", "2023-06-01"),
    ("Accept", "application/json"),
    ("Content-Type", "application/json"),
    ("X-Stainless-Lang", "js"),
    ("X-Stainless-Package-Version", STAINLESS_PACKAGE_VERSION),
    ("X-Stainless-OS", "Linux"),
    ("X-Stainless-Arch", "arm64"),
    ("X-Stainless-Runtime", "node"),
    ("X-Stainless-Runtime-Version", "v26.12.1"),
    ("X-Stainless-Retry-Count", "0"),
    ("X-Stainless-Timeout", "600"),
    ("anthropic-beta", ANTHROPIC_BETA_SONNET_OPUS),
];

pub const CLAUDE_CODE_HEADERS_HAIKU: &[(&str, &str)] = &[
    ("User-Agent", "claude-cli/2.1.333 (external, cli)"),
    ("x-app", "cli"),
    ("anthropic-dangerous-direct-browser-access", "true"),
    ("anthropic-version", "2023-06-01"),
    ("Accept", "application/json"),
    ("Content-Type", "application/json"),
    ("X-Stainless-Lang", "js"),
    ("X-Stainless-Package-Version", STAINLESS_PACKAGE_VERSION),
    ("X-Stainless-OS", "Linux"),
    ("X-Stainless-Arch", "arm64"),
    ("X-Stainless-Runtime", "node"),
    ("X-Stainless-Runtime-Version", "v26.12.1"),
    ("X-Stainless-Retry-Count", "0"),
    ("X-Stainless-Timeout", "600"),
    ("anthropic-beta", ANTHROPIC_BETA_HAIKU),
];

/// `pickClaudeCodeHeaders`.
pub fn pick_claude_code_headers(model_id: &str) -> &'static [(&'static str, &'static str)] {
    if model_id.contains("haiku") {
        CLAUDE_CODE_HEADERS_HAIKU
    } else {
        CLAUDE_CODE_HEADERS_SONNET_OPUS
    }
}

/// `buildClaudeCodeReshapedHeaders`.
pub fn build_claude_code_reshaped_headers(
    model_id: &str,
    anthropic_beta: &[String],
    strip_billing_attribution: bool,
    session_id: Option<&str>,
) -> HttpHeaders {
    let mut headers = HttpHeaders::new();
    for &(name, value) in pick_claude_code_headers(model_id) {
        if name.eq_ignore_ascii_case("anthropic-beta") {
            let mut seen = HashSet::new();
            let mut merged = Vec::new();
            for token in value.split(',').chain(anthropic_beta.iter().map(String::as_str)) {
                let trimmed = trim(token);
                if trimmed.is_empty() {
                    continue;
                }
                if strip_billing_attribution && trimmed == CLAUDE_CODE_BILLING_BETA {
                    continue;
                }
                if seen.insert(trimmed) {
                    merged.push(trimmed);
                }
            }
            if !merged.is_empty() {
                headers.append(name, merged.join(","));
            }
            continue;
        }
        headers.append(name, value);
    }
    if let Some(session_id) = session_id.filter(|value| !value.is_empty()) {
        headers.append("x-claude-code-session-id", session_id);
    }
    headers
}
