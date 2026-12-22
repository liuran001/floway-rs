//! Port of `upstreams/chatgpt/runtime/src/auth/oauth.ts`.

use anyhow::{Context as _, Result, bail};
use floway_http::{FetchRequest, Fetcher, HttpHeaders, RequestBody};
use floway_json::{parse_as_js, read_finite, string};
use floway_upstream_runtime::body::parse_buffered_body;
use floway_upstream_runtime::oauth::OAuthTokenRateLimitError;
use serde_json::{Map, Value};
use url::form_urlencoded;

use crate::constants::{
    AUTHORIZE_URL, CLIENT_ID, OAUTH_SCOPE, OAUTH_TOKEN_URL, OAUTH_USER_AGENT, ORIGINATOR, REDIRECT_URI,
};
use crate::validation::text;

/// `ChatGPTOAuthRefreshTokens`.
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    /// In seconds.
    pub expires_in: f64,
    /// Refreshes have been seen without one.
    pub id_token: Option<String>,
}

impl Tokens {
    /// `chatgptTokenExpiresAt`, by the clock of now.
    pub fn expires_at(&self, now: i64) -> f64 {
        now as f64 + self.expires_in * 1000.0
    }
}

/// `ChatGPTOAuthSessionTerminatedError`: the account has to be imported again.
/// `code` is the `error` of OAuth.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("ChatGPT OAuth session terminated: {message}")]
pub struct SessionTerminatedError {
    pub code: String,
    pub message: String,
}

/// An `invalid_grant` in answer to a code is an old or wrong address that was
/// pasted, which signing in once more corrects.
const TERMINAL_EXCHANGE_CODES: &[&str] = &["app_session_terminated"];
/// Those of `isNonRetryableRefreshError` in `token_refresh_service.go` of
/// sub2api.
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

/// The code of an error, and what a person may read.
fn oauth_error(root: Option<&Map<String, Value>>, body: &str) -> (Option<String>, String) {
    fn text(object: Option<&Map<String, Value>>, key: &str) -> Option<String> {
        object?.get(key)?.as_str().map(str::to_owned)
    }
    let (code, message) = match root.and_then(|root| root.get("error")) {
        Some(Value::String(code)) => (Some(code.clone()), Some(code.clone())),
        Some(Value::Object(error)) => (text(Some(error), "code"), text(Some(error), "message")),
        _ => (None, None),
    };
    let message = message.or_else(|| text(root, "detail"));
    (code, message.unwrap_or_else(|| snippet(body)))
}

/// `chatgptTokenRequest`.
async fn request_tokens(form: &[(&str, &str)], terminal_codes: &[&str], fetcher: &dyn Fetcher) -> Result<Tokens> {
    let mut headers = HttpHeaders::new();
    headers.set("content-type", "application/x-www-form-urlencoded");
    headers.set("user-agent", OAUTH_USER_AGENT);
    headers.set("accept", "application/json");
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    let response = fetcher
        .fetch(FetchRequest {
            url: OAUTH_TOKEN_URL.to_owned(),
            method: "POST".to_owned(),
            headers: headers.to_request(),
            body: Some(RequestBody::Bytes(body.into())),
        })
        .await?;
    let status = response.status;
    let headers = HttpHeaders::from_response(&response.headers);
    let bytes = response.body.collect().await?;
    let body = String::from_utf8_lossy(&bytes);
    let body = body.strip_prefix('\u{feff}').unwrap_or(&body);
    let none = Map::new();
    let parsed = parse_as_js(body);
    let root = match &parsed {
        Ok(Value::Object(root)) => Some(root),
        // Neither an array nor something else than JSON has any of the fields.
        Ok(Value::Array(_)) | Err(_) => Some(&none),
        Ok(_) => None,
    };
    if !(200..300).contains(&status) {
        let (code, message) = oauth_error(root, body);
        if status == 429 {
            let message = format!("ChatGPT OAuth /token returned 429: {message}");
            let body = parse_buffered_body(bytes.clone(), headers.get("content-type"));
            let retry_after = headers.get("retry-after").map(str::to_owned);
            return Err(OAuthTokenRateLimitError::new(message, headers, retry_after.as_deref(), body).into());
        }
        if let Some(code) = code.filter(|code| terminal_codes.contains(&code.as_str())) {
            return Err(SessionTerminatedError { code, message }.into());
        }
        bail!("ChatGPT OAuth /token returned {status}: {message}");
    }
    let root = root.context("ChatGPT OAuth /token response is not an object")?;
    let token = |key: &str| {
        let token = text(root, key).map(str::to_owned);
        token.with_context(|| format!("ChatGPT OAuth /token response missing {key}"))
    };
    let (access_token, refresh_token) = (token("access_token")?, token("refresh_token")?);
    let expires_in = root.get("expires_in").and_then(read_finite);
    Ok(Tokens {
        access_token,
        refresh_token,
        expires_in: expires_in.context("ChatGPT OAuth /token response missing expires_in")?,
        id_token: text(root, "id_token").map(str::to_owned),
    })
}

/// `exchangeChatGPTAuthorizationCode`. OpenAI refuses an exchange with a
/// `state`, which Codex leaves out too.
pub async fn exchange_authorization_code(code: &str, code_verifier: &str, fetcher: &dyn Fetcher) -> Result<Tokens> {
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", CLIENT_ID),
        ("code", code),
        ("redirect_uri", REDIRECT_URI),
        ("code_verifier", code_verifier),
    ];
    let tokens = request_tokens(&form, TERMINAL_EXCHANGE_CODES, fetcher).await?;
    if tokens.id_token.is_none() {
        bail!("ChatGPT OAuth /token response missing id_token");
    }
    Ok(tokens)
}

/// `refreshChatGPTAccessToken`.
pub async fn refresh_access_token(refresh_token: &str, fetcher: &dyn Fetcher) -> Result<Tokens> {
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", CLIENT_ID),
        ("scope", OAUTH_SCOPE),
    ];
    request_tokens(&form, TERMINAL_REFRESH_CODES, fetcher).await
}

/// `buildChatGPTAuthorizeUrl`.
pub fn authorize_url(state: &str, code_challenge: &str) -> String {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("scope", OAUTH_SCOPE)
        .append_pair("state", state)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", ORIGINATOR)
        .finish();
    format!("{AUTHORIZE_URL}?{query}")
}
