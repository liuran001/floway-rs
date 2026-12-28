//! Pinned Claude Code mimicry header surface, per-account device profile,
//! per-request `anthropic-beta` assembly, and inbound allowlist. Port of
//! `upstreams/core/runtime/src/client-profiles/claude-code/headers.ts`, brought
//! forward to the community-measured Claude Code 2.1.351 request shape.
//!
//! Sources (Floway captures no traffic itself; every value below is taken from
//! these public references):
//! - beta order and per-request gating: CLIProxyAPI `main`,
//!   `claudeCodeCLIBetasForEntrypointFromSummary`
//!   <https://raw.githubusercontent.com/router-for-me/CLIProxyAPI/main/internal/runtime/executor/claude_executor_request.go>
//! - default CLI/Stainless/runtime versions: CLIProxyAPI `main`,
//!   `helps/claude_device_profile.go` (`defaultClaudeFingerprintUserAgent`)
//!   <https://raw.githubusercontent.com/router-for-me/CLIProxyAPI/main/internal/runtime/executor/helps/claude_device_profile.go>
//! - 2.1.346 header lines and wire order: sub2api PR 9489
//!   <https://github.com/Wei-Shaw/sub2api/pull/9489>

use std::collections::HashSet;

use floway_http::HttpHeaders;
use floway_json::string::trim;
use floway_json::{Json, encode_hex};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::capabilities::{ModelClass, RequestSummary};
use super::continuity::{prompt_seed_text, sandy_plover_value};
use crate::uuid;

/// <https://github.com/decolua/9router/issues/4739>
pub const CLAUDE_CODE_BILLING_BETA: &str = "claude-code-20250219";

pub const OAUTH_BETA: &str = "oauth-2025-04-20";
pub const TOKEN_COUNTING_BETA: &str = "token-counting-2024-11-01";
pub const CONTEXT_1M_BETA: &str = "context-1m-2025-08-07";
pub const FAST_MODE_BETA: &str = "fast-mode-2026-02-01";
pub const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
pub const EXTENDED_CACHE_TTL_BETA: &str = "extended-cache-ttl-2025-04-11";
pub const EFFORT_BETA: &str = "effort-2025-11-24";
pub const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
pub const REDACT_THINKING_BETA: &str = "redact-thinking-2026-02-12";
pub const CONTEXT_MANAGEMENT_BETA: &str = "context-management-2025-06-27";
pub const PROMPT_CACHING_SCOPE_BETA: &str = "prompt-caching-scope-2026-01-05";
pub const MID_CONVERSATION_SYSTEM_BETA: &str = "mid-conversation-system-2026-04-07";
pub const PER_TURN_CONTROL_BETA: &str = "per-turn-control-2026-07-01";
pub const PER_TURN_TIMING_BETA: &str = "timing-2026-09-09";
pub const MID_CONVERSATION_TOOL_CHANGES_BETA: &str = "mid-conversation-tool-changes-2026-07-01";
pub const INLINE_TOOLS_BETA: &str = "inline-tools-2026-09-15";
pub const ADVISOR_TOOL_BETA: &str = "advisor-tool-2026-03-01";
pub const TOOL_PROVENANCE_BETA: &str = "tool-provenance-2026-10-26";
pub const THINKING_TOKEN_COUNT_BETA: &str = "thinking-token-count-2026-05-13";
pub const ADVANCED_TOOL_USE_BETA: &str = "advanced-tool-use-2025-11-20";
pub const MID_CONVERSATION_SYSTEM_CLEAR_AT_BETA: &str = "mid-conversation-system-clear-at-2026-08-21";
/// Only an API key directly against api.anthropic.com requests this; never a
/// Claude Code subscription OAuth token, even when the caller names it.
/// <https://github.com/router-for-me/CLIProxyAPI/pull/9315>
pub const CYBER_VERIFICATION_BETA: &str = "cyber-verification-status-2026-10-26";
pub const DANGEROUS_TOOL_USE_BETA: &str = "dangerous-tool-use-2026-09-03";
pub const SERVER_SIDE_FALLBACK_BETA: &str = "server-side-fallback-2026-06-01";
pub const FALLBACK_CREDIT_BETA: &str = "fallback-credit-2026-06-01";
pub const STRUCTURED_OUTPUTS_BETA: &str = "structured-outputs-2025-12-15";
pub const THINKING_DISPLAY_UPDATES_BETA: &str = "thinking-display-updates-2026-08-18";
pub const THINKING_RESUMPTION_BETA: &str = "thinking-resumption-2026-07-17";
pub const AFK_MODE_BETA: &str = "afk-mode-2026-01-31";
pub const PROMPT_CACHING_EVICT_BETA: &str = "prompt-caching-evict-2026-05-12";
pub const CACHE_DIAGNOSIS_BETA: &str = "cache-diagnosis-2026-04-07";
pub const MESSAGE_THREADS_BETA: &str = "message-threads-2026-08-12";

/// Default Claude Code CLI version presented by mimicry: the current official
/// release, also tracked by CLIProxyAPI PR 9315. Claude 5.6 models require
/// `>= 2.1.354` (issue 9257). A genuine newer client seen on an account raises
/// the stored version through [`ClaudeCodeDeviceProfile::observe_client_headers`].
/// <https://github.com/anthropics/claude-code/releases/tag/v2.1.358>
/// <https://github.com/router-for-me/CLIProxyAPI/pull/9315>
pub const CLAUDE_CLI_VERSION: &str = "2.1.358";

/// Curated inbound header allowlist forwarded when an incoming request already
/// matches genuine Claude Code traffic.
/// <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/gateway_service.go#L421-L444>
pub const ALLOWED_PASSTHROUGH_HEADER_NAMES: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-language",
    "content-type",
    "sec-fetch-mode",
    "user-agent",
    "x-app",
    "x-client-app",
    "x-client-request-id",
    "x-anthropic-additional-protection",
];

/// Header families a genuine Claude Code client adds as it gains features
/// (`x-claude-code-prompt-id`, `-request-class`, `-sandy-plover`, `-agent-id`,
/// `-parent-agent-id`, `-dispatch-id`, `-usage-limit`, `anthropic-*`, ...).
/// They are forwarded as a family so a newer client keeps working without a
/// Floway release. Credentials stay out: the upstream overwrites
/// `authorization`, and key-style names are never forwarded.
/// <https://raw.githubusercontent.com/router-for-me/CLIProxyAPI/main/internal/runtime/executor/claude_executor_request.go>
const ALLOWED_PASSTHROUGH_HEADER_PREFIXES: &[&str] = &[
    "anthropic-",
    "x-claude-code-",
    "x-claude-1p-",
    "x-claude-remote-",
    "x-stainless-",
];

fn is_credential_header(lower_name: &str) -> bool {
    lower_name.contains("api-key")
        || lower_name.contains("auth-token")
        || lower_name.contains("authorization")
        || lower_name.contains("cookie")
}

/// Whether a lowercased inbound header name is in
/// `CLAUDE_CODE_INBOUND_HEADER_ALLOWLIST`.
pub fn is_allowed_claude_code_inbound_header(lower_name: &str) -> bool {
    if is_credential_header(lower_name) {
        return false;
    }
    ALLOWED_PASSTHROUGH_HEADER_NAMES.contains(&lower_name)
        || ALLOWED_PASSTHROUGH_HEADER_PREFIXES
            .iter()
            .any(|prefix| lower_name.starts_with(prefix))
}

/// Betas Claude Code sends on every `/v1/messages` request from the `cli`
/// entrypoint, in wire order, between `oauth`/`context-1m` and the gated tail.
const CLI_CONSTANT_BETAS: &[&str] = &[
    INTERLEAVED_THINKING_BETA,
    REDACT_THINKING_BETA,
    CONTEXT_MANAGEMENT_BETA,
    PROMPT_CACHING_SCOPE_BETA,
];

/// Every beta the profile assembles or gates itself. A caller beta outside
/// this set is newer than the pinned profile and is forwarded verbatim.
const MANAGED_BETAS: &[&str] = &[
    CLAUDE_CODE_BILLING_BETA,
    OAUTH_BETA,
    TOKEN_COUNTING_BETA,
    CONTEXT_1M_BETA,
    FAST_MODE_BETA,
    THINKING_BINDING_BETA,
    EXTENDED_CACHE_TTL_BETA,
    EFFORT_BETA,
    INTERLEAVED_THINKING_BETA,
    REDACT_THINKING_BETA,
    CONTEXT_MANAGEMENT_BETA,
    PROMPT_CACHING_SCOPE_BETA,
    MID_CONVERSATION_SYSTEM_BETA,
    PER_TURN_CONTROL_BETA,
    PER_TURN_TIMING_BETA,
    MID_CONVERSATION_TOOL_CHANGES_BETA,
    INLINE_TOOLS_BETA,
    ADVISOR_TOOL_BETA,
    TOOL_PROVENANCE_BETA,
    THINKING_TOKEN_COUNT_BETA,
    ADVANCED_TOOL_USE_BETA,
    MID_CONVERSATION_SYSTEM_CLEAR_AT_BETA,
    CYBER_VERIFICATION_BETA,
    DANGEROUS_TOOL_USE_BETA,
    SERVER_SIDE_FALLBACK_BETA,
    FALLBACK_CREDIT_BETA,
    STRUCTURED_OUTPUTS_BETA,
    THINKING_DISPLAY_UPDATES_BETA,
    THINKING_RESUMPTION_BETA,
    AFK_MODE_BETA,
    PROMPT_CACHING_EVICT_BETA,
    CACHE_DIAGNOSIS_BETA,
    MESSAGE_THREADS_BETA,
];

/// The bundled SDK version surfaces as `X-Stainless-Package-Version`
/// (CLIProxyAPI `main` default: `@anthropic-ai/sdk` 0.128.0).
pub const STAINLESS_PACKAGE_VERSION: &str = "0.128.0";

/// Runtime version CLIProxyAPI `main` presents for Claude Code 2.1.35x.
const DEFAULT_RUNTIME_VERSION: &str = "v26.12.1";

/// Static header values of the pinned profile, still used for the models
/// listing request. Message requests build their lines in wire order through
/// [`build_claude_code_headers_with_options`].
const ANTHROPIC_BETA_SONNET_OPUS: &str = "claude-code-20250219,interleaved-thinking-2025-05-14,prompt-caching-scope-2026-01-05,effort-2025-11-24,context-management-2025-06-27,extended-cache-ttl-2025-04-11,mid-conversation-system-2026-04-07";

const ANTHROPIC_BETA_HAIKU: &str = "claude-code-20250219,fine-grained-tool-streaming-2025-05-14";

pub const CLAUDE_CODE_HEADERS_SONNET_OPUS: &[(&str, &str)] = &[
    ("User-Agent", "claude-cli/2.1.358 (external, cli)"),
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
    ("X-Stainless-Runtime-Version", DEFAULT_RUNTIME_VERSION),
    ("X-Stainless-Retry-Count", "0"),
    ("X-Stainless-Timeout", "600"),
    ("anthropic-beta", ANTHROPIC_BETA_SONNET_OPUS),
];

pub const CLAUDE_CODE_HEADERS_HAIKU: &[(&str, &str)] = &[
    ("User-Agent", "claude-cli/2.1.358 (external, cli)"),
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
    ("X-Stainless-Runtime-Version", DEFAULT_RUNTIME_VERSION),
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
    ("MacOS", "arm64", DEFAULT_RUNTIME_VERSION),
    ("Linux", "x64", "v24.11.1"),
    ("Linux", "arm64", DEFAULT_RUNTIME_VERSION),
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

    /// Raises a stored version that is older than the pinned default, so a
    /// profile persisted by an earlier Floway release does not keep presenting
    /// a CLI version the 5.x models reject.
    pub fn refresh_stale_version(&mut self) {
        if is_newer_semver(CLAUDE_CLI_VERSION, &self.cli_version) {
            self.cli_version = CLAUDE_CLI_VERSION.to_owned();
        }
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

/// The `claude-cli/<version>` of a Claude Code user agent.
pub fn extract_cli_version(ua: &str) -> Option<&str> {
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

/// `x-claude-1p-request-class` only exists from Claude Code 2.1.345.
pub fn supports_1p_request_class(cli_version: &str) -> bool {
    parse_semver3(cli_version).is_some_and(|version| version >= (2, 1, 345))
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

/// `claudeCodeCLIBetasForEntrypointFromSummary` for the `cli` entrypoint:
/// the per-request beta list, in Claude Code 2.1.351 wire order. Feature betas
/// are emitted only for the model capability or body shape that sends them.
fn cli_betas<'a>(summary: &RequestSummary<'_>, model: ModelClass, requested: &[&'a str], oauth: bool) -> Vec<&'a str> {
    let req = |beta: &str| requested.contains(&beta);
    let mut betas: Vec<&'a str> = Vec::with_capacity(24);
    let quota_probe = summary.quota_probe;
    let probe_or_helper = summary.is_probe_or_helper();
    let claude_code_after_scope = model.haiku_55;
    if !quota_probe && !claude_code_after_scope {
        betas.push(CLAUDE_CODE_BILLING_BETA);
    }
    if oauth {
        betas.push(OAUTH_BETA);
    }
    if req(CONTEXT_1M_BETA) {
        betas.push(CONTEXT_1M_BETA);
    }
    let redact_thinking = summary.thinking_display.trim().is_empty();
    for beta in CLI_CONSTANT_BETAS {
        if *beta == REDACT_THINKING_BETA && !redact_thinking {
            continue;
        }
        betas.push(beta);
    }
    if !quota_probe && claude_code_after_scope {
        betas.push(CLAUDE_CODE_BILLING_BETA);
    }
    let per_turn_control = req(PER_TURN_CONTROL_BETA) || model.has_per_turn_effort();
    let per_turn_timing = req(PER_TURN_TIMING_BETA)
        || (model.has_per_turn_timing() && (summary.output_config_timing || summary.has_message_timing));
    if !model.legacy_system_reminder {
        if req(MID_CONVERSATION_SYSTEM_BETA) {
            betas.push(MID_CONVERSATION_SYSTEM_BETA);
        }
        if per_turn_control {
            betas.push(PER_TURN_CONTROL_BETA);
        }
        if per_turn_timing {
            betas.push(PER_TURN_TIMING_BETA);
        }
        if !model.sonnet_5 {
            betas.push(MID_CONVERSATION_TOOL_CHANGES_BETA);
        }
        if req(INLINE_TOOLS_BETA) || summary.has_inline_tool_addition {
            betas.push(INLINE_TOOLS_BETA);
        }
    } else {
        // Legacy models have no mid-conversation slot. A caller that still
        // names these betas keeps them, in the same relative order.
        if per_turn_control {
            betas.push(PER_TURN_CONTROL_BETA);
        }
        if per_turn_timing {
            betas.push(PER_TURN_TIMING_BETA);
        }
    }
    if req(ADVISOR_TOOL_BETA) || summary.has_advisor_tool {
        betas.push(ADVISOR_TOOL_BETA);
    }
    if (!quota_probe && !probe_or_helper) || req(TOOL_PROVENANCE_BETA) {
        betas.push(TOOL_PROVENANCE_BETA);
    }
    if !quota_probe || req(THINKING_TOKEN_COUNT_BETA) {
        betas.push(THINKING_TOKEN_COUNT_BETA);
    }
    if req(ADVANCED_TOOL_USE_BETA) || summary.uses_advanced_tool_use {
        betas.push(ADVANCED_TOOL_USE_BETA);
    }
    if !model.legacy_system_reminder
        && (req(MID_CONVERSATION_SYSTEM_CLEAR_AT_BETA) || model.uses_progress_display() || summary.has_message_clear_at)
    {
        betas.push(MID_CONVERSATION_SYSTEM_CLEAR_AT_BETA);
    }
    if supports_effort(summary, model) {
        betas.push(EFFORT_BETA);
    }
    if req(DANGEROUS_TOOL_USE_BETA) || summary.has_safeguards {
        betas.push(DANGEROUS_TOOL_USE_BETA);
    }
    if !probe_or_helper && (req(SERVER_SIDE_FALLBACK_BETA) || summary.has_fallbacks) {
        betas.push(SERVER_SIDE_FALLBACK_BETA);
    }
    if req(FALLBACK_CREDIT_BETA) || summary.has_fallback_credit_token || (oauth && summary.has_fallbacks) {
        betas.push(FALLBACK_CREDIT_BETA);
    }
    if req(STRUCTURED_OUTPUTS_BETA) || summary.structured_output {
        betas.push(STRUCTURED_OUTPUTS_BETA);
    }
    let thinking_disabled = summary.thinking_type.eq_ignore_ascii_case("disabled");
    if req(THINKING_BINDING_BETA)
        || summary.has_block_binding
        || (!probe_or_helper && model.uses_progress_display() && !thinking_disabled)
    {
        betas.push(THINKING_BINDING_BETA);
    }
    if !probe_or_helper
        && !thinking_disabled
        && (req(THINKING_DISPLAY_UPDATES_BETA) || summary.thinking_display.trim().eq_ignore_ascii_case("updates"))
    {
        betas.push(THINKING_DISPLAY_UPDATES_BETA);
    }
    if req(THINKING_RESUMPTION_BETA) {
        betas.push(THINKING_RESUMPTION_BETA);
    }
    if req(FAST_MODE_BETA) || summary.speed_fast {
        betas.push(FAST_MODE_BETA);
    }
    if req(AFK_MODE_BETA) {
        betas.push(AFK_MODE_BETA);
    }
    if !probe_or_helper && ((oauth && !summary.subagent_body) || req(EXTENDED_CACHE_TTL_BETA) || summary.has_1h_ttl) {
        betas.push(EXTENDED_CACHE_TTL_BETA);
    }
    if req(PROMPT_CACHING_EVICT_BETA) || summary.has_evict_on_complete {
        betas.push(PROMPT_CACHING_EVICT_BETA);
    }
    if summary.has_diagnostics_object {
        betas.push(CACHE_DIAGNOSIS_BETA);
    }
    if req(MESSAGE_THREADS_BETA) || summary.has_thread_object {
        betas.push(MESSAGE_THREADS_BETA);
    }
    betas
}

/// `claudeRequestSupportsEffortFromSummary`.
pub(super) fn supports_effort(summary: &RequestSummary<'_>, model: ModelClass) -> bool {
    if !summary.has_body {
        return true;
    }
    if summary.is_probe_or_helper() {
        return false;
    }
    if model.haiku && !model.haiku_55 {
        return false;
    }
    !summary.thinking_type.trim().eq_ignore_ascii_case("disabled")
}

/// The fixed profile Claude Code sends to `/v1/messages/count_tokens`; far
/// smaller than the inference baseline.
fn count_tokens_betas<'a>(summary: &RequestSummary<'_>, requested: &[&'a str], oauth: bool) -> Vec<&'a str> {
    let req = |beta: &str| requested.contains(&beta);
    let mut betas: Vec<&'a str> = vec![CLAUDE_CODE_BILLING_BETA];
    if oauth {
        betas.push(OAUTH_BETA);
    }
    if req(CONTEXT_1M_BETA) {
        betas.push(CONTEXT_1M_BETA);
    }
    betas.push(INTERLEAVED_THINKING_BETA);
    betas.push(CONTEXT_MANAGEMENT_BETA);
    betas.push(TOKEN_COUNTING_BETA);
    if summary.has_block_binding || req(THINKING_BINDING_BETA) {
        betas.push(THINKING_BINDING_BETA);
    }
    if summary.has_1h_ttl {
        betas.push(EXTENDED_CACHE_TTL_BETA);
    }
    betas
}

/// Per-request `anthropic-beta` assembly: the measured Claude Code baseline for
/// the model and body, followed by caller betas the profile does not manage
/// (those are newer than the pinned profile and must keep working).
pub fn assemble_claude_code_betas(opts: &ClaudeCodeHeaderOptions<'_>) -> Vec<String> {
    let summary = RequestSummary::scan(opts.payload);
    let model = ModelClass::of(if summary.model.is_empty() {
        opts.model_id
    } else {
        summary.model
    });
    let caller: Vec<&str> = opts
        .anthropic_beta
        .iter()
        .flat_map(|entry| entry.split(','))
        .map(trim)
        .filter(|token| !token.is_empty())
        .collect();

    let mut summary = summary;
    if summary.model.is_empty() {
        summary.model = opts.model_id;
    }
    let base = if opts.count_tokens {
        count_tokens_betas(&summary, &caller, opts.first_party_anthropic)
    } else {
        cli_betas(&summary, model, &caller, opts.first_party_anthropic)
    };

    // First-party traffic drops managed betas the gating above did not select;
    // a custom gateway keeps every caller extension.
    let extensions = caller
        .into_iter()
        .filter(|token| !(opts.first_party_anthropic && MANAGED_BETAS.contains(token)));
    let mut seen = HashSet::<&str>::new();
    base.iter()
        .copied()
        .chain(extensions)
        .filter(|token| !(opts.strip_billing_attribution && *token == CLAUDE_CODE_BILLING_BETA))
        .filter(|token| seen.insert(token))
        .map(str::to_owned)
        .collect()
}

/// Canonical wire casing in Claude Code's byte-sorted header order: `Accept`,
/// `Authorization` (slot filled at send time), `Content-Type`, `User-Agent`,
/// `X-Claude-Code-Session-Id`, the `X-Stainless-*` set, then the lowercase
/// names starting at `anthropic-beta`.
/// <https://github.com/Wei-Shaw/sub2api/pull/9489> (2.1.346 wire capture)
const STAINLESS_ORDER: &[&str] = &[
    "X-Stainless-Arch",
    "X-Stainless-Lang",
    "X-Stainless-OS",
    "X-Stainless-Package-Version",
    "X-Stainless-Retry-Count",
    "X-Stainless-Runtime",
    "X-Stainless-Runtime-Version",
    "X-Stainless-Timeout",
];

fn stainless_value(name: &str, profile: Option<&ClaudeCodeDeviceProfile>) -> Option<String> {
    let fixed = |value: &str| Some(value.to_owned());
    match name {
        "X-Stainless-Arch" => profile.map_or_else(|| fixed("arm64"), |p| Some(p.arch.clone())),
        "X-Stainless-Lang" => fixed("js"),
        "X-Stainless-OS" => profile.map_or_else(|| fixed("Linux"), |p| Some(p.os.clone())),
        "X-Stainless-Package-Version" => {
            Some(profile.map_or_else(|| STAINLESS_PACKAGE_VERSION.to_owned(), |p| p.package_version.clone()))
        }
        "X-Stainless-Retry-Count" => fixed("0"),
        "X-Stainless-Runtime" => fixed("node"),
        "X-Stainless-Runtime-Version" => {
            Some(profile.map_or_else(|| DEFAULT_RUNTIME_VERSION.to_owned(), |p| p.runtime_version.clone()))
        }
        "X-Stainless-Timeout" => fixed("600"),
        _ => None,
    }
}

/// Builds full Claude Code reshaped headers with device-profile customization
/// and per-request beta assembly, in Claude Code's wire order. First-party
/// requests reserve an empty `Authorization` slot right after `Accept` so the
/// send step replaces it in place.
pub fn build_claude_code_headers_with_options(opts: &ClaudeCodeHeaderOptions<'_>) -> HttpHeaders {
    let mut headers = HttpHeaders::new();
    let summary = RequestSummary::scan(opts.payload);
    let cli_version = opts
        .device_profile
        .map_or(CLAUDE_CLI_VERSION, |p| p.cli_version.as_str());
    headers.append("Accept", "application/json");
    if opts.first_party_anthropic {
        headers.append("Authorization", "");
    }
    headers.append("Content-Type", "application/json");
    headers.append(
        "User-Agent",
        opts.device_profile.map_or_else(
            || format!("claude-cli/{CLAUDE_CLI_VERSION} (external, cli)"),
            |p| p.user_agent(),
        ),
    );
    if let Some(session_id) = opts.session_id.filter(|value| !value.is_empty()) {
        headers.append("X-Claude-Code-Session-Id", session_id);
    }
    for name in STAINLESS_ORDER {
        // Native Claude Code omits X-Stainless-Timeout on count_tokens.
        if opts.count_tokens && *name == "X-Stainless-Timeout" {
            continue;
        }
        if let Some(value) = stainless_value(name, opts.device_profile) {
            headers.append(*name, value);
        }
    }
    let betas = assemble_claude_code_betas(opts);
    if !betas.is_empty() {
        headers.append("anthropic-beta", betas.join(","));
    }
    headers.append("anthropic-dangerous-direct-browser-access", "true");
    headers.append("anthropic-version", "2023-06-01");
    headers.append("x-app", "cli");
    if opts.first_party_anthropic && !opts.count_tokens && opts.payload.is_some() && !summary.is_probe_or_helper() {
        if !summary.subagent_body {
            if supports_1p_request_class(cli_version) {
                headers.append("x-claude-1p-request-class", "main");
            }
            headers.append("x-claude-code-request-class", "main");
        }
        if let Some(payload) = opts.payload {
            let seed = prompt_seed_text(payload);
            let session = opts.session_id.unwrap_or("");
            headers.append(
                "x-claude-code-prompt-id",
                super::continuity::deterministic_uuid_v4(&format!("floway:prompt-header\0{session}\0{seed}")),
            );
            headers.append("x-claude-code-sandy-plover", sandy_plover_value(payload));
        }
    }
    if opts.first_party_anthropic && !opts.count_tokens {
        headers.append("x-client-request-id", uuid::v4());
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

    if !has(CONTEXT_MANAGEMENT_BETA) {
        obj.shift_remove("context_management");
    }
    if !has(THINKING_BINDING_BETA)
        && let Some(thinking) = obj.get_mut("thinking").and_then(Json::as_object_mut)
    {
        thinking.shift_remove("block_binding");
    }
    if !has(THINKING_DISPLAY_UPDATES_BETA)
        && let Some(thinking) = obj.get_mut("thinking").and_then(Json::as_object_mut)
        && thinking.get("display").and_then(Json::as_str) == Some("updates")
    {
        thinking.shift_remove("display");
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
    if !has(CACHE_DIAGNOSIS_BETA) {
        obj.shift_remove("diagnostics");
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

    fn beta_tokens(headers: &HttpHeaders) -> Vec<String> {
        headers
            .get("anthropic-beta")
            .unwrap()
            .split(',')
            .map(str::to_owned)
            .collect()
    }

    fn index_of(tokens: &[String], beta: &str) -> usize {
        tokens
            .iter()
            .position(|token| token == beta)
            .unwrap_or_else(|| panic!("{beta} missing from {tokens:?}"))
    }

    #[test]
    fn default_cli_version_is_2_1_354_and_tables_agree() {
        assert_eq!(CLAUDE_CLI_VERSION, "2.1.358");
        let expected = format!("claude-cli/{CLAUDE_CLI_VERSION} (external, cli)");
        for table in [CLAUDE_CODE_HEADERS_SONNET_OPUS, CLAUDE_CODE_HEADERS_HAIKU] {
            let ua = table.iter().find(|(name, _)| *name == "User-Agent").unwrap().1;
            assert_eq!(ua, expected);
        }
        assert_eq!(STAINLESS_PACKAGE_VERSION, "0.128.0");
    }

    #[test]
    fn device_profile_is_stable_and_learns_newer_versions() {
        let mut p1 = ClaudeCodeDeviceProfile::for_account("up-1");
        let p2 = ClaudeCodeDeviceProfile::for_account("up-1");
        assert_eq!(p1, p2);
        assert_eq!(p1.device_id.len(), 64);
        assert_eq!(p1.cli_version, CLAUDE_CLI_VERSION);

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
    fn stale_persisted_version_is_raised_to_the_default() {
        let mut profile = ClaudeCodeDeviceProfile::for_account("up-1");
        profile.cli_version = "2.1.333".to_owned();
        profile.refresh_stale_version();
        assert_eq!(profile.cli_version, CLAUDE_CLI_VERSION);

        profile.cli_version = "2.1.400".to_owned();
        profile.refresh_stale_version();
        assert_eq!(profile.cli_version, "2.1.400");
    }

    #[test]
    fn inbound_allowlist_is_open_to_new_claude_code_families_but_never_credentials() {
        for name in [
            "x-claude-code-prompt-id",
            "x-claude-code-request-class",
            "x-claude-code-sandy-plover",
            "x-claude-code-agent-id",
            "x-claude-code-parent-agent-id",
            "x-claude-code-dispatch-id",
            "x-claude-code-usage-limit",
            "x-claude-1p-request-class",
            "anthropic-version",
            "anthropic-dangerous-direct-browser-access",
            "anthropic-some-future-capability",
            "x-claude-code-session-id",
            "x-stainless-lang",
            "x-client-request-id",
            "user-agent",
        ] {
            assert!(is_allowed_claude_code_inbound_header(name), "{name}");
        }
        for name in [
            "authorization",
            "x-api-key",
            "anthropic-api-key",
            "cookie",
            "host",
            "x-forwarded-for",
        ] {
            assert!(!is_allowed_claude_code_inbound_header(name), "{name}");
        }
    }

    #[test]
    fn opus_beta_order_follows_the_2_1_351_baseline() {
        let payload = json!({
            "model": "claude-opus-5-6",
            "thinking": json!({ "type": "adaptive", "display": "updates" }),
            "diagnostics": json!({ "previous_message_id": Json::Null }),
        });
        let caller = vec![CONTEXT_1M_BETA.to_owned()];
        let headers = build_claude_code_headers_with_options(&ClaudeCodeHeaderOptions {
            model_id: "claude-opus-5-6",
            anthropic_beta: &caller,
            strip_billing_attribution: false,
            session_id: Some("sess-1"),
            device_profile: None,
            count_tokens: false,
            first_party_anthropic: true,
            payload: Some(&payload),
        });
        let tokens = beta_tokens(&headers);
        let expected = [
            CLAUDE_CODE_BILLING_BETA,
            OAUTH_BETA,
            CONTEXT_1M_BETA,
            INTERLEAVED_THINKING_BETA,
            // redact-thinking is dropped because thinking.display is set.
            CONTEXT_MANAGEMENT_BETA,
            PROMPT_CACHING_SCOPE_BETA,
            PER_TURN_CONTROL_BETA,
            MID_CONVERSATION_TOOL_CHANGES_BETA,
            TOOL_PROVENANCE_BETA,
            THINKING_TOKEN_COUNT_BETA,
            MID_CONVERSATION_SYSTEM_CLEAR_AT_BETA,
            EFFORT_BETA,
            THINKING_BINDING_BETA,
            THINKING_DISPLAY_UPDATES_BETA,
            EXTENDED_CACHE_TTL_BETA,
            CACHE_DIAGNOSIS_BETA,
        ];
        assert_eq!(tokens, expected);
    }

    #[test]
    fn betas_are_gated_per_request_not_stuffed_into_every_request() {
        let plain = json!({ "model": "claude-sonnet-4-6", "messages": json!([]) });
        let headers = build_claude_code_headers_with_options(&ClaudeCodeHeaderOptions {
            model_id: "claude-sonnet-4-6",
            anthropic_beta: &[],
            strip_billing_attribution: false,
            session_id: None,
            device_profile: None,
            count_tokens: false,
            first_party_anthropic: true,
            payload: Some(&plain),
        });
        let tokens = beta_tokens(&headers);
        for absent in [
            PER_TURN_CONTROL_BETA,
            PER_TURN_TIMING_BETA,
            INLINE_TOOLS_BETA,
            ADVISOR_TOOL_BETA,
            DANGEROUS_TOOL_USE_BETA,
            SERVER_SIDE_FALLBACK_BETA,
            FALLBACK_CREDIT_BETA,
            STRUCTURED_OUTPUTS_BETA,
            THINKING_DISPLAY_UPDATES_BETA,
            THINKING_RESUMPTION_BETA,
            AFK_MODE_BETA,
            PROMPT_CACHING_EVICT_BETA,
            CACHE_DIAGNOSIS_BETA,
            MESSAGE_THREADS_BETA,
            FAST_MODE_BETA,
            MID_CONVERSATION_SYSTEM_BETA,
            MID_CONVERSATION_SYSTEM_CLEAR_AT_BETA,
            THINKING_BINDING_BETA,
            // Legacy 4.x models have no mid-conversation slot.
        ] {
            assert!(
                !tokens.iter().any(|t| t == absent),
                "{absent} must be gated off: {tokens:?}"
            );
        }
        // Claude 4.x models never get the mid-conversation tool-change beta
        // when they accept no role=system turn? They do not send timing either.
        assert!(tokens.iter().any(|t| t == REDACT_THINKING_BETA));
        assert!(index_of(&tokens, OAUTH_BETA) == 1);
    }

    #[test]
    fn body_shapes_and_caller_requests_select_feature_betas() {
        let payload = json!({
            "model": "claude-sonnet-5-5",
            "speed": "fast",
            "safeguards": json!({}),
            "fallbacks": json!([json!({ "model": "claude-sonnet-5-5" })]),
            "output_config": json!({ "format": json!({ "type": "json_schema" }) }),
            "tools": json!([json!({ "type": "advisor_20260301", "name": "advisor" })]),
            "thread": json!({ "previous_message_id": Json::Null }),
        });
        let caller = vec![
            AFK_MODE_BETA.to_owned(),
            THINKING_RESUMPTION_BETA.to_owned(),
            PROMPT_CACHING_EVICT_BETA.to_owned(),
            "unknown-third-party-beta-2099".to_owned(),
        ];
        let headers = build_claude_code_headers_with_options(&ClaudeCodeHeaderOptions {
            model_id: "claude-sonnet-5-5",
            anthropic_beta: &caller,
            strip_billing_attribution: false,
            session_id: None,
            device_profile: None,
            count_tokens: false,
            first_party_anthropic: true,
            payload: Some(&payload),
        });
        let tokens = beta_tokens(&headers);
        let ordered = [
            ADVISOR_TOOL_BETA,
            EFFORT_BETA,
            DANGEROUS_TOOL_USE_BETA,
            SERVER_SIDE_FALLBACK_BETA,
            FALLBACK_CREDIT_BETA,
            STRUCTURED_OUTPUTS_BETA,
            THINKING_RESUMPTION_BETA,
            FAST_MODE_BETA,
            AFK_MODE_BETA,
            EXTENDED_CACHE_TTL_BETA,
            PROMPT_CACHING_EVICT_BETA,
            MESSAGE_THREADS_BETA,
        ];
        let positions: Vec<usize> = ordered.iter().map(|beta| index_of(&tokens, beta)).collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{tokens:?}");
        // Unknown betas are forwarded after the managed baseline.
        assert_eq!(tokens.last().map(String::as_str), Some("unknown-third-party-beta-2099"));
    }

    #[test]
    fn haiku_5_5_moves_claude_code_after_scope_and_probe_omits_it() {
        let payload = json!({ "model": "claude-haiku-5-5", "messages": json!([]) });
        let headers = build_claude_code_headers_with_options(&ClaudeCodeHeaderOptions {
            model_id: "claude-haiku-5-5",
            anthropic_beta: &[],
            strip_billing_attribution: false,
            session_id: None,
            device_profile: None,
            count_tokens: false,
            first_party_anthropic: true,
            payload: Some(&payload),
        });
        let tokens = beta_tokens(&headers);
        assert!(index_of(&tokens, CLAUDE_CODE_BILLING_BETA) > index_of(&tokens, PROMPT_CACHING_SCOPE_BETA));

        let probe = json!({
            "model": "claude-haiku-4-5",
            "max_tokens": 1.0,
            "messages": json!([json!({ "role": "user", "content": "quota" })]),
        });
        let headers = build_claude_code_headers_with_options(&ClaudeCodeHeaderOptions {
            model_id: "claude-haiku-4-5",
            anthropic_beta: &[],
            strip_billing_attribution: false,
            session_id: None,
            device_profile: None,
            count_tokens: false,
            first_party_anthropic: true,
            payload: Some(&probe),
        });
        let tokens = beta_tokens(&headers);
        assert!(!tokens.iter().any(|t| t == CLAUDE_CODE_BILLING_BETA));
        assert!(!tokens.iter().any(|t| t == THINKING_TOKEN_COUNT_BETA));
        assert!(!tokens.iter().any(|t| t == TOOL_PROVENANCE_BETA));
        assert!(!tokens.iter().any(|t| t == EFFORT_BETA));
    }

    #[test]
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
    fn unknown_betas_are_not_dropped_by_a_whitelist() {
        let payload = json!({ "speed": "fast" });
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
        let tokens = beta_tokens(&headers);
        assert_eq!(
            tokens,
            [
                CLAUDE_CODE_BILLING_BETA,
                OAUTH_BETA,
                CONTEXT_1M_BETA,
                INTERLEAVED_THINKING_BETA,
                CONTEXT_MANAGEMENT_BETA,
                TOKEN_COUNTING_BETA,
                "unknown-third-party-beta-2099",
            ]
        );
    }

    #[test]
    fn headers_follow_claude_code_wire_order_with_an_authorization_slot() {
        let payload = json!({
            "model": "claude-opus-5-6",
            "messages": json!([
                json!({ "role": "user", "content": "hi" }),
                json!({ "role": "assistant", "content": json!([
                    json!({ "type": "tool_use", "id": "t1", "name": "Bash", "input": json!({}) }),
                    json!({ "type": "tool_use", "id": "t2", "name": "Read", "input": json!({}) }),
                    json!({ "type": "tool_use", "id": "t3", "name": "Bash", "input": json!({}) }),
                ]) }),
            ]),
        });
        let headers = build_claude_code_headers_with_options(&ClaudeCodeHeaderOptions {
            model_id: "claude-opus-5-6",
            anthropic_beta: &[],
            strip_billing_attribution: false,
            session_id: Some("0b1f4c1e-1111-4222-8333-444455556666"),
            device_profile: None,
            count_tokens: false,
            first_party_anthropic: true,
            payload: Some(&payload),
        });
        let names: Vec<&str> = headers.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Accept",
                "Authorization",
                "Content-Type",
                "User-Agent",
                "X-Claude-Code-Session-Id",
                "X-Stainless-Arch",
                "X-Stainless-Lang",
                "X-Stainless-OS",
                "X-Stainless-Package-Version",
                "X-Stainless-Retry-Count",
                "X-Stainless-Runtime",
                "X-Stainless-Runtime-Version",
                "X-Stainless-Timeout",
                "anthropic-beta",
                "anthropic-dangerous-direct-browser-access",
                "anthropic-version",
                "x-app",
                "x-claude-1p-request-class",
                "x-claude-code-request-class",
                "x-claude-code-prompt-id",
                "x-claude-code-sandy-plover",
                "x-client-request-id",
            ]
        );
        assert_eq!(headers.get("x-claude-1p-request-class"), Some("main"));
        assert_eq!(headers.get("x-claude-code-request-class"), Some("main"));
        assert_eq!(headers.get("x-claude-code-sandy-plover"), Some(r#"["Bash","Read"]"#));
        // The slot is replaced in place, never appended.
        let mut sent = headers.clone();
        sent.set_secret("authorization", "Bearer token");
        let sent_names: Vec<&str> = sent.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(sent_names[1].to_ascii_lowercase(), "authorization");
        assert_eq!(sent_names.len(), names.len());
    }

    #[test]
    fn count_tokens_headers_have_no_request_class_prompt_or_client_request_id() {
        let payload = json!({ "model": "claude-opus-5-6", "messages": json!([]) });
        let headers = build_claude_code_headers_with_options(&ClaudeCodeHeaderOptions {
            model_id: "claude-opus-5-6",
            anthropic_beta: &[],
            strip_billing_attribution: false,
            session_id: Some("sess"),
            device_profile: None,
            count_tokens: true,
            first_party_anthropic: true,
            payload: Some(&payload),
        });
        let names: Vec<&str> = headers.iter().map(|entry| entry.name.as_str()).collect();
        assert!(names.starts_with(&["Accept", "Authorization", "Content-Type", "User-Agent"]));
        for absent in [
            "x-claude-1p-request-class",
            "x-claude-code-request-class",
            "x-claude-code-prompt-id",
            "x-claude-code-sandy-plover",
            "x-client-request-id",
            "X-Stainless-Timeout",
        ] {
            assert!(!headers.has(absent), "{absent}");
        }
    }

    #[test]
    fn non_first_party_headers_carry_no_authorization_slot_or_gateway_hints() {
        let payload = json!({ "model": "claude-opus-5-6", "messages": json!([]) });
        let headers = build_claude_code_headers_with_options(&ClaudeCodeHeaderOptions {
            model_id: "claude-opus-5-6",
            anthropic_beta: &[],
            strip_billing_attribution: false,
            session_id: None,
            device_profile: None,
            count_tokens: false,
            first_party_anthropic: false,
            payload: Some(&payload),
        });
        assert!(!headers.has("authorization"));
        assert!(!headers.has("x-claude-code-prompt-id"));
        assert!(!headers.has("x-client-request-id"));
    }

    #[test]
    fn sanitize_drops_fields_without_their_beta() {
        let mut payload = json!({
            "speed": "fast",
            "diagnostics": json!({ "previous_message_id": Json::Null }),
            "output_config": json!({ "effort": "medium" }),
            "thinking": json!({ "type": "adaptive", "display": "updates" }),
        });
        sanitize_body_for_betas(&mut payload, &[]);
        let obj = payload.as_object().unwrap();
        assert!(!obj.contains_key("speed"));
        assert!(!obj.contains_key("diagnostics"));
        assert!(!obj.contains_key("output_config"));
        assert!(payload.get("thinking").unwrap().get("display").is_none());
    }
}
