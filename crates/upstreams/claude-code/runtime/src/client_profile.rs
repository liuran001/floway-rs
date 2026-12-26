//! Wraps the shared Claude Code wire profile with the OAuth beta token needed
//! by all first-party OAuth bearer calls (both genuine Claude Code CLI
//! passthrough and non-CC mimicry).

use anyhow::Result;
use floway_http::HttpHeaders;
use floway_upstream_runtime::client_profiles::claude_code::{
    ClaudeCodeProfileInput, ShapedClaudeCodeRequest, TOKEN_COUNTING_BETA, shape_claude_code_request as shape_shared,
};

use crate::constants::OAUTH_BETA_TOKEN;

fn ensure_oauth_betas(mut headers: HttpHeaders, count_tokens: bool) -> HttpHeaders {
    let existing = headers.get("anthropic-beta").map(str::to_owned);
    let mut tokens: Vec<String> = existing.as_deref().map_or_else(Vec::new, |s| {
        s.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    });

    if !tokens.iter().any(|t| t == OAUTH_BETA_TOKEN) {
        tokens.insert(0, OAUTH_BETA_TOKEN.to_owned());
    }
    if count_tokens && !tokens.iter().any(|t| t == TOKEN_COUNTING_BETA) {
        tokens.push(TOKEN_COUNTING_BETA.to_owned());
    }
    headers.set("anthropic-beta", tokens.join(","));
    if count_tokens {
        headers.remove("x-stainless-timeout");
    }
    headers
}

/// `shapeClaudeCodeRequest`: applies the shared Claude Code profile and ALWAYS
/// ensures `oauth-2025-04-20` is present for first-party OAuth bearer calls,
/// including when a genuine Claude Code CLI connects through Floway via an API
/// key (so the client did not send `oauth-2025-04-20` itself).
///
/// Confirmed genuine Claude Code clients keep all of their incoming beta flags
/// intact (matching CLIProxyAPI & sub2api) so newly released Anthropic betas
/// are never silently stripped.
pub fn shape_claude_code_request(input: ClaudeCodeProfileInput<'_>) -> Result<ShapedClaudeCodeRequest> {
    let count_tokens = input.count_tokens;
    let mut shaped = shape_shared(input)?;
    shaped.headers = ensure_oauth_betas(shaped.headers, count_tokens);
    Ok(shaped)
}
