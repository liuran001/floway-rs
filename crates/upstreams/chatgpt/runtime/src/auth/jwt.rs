//! What tokens say of an account. Port of
//! `upstreams/chatgpt/runtime/src/auth/jwt.ts`.
//!
//! Signatures are not checked: the operator provided the token, and it is up to
//! OpenAI to accept it.

use anyhow::{Context as _, Result, anyhow, bail};
use floway_json::{decode_canonical_base64url, parse_as_js};
use serde_json::{Map, Value};

use crate::validation::{finite, text};

const AUTH_CLAIM: &str = "https://api.openai.com/auth";

/// `ChatGPTTokenClaims`. Which of them a token has depends on where it is from.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Claims {
    pub email: Option<String>,
    pub account_id: Option<String>,
    pub user_id: Option<String>,
    pub plan_type: Option<String>,
    /// In ms since 1970.
    pub expires_at: Option<f64>,
}

fn payload(token: &str, label: &str) -> Result<Map<String, Value>> {
    let segments: Vec<_> = token.split('.').collect();
    let [_, payload, _] = segments.as_slice() else {
        bail!("{label} must have 3 segments, got {}", segments.len());
    };
    // https://www.rfc-editor.org/rfc/rfc7515.html#section-2
    let decoded = decode_canonical_base64url(payload).context("Invalid canonical Base64URL JWT segment");
    let parsed = decoded.and_then(|bytes| {
        let text = String::from_utf8_lossy(&bytes);
        parse_as_js(text.strip_prefix('\u{feff}').unwrap_or(&text)).map_err(|error| anyhow!(error))
    });
    match parsed.with_context(|| format!("{label} payload is not base64url-encoded JSON"))? {
        Value::Object(payload) => Ok(payload),
        _ => bail!("{label} payload is not an object"),
    }
}

/// `parseChatGPTTokenClaims`.
pub fn parse_claims(token: &str, label: &str) -> Result<Claims> {
    let payload = payload(token, label)?;
    let within = |claim: &str, key: &str| {
        let claim = payload.get(claim).and_then(Value::as_object);
        claim.and_then(|claim| text(claim, key)).map(str::to_owned)
    };
    let email = within("https://api.openai.com/profile", "email");
    Ok(Claims {
        email: email.or_else(|| text(&payload, "email").map(str::to_owned)),
        account_id: within(AUTH_CLAIM, "chatgpt_account_id"),
        user_id: within(AUTH_CLAIM, "chatgpt_user_id"),
        plan_type: within(AUTH_CLAIM, "chatgpt_plan_type"),
        expires_at: finite(&payload, "exp").filter(|at| *at > 0.0).map(|at| at * 1000.0),
    })
}

/// `parseChatGPTIdTokenPlanType`: the plan, if the token tells it. Who the
/// account is was settled when it was imported.
pub fn id_token_plan(id_token: &str) -> Result<Option<String>> {
    let payload = payload(id_token, "id_token")?;
    let Some(auth) = payload.get(AUTH_CLAIM) else {
        return Ok(None);
    };
    let auth = auth.as_object();
    let auth = auth.with_context(|| format!("id_token {AUTH_CLAIM} claim is not an object"))?;
    if !auth.contains_key("chatgpt_plan_type") {
        return Ok(None);
    }
    let plan = text(auth, "chatgpt_plan_type").context("id_token has malformed chatgpt_plan_type claim")?;
    Ok(Some(plan.to_owned()))
}
