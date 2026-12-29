//! Claude Code client wire profile. Port of
//! `upstreams/core/runtime/src/client-profiles/claude-code/index.ts`.

pub mod capabilities;
pub mod continuity;
pub mod detection;
pub mod headers;
pub mod mimicry;
pub mod payload;
pub mod system_blocks;
pub mod tool_cloak;

use anyhow::Result;
use floway_http::HttpHeaders;
use floway_json::Json;
use floway_platform::FileStore;
use floway_upstream_shared::model::UpstreamModel;

pub use capabilities::{ModelClass, RequestSummary};
pub use continuity::{
    CONTINUITY_MAX_ENTRIES, CONTINUITY_TTL_MS, ContinuityStore, ContinuityTicket, TurnInput, apply_turn_continuity,
    is_new_prompt_turn,
};
pub use detection::{ParsedUserId, is_claude_code_shaped_request, parse_metadata_user_id};
pub use headers::{
    ALLOWED_PASSTHROUGH_HEADER_NAMES, CLAUDE_CLI_VERSION, CLAUDE_CODE_BILLING_BETA, CLAUDE_CODE_HEADERS_HAIKU,
    CLAUDE_CODE_HEADERS_SONNET_OPUS, CONTEXT_1M_BETA, ClaudeCodeDeviceProfile, ClaudeCodeHeaderOptions, EFFORT_BETA,
    EXTENDED_CACHE_TTL_BETA, FAST_MODE_BETA, OAUTH_BETA, STAINLESS_PACKAGE_VERSION, THINKING_BINDING_BETA,
    TOKEN_COUNTING_BETA, assemble_claude_code_betas, build_claude_code_headers_with_options,
    build_claude_code_reshaped_headers, is_allowed_claude_code_inbound_header, pick_claude_code_headers,
    sanitize_body_for_betas,
};
pub use mimicry::{
    MimicryAccountContext, RelocatedSystem, apply_claude_code_mimicry, apply_claude_code_mimicry_with_context,
    backfill_required_fields, backfill_required_fields_with_mode, bind_account_metadata_user_id, inject_billing_block,
    inject_billing_block_with_version, inject_default_template, inject_default_template_with_carried,
    inject_identity_block, relocate_user_system, synthesize_metadata_user_id,
};
pub use payload::{order_top_level_keys, strip_tool_use_signatures};
pub use system_blocks::{
    ANTHROPIC_CACHE_BREAKPOINT_CAP, BILLING_CCH_XXH64_SEED, billing_cch_digits, billing_text_cch_range,
    build_billing_block, compute_billing_cch_hex, compute_billing_cch_hex_from_zeroed_json,
    compute_cc_version_fingerprint, default_cache_control, default_template_block, extract_fingerprint_user_text,
    extract_first_user_text, first_user_fingerprint_needs_unspill, identity_block, is_internal_user_text,
    is_lean_prompt_model, lean_template_block, normalize_cache_control_scope, pick_default_template_block,
    sign_billing_cch_in_json, trim_caller_cache_breakpoints, xxhash64,
};
pub use tool_cloak::{ToolCloakMap, cloak_request_tools, restore_tool_names_in_event};

pub struct ClaudeCodeProfileInput<'a> {
    pub upstream_id: &'a str,
    pub model: &'a UpstreamModel,
    pub payload: Json,
    pub headers: HttpHeaders,
    pub anthropic_beta: &'a [String],
    pub files: Option<&'a FileStore>,
    pub count_tokens: bool,
    /// Optional upstream subscription account UUID for binding `metadata.user_id`.
    pub account_uuid: Option<&'a str>,
    /// Optional per-account persistent HTTP/device profile.
    pub device_profile: Option<&'a ClaudeCodeDeviceProfile>,
    /// Optional rolling account-level masked session UUID.
    pub session_mask_id: Option<&'a str>,
    /// True when sending directly to first-party Anthropic OAuth endpoints.
    pub first_party_oauth: bool,
    /// Enable non-CC custom tool name cloaking & response restoration.
    pub cloak_tools: bool,
}

pub struct ShapedClaudeCodeRequest {
    pub payload: Json,
    pub headers: HttpHeaders,
    pub shaped: bool,
    pub tool_cloak: Option<ToolCloakMap>,
}

/// Genuine Claude Code keeps its own betas; first-party OAuth bearer calls
/// additionally need `oauth-2025-04-20`, which the CLI itself sends right after
/// `claude-code-20250219`.
fn ensure_oauth_beta_after_claude_code(headers: &mut HttpHeaders) {
    let Some(existing) = headers.get("anthropic-beta").map(str::to_owned) else {
        return;
    };
    let mut tokens: Vec<&str> = existing
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .collect();
    if tokens.contains(&OAUTH_BETA) {
        return;
    }
    let at = tokens
        .iter()
        .position(|token| *token == CLAUDE_CODE_BILLING_BETA)
        .map_or(0, |index| index + 1);
    tokens.insert(at, OAUTH_BETA);
    headers.set("anthropic-beta", tokens.join(","));
}

/// `shapeClaudeCodeRequest`.
pub fn shape_claude_code_request(input: ClaudeCodeProfileInput<'_>) -> Result<ShapedClaudeCodeRequest> {
    let mut check_headers = input.headers.clone();
    if !input.anthropic_beta.is_empty() {
        check_headers.set("anthropic-beta", input.anthropic_beta.join(","));
    }
    let shaped = is_claude_code_shaped_request(&check_headers, &input.payload, &input.model.upstream_model_id);
    if shaped {
        let mut payload = input.payload;
        let mut headers = input.headers;
        // On first-party OAuth subscriptions, rebind `metadata.user_id` to the
        // upstream account's device/account UUID + isolated session ID so
        // shared accounts never leak unrelated caller identities.
        if input.first_party_oauth && !input.count_tokens {
            let has_user_id = payload
                .get("metadata")
                .and_then(|m| m.get("user_id"))
                .and_then(Json::as_str)
                .is_some_and(|v| !v.is_empty());
            if has_user_id {
                let (bound, session_id) = bind_account_metadata_user_id(
                    payload,
                    input.upstream_id,
                    input.account_uuid,
                    input.device_profile.map(|p| p.device_id.as_str()),
                    input.session_mask_id,
                    true,
                    None,
                )?;
                payload = bound;
                if headers.has("x-claude-code-session-id") {
                    headers.set("x-claude-code-session-id", session_id);
                }
            }
            ensure_oauth_beta_after_claude_code(&mut headers);
        }
        return Ok(ShapedClaudeCodeRequest {
            payload,
            headers,
            shaped: true,
            tool_cloak: None,
        });
    }

    let mut payload = if input.count_tokens {
        input.payload
    } else {
        apply_claude_code_mimicry_with_context(
            input.payload,
            input.model,
            input.upstream_id,
            input.files,
            MimicryAccountContext {
                account_uuid: input.account_uuid,
                device_id: input.device_profile.map(|p| p.device_id.as_str()),
                cli_version: input.device_profile.map(|p| p.cli_version.as_str()),
                session_mask_id: input.session_mask_id,
                first_party_oauth: input.first_party_oauth,
            },
        )?
    };
    let tool_cloak = if input.cloak_tools && !input.count_tokens {
        cloak_request_tools(&mut payload)
    } else {
        None
    };
    let session_id = payload
        .get("metadata")
        .and_then(|metadata| metadata.get("user_id"))
        .and_then(Json::as_str)
        .and_then(parse_metadata_user_id)
        .map(|parsed| parsed.session_id);
    let wire_headers = build_claude_code_headers_with_options(&ClaudeCodeHeaderOptions {
        model_id: &input.model.upstream_model_id,
        anthropic_beta: input.anthropic_beta,
        strip_billing_attribution: input.model.options.anthropic_messages_strip_billing_attribution,
        session_id: session_id.as_deref(),
        device_profile: input.device_profile,
        count_tokens: input.count_tokens,
        first_party_anthropic: input.first_party_oauth,
        payload: Some(&payload),
    });
    if input.first_party_oauth && !input.count_tokens {
        let active_betas: Vec<String> = wire_headers
            .get("anthropic-beta")
            .map(|s| s.split(',').map(|t| t.trim().to_owned()).collect())
            .unwrap_or_default();
        sanitize_body_for_betas(&mut payload, &active_betas);
    }
    Ok(ShapedClaudeCodeRequest {
        payload,
        headers: wire_headers,
        shaped: false,
        tool_cloak,
    })
}
