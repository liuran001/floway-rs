//! Claude Code PKCE OAuth authorization URL, code exchange, and token refresh.
//! Port of `upstreams/claude-code/runtime/src/auth/oauth.ts`.

use anyhow::{Context as _, Result, bail};
use floway_http::{FetchRequest, Fetcher, HttpHeaders, RequestBody};
use floway_json::{parse_as_js, read_finite, string};
use floway_upstream_runtime::body::parse_buffered_body;
use floway_upstream_runtime::oauth::OAuthTokenRateLimitError;
use serde_json::{Map, Value, json};
use url::form_urlencoded;

use crate::constants::{
    CLAUDE_CODE_AUTHORIZE_URL, CLAUDE_CODE_CLIENT_ID, CLAUDE_CODE_OAUTH_SCOPE, CLAUDE_CODE_OAUTH_SETUP_TOKEN_SCOPE,
    CLAUDE_CODE_OAUTH_TOKEN_URL, CLAUDE_CODE_OAUTH_USER_AGENT, CLAUDE_CODE_REDIRECT_URI,
    CLAUDE_CODE_SETUP_TOKEN_EXPIRES_IN_SECONDS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeCodeOAuthFlowKind {
    OAuth,
    SetupToken,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeCodeOAuthTokenResponse {
    pub access_token: String,
    pub expires_in: f64,
    pub refresh_token: Option<String>,
    pub scope: String,
}

/// `ClaudeCodeOAuthSessionTerminatedError`: refresh_token is dead, operator
/// must re-import.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Claude Code OAuth session terminated: {upstream_message}")]
pub struct SessionTerminatedError {
    pub code: String,
    pub upstream_message: String,
}

const EXCHANGE_TERMINAL_OAUTH_CODES: &[&str] = &["app_session_terminated"];
const REFRESH_TERMINAL_OAUTH_CODES: &[&str] = &[
    "app_session_terminated",
    "invalid_grant",
    "invalid_refresh_token",
    "invalid_client",
    "unauthorized_client",
    "access_denied",
];

fn snippet(text: &str) -> String {
    string::truncated(text, 256).unwrap_or_else(|| text.to_owned())
}

fn extract_oauth_error(root: Option<&Map<String, Value>>, raw_text: &str) -> (Option<String>, String) {
    let mut code: Option<String> = None;
    let mut nested_message: Option<String> = None;
    if let Some(err) = root.and_then(|r| r.get("error")) {
        if let Some(s) = err.as_str() {
            code = Some(s.to_owned());
        } else if let Some(obj) = err.as_object() {
            if let Some(s) = obj.get("code").and_then(Value::as_str) {
                code = Some(s.to_owned());
            }
            if let Some(s) = obj.get("message").and_then(Value::as_str) {
                nested_message = Some(s.to_owned());
            }
        }
    }
    let message = root
        .and_then(|r| r.get("error_description"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            root.and_then(|r| r.get("detail"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or(nested_message)
        .or_else(|| code.clone())
        .unwrap_or_else(|| snippet(raw_text));
    (code, message)
}

async fn token_request(
    body: Value,
    terminal_codes: &[&str],
    fetcher: &dyn Fetcher,
) -> Result<ClaudeCodeOAuthTokenResponse> {
    let mut headers = HttpHeaders::new();
    headers.set("content-type", "application/json");
    headers.set("user-agent", CLAUDE_CODE_OAUTH_USER_AGENT);
    headers.set("accept", "application/json");

    let response = fetcher
        .fetch(FetchRequest {
            url: CLAUDE_CODE_OAUTH_TOKEN_URL.to_owned(),
            method: "POST".to_owned(),
            headers: headers.to_request(),
            body: Some(RequestBody::Bytes(body.to_string().into())),
        })
        .await?;

    let status = response.status;
    let resp_headers = HttpHeaders::from_response(&response.headers);
    let raw_bytes = response.body.collect().await?;
    let raw_text = String::from_utf8_lossy(&raw_bytes);

    let parsed = if raw_text.is_empty() {
        Ok(Value::Object(Map::new()))
    } else {
        parse_as_js(&raw_text)
    };
    let root = parsed.as_ref().ok().and_then(Value::as_object);

    if status == 429 {
        let (_, message) = extract_oauth_error(root, &raw_text);
        let body = parse_buffered_body(raw_bytes.clone(), resp_headers.get("content-type"));
        let retry_after = resp_headers.get("retry-after").map(str::to_owned);
        return Err(OAuthTokenRateLimitError::new(
            format!("Claude Code OAuth /token returned 429: {message}"),
            resp_headers,
            retry_after.as_deref(),
            body,
        )
        .into());
    }

    let parsed = match parsed {
        Ok(value) => value,
        Err(cause) => {
            return Err(anyhow::Error::new(cause).context(format!(
                "Claude Code OAuth /token returned {status} with non-JSON body: {}",
                snippet(&raw_text)
            )));
        }
    };
    let root = parsed.as_object();

    if !(200..300).contains(&status) {
        let (code, message) = extract_oauth_error(root, &raw_text);
        if let Some(code) = code.filter(|code| terminal_codes.contains(&code.as_str())) {
            return Err(SessionTerminatedError {
                code,
                upstream_message: message,
            }
            .into());
        }
        bail!("Claude Code OAuth /token returned {status}: {message}");
    }

    let root = root.context("Claude Code OAuth /token response is not an object")?;
    let access_token = root
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("Claude Code OAuth /token response missing access_token")?
        .to_owned();
    let expires_in = root
        .get("expires_in")
        .and_then(read_finite)
        .context("Claude Code OAuth /token response missing expires_in")?;
    let refresh_token = match root.get("refresh_token") {
        None => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(_) => bail!("Claude Code OAuth /token response carries non-string refresh_token"),
    };
    let scope = root
        .get("scope")
        .and_then(Value::as_str)
        .context("Claude Code OAuth /token response missing scope")?
        .to_owned();

    Ok(ClaudeCodeOAuthTokenResponse {
        access_token,
        expires_in,
        refresh_token,
        scope,
    })
}

/// `exchangeClaudeCodeAuthorizationCode`.
pub async fn exchange_authorization_code(
    code: &str,
    code_verifier: &str,
    state: &str,
    kind: ClaudeCodeOAuthFlowKind,
    fetcher: &dyn Fetcher,
) -> Result<ClaudeCodeOAuthTokenResponse> {
    let mut body = json!({
        "grant_type": "authorization_code",
        "code": code,
        "client_id": CLAUDE_CODE_CLIENT_ID,
        "redirect_uri": CLAUDE_CODE_REDIRECT_URI,
        "code_verifier": code_verifier,
        "state": state,
    });
    if kind == ClaudeCodeOAuthFlowKind::SetupToken {
        body["expires_in"] = CLAUDE_CODE_SETUP_TOKEN_EXPIRES_IN_SECONDS.into();
    }
    token_request(body, EXCHANGE_TERMINAL_OAUTH_CODES, fetcher).await
}

/// `refreshClaudeCodeAccessToken`.
pub async fn refresh_access_token(refresh_token: &str, fetcher: &dyn Fetcher) -> Result<ClaudeCodeOAuthTokenResponse> {
    let body = json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLAUDE_CODE_CLIENT_ID,
    });
    token_request(body, REFRESH_TERMINAL_OAUTH_CODES, fetcher).await
}

/// `buildClaudeCodeAuthorizeUrl`.
pub fn authorize_url(state: &str, code_challenge: &str, kind: ClaudeCodeOAuthFlowKind) -> String {
    let scope = match kind {
        ClaudeCodeOAuthFlowKind::SetupToken => CLAUDE_CODE_OAUTH_SETUP_TOKEN_SCOPE,
        ClaudeCodeOAuthFlowKind::OAuth => CLAUDE_CODE_OAUTH_SCOPE,
    };
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", CLAUDE_CODE_CLIENT_ID)
        .append_pair("response_type", "code")
        .append_pair("code", "true")
        .append_pair("redirect_uri", CLAUDE_CODE_REDIRECT_URI)
        .append_pair("scope", scope)
        .append_pair("state", state)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .finish();
    format!("{CLAUDE_CODE_AUTHORIZE_URL}?{query}")
}
