//! Microsoft Web IQ. Port of
//! `gateway/web-search/src/backends/microsoft-web-iq.ts`.

use floway_gateway_repo::time::iso_string;
use floway_http::HttpResponse;
use floway_json::string::trim;
use floway_json::{Json, js_number_string, json};
use futures_util::future::join_all;

use super::{
    DateFilter, ReadFailure, all_unreachable, country, date_filter, error_code, error_message, fetch_with_retry, is_ok,
    json as read_json, page, request, trimmed, unless_blank, validate_query,
};
use crate::backend::WebSearchBackend;
use crate::domain_normalize::{extract_url_hostname, normalize_domain_list};
use crate::types::{
    BackendError, DEFAULT_WEB_SEARCH_RESULT_COUNT, ErrorCode, FetchedPage, FetchedPages, ImageResult, PageFailure,
    SearchRequest, SearchResult,
};

/// <https://learn.microsoft.com/en-us/web-iq/reference/web-search>
const SEARCH_URL: &str = "https://api.microsoft.ai/v3/search/web";
/// <https://learn.microsoft.com/en-us/web-iq/reference/image-search>
const IMAGE_SEARCH_URL: &str = "https://api.microsoft.ai/v3/search/images";
const IMAGE_MAX_RESULTS: usize = 30;
/// Reads one page per request.
/// <https://learn.microsoft.com/en-us/web-iq/reference/browse>
const BROWSE_URL: &str = "https://api.microsoft.ai/v3/browse";
const BROWSE_DEFAULT_MAX_LENGTH: usize = 50_000;
const BROWSE_MAX_LENGTH: usize = 500_000;

fn language(request: &SearchRequest) -> Option<String> {
    let primary = trim(request.language.as_deref()?)
        .split(['-', '_'])
        .next()?
        .to_lowercase();
    (primary.len() == 2 && primary.bytes().all(|b| b.is_ascii_lowercase())).then_some(primary)
}

fn location(request: &SearchRequest) -> Option<String> {
    let at = request.user_location.coordinates?;
    if !((-90.0..=90.0).contains(&at.latitude) && (-180.0..=180.0).contains(&at.longitude)) {
        return None;
    }
    let (latitude, longitude) = (js_number_string(at.latitude)?, js_number_string(at.longitude)?);
    Some(format!("lat:{latitude};long:{longitude}"))
}

/// A range relative to now, or whole seconds of UTC with `..` for an open
/// boundary.
fn freshness(request: &SearchRequest) -> Option<String> {
    Some(match date_filter(request)? {
        DateFilter::Relative(range) => range.to_owned(),
        DateFilter::Range { after, before } => {
            let boundary = |at: Option<i64>| match at {
                None => "..".to_owned(),
                Some(at) => {
                    let text = iso_string(at);
                    format!("{}Z", &text[..text.len() - ".000Z".len()])
                }
            };
            format!("{}/{}", boundary(after), boundary(before))
        }
    })
}

async fn post(backend: &WebSearchBackend, url: &str, body: &Json) -> Result<HttpResponse, String> {
    let headers = [("content-type", "application/json"), ("x-apikey", &backend.api_key)];
    let sent = request("POST", url, &headers, Some(body));
    fetch_with_retry(backend.fetcher.as_ref(), sent).await
}

pub(crate) async fn search(
    backend: &WebSearchBackend,
    search: &SearchRequest,
) -> Result<Vec<SearchResult>, BackendError> {
    let mut query = validate_query(&search.query)?;
    for (prefix, domains) in [("site:", &search.allowed_domains), ("-site:", &search.blocked_domains)] {
        for domain in normalize_domain_list(domains.as_deref()) {
            query += &format!(" {prefix}{domain}");
        }
    }
    let limit = search.max_results.unwrap_or(DEFAULT_WEB_SEARCH_RESULT_COUNT);
    let body = json!({
        "query": query,
        "count": limit as u64,
        "contentFormat": "passage",
        "region"?: country(search).map(str::to_uppercase),
        "language"?: language(search),
        "location"?: location(search),
        "freshness"?: freshness(search),
    });
    let unavailable = |message: String| BackendError::unavailable(message);
    let response = post(backend, SEARCH_URL, &body).await.map_err(unavailable)?;
    if !is_ok(&response) {
        let status = response.status;
        let message = error_message(response).await.map_err(unavailable)?;
        let message = message.unwrap_or_else(|| {
            match status {
                429 => "Microsoft Web IQ rate limited the request.",
                400 => "Microsoft Web IQ rejected the search query.",
                413 => "Microsoft Web IQ rejected the request as too large.",
                _ => "Microsoft Web IQ search failed.",
            }
            .to_owned()
        });
        return Err(BackendError::new(error_code(status), message));
    }
    let payload = read_json(response).await.map_err(unavailable)?;
    // Another shape is an outage, not an empty result.
    let Some(results) = payload.get("webResults").and_then(Json::as_array) else {
        return Err(BackendError::unavailable(
            "Microsoft Web IQ returned an unexpected payload shape; check provider status.",
        ));
    };
    let results = results.iter().filter_map(|value| {
        Some(SearchResult {
            source: value.get("url")?.as_str()?.to_owned(),
            title: value.get("title")?.as_str()?.to_owned(),
            page_age: unless_blank(value, "lastUpdatedAt").or_else(|| unless_blank(value, "crawledAt")),
            content: trimmed(value, "content").map(str::to_owned),
        })
    });
    Ok(results.take(limit).collect())
}

pub(crate) async fn search_images(
    backend: &WebSearchBackend,
    search: &SearchRequest,
) -> Result<Vec<ImageResult>, BackendError> {
    let query = validate_query(&search.query)?;
    let limit = search.max_results.unwrap_or(DEFAULT_WEB_SEARCH_RESULT_COUNT);
    let body = json!({
        "query": query,
        "maxResults": limit.min(IMAGE_MAX_RESULTS) as u64,
        "region"?: country(search).map(str::to_uppercase),
        "language"?: language(search),
    });
    let unavailable = |message: String| BackendError::unavailable(message);
    let response = post(backend, IMAGE_SEARCH_URL, &body).await.map_err(unavailable)?;
    if !is_ok(&response) {
        let status = response.status;
        let message = error_message(response).await.map_err(unavailable)?;
        let message = message.unwrap_or_else(|| format!("Microsoft Web IQ image search failed (HTTP {status})."));
        return Err(BackendError::new(error_code(status), message));
    }
    let payload = read_json(response).await.map_err(unavailable)?;
    let Some(images) = payload.get("imageResults").and_then(Json::as_array) else {
        return Err(BackendError::unavailable(
            "Microsoft Web IQ image search returned an unexpected payload shape; check provider status.",
        ));
    };
    let images = images.iter().filter_map(|value| {
        let url = trimmed(value, "url")?;
        let page = trimmed(value, "hostPageUrl");
        let domain = trimmed(value, "domain").map(str::to_owned);
        Some(ImageResult {
            image_url: url.to_owned(),
            source_url: page.map(str::to_owned),
            title: trimmed(value, "title").map(str::to_owned),
            domain: domain.or_else(|| extract_url_hostname(page.unwrap_or(url))),
            description: trimmed(value, "caption").map(str::to_owned),
        })
    });
    Ok(images.take(limit).collect())
}

enum Browsed {
    Page(FetchedPage),
    /// It was not cached, and a crawl has begun. A later turn may ask again.
    Pending,
    Failed(ReadFailure),
}

async fn browse(backend: &WebSearchBackend, url: &str, max_bytes: usize) -> Browsed {
    let read = async {
        let body = json!({
            "url": url,
            "maxLength": max_bytes.clamp(BROWSE_DEFAULT_MAX_LENGTH, BROWSE_MAX_LENGTH) as u64,
            "liveCrawl": "fallback",
            "contentFormat": "markdown",
            "renderDynamicPages": true,
        });
        let response = post(backend, BROWSE_URL, &body).await?;
        let status = response.status;
        if status == 202 {
            return Ok(Browsed::Pending);
        }
        if !is_ok(&response) {
            let message = error_message(response).await?;
            let message = message.unwrap_or_else(|| format!("HTTP {status}"));
            return Ok(Browsed::Failed(ReadFailure { status, message }));
        }
        let payload = read_json(response).await?;
        let text = |name: &str| payload.get(name).and_then(Json::as_str);
        Ok(match text("url") {
            Some(url) => Browsed::Page(page(
                url.to_owned(),
                text("title").map(str::to_owned),
                text("content").unwrap_or_default(),
                max_bytes,
            )),
            None => Browsed::Failed(ReadFailure {
                status,
                message: "Microsoft Web IQ browse returned an unexpected payload.".to_owned(),
            }),
        })
    };
    let read: Result<_, String> = read.await;
    read.unwrap_or_else(|message| Browsed::Failed(ReadFailure { status: 0, message }))
}

pub(crate) async fn fetch_pages(
    backend: &WebSearchBackend,
    urls: &[String],
    max_bytes: usize,
) -> Result<FetchedPages, BackendError> {
    let outcomes = join_all(urls.iter().map(|url| browse(backend, url, max_bytes))).await;
    let failures = outcomes.iter().map(|outcome| match outcome {
        Browsed::Failed(failure) => Some(failure),
        _ => None,
    });
    if let Some(error) = all_unreachable(failures) {
        return Err(error);
    }
    let mut fetched = FetchedPages::default();
    for (url, outcome) in urls.iter().zip(outcomes) {
        let (code, message) = match outcome {
            Browsed::Page(page) => {
                fetched.pages.push(page);
                continue;
            }
            Browsed::Pending => (ErrorCode::Unavailable, "live crawl pending".to_owned()),
            // Too many crawls on demand.
            Browsed::Failed(ReadFailure { status: 430, message }) => (ErrorCode::TooManyRequests, message),
            Browsed::Failed(ReadFailure { status, message }) => (error_code(status), message),
        };
        fetched.failures.push(PageFailure {
            url: url.clone(),
            code,
            message: Some(message),
        });
    }
    Ok(fetched)
}
