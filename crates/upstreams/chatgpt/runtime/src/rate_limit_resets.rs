//! Resets of the rate limits that a subscription earned. Port of
//! `upstreams/chatgpt/runtime/src/rate-limit-resets.ts`.
//!
//! Kinds and statuses are open: one that is new to Floway may be what the
//! operator has to look at.
//! <https://github.com/openai/codex/blob/ac7634b9f73ec1bf96466be7a5869f0949d20b30/codex-rs/app-server-protocol/src/protocol/v2/account.rs#L363-L399>

use anyhow::{Context as _, Result, anyhow, bail};
use floway_http::{FetchRequest, Fetcher, HttpHeaders, RequestBody};
use floway_json::date;
use floway_json::string::{trim, truncated};
use floway_json::{parse_as_js, read_finite};
use serde_json::{Map, Value, json};

use crate::constants::{
    BACKEND_BASE, RATE_LIMIT_RESET_CREDITS_CONSUME_PATH, RATE_LIMIT_RESET_CREDITS_PATH, USER_AGENT,
};

/// `ChatGPTRateLimitResetRequestError`.
#[derive(Debug, Clone, thiserror::Error)]
#[error(
    "ChatGPT reset-credit {operation} failed: {status} {}",
    truncated(.body, 200).as_ref().unwrap_or(.body)
)]
pub struct ResetRequestError {
    /// `list` or `consume`.
    pub operation: &'static str,
    pub status: u16,
    pub body: String,
}

fn text<'v>(object: &'v Map<String, Value>, key: &str, path: &str) -> Result<&'v str> {
    let text = object.get(key).and_then(Value::as_str);
    let text = text.filter(|text| !trim(text).is_empty());
    text.with_context(|| format!("{path}.{key} must be a non-empty string"))
}

fn text_or_null<'v>(object: &'v Map<String, Value>, key: &str, path: &str) -> Result<Option<&'v str>> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => bail!("{path}.{key} must be a string or null"),
    }
}

fn parse_credit(credit: &Value, path: &str) -> Result<Value> {
    let credit = credit.as_object();
    let credit = credit.with_context(|| format!("{path} must be an object"))?;
    // The first thing that is wrong is told, in this order.
    let id = text(credit, "id", path)?;
    let reset_type = text(credit, "reset_type", path)?;
    let status = text(credit, "status", path)?;
    let granted_at = text(credit, "granted_at", path)?;
    if date::parse(granted_at).is_none() {
        bail!("{path}.granted_at must be a valid date-time string");
    }
    let expires_at = text_or_null(credit, "expires_at", path)?;
    if expires_at.is_some_and(|at| date::parse(at).is_none()) {
        bail!("{path}.expires_at must be a valid date-time string or null");
    }
    Ok(json!({
        "id": id,
        "reset_type": reset_type,
        "status": status,
        "granted_at": granted_at,
        "expires_at": expires_at,
        "title": text_or_null(credit, "title", path)?,
        "description": text_or_null(credit, "description", path)?,
    }))
}

/// `parseChatGPTRateLimitResetCredits`.
fn parse_credits(answer: &Value) -> Result<Value> {
    const PATH: &str = "ChatGPT reset-credit response";
    let answer = answer.as_object();
    let answer = answer.with_context(|| format!("{PATH} must be an object"))?;
    let count = answer.get("available_count").and_then(read_finite);
    let count = count.filter(|count| (0.0..=9_007_199_254_740_991.0).contains(count) && count.fract() == 0.0);
    let count = count.with_context(|| format!("{PATH}.available_count must be a non-negative integer"))?;
    let credits = answer.get("credits").and_then(Value::as_array);
    let credits = credits.with_context(|| format!("{PATH}.credits must be an array"))?;
    let credits = credits.iter().enumerate();
    let credits = credits.map(|(index, credit)| parse_credit(credit, &format!("{PATH}.credits[{index}]")));
    let credits = credits.collect::<Result<Vec<_>>>()?;
    Ok(json!({ "available_count": count as i64, "credits": credits }))
}

async fn ask(
    operation: &'static str,
    path: &str,
    body: Option<Value>,
    access_token: &str,
    account_id: Option<&str>,
    fetcher: &dyn Fetcher,
) -> Result<Value> {
    let mut headers = HttpHeaders::new();
    headers.set_secret("authorization", format!("Bearer {access_token}"));
    if let Some(account_id) = account_id {
        headers.set("chatgpt-account-id", account_id);
    }
    headers.set("user-agent", USER_AGENT);
    headers.set("accept", "application/json");
    if body.is_some() {
        headers.set("content-type", "application/json");
    }
    let response = fetcher
        .fetch(FetchRequest {
            url: format!("{BACKEND_BASE}{path}"),
            method: if body.is_some() { "POST" } else { "GET" }.to_owned(),
            headers: headers.to_request(),
            body: body.map(|body| RequestBody::Bytes(body.to_string().into())),
        })
        .await?;
    let status = response.status;
    let body = response.body.text().await?;
    if !(200..300).contains(&status) {
        return Err(ResetRequestError {
            operation,
            status,
            body,
        }
        .into());
    }
    parse_as_js(&body)
        .map_err(|error| anyhow!(error).context(format!("ChatGPT reset-credit {operation} returned malformed JSON")))
}

/// `fetchChatGPTRateLimitResetCredits`.
pub async fn fetch_reset_credits(access_token: &str, account_id: Option<&str>, fetcher: &dyn Fetcher) -> Result<Value> {
    let path = RATE_LIMIT_RESET_CREDITS_PATH;
    parse_credits(&ask("list", path, None, access_token, account_id, fetcher).await?)
}

/// `consumeChatGPTRateLimitResetCredit`: redeems one, and returns the code that
/// says how that went. The same `idempotency_key` redeems no second one.
pub async fn consume_reset_credit(
    credit_id: &str,
    idempotency_key: &str,
    access_token: &str,
    account_id: Option<&str>,
    fetcher: &dyn Fetcher,
) -> Result<String> {
    const PATH: &str = "ChatGPT reset-credit consume response";
    let body = json!({ "redeem_request_id": idempotency_key, "credit_id": credit_id });
    let path = RATE_LIMIT_RESET_CREDITS_CONSUME_PATH;
    let answer = ask("consume", path, Some(body), access_token, account_id, fetcher).await?;
    let answer = answer.as_object();
    let answer = answer.with_context(|| format!("{PATH} must be an object"))?;
    Ok(text(answer, "code", PATH)?.to_owned())
}
