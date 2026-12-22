//! Requests to Ollama's own API, outside of client requests. Port of
//! `upstreams/ollama/runtime/src/fetch.ts`.

use anyhow::{Context as _, Result, bail};
use floway_http::{BoxFuture, FetchRequest, Fetcher, HttpError, HttpResponse, RequestBody};
use floway_json::string::{trim, truncated};
use floway_upstream_shared::url::join_base_and_path;
use serde_json::{Map, Value};

use crate::config::OllamaUpstreamConfig;

/// A GET of `path`, or a POST if there is a body.
pub fn fetch<'f>(
    config: &OllamaUpstreamConfig,
    path: &str,
    body: Option<Value>,
    accept: Option<&str>,
    fetcher: &'f dyn Fetcher,
) -> BoxFuture<'f, Result<HttpResponse, HttpError>> {
    let mut headers = Vec::new();
    if let Some(accept) = accept {
        headers.push(("accept".to_owned(), accept.to_owned()));
    }
    if let Some(key) = &config.api_key {
        headers.push(("authorization".to_owned(), format!("Bearer {key}")));
    }
    if body.is_some() {
        headers.push(("content-type".to_owned(), "application/json".to_owned()));
    }
    fetcher.fetch(FetchRequest {
        url: join_base_and_path(&config.base_url, path),
        method: if body.is_some() { "POST" } else { "GET" }.to_owned(),
        headers,
        body: body.map(|body| RequestBody::Bytes(body.to_string().into())),
    })
}

/// How much of a refusal is shown.
const MAX_REFUSAL_LENGTH: usize = 256;

/// `readOllamaObservation`: the object an account endpoint answers.
pub async fn ask(
    config: &OllamaUpstreamConfig,
    path: &str,
    body: Option<Value>,
    fetcher: &dyn Fetcher,
) -> Result<Map<String, Value>> {
    let response = fetch(config, path, body, Some("application/json"), fetcher).await?;
    let status = response.status;
    let text = response.body.text().await?;
    if !(200..300).contains(&status) {
        let shown = trim(&text);
        let shown = truncated(shown, MAX_REFUSAL_LENGTH).unwrap_or_else(|| shown.to_owned());
        bail!("Ollama {path} returned {status}: {shown}");
    }
    let parsed = floway_json::parse_as_js(&text)
        .with_context(|| format!("Ollama {path} returned a non-JSON body ({status})"))?;
    match parsed {
        Value::Object(answer) => Ok(answer),
        _ => bail!("Ollama {path} returned a non-object body ({status})"),
    }
}
