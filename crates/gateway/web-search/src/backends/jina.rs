//! Jina. Port of `gateway/web-search/src/backends/jina.ts`.

use floway_json::string::trim;
use floway_json::{Json, json};
use futures_util::future::join_all;
use url::form_urlencoded;

use super::{
    ReadFailure, all_unreachable, chinese, country, error_code, error_message, fetch, fetch_with_retry, is_ok,
    json as read_json, page, request, trimmed, unless_blank, validate_query,
};
use crate::backend::WebSearchBackend;
use crate::domain_normalize::{extract_url_hostname, normalize_domain_list};
use crate::types::{
    BackendError, DEFAULT_WEB_SEARCH_RESULT_COUNT, FetchedPage, FetchedPages, ImageResult, PageFailure, SearchRequest,
    SearchResult,
};

const SEARCH_URL: &str = "https://s.jina.ai/";
const READER_URL: &str = "https://r.jina.ai/";

/// Tokens of each result, or Jina sends all of every page. The least it takes,
/// and about what the other backends send. `X-Token-Budget` does nothing here.
/// <https://github.com/jina-ai/reader/blob/a9c8d46c1e4f8a2f4a4fe19e0f154c115d2aa974/src/services/snapshot-formatter.ts>
const MAX_TOKENS_PER_RESULT: &str = "500";
const MAX_COUNT: usize = 20;

/// What `hl` may be, apart from the five made-up `xx-*`.
/// <https://github.com/jina-ai/reader/blob/a9c8d46c1e4f8a2f4a4fe19e0f154c115d2aa974/src/3rd-party/serper-search.ts#L7>
/// <https://github.com/jina-ai/reader/blob/a9c8d46c1e4f8a2f4a4fe19e0f154c115d2aa974/src/api/searcher.ts#L121>
#[rustfmt::skip]
const LANGUAGES: [&str; 145] = [
    "af", "ak", "sq", "am", "ar", "hy", "az", "eu", "be", "bem", "bn", "bh", "bs", "br", "bg", "km",
    "ca", "chr", "ny", "zh-cn", "zh-tw", "co", "hr", "cs", "da", "nl", "en", "eo", "et", "ee", "fo",
    "tl", "fi", "fr", "fy", "gaa", "gl", "ka", "de", "el", "gn", "gu", "ht", "ha", "haw", "iw", "hi",
    "hu", "is", "ig", "id", "ia", "ga", "it", "ja", "jw", "kn", "kk", "rw", "rn", "kg", "ko", "kri",
    "ku", "ckb", "ky", "lo", "la", "lv", "ln", "lt", "loz", "lg", "ach", "mk", "mg", "ms", "ml", "mt",
    "mi", "mr", "mfe", "mo", "mn", "sr-ME", "ne", "pcm", "nso", "no", "nn", "oc", "or", "om", "ps",
    "fa", "pl", "pt", "pt-br", "pt-pt", "pa", "qu", "ro", "rm", "nyn", "ru", "gd", "sr", "sh", "st",
    "tn", "crs", "sn", "sd", "si", "sk", "sl", "so", "es", "es-419", "su", "sw", "sv", "tg", "ta",
    "tt", "te", "th", "ti", "to", "lua", "tum", "tr", "tk", "tw", "ug", "uk", "ur", "uz", "vi", "cy",
    "wo", "xh", "yi", "yo", "zu",
];

fn language(tag: &str) -> Option<String> {
    let tag = trim(tag).replace('_', "-").to_lowercase();
    if tag == "sr-me" {
        return Some("sr-ME".to_owned());
    }
    if let Some(chinese) = chinese(&tag) {
        return Some(chinese.to_owned());
    }
    if tag == "he" || tag.starts_with("he-") {
        return Some("iw".to_owned());
    }
    if LANGUAGES.contains(&tag.as_str()) {
        return Some(tag);
    }
    let primary = tag.split('-').next()?;
    LANGUAGES.contains(&primary).then(|| primary.to_owned())
}

fn search_url(search: &SearchRequest, limit: usize, images: bool) -> Result<String, BackendError> {
    let query = validate_query(&search.query)?;
    let mut params = form_urlencoded::Serializer::new(String::new());
    params.append_pair("q", &query).append_pair("count", &limit.to_string());
    if images {
        params.append_pair("type", "images");
    }
    if let Some(country) = country(search) {
        params.append_pair("gl", &country.to_lowercase());
    }
    if let Some(language) = search.language.as_deref().and_then(language) {
        params.append_pair("hl", &language);
    }
    Ok(format!("{SEARCH_URL}?{}", params.finish()))
}

/// The data of the answer to a search. Jina has no filter for dates, blocked
/// domains and coordinates.
/// <https://github.com/jina-ai/reader/blob/a9c8d46c1e4f8a2f4a4fe19e0f154c115d2aa974/src/api/searcher.ts#L112-L125>
async fn run(
    backend: &WebSearchBackend,
    search: &SearchRequest,
    limit: usize,
    images: bool,
) -> Result<Vec<Json>, BackendError> {
    let url = search_url(search, limit, images)?;
    let authorization = format!("Bearer {}", backend.api_key);
    // Several sites are one header, parted by exactly this.
    let sites = normalize_domain_list(search.allowed_domains.as_deref()).join(", ");
    let mut headers = vec![
        ("authorization", authorization.as_str()),
        ("accept", "application/json"),
        ("x-max-tokens", MAX_TOKENS_PER_RESULT),
    ];
    if !sites.is_empty() {
        headers.push(("x-site", &sites));
    }
    let response = fetch(backend.fetcher.as_ref(), request("GET", url, &headers, None))
        .await
        .map_err(BackendError::unavailable)?;
    let (ok, status) = (is_ok(&response), response.status);
    let envelope = read_json(response).await.ok().and_then(Envelope::read);
    if !ok {
        // No results are an error to Jina.
        if envelope.as_ref().is_some_and(Envelope::is_without_results) {
            return Ok(Vec::new());
        }
        let message = envelope.and_then(|envelope| envelope.text("message").map(str::to_owned));
        let message = message.unwrap_or_else(|| format!("Jina search failed (HTTP {status})."));
        return Err(BackendError::new(error_code(status), message));
    }
    let data = envelope
        .as_ref()
        .and_then(|envelope| envelope.0.get("data")?.as_array());
    data.map(<[Json]>::to_vec).ok_or_else(|| {
        BackendError::unavailable("Jina search returned an unexpected payload shape; check provider status.")
    })
}

/// `JinaEnvelope`: an object with a numeric `code`.
struct Envelope(Json);

impl Envelope {
    fn read(payload: Json) -> Option<Self> {
        payload.get("code")?.as_number()?;
        Some(Self(payload))
    }

    fn text(&self, name: &str) -> Option<&str> {
        self.0.get(name)?.as_str()
    }

    fn is_without_results(&self) -> bool {
        let message = self.text("message").unwrap_or_default().to_ascii_lowercase();
        self.text("name") == Some("AssertionFailureError") && message.contains("no search results")
    }
}

fn limit(search: &SearchRequest) -> usize {
    search
        .max_results
        .unwrap_or(DEFAULT_WEB_SEARCH_RESULT_COUNT)
        .min(MAX_COUNT)
}

pub(crate) async fn search(
    backend: &WebSearchBackend,
    search: &SearchRequest,
) -> Result<Vec<SearchResult>, BackendError> {
    let limit = limit(search);
    let data = run(backend, search, limit, false).await?;
    let results = data.iter().filter_map(|value| {
        // The page's text, or else the search engine's snippet.
        let content = value.get("content").and_then(Json::as_str);
        let content = content
            .or_else(|| value.get("description")?.as_str())
            .unwrap_or_default();
        Some(SearchResult {
            source: value.get("url")?.as_str()?.to_owned(),
            title: value.get("title")?.as_str()?.to_owned(),
            page_age: unless_blank(value, "publishedTime"),
            content: Some(trim(content)).filter(|text| !text.is_empty()).map(str::to_owned),
        })
    });
    Ok(results.take(limit).collect())
}

pub(crate) async fn search_images(
    backend: &WebSearchBackend,
    search: &SearchRequest,
) -> Result<Vec<ImageResult>, BackendError> {
    let limit = limit(search);
    let data = run(backend, search, limit, true).await?;
    let images = data.iter().filter_map(|value| {
        let url = trimmed(value, "imageUrl")?;
        let page = trimmed(value, "url");
        Some(ImageResult {
            image_url: url.to_owned(),
            source_url: page.map(str::to_owned),
            title: trimmed(value, "title").map(str::to_owned),
            domain: extract_url_hostname(page.unwrap_or(url)),
            description: trimmed(value, "description").map(str::to_owned),
        })
    });
    Ok(images.take(limit).collect())
}

async fn read(backend: &WebSearchBackend, url: &str, max_bytes: usize) -> Result<FetchedPage, ReadFailure> {
    let unreachable = |message: String| ReadFailure { status: 0, message };
    let authorization = format!("Bearer {}", backend.api_key);
    let headers = [
        ("authorization", authorization.as_str()),
        ("accept", "application/json"),
        ("content-type", "application/json"),
    ];
    let sent = request("POST", READER_URL, &headers, Some(&json!({ "url": url })));
    let response = fetch_with_retry(backend.fetcher.as_ref(), sent)
        .await
        .map_err(unreachable)?;
    let status = response.status;
    let failed = |message: String| ReadFailure { status, message };
    if !is_ok(&response) {
        let message = error_message(response).await.map_err(unreachable)?;
        return Err(failed(message.unwrap_or_else(|| format!("HTTP {status}"))));
    }
    let payload = read_json(response).await.map_err(unreachable)?;
    let envelope = Envelope::read(payload)
        .ok_or_else(|| failed("Jina reader returned an unexpected payload shape.".to_owned()))?;
    let is_read = envelope.0.get("code").and_then(Json::as_f64) == Some(200.0);
    let Some(data) = envelope
        .0
        .get("data")
        .filter(|data| is_read && data.as_object().is_some())
    else {
        let message = envelope.text("message").unwrap_or("Jina reader returned no content.");
        return Err(failed(message.to_owned()));
    };
    let text = |name: &str| data.get(name).and_then(Json::as_str);
    // Where redirects led to.
    Ok(page(
        text("url").unwrap_or(url).to_owned(),
        text("title").filter(|title| !title.is_empty()).map(str::to_owned),
        text("content").unwrap_or_default(),
        max_bytes,
    ))
}

pub(crate) async fn fetch_pages(
    backend: &WebSearchBackend,
    urls: &[String],
    max_bytes: usize,
) -> Result<FetchedPages, BackendError> {
    let outcomes = join_all(urls.iter().map(|url| read(backend, url, max_bytes))).await;
    if let Some(error) = all_unreachable(outcomes.iter().map(|outcome| outcome.as_ref().err())) {
        return Err(error);
    }
    let mut fetched = FetchedPages::default();
    for (url, outcome) in urls.iter().zip(outcomes) {
        match outcome {
            Ok(page) => fetched.pages.push(page),
            Err(failure) => fetched.failures.push(PageFailure {
                url: url.clone(),
                code: error_code(failure.status),
                message: Some(failure.message),
            }),
        }
    }
    Ok(fetched)
}
