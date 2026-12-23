//! Claude Code client wire profile. Port of
//! `upstreams/core/runtime/src/client-profiles/claude-code/index.ts`.

pub mod detection;
pub mod headers;
pub mod mimicry;
pub mod system_blocks;

use anyhow::Result;
use floway_http::HttpHeaders;
use floway_json::Json;
use floway_platform::FileStore;
use floway_upstream_shared::model::UpstreamModel;

pub use detection::{ParsedUserId, is_claude_code_shaped_request, parse_metadata_user_id};
pub use headers::{
    ALLOWED_PASSTHROUGH_HEADER_NAMES, CLAUDE_CLI_VERSION, CLAUDE_CODE_BILLING_BETA, CLAUDE_CODE_HEADERS_HAIKU,
    CLAUDE_CODE_HEADERS_SONNET_OPUS, build_claude_code_reshaped_headers, is_allowed_claude_code_inbound_header,
    pick_claude_code_headers,
};
pub use mimicry::{
    apply_claude_code_mimicry, backfill_required_fields, hoist_user_system_to_messages, inject_billing_block,
    inject_default_template, inject_identity_block, synthesize_metadata_user_id,
};
pub use system_blocks::{
    ANTHROPIC_CACHE_BREAKPOINT_CAP, build_billing_block, compute_cc_version_fingerprint, default_template_block,
    extract_first_user_text, first_user_fingerprint_needs_unspill, identity_block, is_lean_prompt_model,
    lean_template_block, pick_default_template_block, trim_caller_cache_breakpoints,
};

pub struct ClaudeCodeProfileInput<'a> {
    pub upstream_id: &'a str,
    pub model: &'a UpstreamModel,
    pub payload: Json,
    pub headers: HttpHeaders,
    pub anthropic_beta: &'a [String],
    pub files: Option<&'a FileStore>,
    pub count_tokens: bool,
}

pub struct ShapedClaudeCodeRequest {
    pub payload: Json,
    pub headers: HttpHeaders,
    pub shaped: bool,
}

/// `shapeClaudeCodeRequest`.
pub fn shape_claude_code_request(input: ClaudeCodeProfileInput<'_>) -> Result<ShapedClaudeCodeRequest> {
    let mut check_headers = input.headers.clone();
    if !input.anthropic_beta.is_empty() {
        check_headers.set("anthropic-beta", input.anthropic_beta.join(","));
    }
    let shaped = is_claude_code_shaped_request(&check_headers, &input.payload, &input.model.upstream_model_id);
    if shaped {
        return Ok(ShapedClaudeCodeRequest {
            payload: input.payload,
            headers: input.headers,
            shaped: true,
        });
    }
    let payload = if input.count_tokens {
        input.payload
    } else {
        apply_claude_code_mimicry(input.payload, input.model, input.upstream_id, input.files)?
    };
    let session_id = payload
        .get("metadata")
        .and_then(|metadata| metadata.get("user_id"))
        .and_then(Json::as_str)
        .and_then(parse_metadata_user_id)
        .map(|parsed| parsed.session_id);
    let wire_headers = build_claude_code_reshaped_headers(
        &input.model.upstream_model_id,
        input.anthropic_beta,
        input.model.options.anthropic_messages_strip_billing_attribution,
        session_id.as_deref(),
    );
    Ok(ShapedClaudeCodeRequest {
        payload,
        headers: wire_headers,
        shaped: false,
    })
}
