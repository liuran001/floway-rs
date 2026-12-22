//! Signs in at GitHub: Floway shows a code, which the operator types in there.
//! Port of `upstreams/copilot/runtime/src/github-device-flow.ts`, with the
//! checks of `oauth4webapi` that it relies on.
//!
//! - <https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/authorizing-oauth-apps#device-flow>
//! - <https://github.com/panva/oauth4webapi/blob/main/src/index.ts>

use anyhow::{Context as _, Result, bail};
use floway_http::{FetchRequest, Fetcher, HttpHeaders, HttpResponse, RequestBody};
use floway_json::{js_number, parse_as_js, read_finite};
use serde_json::{Map, Value};
use url::form_urlencoded;

use crate::github::{user_request, web_origin};
use crate::headers::USER_AGENT;

/// GitHub's device flow needs no secret.
const CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
const SCOPES: &str = "read:user";

/// What GitHub answered, read to its end.
struct Answer {
    status: u16,
    headers: HttpHeaders,
    body: String,
}

impl Answer {
    async fn read(response: HttpResponse) -> Result<Self> {
        Ok(Self {
            status: response.status,
            headers: HttpHeaders::from_response(&response.headers),
            body: response.body.text().await?,
        })
    }

    /// `getContentType(response) === 'application/json'`.
    fn check_json(&self) -> Result<()> {
        let content_type = self.headers.get("content-type").unwrap_or_default();
        if content_type.split(';').next() != Some("application/json") {
            bail!("\"response\" content-type must be application/json");
        }
        Ok(())
    }

    /// `parseOAuthResponseErrorBody` and the rest of `checkOAuthBodyError`,
    /// for an answer that is no success. Returns the error GitHub states.
    fn stated_error(&self, label: &str) -> Result<Map<String, Value>> {
        if has_challenge(self.headers.get("www-authenticate")) {
            bail!("server responded with a challenge in the WWW-Authenticate HTTP Header");
        }
        if (400..500).contains(&self.status) {
            self.check_json()?;
            if let Some(error) = error_of(&self.body) {
                return Ok(error);
            }
        }
        bail!("\"response\" is not a conform {label} response (unexpected HTTP status code)")
    }

    /// `getResponseJsonBody`.
    fn json(&self) -> Result<Map<String, Value>> {
        match parse_as_js(&self.body) {
            Ok(Value::Object(body)) => Ok(body),
            Ok(_) => bail!("\"response\" body must be a top level object"),
            Err(error) => {
                self.check_json()?;
                Err(error).context("failed to parse \"response\" body as JSON")
            }
        }
    }
}

/// Whether the header begins with a scheme, as far as `parseWwwAuthenticate`
/// reads it. GitHub sends `Basic realm="GitHub"`.
fn has_challenge(header: Option<&str>) -> bool {
    let header = header.unwrap_or_default();
    let header = header.trim_start_matches([',', ' ', '\t']);
    header.starts_with(|char: char| char.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(char))
}

/// A body that states an error by its code.
fn error_of(body: &str) -> Option<Map<String, Value>> {
    let Ok(Value::Object(body)) = parse_as_js(body) else {
        return None;
    };
    let is_error = body.get("error")?.as_str().is_some_and(|error| !error.is_empty());
    is_error.then_some(body)
}

/// `assertString`.
fn check_text(body: &Map<String, Value>, key: &str) -> Result<()> {
    match body.get(key) {
        Some(Value::String(text)) if text.is_empty() => bail!("\"response\" body \"{key}\" property must not be empty"),
        Some(Value::String(_)) => Ok(()),
        _ => bail!("\"response\" body \"{key}\" property must be a string"),
    }
}

/// `parseFloat`: the number that a text begins with.
fn leading_number(text: &str) -> Option<f64> {
    let text = floway_json::string::trim(text);
    let is_number = |char: char| char.is_ascii_digit() || matches!(char, '+' | '-' | '.' | 'e' | 'E');
    let end = text.find(|char| !is_number(char)).unwrap_or(text.len());
    let number = (1..=end).rev().find_map(|end| text[..end].parse::<f64>().ok());
    number.filter(|number| number.is_finite())
}

/// `expires_in`, which some servers state as a text.
fn check_expires_in(body: &mut Map<String, Value>) -> Result<()> {
    const PROPERTY: &str = "\"response\" body \"expires_in\" property";
    let expires_in = match body.get("expires_in") {
        Some(Value::String(text)) => leading_number(text),
        value => value.and_then(read_finite),
    };
    let Some(expires_in) = expires_in else {
        bail!("{PROPERTY} must be a number");
    };
    if expires_in < 0.0 {
        bail!("{PROPERTY} must be a non-negative number");
    }
    body.insert("expires_in".to_owned(), js_number(expires_in));
    Ok(())
}

async fn ask(url: String, form: &[(&str, &str)], fetcher: &dyn Fetcher) -> Result<Answer> {
    let mut headers = HttpHeaders::new();
    headers.set("accept", "application/json");
    headers.set("content-type", "application/x-www-form-urlencoded;charset=UTF-8");
    headers.set("user-agent", USER_AGENT);
    let body = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    let request = FetchRequest {
        url,
        method: "POST".to_owned(),
        headers: headers.to_request(),
        body: Some(RequestBody::Bytes(body.into())),
    };
    Answer::read(fetcher.fetch(request).await?).await
}

/// `startGitHubDeviceFlow`: the codes, where to type the one for people, and
/// how often to ask for the outcome.
pub async fn start_device_flow(github_host: &str, fetcher: &dyn Fetcher) -> Result<Value> {
    let url = format!("{}/login/device/code", web_origin(github_host));
    let form = [("scope", SCOPES), ("client_id", CLIENT_ID)];
    let answer = ask(url, &form, fetcher).await?;
    if !(200..300).contains(&answer.status) {
        bail!("GitHub error: {}", answer.body);
    }
    if answer.status != 200 {
        answer.stated_error("Device Authorization Endpoint")?;
    }
    let mut body = answer.json()?;
    check_text(&body, "device_code")?;
    check_text(&body, "user_code")?;
    check_text(&body, "verification_uri")?;
    check_expires_in(&mut body)?;
    if body.contains_key("verification_uri_complete") {
        check_text(&body, "verification_uri_complete")?;
    }
    match body.get("interval") {
        None => bail!("GitHub device authorization response missing interval"),
        Some(interval) => match read_finite(interval) {
            None => bail!("\"response\" body \"interval\" property must be a number"),
            Some(interval) if interval <= 0.0 => {
                bail!("\"response\" body \"interval\" property must be a positive number")
            }
            Some(_) => {}
        },
    }
    Ok(body.into())
}

/// What became of a code so far.
#[derive(Debug, Clone, PartialEq)]
pub enum DeviceFlow {
    /// The token of the account.
    Granted(String),
    /// The code GitHub gives for it, such as `authorization_pending`, and what
    /// a person may read.
    Refused { error: String, description: Option<String> },
}

/// `pollGitHubDeviceFlow`. GitHub states these errors with HTTP 200.
/// <https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/authorizing-oauth-apps#error-codes-for-the-device-flow>
pub async fn poll_device_flow(github_host: &str, device_code: &str, fetcher: &dyn Fetcher) -> Result<DeviceFlow> {
    let url = format!("{}/login/oauth/access_token", web_origin(github_host));
    let form = [
        ("device_code", device_code),
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ("client_id", CLIENT_ID),
    ];
    let mut answer = ask(url, &form, fetcher).await?;
    if answer.status == 200 && error_of(&answer.body).is_some() {
        answer.status = 400;
    }
    if answer.status != 200 {
        let stated = answer.stated_error("Token Endpoint")?;
        let text = |key: &str| stated.get(key).and_then(Value::as_str).map(str::to_owned);
        return Ok(DeviceFlow::Refused {
            error: text("error").unwrap_or_default(),
            description: text("error_description"),
        });
    }
    let mut body = answer.json()?;
    check_text(&body, "access_token")?;
    check_text(&body, "token_type")?;
    if body.contains_key("expires_in") {
        check_expires_in(&mut body)?;
    }
    if body.contains_key("refresh_token") {
        check_text(&body, "refresh_token")?;
    }
    if body.get("scope").is_some_and(|scope| !scope.is_string()) {
        bail!("\"response\" body \"scope\" property must be a string");
    }
    let token_type = body["token_type"].as_str().unwrap_or_default().to_lowercase();
    if !matches!(token_type.as_str(), "bearer" | "dpop") {
        bail!("unsupported `token_type` value");
    }
    Ok(DeviceFlow::Granted(
        body["access_token"].as_str().unwrap_or_default().to_owned(),
    ))
}

/// `fetchGitHubUser`: whose the token is, as GitHub tells it.
pub async fn fetch_user(github_host: &str, github_token: &str, fetcher: &dyn Fetcher) -> Result<Value> {
    let response = fetcher.fetch(user_request(github_host, github_token)).await?;
    let status = response.status;
    let body = response.body.text().await?;
    if !(200..300).contains(&status) {
        bail!("GitHub user lookup failed: {status} {body}");
    }
    Ok(parse_as_js(&body)?)
}
