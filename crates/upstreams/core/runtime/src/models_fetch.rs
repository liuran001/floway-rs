//! Reads an upstream's model listing. Port of
//! `upstreams/core/runtime/src/models-fetch.ts`.

use anyhow::{Result, anyhow};
use floway_http::{BoxError, HttpError, HttpHeaders, HttpResponse};
use floway_json::{parse_as_js, string};
use serde::Serialize;
use serde_json::Value;

/// `UpstreamModelsFailureResponse`: a refusal as the dashboard shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpstreamModelsFailureResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

const MAX_FAILURE_BODY_LENGTH: usize = 12_288;

fn display_failure_body(body: &str) -> String {
    let display = parse_as_js(body)
        .and_then(|value| serde_json::to_string_pretty(&value))
        .unwrap_or_else(|_| body.to_owned());
    match string::truncated(&display, MAX_FAILURE_BODY_LENGTH) {
        Some(start) => format!("{start}…"),
        None => display,
    }
}

/// The listing's answer, when it was not a success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListingRefusal {
    pub status: u16,
    pub headers: HttpHeaders,
    pub body: String,
}

#[derive(Debug, thiserror::Error)]
#[error("Upstream model listing failed")]
pub struct UpstreamModelsUnavailableError {
    pub response: Option<ListingRefusal>,
    pub display: Option<UpstreamModelsFailureResponse>,
    #[source]
    pub source: Option<BoxError>,
}

impl UpstreamModelsUnavailableError {
    pub fn answered(status: u16, headers: HttpHeaders, body: String) -> Self {
        Self {
            display: Some(UpstreamModelsFailureResponse {
                status,
                headers: headers.to_wire(),
                body: display_failure_body(&body),
            }),
            response: Some(ListingRefusal { status, headers, body }),
            source: None,
        }
    }

    pub fn failed(source: impl Into<BoxError>) -> Self {
        Self {
            response: None,
            display: None,
            source: Some(source.into()),
        }
    }
}

/// `fetchUpstreamModels`: what `parse` makes of a listing. `None` refuses its
/// shape.
pub async fn fetch_upstream_models<T>(
    fetch: impl Future<Output = Result<HttpResponse, HttpError>>,
    parse: impl FnOnce(Value) -> Option<T>,
) -> Result<T> {
    let response = fetch.await.map_err(UpstreamModelsUnavailableError::failed)?;
    let (status, headers) = (response.status, HttpHeaders::from_response(&response.headers));
    let body = response.body.collect().await;
    let text = |bytes: &[u8]| {
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
        String::from_utf8_lossy(bytes).into_owned()
    };
    if !(200..300).contains(&status) {
        return Err(UpstreamModelsUnavailableError::answered(status, headers, text(&body?)).into());
    }
    let body = body.map_err(UpstreamModelsUnavailableError::failed)?;
    let parsed = parse_as_js(&text(&body)).map_err(UpstreamModelsUnavailableError::failed)?;
    Ok(parse(parsed)
        .ok_or_else(|| UpstreamModelsUnavailableError::failed(anyhow!("Invalid /models response shape")))?)
}
