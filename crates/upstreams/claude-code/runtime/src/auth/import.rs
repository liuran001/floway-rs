//! Accounts as they are added. Port of
//! `upstreams/claude-code/runtime/src/auth/import.ts`.

use anyhow::{Context as _, Result, anyhow, bail};
use floway_http::Fetcher;
use floway_json::date::iso_string;
use floway_json::parse_as_js;
use serde_json::{Map, Value, json};

use super::identity::{Identity, fetch_identity};
use super::oauth::{FlowKind, exchange_authorization_code};
use crate::state::AccessToken;
use crate::validation::{finite, text};

/// `ClaudeCodeImportResult`: the configuration and the state of an upstream.
#[derive(Debug, Clone, PartialEq)]
pub struct Import {
    pub config: Value,
    pub state: Value,
}

/// `buildClaudeCodeImportResult`. Without a refresh token it is a setup token.
fn import(
    identity: &Identity,
    access_token: String,
    refresh_token: Option<String>,
    expires_at: f64,
    now: i64,
) -> Import {
    let now = iso_string(now);
    let access_token = AccessToken {
        token: access_token,
        expires_at,
        refreshed_at: now.clone(),
    };
    Import {
        config: identity.to_config(),
        state: json!({ "accounts": [json!({
            "accountUuid": identity.account_uuid,
            "state": "active",
            "stateUpdatedAt": now,
            "accessToken": access_token.to_value(),
            "quotaSnapshot": null,
            "usageProbeSnapshot": null,
            "tokenKind": if refresh_token.is_some() { "oauth" } else { "setup-token" },
            "refreshToken": refresh_token,
        })] }),
    }
}

/// `importClaudeCodeFromCallback` and `importClaudeCodeFromSetupTokenCallback`:
/// what the address that signing in ended at is good for.
pub async fn import_from_callback(
    code: &str,
    pkce_verifier: &str,
    state: &str,
    kind: FlowKind,
    fetcher: &dyn Fetcher,
    now: impl Fn() -> i64,
) -> Result<Import> {
    let tokens = exchange_authorization_code(code, pkce_verifier, state, kind, fetcher).await?;
    let refresh_token = match kind {
        FlowKind::SetupToken => None,
        FlowKind::OAuth => {
            let missing = "Claude Code OAuth /token response missing refresh_token on full-scope exchange";
            Some(tokens.refresh_token.context(missing)?)
        }
    };
    let identity = fetch_identity(&tokens.access_token, fetcher).await?;
    let now = now();
    let expires_at = now as f64 + tokens.expires_in * 1000.0;
    Ok(import(&identity, tokens.access_token, refresh_token, expires_at, now))
}

/// `importClaudeCodeFromCredentialsJson`: what Claude Code keeps in
/// `~/.claude/.credentials.json`. The plan is taken from there rather than from
/// the profile, if it is one that is known.
pub async fn import_from_credentials_json(
    credentials: &str,
    fetcher: &dyn Fetcher,
    now: impl Fn() -> i64,
) -> Result<Import> {
    const PATH: &str = "credentials.json.claudeAiOauth";
    let parsed =
        parse_as_js(credentials).map_err(|error| anyhow!(error).context("credentials.json is not valid JSON"))?;
    let root = parsed.as_object().context("credentials.json must be a JSON object")?;
    let kept = root.get("claudeAiOauth").and_then(Value::as_object);
    let kept = kept.context("credentials.json missing `claudeAiOauth` object")?;
    fn required<'v>(kept: &'v Map<String, Value>, key: &str) -> Result<&'v str> {
        text(kept, key).with_context(|| format!("{PATH}.{key} must be a non-empty string"))
    }
    let access_token = required(kept, "accessToken")?;
    let refresh_token = required(kept, "refreshToken")?;
    let expires_at = finite(kept, "expiresAt");
    let expires_at = expires_at.with_context(|| format!("{PATH}.expiresAt must be a finite number (unix ms)"))?;
    if expires_at < 1e12 {
        bail!("{PATH}.expiresAt looks like seconds, expected milliseconds");
    }
    let mut identity = fetch_identity(access_token, fetcher).await?;
    if let Some(plan @ ("pro" | "max" | "team" | "enterprise")) = text(kept, "subscriptionType") {
        identity.subscription_type = Some(plan.to_owned());
    }
    if let Some(tier) = text(kept, "rateLimitTier") {
        identity.rate_limit_tier = Some(tier.to_owned());
    }
    let refresh_token = Some(refresh_token.to_owned());
    Ok(import(
        &identity,
        access_token.to_owned(),
        refresh_token,
        expires_at,
        now(),
    ))
}
