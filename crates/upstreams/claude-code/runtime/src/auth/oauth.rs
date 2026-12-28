//! Claude Code PKCE OAuth authorization URL, code exchange, token refresh, and
//! cookie (`sessionKey`) automated OAuth login. Port of
//! `upstreams/claude-code/runtime/src/auth/oauth.ts`.

use anyhow::{Context as _, Result, bail};
use floway_http::{FetchRequest, Fetcher, HttpHeaders, RequestBody};
use floway_json::{encode_hex, parse_as_js, read_finite, string};
use floway_upstream_runtime::body::parse_buffered_body;
use floway_upstream_runtime::oauth::OAuthTokenRateLimitError;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use url::{Url, form_urlencoded};

use crate::constants::{
    CLAUDE_CODE_AUTHORIZE_URL, CLAUDE_CODE_CLIENT_ID, CLAUDE_CODE_COOKIE_AUTHORIZE_BASE, CLAUDE_CODE_COOKIE_ORGS_URL,
    CLAUDE_CODE_OAUTH_COOKIE_SCOPE, CLAUDE_CODE_OAUTH_SCOPE, CLAUDE_CODE_OAUTH_SETUP_TOKEN_SCOPE,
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

/// Parses `retry-after-ms` or `retry-after` (seconds) into milliseconds.
pub fn parse_retry_after_ms(headers: &HttpHeaders) -> Option<u64> {
    if let Some(raw_ms) = headers.get("retry-after-ms")
        && let Ok(ms) = raw_ms.trim().parse::<f64>()
        && ms.is_finite()
        && ms >= 0.0
    {
        return Some(ms.ceil() as u64);
    }
    if let Some(raw_secs) = headers.get("retry-after")
        && let Ok(secs) = raw_secs.trim().parse::<f64>()
        && secs.is_finite()
        && secs >= 0.0
    {
        return Some((secs * 1000.0).ceil() as u64);
    }
    None
}

/// Splits an Anthropic callback string of the form `<code>#<state>` into
/// `(code, Some(state))` when a non-empty fragment state is present.
pub fn split_code_and_state<'a>(code: &'a str, fallback_state: &'a str) -> (&'a str, &'a str) {
    let trimmed = code.trim();
    if let Some((raw_code, frag_state)) = trimmed.split_once('#') {
        let state = if frag_state.trim().is_empty() {
            fallback_state
        } else {
            frag_state.trim()
        };
        (raw_code.trim(), state)
    } else {
        (trimmed, fallback_state)
    }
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
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::String(_)) => None,
        Some(_) => bail!("Claude Code OAuth /token response carries non-string refresh_token"),
    };
    let scope = root.get("scope").and_then(Value::as_str).unwrap_or("").to_owned();

    Ok(ClaudeCodeOAuthTokenResponse {
        access_token,
        expires_in,
        refresh_token,
        scope,
    })
}

/// `exchangeClaudeCodeAuthorizationCode`. Automatically handles `code#state`
/// callback strings copied directly from Anthropic's callback page.
pub async fn exchange_authorization_code(
    code: &str,
    code_verifier: &str,
    state: &str,
    kind: ClaudeCodeOAuthFlowKind,
    fetcher: &dyn Fetcher,
) -> Result<ClaudeCodeOAuthTokenResponse> {
    let (clean_code, effective_state) = split_code_and_state(code, state);
    let mut body = json!({
        "grant_type": "authorization_code",
        "code": clean_code,
        "client_id": CLAUDE_CODE_CLIENT_ID,
        "redirect_uri": CLAUDE_CODE_REDIRECT_URI,
        "code_verifier": code_verifier,
        "state": effective_state,
    });
    if kind == ClaudeCodeOAuthFlowKind::SetupToken {
        body["expires_in"] = CLAUDE_CODE_SETUP_TOKEN_EXPIRES_IN_SECONDS.into();
    }
    token_request(body, EXCHANGE_TERMINAL_OAUTH_CODES, fetcher).await
}

/// `refreshClaudeCodeAccessToken`. Intentionally omits `scope` so Anthropic
/// preserves the token's existing granted scopes without risking `invalid_scope`
/// on older 3-scope or imported CLI credentials (matching sub2api / CLIProxyAPI).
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

fn base64url_nopad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= bytes.len() {
        let n = (u32::from(bytes[i]) << 16) | (u32::from(bytes[i + 1]) << 8) | u32::from(bytes[i + 2]);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(n & 0x3f) as usize] as char);
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem == 1 {
        let n = u32::from(bytes[i]) << 16;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
    } else if rem == 2 {
        let n = (u32::from(bytes[i]) << 16) | (u32::from(bytes[i + 1]) << 8);
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
    }
    out
}

/// Automated OAuth login using a claude.ai `sessionKey` cookie (mirroring
/// sub2api's cookie-auth flow): discovers the organization UUID, mints an
/// authorization code via PKCE S256, and exchanges it for OAuth tokens.
pub async fn authorize_with_session_key(
    session_key: &str,
    kind: ClaudeCodeOAuthFlowKind,
    fetcher: &dyn Fetcher,
) -> Result<ClaudeCodeOAuthTokenResponse> {
    let session_key = session_key.trim();
    if session_key.is_empty() {
        bail!("sessionKey must be non-empty");
    }
    let cookie = format!("sessionKey={session_key}");

    // 1. Fetch organizations.
    let org_resp = fetcher
        .fetch(FetchRequest {
            url: CLAUDE_CODE_COOKIE_ORGS_URL.to_owned(),
            method: "GET".to_owned(),
            headers: vec![
                ("cookie".to_owned(), cookie.clone()),
                ("accept".to_owned(), "application/json".to_owned()),
                ("user-agent".to_owned(), CLAUDE_CODE_OAUTH_USER_AGENT.to_owned()),
            ],
            body: None,
        })
        .await?;
    let org_status = org_resp.status;
    let org_bytes = org_resp.body.collect().await?;
    let org_text = String::from_utf8_lossy(&org_bytes);
    if !(200..300).contains(&org_status) {
        bail!(
            "claude.ai /api/organizations returned {org_status}: {}",
            snippet(&org_text)
        );
    }
    let orgs = parse_as_js(&org_text).context("claude.ai /api/organizations returned non-JSON")?;
    let org_list = orgs
        .as_array()
        .filter(|arr| !arr.is_empty())
        .context("claude.ai /api/organizations returned no organizations")?;

    // Prefer team org (`raven_type == "team"`) when multiple exist, else sole/first org.
    let chosen = org_list
        .iter()
        .find(|org| org.get("raven_type").and_then(Value::as_str) == Some("team"))
        .unwrap_or(&org_list[0]);
    let org_uuid = chosen
        .get("uuid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("claude.ai organization missing uuid")?;

    // 2. Generate PKCE verifier/challenge and state.
    let mut verifier_bytes = [0u8; 32];
    rand::fill(&mut verifier_bytes);
    let code_verifier = base64url_nopad(&verifier_bytes);
    let code_challenge = base64url_nopad(&Sha256::digest(code_verifier.as_bytes()));

    let mut state_bytes = [0u8; 16];
    rand::fill(&mut state_bytes);
    let state = encode_hex(&state_bytes);

    let scope = match kind {
        ClaudeCodeOAuthFlowKind::SetupToken => CLAUDE_CODE_OAUTH_SETUP_TOKEN_SCOPE,
        ClaudeCodeOAuthFlowKind::OAuth => CLAUDE_CODE_OAUTH_COOKIE_SCOPE,
    };

    // 3. Request authorization code via session cookie.
    let auth_body = json!({
        "organization_uuid": org_uuid,
        "client_id": CLAUDE_CODE_CLIENT_ID,
        "response_type": "code",
        "redirect_uri": CLAUDE_CODE_REDIRECT_URI,
        "scope": scope,
        "state": state,
        "code_challenge": code_challenge,
        "code_challenge_method": "S256",
    });
    let auth_resp = fetcher
        .fetch(FetchRequest {
            url: format!("{CLAUDE_CODE_COOKIE_AUTHORIZE_BASE}/{org_uuid}/authorize"),
            method: "POST".to_owned(),
            headers: vec![
                ("cookie".to_owned(), cookie),
                ("content-type".to_owned(), "application/json".to_owned()),
                ("accept".to_owned(), "application/json".to_owned()),
                ("user-agent".to_owned(), CLAUDE_CODE_OAUTH_USER_AGENT.to_owned()),
            ],
            body: Some(RequestBody::Bytes(auth_body.to_string().into())),
        })
        .await?;
    let auth_status = auth_resp.status;
    let auth_headers = HttpHeaders::from_response(&auth_resp.headers);
    let auth_bytes = auth_resp.body.collect().await?;
    let auth_text = String::from_utf8_lossy(&auth_bytes);
    if !(200..400).contains(&auth_status) {
        bail!(
            "claude.ai OAuth cookie authorize returned {auth_status}: {}",
            snippet(&auth_text)
        );
    }

    let redirect_uri = if let Ok(parsed) = parse_as_js(&auth_text)
        && let Some(uri) = parsed.get("redirect_uri").and_then(Value::as_str)
    {
        uri.to_owned()
    } else if let Some(loc) = auth_headers.get("location") {
        loc.to_owned()
    } else {
        bail!("claude.ai OAuth cookie authorize response missing redirect_uri");
    };

    let parsed_redirect = Url::parse(&redirect_uri).context("Invalid redirect_uri from cookie authorize")?;
    let mut returned_code: Option<String> = None;
    let mut returned_state: Option<String> = None;
    for (k, v) in parsed_redirect.query_pairs() {
        if k == "code" {
            returned_code = Some(v.into_owned());
        } else if k == "state" {
            returned_state = Some(v.into_owned());
        }
    }
    let code = returned_code
        .filter(|s| !s.is_empty())
        .context("redirect_uri from cookie authorize missing code parameter")?;
    let effective_state = returned_state.as_deref().unwrap_or(&state);

    // 4. Exchange code for tokens.
    exchange_authorization_code(&code, &code_verifier, effective_state, kind, fetcher).await
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use bytes::Bytes;
    use floway_http::{BoxFuture, HttpError, HttpResponse, ResponseBody};

    use super::*;

    #[derive(Default)]
    struct ScopeFetcher {
        responses: Mutex<VecDeque<HttpResponse>>,
        bodies: Mutex<Vec<Value>>,
    }

    impl ScopeFetcher {
        fn with_responses() -> Arc<Self> {
            let responses = [
                r#"[{"uuid":"org-team","raven_type":"team"}]"#,
                r#"{"redirect_uri":"https://platform.claude.com/oauth/code/callback?code=code&state=state"}"#,
                r#"{"access_token":"at","refresh_token":"rt","expires_in":3600}"#,
            ]
            .into_iter()
            .map(|body| HttpResponse {
                status: 200,
                status_text: String::new(),
                headers: http::HeaderMap::new(),
                body: ResponseBody::from_stream(Box::pin(futures_util::stream::once(async move {
                    Ok(Bytes::from_static(body.as_bytes()))
                }))),
            })
            .collect();
            Arc::new(Self {
                responses: Mutex::new(responses),
                bodies: Mutex::new(Vec::new()),
            })
        }

        fn authorize_scope(&self) -> String {
            self.bodies.lock().unwrap()[1]["scope"].as_str().unwrap().to_owned()
        }
    }

    impl Fetcher for ScopeFetcher {
        fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
            let body = match request.body {
                Some(RequestBody::Bytes(bytes)) => serde_json::from_slice(&bytes).unwrap(),
                _ => Value::Null,
            };
            self.bodies.lock().unwrap().push(body);
            Box::pin(async move { Ok(self.responses.lock().unwrap().pop_front().expect("scripted response")) })
        }
    }

    #[tokio::test]
    async fn browser_and_cookie_flows_use_their_own_scopes() {
        let browser = authorize_url("state", "challenge", ClaudeCodeOAuthFlowKind::OAuth);
        assert!(browser.starts_with("https://claude.com/cai/oauth/authorize?"));
        assert!(
            browser.contains(
                &form_urlencoded::Serializer::new(String::new())
                    .append_pair("scope", CLAUDE_CODE_OAUTH_SCOPE)
                    .finish()[1..]
            )
        );

        for (kind, expected) in [
            (ClaudeCodeOAuthFlowKind::OAuth, CLAUDE_CODE_OAUTH_COOKIE_SCOPE),
            (ClaudeCodeOAuthFlowKind::SetupToken, CLAUDE_CODE_OAUTH_SETUP_TOKEN_SCOPE),
        ] {
            let fetcher = ScopeFetcher::with_responses();
            authorize_with_session_key("session", kind, &*fetcher).await.unwrap();
            assert_eq!(fetcher.authorize_scope(), expected);
        }
    }
}
