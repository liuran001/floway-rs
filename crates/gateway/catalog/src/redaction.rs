//! Keeps credentials an upstream echoes out of what a failed refresh shows and
//! stores. Port of `withRedactedCredentialEcho` in
//! `gateway/catalog/src/upstreams/models-refresh.ts`.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use floway_http::{BoxFuture, FetchRequest, Fetcher, HttpError, HttpResponse, RequestBody, ResponseBody};
use floway_json::parse_as_js;
use floway_json::string::compare_code_units;
use http::{HeaderMap, HeaderValue};
use serde_json::Value;
use url::form_urlencoded;

const CREDENTIAL_HEADERS: [&str; 4] = ["authorization", "x-api-key", "api-key", "x-goog-api-key"];
const CREDENTIAL_QUERY_WORDS: [&str; 8] = [
    "key",
    "token",
    "secret",
    "password",
    "credential",
    "auth",
    "sig",
    "signature",
];

/// `isCredentialQueryParam`: by a word of the name, in either case style, or
/// two that are written together.
fn is_credential_query_param(name: &str) -> bool {
    let mut words = String::with_capacity(name.len() + 4);
    let mut previous = ' ';
    for character in name.chars() {
        let starts_word = previous.is_ascii_lowercase() || previous.is_ascii_digit();
        if starts_word && character.is_ascii_uppercase() {
            words.push('_');
        }
        words.push(character);
        previous = character;
    }
    let words = words.to_lowercase();
    let lower = name.to_ascii_lowercase();
    let is_joined = |start: &&str| {
        let rest = lower.strip_prefix(*start);
        rest.is_some_and(|rest| rest != "auth" && CREDENTIAL_QUERY_WORDS.contains(&rest))
    };
    words
        .split(['-', '_'])
        .any(|word| CREDENTIAL_QUERY_WORDS.contains(&word))
        || ["xapi", "api", "access", "refresh", "client", "auth"]
            .iter()
            .any(is_joined)
}

/// `encodeURIComponent`.
fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The credentials that went out.
#[derive(Default)]
struct Credentials(Vec<String>);

impl Credentials {
    fn add(&mut self, credential: &str) {
        if !credential.is_empty() && !self.0.iter().any(|known| known == credential) {
            self.0.push(credential.to_owned());
        }
    }

    fn note(&mut self, request: &FetchRequest) {
        if let Ok(url) = url::Url::parse(&request.url) {
            for encoded in [url.username(), url.password().unwrap_or_default()] {
                self.add(encoded);
                for (_, decoded) in form_urlencoded::parse(format!("value={encoded}").as_bytes()) {
                    self.add(&decoded);
                }
            }
            for field in url.query().unwrap_or_default().split('&') {
                let Some((name, value)) = form_urlencoded::parse(field.as_bytes()).next() else {
                    continue;
                };
                if value.is_empty() || !is_credential_query_param(&name) {
                    continue;
                }
                self.add(&value);
                if let Some((_, encoded)) = field.split_once('=') {
                    self.add(encoded);
                }
            }
        }
        let header = |name: &str| {
            let lines = request
                .headers
                .iter()
                .filter(|(known, _)| known.eq_ignore_ascii_case(name));
            lines.map(|(_, value)| value.trim()).collect::<Vec<_>>().join(", ")
        };
        for name in CREDENTIAL_HEADERS {
            let value = header(name);
            self.add(&value);
            if name == "authorization"
                && let Some((_, token)) = value.split_once(char::is_whitespace)
            {
                self.add(token.trim_start());
            }
        }
        if let Some(RequestBody::Bytes(body)) = &request.body
            && let Ok(body) = std::str::from_utf8(body)
        {
            let content_type = header("content-type");
            if content_type.starts_with("application/json") && body.contains("\"refresh_token\"") {
                let body = parse_as_js(body).ok();
                let token = body.as_ref().and_then(|body| body.get("refresh_token")?.as_str());
                self.add(token.unwrap_or_default());
            } else if content_type.starts_with("application/x-www-form-urlencoded") {
                let mut fields = form_urlencoded::parse(body.as_bytes());
                if let Some((_, token)) = fields.find(|(name, _)| name == "refresh_token") {
                    self.add(&token);
                }
            }
        }
    }

    fn redact(&self, text: &str) -> String {
        let spellings = self.0.iter().flat_map(|credential| {
            let quoted = Value::from(credential.as_str()).to_string();
            [
                credential.clone(),
                quoted[1..quoted.len() - 1].to_owned(),
                encode_uri_component(credential),
                form_urlencoded::byte_serialize(credential.as_bytes()).collect(),
            ]
        });
        let mut spellings: Vec<String> = spellings.collect();
        // A longer one may hold a shorter one.
        spellings.sort_by(|left, right| {
            right
                .len()
                .cmp(&left.len())
                .then_with(|| compare_code_units(left, right))
        });
        spellings.dedup();
        spellings
            .iter()
            .fold(text.to_owned(), |text, spelling| text.replace(spelling, "[REDACTED]"))
    }
}

/// Fetches like another, keeping what credentials it sees out of the refusals
/// it returns.
#[derive(Clone)]
pub(crate) struct RedactingFetcher {
    fetcher: Arc<dyn Fetcher>,
    credentials: Arc<Mutex<Credentials>>,
}

impl RedactingFetcher {
    pub fn new(fetcher: Arc<dyn Fetcher>) -> Self {
        Self {
            fetcher,
            credentials: Arc::default(),
        }
    }

    fn credentials(&self) -> MutexGuard<'_, Credentials> {
        self.credentials.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn redact(&self, text: &str) -> String {
        self.credentials().redact(text)
    }
}

impl Fetcher for RedactingFetcher {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            self.credentials().note(&request);
            let response = self.fetcher.fetch(request).await?;
            if (200..300).contains(&response.status) || self.credentials().0.is_empty() {
                return Ok(response);
            }
            let body = response.body.collect().await?;
            let body = String::from_utf8_lossy(&body);
            let body = match parse_as_js(&body) {
                Ok(value) => self.redact(&value.to_string()),
                Err(_) => self.redact(&body),
            };
            let headers = response.headers.iter().map(|(name, value)| {
                let text: String = value.as_bytes().iter().copied().map(char::from).collect();
                let bytes: Vec<u8> = self
                    .redact(&text)
                    .chars()
                    .map(|c| u8::try_from(c).unwrap_or(b'?'))
                    .collect();
                (
                    name.clone(),
                    HeaderValue::from_bytes(&bytes).unwrap_or_else(|_| value.clone()),
                )
            });
            Ok(HttpResponse {
                headers: headers.collect::<HeaderMap>(),
                body: ResponseBody::from_stream(Box::pin(futures_util::stream::iter([Ok(Bytes::from(body))]))),
                ..response
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_known_by_the_names_of_their_parameters() {
        for name in [
            "key",
            "api_key",
            "apiKey",
            "X-Goog-Signature",
            "accesstoken",
            "APIKEY",
            "xapikey",
            "authSig",
            "ClientSecret",
        ] {
            assert!(is_credential_query_param(name), "{name}");
        }
        for name in ["model", "keyboard", "monkey", "apiauth", "tokens", "refresh", ""] {
            assert!(!is_credential_query_param(name), "{name}");
        }
    }

    #[test]
    fn every_spelling_is_redacted() {
        let mut credentials = Credentials::default();
        credentials.note(&FetchRequest {
            url: "https://us%20er:p%2Bw@up.example/v1?api_key=a%2Fb+c&model=plain".into(),
            method: "POST".into(),
            headers: vec![
                ("Authorization".into(), "Bearer  tok\"en".into()),
                ("content-type".into(), "application/json; charset=utf-8".into()),
            ],
            body: Some(RequestBody::Bytes(Bytes::from_static(br#"{"refresh_token":"r1"}"#))),
        });
        let text = r#"us er us%20er us+er p+w p%2Bw a/b c a%2Fb%20c a%2Fb+c tok"en tok\"en Bearer  tok"en r1 plain"#;
        assert_eq!(credentials.redact(text), format!("{}plain", "[REDACTED] ".repeat(12)));
    }
}
