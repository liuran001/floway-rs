//! Port of `gateway/control-plane/src/oauth/providers.ts`: signing in to the
//! dashboard with GitHub or LinuxDO.
//!
//! The credentials live in the environment like `ADMIN_KEY`, so that no backup
//! carries them. The endpoints can be overridden for tests and for proxies.

use std::time::Duration;

use anyhow::{anyhow, bail};
use floway_http::{FetchRequest, Fetcher, RequestBody};
use floway_json::encode_base64;
use floway_json::string::trim;
use floway_platform::Env;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};
use url::Url;

pub const OAUTH_STATE_TTL_MS: i64 = 10 * 60 * 1000;
const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const TIMED_OUT: &str = "The operation was aborted due to timeout";

#[derive(Clone, Serialize, Deserialize)]
pub struct OAuthProfile {
    pub provider_user_id: String,
    pub username: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    GitHub,
    LinuxDo,
}

/// A provider as the environment sets it up at the moment.
pub struct OAuthProvider {
    kind: Kind,
    client_id: String,
    client_secret: String,
    authorize_url: String,
    token_url: String,
    user_url: String,
    redirect_uri_override: String,
}

fn read_env(env: &Env, name: &str) -> anyhow::Result<String> {
    Ok(trim(&env.optional(name, "")?).to_owned())
}

fn optional_text(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).map_or("", trim)
}

fn error_message(value: Option<&Value>) -> String {
    let Some(value @ (Value::Object(_) | Value::Array(_))) = value else {
        return String::new();
    };
    let code = optional_text(value.get("error"));
    let description = match optional_text(value.get("error_description")) {
        "" => optional_text(value.get("message")),
        description => description,
    };
    match (code, description) {
        ("", "") => {}
        (code, "") => return code.to_owned(),
        ("", description) => return description.to_owned(),
        (code, description) if code == description => return code.to_owned(),
        (code, description) => return format!("{code}: {description}"),
    }
    match error_message(value.get("error")) {
        nested if nested.is_empty() => error_message(value.get("message")),
        nested => nested,
    }
}

/// `: message`, if there is one.
fn detail(message: &str) -> String {
    if message.is_empty() {
        String::new()
    } else {
        format!(": {message}")
    }
}

async fn request_json(fetcher: &dyn Fetcher, label: &str, request: FetchRequest) -> anyhow::Result<Value> {
    let deadline = Instant::now() + OAUTH_HTTP_TIMEOUT;
    let response = match timeout_at(deadline, fetcher.fetch(request)).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => bail!("{label} request failed: {error}"),
        Err(_) => bail!("{label} request failed: {TIMED_OUT}"),
    };
    let status = response.status;
    let text = timeout_at(deadline, response.body.text())
        .await
        .map_err(|_| anyhow!(TIMED_OUT))??;
    let body = floway_json::parse_as_js(&text).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let message = detail(&error_message(Some(&body)));
        bail!("{label} failed (HTTP {status}){message}");
    }
    if body.is_null() {
        bail!("{label} returned a non-JSON response");
    }
    if !body.is_object() {
        bail!("{label} returned an invalid payload");
    }
    Ok(body)
}

fn read_provider_user_id(value: Option<&Value>) -> anyhow::Result<String> {
    match value {
        Some(Value::Number(id)) => return Ok(id.to_string()),
        Some(Value::String(id)) if !trim(id).is_empty() => return Ok(trim(id).to_owned()),
        _ => {}
    }
    bail!("OAuth provider did not return a user id")
}

/// `url.searchParams.set` for each of `params`.
pub fn with_params(mut url: Url, params: &[(&str, &str)]) -> Url {
    let mut pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    for (name, value) in params {
        match pairs.iter().position(|(known, _)| known == name) {
            Some(first) => {
                pairs[first].1 = (*value).to_owned();
                let mut index = 0;
                pairs.retain(|(known, _)| {
                    index += 1;
                    index <= first + 1 || known != name
                });
            }
            None => pairs.push(((*name).to_owned(), (*value).to_owned())),
        }
    }
    if !params.is_empty() {
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    url
}

impl OAuthProvider {
    fn new(env: &Env, kind: Kind) -> anyhow::Result<Self> {
        let (prefix, authorize_url, token_url, user_url) = match kind {
            Kind::GitHub => (
                "GITHUB",
                "https://github.com/login/oauth/authorize",
                "https://github.com/login/oauth/access_token",
                "https://api.github.com/user",
            ),
            Kind::LinuxDo => (
                "LINUXDO",
                "https://connect.linux.do/oauth2/authorize",
                "https://connect.linux.do/oauth2/token",
                "https://connect.linux.do/api/user",
            ),
        };
        let read = |name: &str| read_env(env, &format!("{prefix}_OAUTH_{name}"));
        let endpoint = |name: &str, default: &str| {
            let url = read(name)?;
            anyhow::Ok(if url.is_empty() { default.to_owned() } else { url })
        };
        Ok(Self {
            kind,
            client_id: read("CLIENT_ID")?,
            client_secret: read("CLIENT_SECRET")?,
            authorize_url: endpoint("AUTHORIZE_URL", authorize_url)?,
            token_url: endpoint("TOKEN_URL", token_url)?,
            user_url: endpoint("USER_URL", user_url)?,
            redirect_uri_override: read("REDIRECT_URI")?,
        })
    }

    pub fn find(env: &Env, id: &str) -> anyhow::Result<Option<Self>> {
        let kind = match id {
            "github" => Kind::GitHub,
            "linuxdo" => Kind::LinuxDo,
            _ => return Ok(None),
        };
        Self::new(env, kind).map(Some)
    }

    /// Those that have credentials.
    pub fn configured(env: &Env) -> anyhow::Result<Vec<Self>> {
        let mut providers = vec![Self::new(env, Kind::GitHub)?, Self::new(env, Kind::LinuxDo)?];
        providers.retain(Self::is_enabled);
        Ok(providers)
    }

    pub fn id(&self) -> &'static str {
        match self.kind {
            Kind::GitHub => "github",
            Kind::LinuxDo => "linuxdo",
        }
    }

    pub fn name(&self) -> &'static str {
        match self.kind {
            Kind::GitHub => "GitHub",
            Kind::LinuxDo => "LinuxDO",
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.client_id.is_empty() && !self.client_secret.is_empty()
    }

    pub fn redirect_uri(&self, origin: &str) -> String {
        if self.redirect_uri_override.is_empty() {
            format!("{origin}/oauth/{}", self.id())
        } else {
            self.redirect_uri_override.clone()
        }
    }

    pub fn authorize_url(&self, state: &str, redirect_uri: &str) -> anyhow::Result<String> {
        let url = Url::parse(&self.authorize_url)?;
        let mut params = match self.kind {
            Kind::GitHub => vec![
                ("client_id", self.client_id.as_str()),
                ("state", state),
                ("scope", "user:email"),
            ],
            Kind::LinuxDo => vec![
                ("response_type", "code"),
                ("client_id", self.client_id.as_str()),
                ("state", state),
                ("redirect_uri", self.effective_redirect_uri(redirect_uri)),
            ],
        };
        // GitHub goes by the URL that the OAuth app was registered with, unless
        // another one is configured.
        if self.kind == Kind::GitHub && !self.redirect_uri_override.is_empty() {
            params.push(("redirect_uri", &self.redirect_uri_override));
        }
        Ok(with_params(url, &params).into())
    }

    fn effective_redirect_uri<'a>(&'a self, redirect_uri: &'a str) -> &'a str {
        if self.redirect_uri_override.is_empty() {
            redirect_uri
        } else {
            &self.redirect_uri_override
        }
    }

    pub async fn exchange_code(&self, fetcher: &dyn Fetcher, code: &str, redirect_uri: &str) -> anyhow::Result<String> {
        let label = format!("{} token exchange", self.name());
        let (headers, body) = match self.kind {
            Kind::GitHub => {
                let mut body = json!({
                    "client_id": self.client_id,
                    "client_secret": self.client_secret,
                    "code": code,
                });
                if !self.redirect_uri_override.is_empty() {
                    body["redirect_uri"] = redirect_uri.into();
                }
                let headers = vec![
                    ("accept", "application/json".to_owned()),
                    ("content-type", "application/json".to_owned()),
                    ("user-agent", "Floway".to_owned()),
                ];
                (headers, body.to_string())
            }
            Kind::LinuxDo => {
                let credentials = encode_base64(format!("{}:{}", self.client_id, self.client_secret).as_bytes());
                let headers = vec![
                    ("accept", "application/json".to_owned()),
                    ("authorization", format!("Basic {credentials}")),
                    ("content-type", "application/x-www-form-urlencoded".to_owned()),
                ];
                let body = url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("grant_type", "authorization_code")
                    .append_pair("code", code)
                    .append_pair("redirect_uri", self.effective_redirect_uri(redirect_uri))
                    .finish();
                (headers, body)
            }
        };
        let request = FetchRequest {
            url: self.token_url.clone(),
            method: "POST".to_owned(),
            headers: headers
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
            body: Some(RequestBody::Bytes(body.into())),
        };
        let body = request_json(fetcher, &label, request).await?;
        let access_token = optional_text(body.get("access_token"));
        if access_token.is_empty() {
            bail!("{label} failed{}", detail(&error_message(Some(&body))));
        }
        Ok(access_token.to_owned())
    }

    pub async fn fetch_profile(&self, fetcher: &dyn Fetcher, access_token: &str) -> anyhow::Result<OAuthProfile> {
        let label = format!("{} user request", self.name());
        let accept = match self.kind {
            Kind::GitHub => "application/vnd.github+json",
            Kind::LinuxDo => "application/json",
        };
        let mut headers = vec![
            ("accept".to_owned(), accept.to_owned()),
            ("authorization".to_owned(), format!("Bearer {access_token}")),
        ];
        if self.kind == Kind::GitHub {
            headers.push(("user-agent".to_owned(), "Floway".to_owned()));
        }
        let request = FetchRequest {
            url: self.user_url.clone(),
            method: "GET".to_owned(),
            headers,
            body: None,
        };
        let body = request_json(fetcher, &label, request).await?;
        let username = match self.kind {
            Kind::GitHub => body.get("login"),
            Kind::LinuxDo => body.get("username"),
        };
        Ok(OAuthProfile {
            provider_user_id: read_provider_user_id(body.get("id"))?,
            username: optional_text(username).to_owned(),
        })
    }
}

/// `OAUTH_SITE_URL`, or where the request went.
pub fn site_origin(env: &Env, asked: impl FnOnce() -> anyhow::Result<Url>) -> anyhow::Result<String> {
    let configured = read_env(env, "OAUTH_SITE_URL")?;
    if configured.is_empty() {
        return Ok(asked()?.origin().ascii_serialization());
    }
    Ok(configured.trim_end_matches('/').to_owned())
}
