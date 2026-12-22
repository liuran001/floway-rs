//! The backends' APIs, and what they have in common. Port of
//! `gateway/web-search/src/backends`.

pub(crate) mod jina;
pub(crate) mod microsoft_web_iq;
pub(crate) mod tavily;

use std::time::Duration;

use floway_http::{FetchRequest, Fetcher, HttpResponse, RequestBody};
use floway_json::Json;
use floway_json::string::{length, to_well_formed, trim};
use futures_util::StreamExt as _;

use crate::types::{BackendError, ErrorCode, FetchedPage, SearchRequest};

const MAX_QUERY_LENGTH: usize = 1000;
const RETRY_DELAYS: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];
/// What is read of an error body at most.
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;

fn request(method: &str, url: impl Into<String>, headers: &[(&str, &str)], body: Option<&Json>) -> FetchRequest {
    let body = body.map(|body| body.stringify().expect("the body holds no spilled text"));
    FetchRequest {
        url: url.into(),
        method: method.to_owned(),
        headers: headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
        body: body.map(|body| RequestBody::Bytes(body.into())),
    }
}

/// `fetchWithRetry`: again after a while when the backend is busy or broken.
async fn fetch_with_retry(fetcher: &dyn Fetcher, request: FetchRequest) -> Result<HttpResponse, String> {
    for delay in RETRY_DELAYS {
        let response = fetch(fetcher, request.clone()).await?;
        if !matches!(response.status, 429 | 500 | 502 | 503 | 504) {
            return Ok(response);
        }
        drop(response);
        tokio::time::sleep(delay).await;
    }
    fetch(fetcher, request).await
}

async fn fetch(fetcher: &dyn Fetcher, request: FetchRequest) -> Result<HttpResponse, String> {
    fetcher.fetch(request).await.map_err(|error| error.to_string())
}

fn is_ok(response: &HttpResponse) -> bool {
    (200..300).contains(&response.status)
}

fn decode(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// `response.json()`.
async fn json(response: HttpResponse) -> Result<Json, String> {
    let bytes = response.body.collect().await.map_err(|error| error.to_string())?;
    floway_json::parse(&decode(&bytes)).map_err(|error| format!("The response is not valid JSON: {error}"))
}

fn error_code(status: u16) -> ErrorCode {
    match status {
        429 => ErrorCode::TooManyRequests,
        413 => ErrorCode::RequestTooLarge,
        400 => ErrorCode::InvalidToolInput,
        _ => ErrorCode::Unavailable,
    }
}

/// `extractWebSearchBackendErrorMessage`: the message in an error body, or all
/// of it.
async fn error_message(response: HttpResponse) -> Result<Option<String>, String> {
    let mut stream = response.body.into_stream();
    let mut bytes = Vec::new();
    while bytes.len() < MAX_ERROR_BODY_BYTES
        && let Some(chunk) = stream.next().await
    {
        bytes.extend_from_slice(&chunk.map_err(|error| error.to_string())?);
    }
    bytes.truncate(MAX_ERROR_BODY_BYTES);
    let text = decode(&bytes);
    if text.is_empty() {
        return Ok(None);
    }
    let Ok(body) = floway_json::parse(&text) else {
        return Ok(Some(text));
    };
    let field = |name: &str| body.get(name).and_then(Json::as_str);
    let message = field("detail")
        .or_else(|| field("error"))
        .or_else(|| body.get("error")?.get("message")?.as_str())
        .or_else(|| field("message"))
        // Microsoft Web IQ says it for people in `userMessage` and for
        // diagnosis in `technicalDetails`.
        .or_else(|| field("userMessage"))
        .or_else(|| field("technicalDetails"));
    Ok(Some(message.map_or_else(|| text.clone(), str::to_owned)))
}

/// `validateWebSearchQuery`: the query as it is sent.
fn validate_query(query: &str) -> Result<String, BackendError> {
    let query = trim(query);
    if query.is_empty() {
        return Err(BackendError::new(
            ErrorCode::InvalidToolInput,
            "Search query must not be empty.",
        ));
    }
    if length(query) > MAX_QUERY_LENGTH {
        return Err(BackendError::new(
            ErrorCode::QueryTooLong,
            "Search query must be at most 1000 characters.",
        ));
    }
    Ok(to_well_formed(query).into_owned())
}

/// A text field that is not blank, trimmed.
fn trimmed<'v>(value: &'v Json, name: &str) -> Option<&'v str> {
    value.get(name)?.as_str().map(trim).filter(|text| !text.is_empty())
}

/// A text field that is not blank, as it is.
fn unless_blank(value: &Json, name: &str) -> Option<String> {
    let text = value.get(name)?.as_str()?;
    (!trim(text).is_empty()).then(|| text.to_owned())
}

/// ISO 3166-1 alpha-2, in the case it came in.
fn country(request: &SearchRequest) -> Option<&str> {
    let country = trim(request.user_location.country.as_deref()?);
    (country.len() == 2 && country.bytes().all(|b| b.is_ascii_alphabetic())).then_some(country)
}

/// `resolveWebSearchDateFilter`.
enum DateFilter {
    Range { after: Option<i64>, before: Option<i64> },
    Relative(&'static str),
}

fn date_filter(request: &SearchRequest) -> Option<DateFilter> {
    let (after, before) = (request.published_after, request.published_before);
    if after.is_some() || before.is_some() {
        return Some(DateFilter::Range { after, before });
    }
    request.recency_days.map(|days| {
        DateFilter::Relative(if days <= 1.0 {
            "day"
        } else if days <= 7.0 {
            "week"
        } else if days <= 30.0 {
            "month"
        } else {
            "year"
        })
    })
}

/// Chinese by script, or `None`, of a normalized tag.
fn chinese(language: &str) -> Option<&'static str> {
    if matches!(language, "zh" | "zh-hans" | "zh-cn" | "zh-sg") || language.starts_with("zh-hans-") {
        Some("zh-cn")
    } else if matches!(language, "zh-hant" | "zh-tw" | "zh-hk" | "zh-mo") || language.starts_with("zh-hant-") {
        Some("zh-tw")
    } else {
        None
    }
}

/// `truncateUtf8`: a page cut to `max_bytes`, never within a character.
fn page(url: String, title: Option<String>, content: &str, max_bytes: usize) -> FetchedPage {
    let well_formed = to_well_formed(content);
    let truncated = well_formed.len() > max_bytes;
    FetchedPage {
        url,
        title,
        content: if truncated {
            well_formed[..well_formed.floor_char_boundary(max_bytes)].to_owned()
        } else {
            content.to_owned()
        },
        truncated,
        full_content_bytes: well_formed.len(),
    }
}

/// Why one page of several could not be read.
struct ReadFailure {
    /// 0 when nothing came back.
    status: u16,
    message: String,
}

/// Failures of the backend rather than of the pages, all of them, are one
/// failure.
fn all_unreachable<'f>(failures: impl IntoIterator<Item = Option<&'f ReadFailure>>) -> Option<BackendError> {
    let mut first = None;
    for failure in failures {
        let failure = failure.filter(|failure| failure.status == 0 || failure.status >= 500)?;
        first.get_or_insert(failure);
    }
    first.map(|failure| BackendError::unavailable(failure.message.clone()))
}
