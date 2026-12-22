//! Tavily. Port of `gateway/web-search/src/backends/tavily.ts`.

use std::collections::HashSet;

use floway_gateway_repo::time::iso_string;
use floway_json::string::trim;
use floway_json::{Json, JsonObject, ObjectExt as _, json, json_object};

use super::{
    DateFilter, chinese, date_filter, error_code, error_message, fetch, is_ok, json as read_json, page, request,
    trimmed, unless_blank, validate_query,
};
use crate::backend::WebSearchBackend;
use crate::domain_normalize::{extract_url_hostname, normalize_domain_list};
use crate::types::{
    BackendError, DEFAULT_WEB_SEARCH_RESULT_COUNT, ErrorCode, FetchedPages, ImageResult, PageFailure, SearchRequest,
    SearchResult,
};

const SEARCH_URL: &str = "https://api.tavily.com/search";
/// Takes several URLs in one request.
/// <https://docs.tavily.com/documentation/api-reference/extract>
const EXTRACT_URL: &str = "https://api.tavily.com/extract";

/// ISO 639-1 codes, `zh-cn` and `zh-tw`.
/// <https://docs.tavily.com/documentation/api-reference/endpoint/search>
fn language(tag: &str) -> Option<String> {
    let tag = trim(tag).replace('_', "-").to_lowercase();
    if let Some(chinese) = chinese(&tag) {
        return Some(chinese.to_owned());
    }
    let primary = tag.split('-').next()?;
    (primary.len() == 2 && primary.bytes().all(|b| b.is_ascii_lowercase())).then(|| primary.to_owned())
}

fn search_body(request: &SearchRequest, query: String, limit: usize, images: bool) -> JsonObject {
    // An empty list would be a filter that nothing passes.
    let domains = |list: Option<&[String]>| {
        let list = normalize_domain_list(list);
        (!list.is_empty()).then(|| Json::array(list.into_iter().map(Json::from).collect()))
    };
    let country = request.user_location.country.as_deref().map(trim);
    let mut body = json_object! {
        "query": query,
        "max_results": limit as u64,
        "country"?: country.filter(|country| !country.is_empty()),
        "language"?: request.language.as_deref().and_then(language),
        "include_domains"?: domains(request.allowed_domains.as_deref()),
        "exclude_domains"?: domains(request.blocked_domains.as_deref()),
        "include_images"?: images.then_some(true),
        "include_image_descriptions"?: images.then_some(true),
    };
    // Dates or a range relative to now, never both.
    match date_filter(request) {
        None => {}
        Some(DateFilter::Relative(range)) => body.set("time_range", range),
        Some(DateFilter::Range { after, before }) => {
            // As `toISOString().slice(0, 10)`, whatever the year.
            for (name, at) in [("start_date", after), ("end_date", before)] {
                if let Some(at) = at {
                    body.set(name, &iso_string(at)[..10]);
                }
            }
        }
    }
    body
}

fn headers(authorization: &str) -> [(&str, &str); 2] {
    [("authorization", authorization), ("content-type", "application/json")]
}

/// The answer's results and images.
async fn execute(
    backend: &WebSearchBackend,
    search: &SearchRequest,
    limit: usize,
    images: bool,
) -> Result<(Vec<Json>, Option<Json>), BackendError> {
    let query = validate_query(&search.query)?;
    let body = search_body(search, query, limit, images).into();
    let authorization = format!("Bearer {}", backend.api_key);
    let sent = request("POST", SEARCH_URL, &headers(&authorization), Some(&body));
    let unavailable = |message: String| BackendError::unavailable(message);
    let response = fetch(backend.fetcher.as_ref(), sent).await.map_err(unavailable)?;
    if !is_ok(&response) {
        let status = response.status;
        let message = error_message(response).await.map_err(unavailable)?;
        let message = message.unwrap_or_else(|| {
            match status {
                429 => "Tavily rate limited the request.",
                400 => "Tavily rejected the search query.",
                413 => "Tavily rejected the request as too large.",
                _ => "Tavily search failed.",
            }
            .to_owned()
        });
        return Err(BackendError::new(error_code(status), message));
    }
    let payload = read_json(response).await.map_err(unavailable)?;
    // Another shape is an outage, not an empty result.
    let Some(results) = payload.get("results").and_then(Json::as_array) else {
        return Err(BackendError::unavailable(
            "Tavily returned an unexpected payload shape; check provider status.",
        ));
    };
    Ok((results.to_vec(), payload.get("images").cloned()))
}

fn limit(search: &SearchRequest) -> usize {
    search.max_results.unwrap_or(DEFAULT_WEB_SEARCH_RESULT_COUNT)
}

pub(crate) async fn search(
    backend: &WebSearchBackend,
    search: &SearchRequest,
) -> Result<Vec<SearchResult>, BackendError> {
    let (results, _) = execute(backend, search, limit(search), false).await?;
    let results = results.iter().filter_map(|value| {
        Some(SearchResult {
            source: value.get("url")?.as_str()?.to_owned(),
            title: value.get("title")?.as_str()?.to_owned(),
            page_age: unless_blank(value, "published_date"),
            content: trimmed(value, "content").map(str::to_owned),
        })
    });
    Ok(results.take(limit(search)).collect())
}

pub(crate) async fn search_images(
    backend: &WebSearchBackend,
    search: &SearchRequest,
) -> Result<Vec<ImageResult>, BackendError> {
    let limit = limit(search);
    let (results, images) = execute(backend, search, limit, true).await?;
    // Those of a result come first because they tell the page they are on.
    let of_results = results.iter().flat_map(|result| {
        let images = result.get("images").and_then(Json::as_array).unwrap_or_default();
        let (page, title) = (trimmed(result, "url"), trimmed(result, "title"));
        images.iter().map(move |image| (image, page, title))
    });
    let others = images.as_ref().and_then(Json::as_array).unwrap_or_default();
    let others = others.iter().map(|image| (image, None, None));
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for (image, page, title) in of_results.chain(others) {
        let url = match image.as_str() {
            Some(url) => url,
            None => match image.get("url").and_then(Json::as_str) {
                Some(url) => url,
                None => continue,
            },
        };
        let url = trim(url);
        if found.len() < limit && !url.is_empty() && seen.insert(url.to_owned()) {
            found.push(ImageResult {
                image_url: url.to_owned(),
                source_url: page.map(str::to_owned),
                title: title.map(str::to_owned),
                domain: extract_url_hostname(page.unwrap_or(url)),
                description: trimmed(image, "description").map(str::to_owned),
            });
        }
    }
    Ok(found)
}

pub(crate) async fn fetch_pages(
    backend: &WebSearchBackend,
    urls: &[String],
    max_bytes: usize,
) -> Result<FetchedPages, BackendError> {
    let body = json!({
        "urls": urls.iter().map(|url| Json::from(url.as_str())).collect::<Vec<_>>(),
        "extract_depth": "basic",
        "format": "markdown",
    });
    let authorization = format!("Bearer {}", backend.api_key);
    let sent = request("POST", EXTRACT_URL, &headers(&authorization), Some(&body));
    let unavailable = |message: String| BackendError::unavailable(message);
    let response = fetch(backend.fetcher.as_ref(), sent).await.map_err(unavailable)?;
    if !is_ok(&response) {
        let status = response.status;
        let message = error_message(response).await.map_err(unavailable)?;
        let message = message.unwrap_or_else(|| format!("Tavily extract failed (HTTP {status})."));
        return Err(BackendError::new(error_code(status), message));
    }
    let payload = read_json(response).await.map_err(unavailable)?;
    if payload.as_object().is_none() {
        return Err(BackendError::unavailable(
            "Tavily extract returned an unexpected payload.",
        ));
    }
    let list = |name: &str| payload.get(name).and_then(Json::as_array);
    let (results, failed) = (list("results"), list("failed_results"));
    // Either may be missing, but not both.
    if results.is_none() && failed.is_none() {
        return Err(BackendError::unavailable(
            "Tavily extract returned an unexpected payload shape; check provider status.",
        ));
    }
    let text = |entry: &Json, name: &str| {
        let text = entry.get(name).and_then(Json::as_str);
        text.filter(|text| !text.is_empty()).map(str::to_owned)
    };
    let url = |entry: &Json| entry.get("url").and_then(Json::as_str).map(str::to_owned);
    let pages = results.unwrap_or_default().iter().filter_map(|entry| {
        let content = text(entry, "raw_content").unwrap_or_default();
        Some(page(url(entry)?, text(entry, "title"), &content, max_bytes))
    });
    let failures = failed.unwrap_or_default().iter().filter_map(|entry| {
        Some(PageFailure {
            url: url(entry)?,
            code: ErrorCode::Unavailable,
            message: text(entry, "error"),
        })
    });
    Ok(FetchedPages {
        pages: pages.collect(),
        failures: failures.collect(),
    })
}
