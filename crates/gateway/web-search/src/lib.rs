//! Web search for models whose upstream has none: searches, image searches
//! and page reads through the backend the operator configured. Port of
//! `gateway/web-search`.
//!
//! A backend stops working for a client that left because the future is
//! dropped, which is what the abort signal was for.

mod backend;
mod backends;
pub mod config;
mod domain_normalize;
mod operations;
mod service;
mod types;

pub use backend::{ConfiguredBackend, WebSearchBackend, test_connection};
pub use domain_normalize::{extract_url_hostname, normalize_domain_entry};
pub use operations::{
    BatchFetch, Operation, OperationError, ParsedOperations, ResponseLength, SearchFilters, SearchSession,
    UnsupportedLocalWebSearchFeature, WebSearchCall, action_search_queries, assert_local_web_search_support,
    max_results_for_context_size, schema_error_call, unsupported_feature_call,
};
pub use service::WebSearchService;
pub use types::{
    BackendError, Coordinates, ErrorCode, FetchedPage, FetchedPages, ImageResult, PageFailure, SearchRequest,
    SearchResult, UserLocation,
};

/// `truncatePreservingCodePoints`: `text` cut to `max` UTF-16 units, less one
/// if that would leave half a character.
pub fn truncate_preserving_code_points(text: &str, max: usize) -> std::borrow::Cow<'_, str> {
    match floway_json::string::truncated(text, max) {
        None => text.into(),
        Some(mut cut) => {
            if floway_json::string::code_units(&cut)
                .last()
                .is_some_and(|unit| (0xd800..0xdc00).contains(&unit))
            {
                cut.pop();
            }
            cut.into()
        }
    }
}
