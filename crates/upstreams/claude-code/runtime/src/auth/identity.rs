//! Who an account is. Port of
//! `upstreams/claude-code/runtime/src/auth/identity.ts`.

use anyhow::{Context as _, Result, anyhow, bail};
use floway_http::{FetchRequest, Fetcher, HttpHeaders};
use floway_json::parse_as_js;
use serde_json::{Map, Value, json};

use super::oauth::snippet;
use crate::validation::text;

/// <https://github.com/Wei-Shaw/claude-relay-service/blob/7dc21cf2820a6784831f289442a38d58fe827f34/src/services/account/claudeAccountService.js#L2241>
/// <https://github.com/ghboke/claude-code-reverse/blob/570324dac73ef43bdcd36660188f3cb66524e572/THIRD_PARTY_CLIENT_GUIDE.md>
const PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";

/// `ClaudeCodeIdentity`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub email: Option<String>,
    pub account_uuid: String,
    pub organization_uuid: Option<String>,
    /// `pro`, `max`, `team` or `enterprise`, as Claude Code calls them.
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
}

impl Identity {
    /// The account of a `ClaudeCodeUpstreamConfig`.
    pub fn to_config(&self) -> Value {
        json!({ "accounts": [json!({
            "email": self.email,
            "accountUuid": self.account_uuid,
            "organizationUuid": self.organization_uuid,
            "subscriptionType": self.subscription_type,
            "rateLimitTier": self.rate_limit_tier,
        })] })
    }
}

/// `deriveDegradedAccountUuid`: only tells accounts apart, here.
fn uuid_of_token(access_token: &str) -> String {
    let hex = floway_platform::sha256_hex(access_token.as_bytes());
    let parts = [&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32]];
    parts.join("-")
}

/// `deriveSubscriptionType`. Personal accounts have no organization.
fn subscription_type(organization_type: &str) -> Option<&'static str> {
    match organization_type {
        "claude_max" => Some("max"),
        "claude_pro" => Some("pro"),
        "claude_enterprise" => Some("enterprise"),
        "claude_team" => Some("team"),
        other => {
            tracing::warn!("claude_code_unknown_organization_type organization_type={other}");
            None
        }
    }
}

/// `fetchClaudeCodeIdentity`.
pub async fn fetch_identity(access_token: &str, fetcher: &dyn Fetcher) -> Result<Identity> {
    let mut headers = HttpHeaders::new();
    headers.set_secret("authorization", format!("Bearer {access_token}"));
    headers.set("accept", "application/json");
    let response = fetcher
        .fetch(FetchRequest {
            url: PROFILE_URL.to_owned(),
            method: "GET".to_owned(),
            headers: headers.to_request(),
            body: None,
        })
        .await?;
    let status = response.status;
    let body = response.body.text().await?;
    let parsed = match body.as_str() {
        "" => Value::Null,
        body => parse_as_js(body).map_err(|error| {
            anyhow!(error).context(format!(
                "Claude Code /api/oauth/profile returned non-JSON body ({status})"
            ))
        })?,
    };
    let none = Map::new();
    let error = parsed.get("error").and_then(Value::as_object).unwrap_or(&none);
    // A token without the scope `user:profile`, such as a setup token, may still
    // be imported.
    if status == 403 && text(error, "type") == Some("permission_error") {
        let account_uuid = uuid_of_token(access_token);
        tracing::warn!(
            "claude_code_identity_degraded_fallback account_uuid={account_uuid} \
             reason=profile_403_missing_user_profile_scope"
        );
        return Ok(Identity {
            account_uuid,
            ..Identity::default()
        });
    }
    if !(200..300).contains(&status) {
        let message = error.get("message").and_then(Value::as_str);
        let message = message.map_or_else(|| snippet(&body), str::to_owned);
        bail!("Claude Code /api/oauth/profile returned {status}: {message}");
    }
    let missing = |what: &str| format!("Claude Code /api/oauth/profile response {what}");
    let root = match &parsed {
        Value::Object(root) => root,
        Value::Array(_) => &none,
        _ => bail!(missing("is not an object")),
    };
    let account = match root.get("account") {
        Some(Value::Object(account)) => account,
        Some(Value::Array(_)) => &none,
        _ => bail!(missing("missing `account`")),
    };
    let account_uuid = text(account, "uuid").with_context(|| missing("missing `account.uuid`"))?;
    let email = text(account, "email").with_context(|| missing("missing `account.email`"))?;
    let organization = root.get("organization").and_then(Value::as_object).unwrap_or(&none);
    let told = |key: &str| text(organization, key).map(str::to_owned);
    Ok(Identity {
        email: Some(email.to_owned()),
        account_uuid: account_uuid.to_owned(),
        organization_uuid: told("uuid"),
        subscription_type: text(organization, "organization_type")
            .and_then(subscription_type)
            .map(str::to_owned),
        rate_limit_tier: told("rate_limit_tier"),
    })
}
