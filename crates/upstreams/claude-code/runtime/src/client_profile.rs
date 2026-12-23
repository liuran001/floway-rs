//! Wraps the shared Claude Code wire profile with the OAuth beta token needed
//! by first-party OAuth bearer calls. Port of
//! `upstreams/claude-code/runtime/src/client-profile.ts`.

use anyhow::Result;
use floway_http::HttpHeaders;
use floway_upstream_runtime::client_profiles::claude_code::{
    ClaudeCodeProfileInput, ShapedClaudeCodeRequest, shape_claude_code_request as shape_shared,
};

use crate::constants::OAUTH_BETA_TOKEN;

fn add_oauth_beta(mut headers: HttpHeaders) -> HttpHeaders {
    let existing = headers.get("anthropic-beta").map(str::to_owned);
    let tokens: Vec<&str> = existing.as_deref().map_or_else(Vec::new, |s| s.split(',').collect());
    if tokens.contains(&OAUTH_BETA_TOKEN) {
        return headers;
    }
    let mut merged = Vec::with_capacity(tokens.len() + 1);
    merged.push(OAUTH_BETA_TOKEN);
    merged.extend(tokens);
    headers.set("anthropic-beta", merged.join(","));
    headers
}

/// `shapeClaudeCodeRequest`.
pub fn shape_claude_code_request(input: ClaudeCodeProfileInput<'_>) -> Result<ShapedClaudeCodeRequest> {
    let mut shaped = shape_shared(input)?;
    if !shaped.shaped {
        shaped.headers = add_oauth_beta(shaped.headers);
    }
    Ok(shaped)
}
