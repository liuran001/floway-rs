//! What a search asks for and brings back. Port of
//! `gateway/web-search/src/types.ts`.

pub(crate) const DEFAULT_WEB_SEARCH_RESULT_COUNT: usize = 10;

/// UTF-8 bytes of a page shown to a model unless the request says otherwise,
/// whatever the backend.
pub(crate) const DEFAULT_FETCH_PAGE_MAX_BYTES: usize = 10_240;

/// `WebSearchBackendErrorCode`: those of Anthropic Messages' web search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    TooManyRequests,
    InvalidToolInput,
    QueryTooLong,
    RequestTooLarge,
    Unavailable,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TooManyRequests => "too_many_requests",
            Self::InvalidToolInput => "invalid_tool_input",
            Self::QueryTooLong => "query_too_long",
            Self::RequestTooLarge => "request_too_large",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendError {
    pub code: ErrorCode,
    pub message: String,
}

impl BackendError {
    pub(crate) fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unavailable, message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coordinates {
    pub latitude: f64,
    pub longitude: f64,
}

/// Where the user is, as far as a backend can use it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserLocation {
    pub country: Option<String>,
    pub coordinates: Option<Coordinates>,
}

/// `WebSearchBackendRequest`. A backend leaves out what it cannot express.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchRequest {
    pub query: String,
    pub allowed_domains: Option<Vec<String>>,
    pub blocked_domains: Option<Vec<String>>,
    pub user_location: UserLocation,
    /// A BCP-47 tag.
    pub language: Option<String>,
    pub max_results: Option<usize>,
    /// Only what was published or updated within so many days, which matters
    /// unless a boundary is given.
    pub recency_days: Option<f64>,
    /// Inclusive boundaries, in milliseconds since the epoch.
    pub published_after: Option<i64>,
    pub published_before: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    pub source: String,
    pub title: String,
    pub page_age: Option<String>,
    /// Trimmed; `None` for none.
    pub content: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageResult {
    pub image_url: String,
    pub source_url: Option<String>,
    pub title: Option<String>,
    pub domain: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedPage {
    pub url: String,
    pub title: Option<String>,
    pub content: String,
    pub truncated: bool,
    pub full_content_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageFailure {
    pub url: String,
    pub code: ErrorCode,
    pub message: Option<String>,
}

impl PageFailure {
    pub(crate) fn text(&self) -> &str {
        self.message.as_deref().unwrap_or(self.code.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchedPages {
    pub pages: Vec<FetchedPage>,
    pub failures: Vec<PageFailure>,
}
