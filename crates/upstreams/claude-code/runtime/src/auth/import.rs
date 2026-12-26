//! Claude Code credential import paths (OAuth PKCE callback, setup-token
//! callback, raw setup-token paste, cookie `sessionKey`, and
//! `~/.claude/.credentials.json`). Port of
//! `upstreams/claude-code/runtime/src/auth/import.ts`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use floway_http::Fetcher;
use floway_json::date::iso_string;
use floway_json::{parse_as_js, read_finite};
use serde_json::{Map, Value};

use crate::config::{ClaudeCodeAccountIdentity, ClaudeCodeUpstreamConfig, SubscriptionType};
use crate::constants::CLAUDE_CODE_SETUP_TOKEN_EXPIRES_IN_SECONDS;
use crate::state::{
    AccountHealth, ClaudeCodeAccessTokenEntry, ClaudeCodeAccountCredential, ClaudeCodeUpstreamState, TokenKind,
};

use super::identity::fetch_identity;
use super::oauth::{ClaudeCodeOAuthFlowKind, authorize_with_session_key, exchange_authorization_code};

pub struct ClaudeCodeImportResult {
    pub config: Value,
    pub state: Value,
}

fn build_import_result(
    identity: ClaudeCodeAccountIdentity,
    token_kind: TokenKind,
    access_token: String,
    refresh_token: Option<String>,
    expires_at: f64,
    now_ms: i64,
) -> ClaudeCodeImportResult {
    let now = iso_string(now_ms);
    let credential = ClaudeCodeAccountCredential {
        account_uuid: identity.account_uuid.clone(),
        token_kind,
        refresh_token,
        state: AccountHealth::Active,
        state_message: None,
        state_updated_at: now.clone(),
        access_token: Some(ClaudeCodeAccessTokenEntry {
            token: access_token,
            expires_at,
            refreshed_at: now,
        }),
        quota_snapshot: None,
        usage_probe_snapshot: None,
        device_fingerprint: None,
    };
    let config = ClaudeCodeUpstreamConfig { accounts: [identity] };
    let state = ClaudeCodeUpstreamState { accounts: [credential] };
    ClaudeCodeImportResult {
        config: serde_json::to_value(&config).expect("ClaudeCodeUpstreamConfig serializes"),
        state: state.to_value(),
    }
}

/// `importClaudeCodeFromCallback`.
pub async fn import_from_callback(
    code: &str,
    pkce_verifier: &str,
    state: &str,
    fetcher: &dyn Fetcher,
    now: impl Fn() -> i64,
) -> Result<ClaudeCodeImportResult> {
    let tokens =
        exchange_authorization_code(code, pkce_verifier, state, ClaudeCodeOAuthFlowKind::OAuth, fetcher).await?;
    let refresh_token = tokens
        .refresh_token
        .filter(|s| !s.is_empty())
        .context("Claude Code OAuth /token response missing refresh_token on full-scope exchange")?;
    let identity = fetch_identity(&tokens.access_token, fetcher).await?;
    let now_ms = now();
    Ok(build_import_result(
        identity,
        TokenKind::OAuth,
        tokens.access_token,
        Some(refresh_token),
        now_ms as f64 + tokens.expires_in * 1000.0,
        now_ms,
    ))
}

/// `importClaudeCodeFromSetupTokenCallback`.
pub async fn import_from_setup_token_callback(
    code: &str,
    pkce_verifier: &str,
    state: &str,
    fetcher: &dyn Fetcher,
    now: impl Fn() -> i64,
) -> Result<ClaudeCodeImportResult> {
    let tokens =
        exchange_authorization_code(code, pkce_verifier, state, ClaudeCodeOAuthFlowKind::SetupToken, fetcher).await?;
    let identity = fetch_identity(&tokens.access_token, fetcher).await?;
    let now_ms = now();
    Ok(build_import_result(
        identity,
        TokenKind::SetupToken,
        tokens.access_token,
        None,
        now_ms as f64 + tokens.expires_in * 1000.0,
        now_ms,
    ))
}

/// Imports a pre-issued Setup Token string (such as `sk-ant-oat01-...` printed
/// by `claude setup-token`) directly without re-running the browser callback.
pub async fn import_from_raw_setup_token(
    raw_token: &str,
    fetcher: &dyn Fetcher,
    now: impl Fn() -> i64,
) -> Result<ClaudeCodeImportResult> {
    let token = raw_token.trim();
    if token.is_empty() {
        bail!("setup_token must be a non-empty string");
    }
    let identity = fetch_identity(token, fetcher).await?;
    let now_ms = now();
    Ok(build_import_result(
        identity,
        TokenKind::SetupToken,
        token.to_owned(),
        None,
        now_ms as f64 + CLAUDE_CODE_SETUP_TOKEN_EXPIRES_IN_SECONDS as f64 * 1000.0,
        now_ms,
    ))
}

/// Automated OAuth or Setup-Token import via a claude.ai `sessionKey` cookie.
pub async fn import_from_session_key(
    session_key: &str,
    kind: ClaudeCodeOAuthFlowKind,
    fetcher: &dyn Fetcher,
    now: impl Fn() -> i64,
) -> Result<ClaudeCodeImportResult> {
    let tokens = authorize_with_session_key(session_key, kind, fetcher).await?;
    let (token_kind, refresh_token) = match kind {
        ClaudeCodeOAuthFlowKind::OAuth => {
            let rt = tokens
                .refresh_token
                .filter(|s| !s.is_empty())
                .context("Claude Code OAuth /token response missing refresh_token on sessionKey exchange")?;
            (TokenKind::OAuth, Some(rt))
        }
        ClaudeCodeOAuthFlowKind::SetupToken => (TokenKind::SetupToken, None),
    };
    let identity = fetch_identity(&tokens.access_token, fetcher).await?;
    let now_ms = now();
    Ok(build_import_result(
        identity,
        token_kind,
        tokens.access_token,
        refresh_token,
        now_ms as f64 + tokens.expires_in * 1000.0,
        now_ms,
    ))
}

fn pick_non_empty_string(record: &Map<String, Value>, key: &str, prefix: &str) -> Result<String> {
    match record.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        _ => bail!("{prefix}.{key} must be a non-empty string"),
    }
}

/// `importClaudeCodeFromCredentialsJson`.
pub async fn import_from_credentials_json(
    raw_json: &str,
    fetcher: &dyn Fetcher,
    now: impl Fn() -> i64,
) -> Result<ClaudeCodeImportResult> {
    let parsed = parse_as_js(raw_json).context("credentials.json is not valid JSON")?;
    let obj = parsed.as_object().context("credentials.json must be a JSON object")?;
    let wrapper = obj
        .get("claudeAiOauth")
        .and_then(Value::as_object)
        .context("credentials.json missing `claudeAiOauth` object")?;

    let access_token = pick_non_empty_string(wrapper, "accessToken", "credentials.json.claudeAiOauth")?;
    let refresh_token = pick_non_empty_string(wrapper, "refreshToken", "credentials.json.claudeAiOauth")?;
    let expires_at = wrapper
        .get("expiresAt")
        .and_then(read_finite)
        .context("credentials.json.claudeAiOauth.expiresAt must be a finite number (unix ms)")?;
    if expires_at < 1_000_000_000_000.0 {
        bail!("credentials.json.claudeAiOauth.expiresAt looks like seconds, expected milliseconds");
    }

    let persisted_subscription_type = wrapper
        .get("subscriptionType")
        .and_then(Value::as_str)
        .and_then(SubscriptionType::from_name);
    let persisted_rate_limit_tier = wrapper
        .get("rateLimitTier")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut identity = fetch_identity(&access_token, fetcher).await?;
    if let Some(sub) = persisted_subscription_type {
        identity.subscription_type = Some(sub);
    }
    if let Some(tier) = persisted_rate_limit_tier {
        identity.rate_limit_tier = Some(tier);
    }

    Ok(build_import_result(
        identity,
        TokenKind::OAuth,
        access_token,
        Some(refresh_token),
        expires_at,
        now(),
    ))
}

/// Resolves the default local Claude Code credentials path
/// (`$CLAUDE_CONFIG_DIR/.credentials.json` or `~/.claude/.credentials.json`).
pub fn default_claude_credentials_path() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR")
        && !dir.trim().is_empty()
    {
        return Some(PathBuf::from(dir).join(".credentials.json"));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".claude").join(".credentials.json"))
}

/// Reads local Claude Code CLI credentials from `path` (or the default
/// `~/.claude/.credentials.json` location) and imports them.
pub async fn import_from_local_claude_credentials(
    path: Option<&Path>,
    fetcher: &dyn Fetcher,
    now: impl Fn() -> i64,
) -> Result<ClaudeCodeImportResult> {
    let resolved = match path {
        Some(p) => p.to_path_buf(),
        None => default_claude_credentials_path()
            .context("Could not determine local Claude Code credentials directory (set CLAUDE_CONFIG_DIR or HOME)")?,
    };
    let raw = std::fs::read_to_string(&resolved)
        .with_context(|| format!("Failed to read Claude Code credentials at {}", resolved.display()))?;
    import_from_credentials_json(&raw, fetcher, now).await
}
