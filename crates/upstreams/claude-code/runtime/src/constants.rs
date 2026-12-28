//! Claude Code OAuth and data-plane upstream constants. Port of
//! `upstreams/claude-code/runtime/src/constants.ts`.
//!
//! Pinned to the public OAuth client the official `claude` CLI ships with:
//! <https://github.com/plandex-ai/plandex/blob/e2d772072efadbe41d2946d97d79be55532dbab5/app/cli/lib/claude_max.go>
//! <https://github.com/decolua/9router/blob/0c47c891e7a6c1a47c35b286235a132c0a5aa0a8/open-sse/providers/registry/claude.js>

pub const CLAUDE_CODE_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

/// Browser authorization endpoint used by sub2api's current main branch.
/// <https://github.com/Wei-Shaw/sub2api/blob/main/backend/internal/pkg/oauth/oauth.go>
pub const CLAUDE_CODE_AUTHORIZE_URL: &str = "https://claude.com/cai/oauth/authorize";
pub const CLAUDE_CODE_OAUTH_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";

/// Cookie-based automated OAuth organization discovery & authorize endpoints
/// (matching sub2api's `sessionKey` login flow).
pub const CLAUDE_CODE_COOKIE_ORGS_URL: &str = "https://claude.ai/api/organizations";
pub const CLAUDE_CODE_COOKIE_AUTHORIZE_BASE: &str = "https://claude.ai/v1/oauth";

/// Fixed redirect URI registered against `CLAUDE_CODE_CLIENT_ID` at Anthropic.
pub const CLAUDE_CODE_REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";

/// Full Claude Code CLI OAuth scope grant (retains the legacy 3-scope prefix
/// and includes modern sessions/mcp/file_upload scopes used by CLIProxyAPI and
/// sub2api).
pub const CLAUDE_CODE_OAUTH_SCOPE: &str =
    "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";

/// Scope for the cookie-authenticated internal authorize API. That API rejects
/// `org:create_api_key`, so unlike the browser flow it must not be requested.
/// <https://github.com/Wei-Shaw/sub2api/blob/main/backend/internal/pkg/oauth/oauth.go>
pub const CLAUDE_CODE_OAUTH_COOKIE_SCOPE: &str =
    "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";

/// Inference-only scope for setup-token long-lived bearers:
/// <https://github.com/Wei-Shaw/sub2api/blob/85a3b122545a6c914704f716a612aea00c3d7ecd/backend/internal/pkg/oauth/oauth.go#L31>
/// <https://github.com/Wei-Shaw/claude-relay-service/blob/13a8158922ff7654e79950fffe086ce5cfbc080c/src/utils/oauthHelper.js#L23>
pub const CLAUDE_CODE_OAUTH_SETUP_TOKEN_SCOPE: &str = "user:inference";

/// 1 year in seconds for setup-token `authorization_code` exchanges.
pub const CLAUDE_CODE_SETUP_TOKEN_EXPIRES_IN_SECONDS: u64 = 365 * 24 * 60 * 60;

/// User-Agent on `/v1/oauth/token` and `/api/oauth/usage` (aligned with
/// current Claude Code / CLIProxyAPI).
pub const CLAUDE_CODE_OAUTH_USER_AGENT: &str = "axios/1.15.2";

/// Identity endpoint deriving email + account/organization UUIDs from a fresh
/// access token.
pub const CLAUDE_CODE_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";

/// Live quota probe endpoint.
pub const CLAUDE_CODE_USAGE_PROBE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

/// Messages endpoint for Claude Code OAuth data-plane traffic.
pub const ANTHROPIC_MESSAGES_ENDPOINT: &str = "https://api.anthropic.com/v1/messages?beta=true";

/// Count-tokens endpoint for Claude Code OAuth data-plane traffic.
pub const ANTHROPIC_COUNT_TOKENS_ENDPOINT: &str = "https://api.anthropic.com/v1/messages/count_tokens?beta=true";

/// Anthropic `/v1/models` catalog endpoint.
pub const ANTHROPIC_MODELS_ENDPOINT: &str = "https://api.anthropic.com/v1/models?limit=100";

/// OAuth beta token required by Claude Code OAuth endpoints.
pub const OAUTH_BETA_TOKEN: &str = "oauth-2025-04-20";
