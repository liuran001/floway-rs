//! Identity lookup via `GET /api/oauth/profile`. Port of
//! `upstreams/claude-code/runtime/src/auth/identity.ts`.
//! <https://github.com/Wei-Shaw/claude-relay-service/blob/7dc21cf2820a6784831f289442a38d58fe827f34/src/services/account/claudeAccountService.js#L2241>

use anyhow::{Context as _, Result, bail};
use floway_http::{FetchRequest, Fetcher};
use floway_json::{encode_hex, parse_as_js, string};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::config::{ClaudeCodeAccountIdentity, SubscriptionType};
use crate::constants::CLAUDE_CODE_PROFILE_URL;

fn derive_degraded_account_uuid(access_token: &str) -> String {
    let hex = encode_hex(&Sha256::digest(access_token.as_bytes()));
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn derive_subscription_type(organization_type: Option<&str>) -> Option<SubscriptionType> {
    let org_type = organization_type?;
    match org_type {
        "claude_max" => Some(SubscriptionType::Max),
        "claude_pro" => Some(SubscriptionType::Pro),
        "claude_enterprise" => Some(SubscriptionType::Enterprise),
        "claude_team" => Some(SubscriptionType::Team),
        other => {
            tracing::warn!(organization_type = other, "claude_code_unknown_organization_type");
            None
        }
    }
}

/// `fetchClaudeCodeIdentity`.
pub async fn fetch_identity(access_token: &str, fetcher: &dyn Fetcher) -> Result<ClaudeCodeAccountIdentity> {
    let response = fetcher
        .fetch(FetchRequest {
            url: CLAUDE_CODE_PROFILE_URL.to_owned(),
            method: "GET".to_owned(),
            headers: vec![
                ("authorization".to_owned(), format!("Bearer {access_token}")),
                ("accept".to_owned(), "application/json".to_owned()),
            ],
            body: None,
        })
        .await?;

    let status = response.status;
    let bytes = response.body.collect().await?;
    let raw_text = String::from_utf8_lossy(&bytes);

    let parsed = if raw_text.is_empty() {
        Value::Null
    } else {
        parse_as_js(&raw_text)
            .with_context(|| format!("Claude Code /api/oauth/profile returned non-JSON body ({status})"))?
    };

    let parsed_error = parsed
        .as_object()
        .and_then(|obj| obj.get("error"))
        .and_then(Value::as_object);

    if status == 403 && parsed_error.and_then(|e| e.get("type")).and_then(Value::as_str) == Some("permission_error") {
        let account_uuid = derive_degraded_account_uuid(access_token);
        tracing::warn!(
            account_uuid = %account_uuid,
            reason = "profile_403_missing_user_profile_scope",
            "claude_code_identity_degraded_fallback"
        );
        return Ok(ClaudeCodeAccountIdentity {
            email: None,
            account_uuid,
            organization_uuid: None,
            subscription_type: None,
            rate_limit_tier: None,
        });
    }

    if !(200..300).contains(&status) {
        let message = parsed_error
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| string::truncated(&raw_text, 256).unwrap_or_else(|| raw_text.into_owned()));
        bail!("Claude Code /api/oauth/profile returned {status}: {message}");
    }

    let root = parsed
        .as_object()
        .context("Claude Code /api/oauth/profile response is not an object")?;
    let account = root
        .get("account")
        .and_then(Value::as_object)
        .context("Claude Code /api/oauth/profile response missing `account`")?;
    let account_uuid = account
        .get("uuid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("Claude Code /api/oauth/profile response missing `account.uuid`")?
        .to_owned();
    let email = account
        .get("email")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("Claude Code /api/oauth/profile response missing `account.email`")?
        .to_owned();

    let organization = root.get("organization").and_then(Value::as_object);
    let organization_uuid = organization
        .and_then(|o| o.get("uuid"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let organization_type = organization
        .and_then(|o| o.get("organization_type"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let rate_limit_tier = organization
        .and_then(|o| o.get("rate_limit_tier"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Ok(ClaudeCodeAccountIdentity {
        email: Some(email),
        account_uuid,
        organization_uuid,
        subscription_type: derive_subscription_type(organization_type),
        rate_limit_tier,
    })
}
