//! Pinned Claude Code mimicry header surface, per-account device profile,
//! dynamic `anthropic-beta` gating, and inbound allowlist. Port of
//! `upstreams/core/runtime/src/client-profiles/claude-code/headers.ts`.

use std::collections::HashSet;

use floway_http::HttpHeaders;
use floway_json::string::trim;
use floway_json::{Json, encode_hex};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// <https://github.com/decolua/9router/issues/4739>
pub const CLAUDE_CODE_BILLING_BETA: &str = "claude-code-20250219";

pub const TOKEN_COUNTING_BETA: &str = "token-counting-2024-11-01";
pub const CONTEXT_1M_BETA: &str = "context-1m-2025-08-07";
pub const FAST_MODE_BETA: &str = "fast-mode-2026-02-01";
pub const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
pub const EXTENDED_CACHE_TTL_BETA: &str = "extended-cache-ttl-2025-04-11";
pub const EFFORT_BETA: &str = "effort-2025-11-24";
/// Only an API key directly against api.anthropic.com requests this; never a
/// Claude Code subscription OAuth token, even when the caller names it.
/// <https://github.com/router-for-me/CLIProxyAPI/pull/9315>
pub const CYBER_VERIFICATION_BETA: &str = "cyber-verification-status-2026-10-26";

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
    "x-stainless-async",
];

/// First-party Anthropic/Claude Code betas accepted by `api.anthropic.com`.
const FIRST_PARTY_ALLOWED_BETAS: &[&str] = &[
    "oauth-2025-04-20",
    CLAUDE_CODE_BILLING_BETA,
    CONTEXT_1M_BETA,
    "interleaved-thinking-2025-05-14",
    "prompt-caching-scope-2026-01-05",
    EFFORT_BETA,
    "context-management-2025-06-27",
    EXTENDED_CACHE_TTL_BETA,
    "mid-conversation-system-2026-04-07",
    "fine-grained-tool-streaming-2025-05-14",
    TOKEN_COUNTING_BETA,
    FAST_MODE_BETA,
    THINKING_BINDING_BETA,
    "structured-outputs-2025-11-13",
    "advanced-tool-use-2025-11-20",
    "pdfs-2024-09-25",
    "files-api-2025-04-14",
    "mcp-client-2025-04-04",
    "mcp-client-2025-11-20",
    "code-execution-2025-05-22",
    "code-execution-2025-08-25",
    "web-fetch-2025-09-10",
    "computer-use-2025-01-24",
    "computer-use-2025-11-24",
    "redact-thinking-2026-02-12",
    "adaptive-thinking-2026-01-28",
    "compact-2026-01-12",
    "output-128k-2025-02-19",
    "token-efficient-tools-2025-02-19",
];

/// Whether a lowercased inbound header name is in
/// `CLAUDE_CODE_INBOUND_HEADER_ALLOWLIST`.
pub fn is_allowed_claude_code_inbound_header(lower_name: &str) -> bool {
    ALLOWED_PASSTHROUGH_HEADER_NAMES.contains(&lower_name) || ALLOWED_STAINLESS_HEADER_NAMES.contains(&lower_name)
}

/// Whether a beta flag is known to be accepted on first-party Anthropic OAuth
/// traffic.
pub fn is_allowed_first_party_beta(beta: &str) -> bool {
    FIRST_PARTY_ALLOWED_BETAS.contains(&beta)
}

/// Filters a comma-separated or slice beta list to first-party allowed betas,
/// preserving order and removing duplicates.
pub fn filter_first_party_betas<'a>(betas: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in betas {
        let token = trim(raw);
        if token.is_empty() || !is_allowed_first_party_beta(token) {
            continue;
        }
        if seen.insert(token.to_owned()) {
            out.push(token.to_owned());
        }
    }
    out
}

/// The bundled SDK version surfaces as `X-Stainless-Package-Version`.
/// <https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-2.1.333.tgz>
pub const STAINLESS_PACKAGE_VERSION: &str = "0.128.0";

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

/// Persistent per-account HTTP client fingerprint, ensuring each subscription
/// account presents a stable, realistic OS/Arch/Node/CLI combination rather
/// than sharing one global hardcoded tuple across all accounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeCodeDeviceProfile {
    pub cli_version: String,
    pub package_version: String,
    pub os: String,
    pub arch: String,
    pub runtime_version: String,
    pub device_id: String,
}

const DEVICE_PRESETS: &[(&str, &str, &str)] = &[
    ("MacOS", "arm64", "v24.11.1"),
    ("MacOS", "arm64", "v26.12.1"),
    ("Linux", "x64", "v24.11.1"),
    ("Linux", "arm64", "v26.12.1"),
];

impl ClaudeCodeDeviceProfile {
    /// Derives a deterministic, realistic device profile from an account seed
    /// (typically `upstream_id` or `account_uuid`).
    pub fn for_account(seed: &str) -> Self {
        let device_digest = Sha256::digest(format!("claude-code-device:{seed}").as_bytes());
        let preset_idx = usize::from(device_digest[0]) % DEVICE_PRESETS.len();
        let (os, arch, runtime_version) = DEVICE_PRESETS[preset_idx];
        Self {
            cli_version: CLAUDE_CLI_VERSION.to_owned(),
            package_version: STAINLESS_PACKAGE_VERSION.to_owned(),
            os: os.to_owned(),
            arch: arch.to_owned(),
            runtime_version: runtime_version.to_owned(),
            device_id: encode_hex(&device_digest),
        }
    }

    pub fn user_agent(&self) -> String {
        format!("claude-cli/{} (external, cli)", self.cli_version)
    }

    /// Updates the cached CLI / Stainless versions when a genuine newer Claude
    /// Code client is observed on this account.
    pub fn observe_client_headers(&mut self, headers: &HttpHeaders) {
        if let Some(ua) = headers.get("user-agent")
            && let Some(ver) = extract_cli_version(ua)
            && is_newer_semver(ver, &self.cli_version)
        {
            self.cli_version = ver.to_owned();
        }
        if let Some(pkg) = headers.get("x-stainless-package-version").filter(|v| !v.is_empty()) {
            self.package_version = pkg.to_owned();
        }
        if let Some(rt) = headers.get("x-stainless-runtime-version").filter(|v| !v.is_empty()) {
            self.runtime_version = rt.to_owned();
        }
    }
}

fn extract_cli_version(ua: &str) -> Option<&str> {
    let rest = ua.get(11..).filter(|_| {
        ua.get(..11)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("claude-cli/"))
    })?;
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let ver = &rest[..end];
    if ver.split('.').count() == 3 { Some(ver) } else { None }
}

fn parse_semver3(v: &str) -> Option<(u64, u64, u64)> {
    let mut parts = v.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn is_newer_semver(candidate: &str, current: &str) -> bool {
    match (parse_semver3(candidate), parse_semver3(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// `pickClaudeCodeHeaders`.
pub fn pick_claude_code_headers(model_id: &str) -> &'static [(&'static str, &'static str)] {
    if model_id.contains("haiku") {
        CLAUDE_CODE_HEADERS_HAIKU
    } else {
        CLAUDE_CODE_HEADERS_SONNET_OPUS
    }
}

/// Options for building Claude Code reshaped wire headers.
pub struct ClaudeCodeHeaderOptions<'a> {
    pub model_id: &'a str,
    pub anthropic_beta: &'a [String],
    pub strip_billing_attribution: bool,
    pub session_id: Option<&'a str>,
    pub device_profile: Option<&'a ClaudeCodeDeviceProfile>,
    pub count_tokens: bool,
    pub first_party_anthropic: bool,
    pub payload: Option<&'a Json>,
}

fn payload_has_fast_speed(payload: Option<&Json>) -> bool {
    payload.and_then(|p| p.get("speed")).and_then(Json::as_str) == Some("fast")
}

fn payload_has_adaptive_thinking(payload: Option<&Json>) -> bool {
    payload
        .and_then(|p| p.get("thinking"))
        .and_then(|t| t.get("type"))
        .and_then(Json::as_str)
        == Some("adaptive")
}

fn payload_has_1h_ttl(payload: Option<&Json>) -> bool {
    let is_1h = |node: Option<&Json>| node.and_then(|cc| cc.get("ttl")).and_then(Json::as_str) == Some("1h");
    let Some(obj) = payload.and_then(Json::as_object) else {
        return false;
    };
    if is_1h(obj.get("cache_control")) {
        return true;
    }
    for key in ["system", "tools"] {
        if let Some(items) = obj.get(key).and_then(Json::as_array)
            && items.iter().any(|item| is_1h(item.get("cache_control")))
        {
            return true;
        }
    }
    if let Some(messages) = obj.get("messages").and_then(Json::as_array) {
        for msg in messages {
            if let Some(blocks) = msg.get("content").and_then(Json::as_array)
                && blocks.iter().any(|b| is_1h(b.get("cache_control")))
            {
                return true;
            }
        }
    }
    false
}

/// Dynamic, model- and feature-gated `anthropic-beta` header assembly.
pub fn assemble_claude_code_betas(opts: &ClaudeCodeHeaderOptions<'_>) -> Vec<String> {
    let is_haiku = opts.model_id.contains("haiku");
    let caller_betas: Vec<&str> = opts
        .anthropic_beta
        .iter()
        .map(|s| trim(s.as_str()))
        .filter(|s| !s.is_empty())
        .collect();

    let mut seen = HashSet::<String>::new();
    let mut merged = Vec::<String>::new();
    let mut push = |token: &str| {
        if token.is_empty() {
            return;
        }
        if opts.strip_billing_attribution && token == CLAUDE_CODE_BILLING_BETA {
            return;
        }
        if opts.first_party_anthropic && !is_allowed_first_party_beta(token) {
            return;
        }
        if is_haiku && token == EFFORT_BETA {
            return;
        }
        if seen.insert(token.to_owned()) {
            merged.push(token.to_owned());
        }
    };

    // 1. Billing beta first (unless stripped).
    push(CLAUDE_CODE_BILLING_BETA);

    // 2. `context-1m` immediately follows `claude-code` when requested.
    if caller_betas.contains(&CONTEXT_1M_BETA) {
        push(CONTEXT_1M_BETA);
    }

    // 3. Model baseline betas.
    let baseline = if is_haiku {
        ANTHROPIC_BETA_HAIKU
    } else {
        ANTHROPIC_BETA_SONNET_OPUS
    };
    for token in baseline.split(',') {
        // Count-tokens omits extended-cache-ttl unless the body explicitly uses 1h TTL.
        if opts.count_tokens && token == EXTENDED_CACHE_TTL_BETA && !payload_has_1h_ttl(opts.payload) {
            continue;
        }
        push(token);
    }

    // 4. Feature-gated betas.
    if opts.count_tokens {
        push(TOKEN_COUNTING_BETA);
    }
    if payload_has_fast_speed(opts.payload) || caller_betas.contains(&FAST_MODE_BETA) {
        push(FAST_MODE_BETA);
    }
    if payload_has_adaptive_thinking(opts.payload) || caller_betas.contains(&THINKING_BINDING_BETA) {
        push(THINKING_BINDING_BETA);
    }

    // 5. Remaining caller betas (filtered on first-party Anthropic).
    for token in caller_betas {
        push(token);
    }

    merged
}

/// Builds full Claude Code reshaped headers with device-profile customization
/// and dynamic beta gating.
pub fn build_claude_code_headers_with_options(opts: &ClaudeCodeHeaderOptions<'_>) -> HttpHeaders {
    let mut headers = HttpHeaders::new();
    for &(name, value) in pick_claude_code_headers(opts.model_id) {
        // Native Claude Code omits X-Stainless-Timeout on count_tokens.
        if opts.count_tokens && name.eq_ignore_ascii_case("x-stainless-timeout") {
            continue;
        }
        if name.eq_ignore_ascii_case("anthropic-beta") {
            let merged = assemble_claude_code_betas(opts);
            if !merged.is_empty() {
                headers.append(name, merged.join(","));
            }
            continue;
        }
        if let Some(profile) = opts.device_profile {
            let overridden = match name {
                "User-Agent" => Some(profile.user_agent()),
                "X-Stainless-Package-Version" => Some(profile.package_version.clone()),
                "X-Stainless-OS" => Some(profile.os.clone()),
                "X-Stainless-Arch" => Some(profile.arch.clone()),
                "X-Stainless-Runtime-Version" => Some(profile.runtime_version.clone()),
                _ => None,
            };
            if let Some(val) = overridden {
                headers.append(name, val);
                continue;
            }
        }
        headers.append(name, value);
    }
    if let Some(session_id) = opts.session_id.filter(|value| !value.is_empty()) {
        headers.append("x-claude-code-session-id", session_id);
    }
    headers
}

/// Strips body fields whose authorizing beta flag is absent from `betas` so
/// Anthropic never rejects the request with a body/beta mismatch 400 (matching
/// sub2api's preventive beta sanitization).
pub fn sanitize_body_for_betas(payload: &mut Json, betas: &[String]) {
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    let has = |flag: &str| betas.iter().any(|b| b == flag);

    if !has("context-management-2025-06-27") {
        obj.shift_remove("context_management");
    }
    if !has(THINKING_BINDING_BETA)
        && let Some(thinking) = obj.get_mut("thinking").and_then(Json::as_object_mut)
    {
        thinking.shift_remove("block_binding");
    }
    if !has(EFFORT_BETA)
        && let Some(out_cfg) = obj.get_mut("output_config").and_then(Json::as_object_mut)
    {
        out_cfg.shift_remove("effort");
        if out_cfg.is_empty() {
            obj.shift_remove("output_config");
        }
    }
    if !has(FAST_MODE_BETA) && obj.get("speed").and_then(Json::as_str) == Some("fast") {
        obj.shift_remove("speed");
    }
}

/// `buildClaudeCodeReshapedHeaders` (compatibility wrapper).
pub fn build_claude_code_reshaped_headers(
    model_id: &str,
    anthropic_beta: &[String],
    strip_billing_attribution: bool,
    session_id: Option<&str>,
) -> HttpHeaders {
    build_claude_code_headers_with_options(&ClaudeCodeHeaderOptions {
        model_id,
        anthropic_beta,
        strip_billing_attribution,
        session_id,
        device_profile: None,
        count_tokens: false,
        first_party_anthropic: false,
        payload: None,
    })
}

#[cfg(test)]
mod tests {
    use floway_json::json;

    use super::*;

    #[test]
    fn device_profile_is_deterministic_and_updates_on_newer_cli() {
        let mut p1 = ClaudeCodeDeviceProfile::for_account("up-1");
        let p2 = ClaudeCodeDeviceProfile::for_account("up-1");
        assert_eq!(p1, p2);
        assert_eq!(p1.device_id.len(), 64);

        let mut h = HttpHeaders::new();
        h.set("user-agent", "claude-cli/2.2.0 (external, cli)");
        h.set("x-stainless-package-version", "0.130.0");
        p1.observe_client_headers(&h);
        assert_eq!(p1.cli_version, "2.2.0");
        assert_eq!(p1.package_version, "0.130.0");

        // Older version does not downgrade.
        let mut old = HttpHeaders::new();
        old.set("user-agent", "claude-cli/2.0.1 (external, cli)");
        p1.observe_client_headers(&old);
        assert_eq!(p1.cli_version, "2.2.0");
    }

    #[test]
    fn dynamic_betas_filter_first_party_and_gate_features() {
        let payload = json!({
            "speed": "fast",
            "thinking": json!({ "type": "adaptive" }),
        });
    fn subscription_oauth_drops_the_api_key_only_cyber_verification_beta() {
        let payload = json!({ "model": "claude-opus-5-6", "messages": json!([]) });
        let caller = vec![CYBER_VERIFICATION_BETA.to_owned()];
        for (first_party_anthropic, expected) in [(true, false), (false, true)] {
            let headers = build_claude_code_headers_with_options(&ClaudeCodeHeaderOptions {
                model_id: "claude-opus-5-6",
                anthropic_beta: &caller,
                strip_billing_attribution: false,
                session_id: None,
                device_profile: None,
                count_tokens: false,
                first_party_anthropic,
                payload: Some(&payload),
            });
            assert_eq!(
                beta_tokens(&headers).contains(&CYBER_VERIFICATION_BETA.to_owned()),
                expected,
                "first_party_anthropic={first_party_anthropic}"
            );
        }
    }

    #[test]
        let caller = vec![CONTEXT_1M_BETA.to_owned(), "unknown-third-party-beta-2099".to_owned()];
        let headers = build_claude_code_headers_with_options(&ClaudeCodeHeaderOptions {
            model_id: "claude-opus-4-6",
            anthropic_beta: &caller,
            strip_billing_attribution: false,
            session_id: Some("sess-1"),
            device_profile: None,
            count_tokens: true,
            first_party_anthropic: true,
            payload: Some(&payload),
        });
        assert!(!headers.has("x-stainless-timeout"));
        let beta = headers.get("anthropic-beta").unwrap();
        let tokens: Vec<&str> = beta.split(',').collect();
        assert_eq!(tokens[0], CLAUDE_CODE_BILLING_BETA);
        assert_eq!(tokens[1], CONTEXT_1M_BETA);
        assert!(tokens.contains(&TOKEN_COUNTING_BETA));
        assert!(tokens.contains(&FAST_MODE_BETA));
        assert!(tokens.contains(&THINKING_BINDING_BETA));
        assert!(!tokens.contains(&"unknown-third-party-beta-2099"));
        assert!(!tokens.contains(&EXTENDED_CACHE_TTL_BETA));
    }
}
