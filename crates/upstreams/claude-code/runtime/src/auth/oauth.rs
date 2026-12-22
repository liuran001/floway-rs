//! Port of `upstreams/claude-code/runtime/src/auth/oauth.ts` and of the
//! addresses in `constants.ts`.
//!
//! All of them are of the public OAuth client that Claude Code signs in with:
//! <https://github.com/plandex-ai/plandex/blob/e2d772072efadbe41d2946d97d79be55532dbab5/app/cli/lib/claude_max.go>
//! <https://github.com/decolua/9router/blob/0c47c891e7a6c1a47c35b286235a132c0a5aa0a8/open-sse/providers/registry/claude.js>

use anyhow::{Context as _, Result, anyhow, bail};
use floway_http::{FetchRequest, Fetcher, HttpHeaders, RequestBody};
use floway_json::{parse_as_js, read_finite, string};
use floway_upstream_runtime::body::parse_buffered_body;
use floway_upstream_runtime::oauth::OAuthTokenRateLimitError;
use serde_json::{Map, Value, json};
use url::form_urlencoded;

const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const AUTHORIZE_URL: &str = "https://claude.ai/oauth/authorize";
const TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
/// The one that is registered for the client.
const REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";

/// `org:create_api_key` is granted with every sign-in and leaves room for
/// minting keys, `user:profile` tells who the account is, and `user:inference`
/// allows messages.
/// <https://github.com/plandex-ai/plandex/blob/e2d772072efadbe41d2946d97d79be55532dbab5/app/cli/lib/claude_max.go#L24>
/// <https://github.com/decolua/9router/blob/0c47c891e7a6c1a47c35b286235a132c0a5aa0a8/open-sse/providers/registry/claude.js#L74-L78>
const SCOPE: &str = "org:create_api_key user:profile user:inference";
/// A setup token is good for nothing but inference.
/// <https://github.com/Wei-Shaw/sub2api/blob/85a3b122545a6c914704f716a612aea00c3d7ecd/backend/internal/pkg/oauth/oauth.go#L31>
/// <https://github.com/Wei-Shaw/claude-relay-service/blob/13a8158922ff7654e79950fffe086ce5cfbc080c/src/utils/oauthHelper.js#L23>
const SETUP_TOKEN_SCOPE: &str = "user:inference";
/// How long a setup token is asked for: a year.
const SETUP_TOKEN_SECONDS: i64 = 365 * 24 * 60 * 60;

/// `ClaudeCodeOAuthFlowKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlowKind {
    OAuth,
    SetupToken,
}

/// `ClaudeCodeOAuthTokenResponse`.
#[derive(Debug, Clone, PartialEq)]
pub struct TokenResponse {
    pub access_token: String,
    pub expires_in: f64,
    /// There is none with a setup token.
    pub refresh_token: Option<String>,
}

/// `ClaudeCodeOAuthSessionTerminatedError`: the account has to be imported
/// again. `code` is the `error` of OAuth, or the state the account is kept in.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Claude Code OAuth session terminated: {message}")]
pub struct SessionTerminatedError {
    pub code: String,
    pub message: String,
}

/// An `invalid_grant` in answer to a code is an old or wrong address that was
/// pasted, which signing in once more corrects.
const TERMINAL_EXCHANGE_CODES: &[&str] = &["app_session_terminated"];
/// <https://github.com/Wei-Shaw/sub2api/blob/85a3b122545a6c914704f716a612aea00c3d7ecd/backend/internal/service/token_refresh_service.go#L429-L451>
const TERMINAL_REFRESH_CODES: &[&str] = &[
    "app_session_terminated",
    "invalid_grant",
    "invalid_refresh_token",
    "invalid_client",
    "unauthorized_client",
    "access_denied",
];

/// The start of a body, for messages.
pub fn snippet(text: &str) -> String {
    string::truncated(text, 256).unwrap_or_else(|| text.to_owned())
}

/// `extractOAuthError`: the code, and what a person may read.
fn oauth_error(root: &Map<String, Value>, body: &str) -> (Option<String>, String) {
    let text = |object: &Map<String, Value>, key: &str| object.get(key).and_then(Value::as_str).map(str::to_owned);
    let (code, nested) = match root.get("error") {
        Some(Value::String(code)) => (Some(code.clone()), None),
        Some(Value::Object(error)) => (text(error, "code"), text(error, "message")),
        _ => (None, None),
    };
    let message = text(root, "error_description")
        .or_else(|| text(root, "detail"))
        .or(nested)
        .or_else(|| code.clone())
        .unwrap_or_else(|| snippet(body));
    (code, message)
}

/// `claudeCodeTokenRequest`.
async fn request_token(body: Value, terminal_codes: &[&str], fetcher: &dyn Fetcher) -> Result<TokenResponse> {
    let mut headers = HttpHeaders::new();
    headers.set("content-type", "application/json");
    headers.set("accept", "application/json");
    let response = fetcher
        .fetch(FetchRequest {
            url: TOKEN_URL.to_owned(),
            method: "POST".to_owned(),
            headers: headers.to_request(),
            body: Some(RequestBody::Bytes(body.to_string().into())),
        })
        .await?;
    let status = response.status;
    let headers = HttpHeaders::from_response(&response.headers);
    let bytes = response.body.collect().await?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let parsed = match text {
        "" => Ok(json!({})),
        text => parse_as_js(text),
    };
    let none = Map::new();
    let root = match &parsed {
        Ok(Value::Object(root)) => Some(root),
        // Which has none of the fields.
        Ok(Value::Array(_)) => Some(&none),
        _ => None,
    };
    if status == 429 {
        let (_, message) = oauth_error(root.unwrap_or(&none), text);
        let body = parse_buffered_body(bytes.clone(), headers.get("content-type"));
        let retry_after = headers.get("retry-after").map(str::to_owned);
        let message = format!("Claude Code OAuth /token returned 429: {message}");
        return Err(OAuthTokenRateLimitError::new(message, headers, retry_after.as_deref(), body).into());
    }
    if let Err(error) = &parsed {
        let message = format!(
            "Claude Code OAuth /token returned {status} with non-JSON body: {}",
            snippet(text)
        );
        return Err(anyhow!("{error}").context(message));
    }
    if !(200..300).contains(&status) {
        let (code, message) = oauth_error(root.unwrap_or(&none), text);
        if let Some(code) = code.filter(|code| terminal_codes.contains(&code.as_str())) {
            return Err(SessionTerminatedError { code, message }.into());
        }
        bail!("Claude Code OAuth /token returned {status}: {message}");
    }
    let root = root.context("Claude Code OAuth /token response is not an object")?;
    let text = |key: &str| root.get(key).and_then(Value::as_str);
    let access_token = text("access_token").filter(|token| !token.is_empty());
    let access_token = access_token.context("Claude Code OAuth /token response missing access_token")?;
    let expires_in = root.get("expires_in").and_then(read_finite);
    let expires_in = expires_in.context("Claude Code OAuth /token response missing expires_in")?;
    let refresh_token = text("refresh_token").filter(|token| !token.is_empty());
    if root.contains_key("refresh_token") && refresh_token.is_none() {
        bail!("Claude Code OAuth /token response carries non-string refresh_token");
    }
    text("scope").context("Claude Code OAuth /token response missing scope")?;
    Ok(TokenResponse {
        access_token: access_token.to_owned(),
        expires_in,
        refresh_token: refresh_token.map(str::to_owned),
    })
}

/// `exchangeClaudeCodeAuthorizationCode`. The endpoint refuses an exchange
/// without `state`, which OAuth leaves to the client.
pub async fn exchange_authorization_code(
    code: &str,
    code_verifier: &str,
    state: &str,
    kind: FlowKind,
    fetcher: &dyn Fetcher,
) -> Result<TokenResponse> {
    let mut body = json!({
        "grant_type": "authorization_code",
        "code": code,
        "client_id": CLIENT_ID,
        "redirect_uri": REDIRECT_URI,
        "code_verifier": code_verifier,
        "state": state,
    });
    if kind == FlowKind::SetupToken {
        body["expires_in"] = SETUP_TOKEN_SECONDS.into();
    }
    request_token(body, TERMINAL_EXCHANGE_CODES, fetcher).await
}

/// `refreshClaudeCodeAccessToken`.
pub async fn refresh_access_token(refresh_token: &str, fetcher: &dyn Fetcher) -> Result<TokenResponse> {
    let body = json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": CLIENT_ID,
    });
    request_token(body, TERMINAL_REFRESH_CODES, fetcher).await
}

/// `buildClaudeCodeAuthorizeUrl`.
pub fn authorize_url(state: &str, code_challenge: &str, kind: FlowKind) -> String {
    let scope = match kind {
        FlowKind::OAuth => SCOPE,
        FlowKind::SetupToken => SETUP_TOKEN_SCOPE,
    };
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", CLIENT_ID)
        .append_pair("response_type", "code")
        // Has the page show the code to copy.
        .append_pair("code", "true")
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("scope", scope)
        .append_pair("state", state)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .finish();
    format!("{AUTHORIZE_URL}?{query}")
}
