//! `application_default_credentials.json` and what Google gives for it. Port of
//! `upstreams/vertex/runtime/src/credentials.ts`.

use anyhow::{Context as _, Result, anyhow, bail};
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use floway_http::{FetchRequest, Fetcher, HttpHeaders, RequestBody};
use floway_json::string::trim;
use floway_json::{decode_forgiving_base64, encode_base64url, parse_as_js, read_finite};
use floway_protocols::common::BufferedHttpBody;
use floway_upstream_runtime::ResponseHead;
use floway_upstream_runtime::body::{body_snippet, parse_buffered_body};
use floway_upstream_shared::ValidationError;
use serde_json::{Map, Value, json};
use url::Url;
use url::form_urlencoded::Serializer;

use crate::config;
use crate::state::AccessToken;

/// The kinds of credentials that can be exchanged as they are:
/// `authorized_user`, which `gcloud auth application-default login` writes, and
/// keys of a `service_account`. Others need a source of tokens of their own.
/// <https://cloud.google.com/docs/authentication/application-default-credentials>
pub enum Identity {
    AuthorizedUser {
        client_id: String,
        client_secret: String,
        refresh_token: String,
        quota_project_id: Option<String>,
    },
    ServiceAccount {
        client_email: String,
        /// The PKCS #8 key in base64.
        private_key: String,
        private_key_id: Option<String>,
        project_id: Option<String>,
    },
}

/// `VertexCredentials`.
pub struct VertexCredentials {
    pub identity: Identity,
    pub token_uri: String,
}

/// Current credentials name the first endpoint, older keys of service accounts
/// the second.
/// <https://developers.google.com/identity/protocols/oauth2/web-server#offline>
/// <https://developers.google.com/identity/protocols/oauth2/service-account#httprest>
const TOKEN_URIS: [&str; 2] = [
    "https://oauth2.googleapis.com/token",
    "https://accounts.google.com/o/oauth2/token",
];

/// <https://developers.google.com/identity/protocols/oauth2/scopes#aiplatform>
const CLOUD_PLATFORM_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

/// Credentials of another universe are for other hosts than those requests go
/// to.
/// <https://github.com/googleapis/google-auth-library-nodejs/blob/a95b8272197f35453d1647eed85be475d51474c9/src/auth/authclient.ts#L151>
const DEFAULT_UNIVERSE_DOMAIN: &str = "googleapis.com";

/// The longest that Google lets an assertion live.
/// <https://developers.google.com/identity/protocols/oauth2/service-account#httprest>
const JWT_LIFETIME_SECONDS: i64 = 3600;

fn malformed<T>(reason: impl std::fmt::Display) -> Result<T, ValidationError> {
    config::malformed(format_args!("credentials: {reason}"))
}

type Document = Map<String, Value>;

fn required(document: &Document, field: &str) -> Result<String, ValidationError> {
    match document.get(field) {
        Some(Value::String(text)) if !trim(text).is_empty() => Ok(text.clone()),
        _ => malformed(format_args!("{field} must be a non-empty string")),
    }
}

fn optional(document: &Document, field: &str) -> Result<Option<String>, ValidationError> {
    match document.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok((!text.is_empty()).then(|| text.clone())),
        Some(_) => malformed(format_args!("{field} must be a string")),
    }
}

fn token_uri(document: &Document) -> Result<String, ValidationError> {
    let Some(stated) = optional(document, "token_uri")? else {
        return Ok(TOKEN_URIS[0].to_owned());
    };
    let Ok(url) = Url::parse(&stated) else {
        return malformed("token_uri must be a Google OAuth token endpoint");
    };
    let normalized = format!("{}{}", url.origin().ascii_serialization(), url.path());
    let is_empty = |part: Option<&str>| part.unwrap_or_default().is_empty();
    if !is_empty(url.query()) || !is_empty(url.fragment()) || !TOKEN_URIS.contains(&normalized.as_str()) {
        return malformed(format_args!(
            "token_uri {stated} is not an allowed Google OAuth token endpoint"
        ));
    }
    Ok(normalized)
}

/// The base64 of a PKCS #8 key in PEM.
fn pem_body(pem: &str) -> Option<String> {
    let body = trim(pem).strip_prefix("-----BEGIN PRIVATE KEY-----")?;
    let body = body.strip_suffix("-----END PRIVATE KEY-----")?;
    let body: String = body.split_whitespace().collect();
    (!body.is_empty()).then_some(body)
}

/// `typeof`.
fn type_name(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Null | Value::Array(_) | Value::Object(_)) => "object",
    }
}

impl VertexCredentials {
    /// `parseVertexCredentials`.
    pub fn parse(raw: &str) -> Result<Self, ValidationError> {
        let document = match parse_as_js(raw) {
            Ok(Value::Object(document)) => document,
            Ok(_) => return malformed("must be a JSON object"),
            Err(_) => return malformed("must be the JSON document of application_default_credentials.json"),
        };
        let document = &document;
        if let Some(universe) = optional(document, "universe_domain")?
            && universe != DEFAULT_UNIVERSE_DOMAIN
        {
            return malformed(format_args!("universe_domain {universe} is not supported"));
        }
        let kind = document.get("type");
        let identity = match kind.and_then(Value::as_str) {
            Some("authorized_user") => Identity::AuthorizedUser {
                quota_project_id: optional(document, "quota_project_id")?,
                client_id: required(document, "client_id")?,
                client_secret: required(document, "client_secret")?,
                refresh_token: required(document, "refresh_token")?,
            },
            Some("service_account") => {
                let Some(private_key) = pem_body(&required(document, "private_key")?) else {
                    return malformed("private_key must be a PKCS #8 PEM key");
                };
                Identity::ServiceAccount {
                    private_key,
                    private_key_id: optional(document, "private_key_id")?,
                    project_id: optional(document, "project_id")?,
                    client_email: required(document, "client_email")?,
                }
            }
            other => {
                return malformed(format_args!(
                    "type must be authorized_user or service_account, got {}",
                    other.unwrap_or(type_name(kind))
                ));
            }
        };
        Ok(Self {
            identity,
            token_uri: token_uri(document)?,
        })
    }

    /// `credentialsProjectId`.
    pub fn project_id(&self) -> Option<&str> {
        match &self.identity {
            Identity::AuthorizedUser { quota_project_id, .. } => quota_project_id.as_deref(),
            Identity::ServiceAccount { project_id, .. } => project_id.as_deref(),
        }
    }

    /// `credentialsRequestHeaders`. Requests with the credentials of a user are
    /// billed to the project in this header; without one Google answers 403,
    /// so credentials that name none get `project_id`.
    /// <https://cloud.google.com/docs/authentication/rest#set-billing-project>
    pub fn set_headers(&self, headers: &mut HttpHeaders, project_id: &str) {
        if let Identity::AuthorizedUser { quota_project_id, .. } = &self.identity {
            headers.set("x-goog-user-project", quota_project_id.as_deref().unwrap_or(project_id));
        }
    }

    /// `serviceAccountAssertion`.
    fn assertion(&self, email: &str, key: &str, key_id: Option<&str>, now_seconds: i64) -> Result<String> {
        let key = decode_forgiving_base64(key).context("The private key of the service account is not valid base64")?;
        let key = RsaKeyPair::from_pkcs8(&key)
            .map_err(|error| anyhow!("The private key of the service account was rejected: {error}"))?;
        let mut header = json!({ "alg": "RS256", "typ": "JWT" });
        if let Some(key_id) = key_id {
            header["kid"] = key_id.into();
        }
        let claims = json!({
            "iss": email,
            "scope": CLOUD_PLATFORM_SCOPE,
            "aud": self.token_uri,
            "iat": now_seconds,
            "exp": now_seconds + JWT_LIFETIME_SECONDS,
        });
        let [header, claims] = [header, claims].map(|part| encode_base64url(part.to_string().as_bytes()));
        let input = format!("{header}.{claims}");
        let mut signature = vec![0; key.public_modulus_len()];
        key.sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            input.as_bytes(),
            &mut signature,
        )
        .map_err(|_| anyhow!("The assertion of the service account could not be signed"))?;
        Ok(format!("{input}.{}", encode_base64url(&signature)))
    }

    /// `tokenRequestBody`.
    fn token_request(&self, now_seconds: i64) -> Result<String> {
        let mut form = Serializer::new(String::new());
        match &self.identity {
            // https://developers.google.com/identity/protocols/oauth2/web-server#offline
            Identity::AuthorizedUser {
                client_id,
                client_secret,
                refresh_token,
                ..
            } => form
                .append_pair("grant_type", "refresh_token")
                .append_pair("client_id", client_id)
                .append_pair("client_secret", client_secret)
                .append_pair("refresh_token", refresh_token),
            // https://developers.google.com/identity/protocols/oauth2/service-account#httprest
            Identity::ServiceAccount {
                client_email,
                private_key,
                private_key_id,
                ..
            } => {
                let assertion = self.assertion(client_email, private_key, private_key_id.as_deref(), now_seconds)?;
                form.append_pair("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer")
                    .append_pair("assertion", &assertion)
            }
        };
        Ok(form.finish())
    }

    /// `mintAccessToken`.
    pub async fn mint(&self, fetcher: &dyn Fetcher, now: i64) -> Result<AccessToken> {
        let body = self.token_request(now.div_euclid(1000))?;
        let headers = [
            ("content-type", "application/x-www-form-urlencoded"),
            ("accept", "application/json"),
        ];
        let request = FetchRequest {
            url: self.token_uri.clone(),
            method: "POST".to_owned(),
            headers: headers.map(|(name, value)| (name.to_owned(), value.to_owned())).into(),
            body: Some(RequestBody::Bytes(body.into())),
        };
        let response = fetcher.fetch(request).await?;
        let head = ResponseHead {
            status: response.status,
            headers: HttpHeaders::from_response(&response.headers),
        };
        if !head.is_success() {
            let body = parse_buffered_body(response.body.collect().await?, head.content_type());
            return Err(TokenExchangeError { head, body }.into());
        }
        let text = response.body.text().await?;
        let payload = parse_as_js(&text).with_context(|| {
            let status = head.status;
            format!("Google OAuth token exchange returned a non-JSON body (HTTP {status}): {text}")
        })?;
        let token = payload.get("access_token").and_then(Value::as_str);
        let expires_in = payload.get("expires_in").and_then(read_finite);
        match (token, expires_in) {
            (Some(token), Some(expires_in)) if !token.is_empty() && expires_in > 0.0 => Ok(AccessToken {
                token: token.to_owned(),
                expires_at: now as f64 + expires_in * 1000.0,
            }),
            _ => bail!("Google OAuth token exchange returned invalid token payload: {text}"),
        }
    }
}

/// `VertexTokenExchangeError`: Google refused the credentials.
#[derive(Debug, thiserror::Error)]
#[error("Google OAuth token exchange failed with HTTP {}: {}", .head.status, body_snippet(.body))]
pub struct TokenExchangeError {
    pub head: ResponseHead,
    pub body: BufferedHttpBody,
}
