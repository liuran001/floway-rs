//! The commands of OpenAI's `web_search` and Codex' search, run by the
//! configured backend. Port of `gateway/web-search/src/operations.ts`.
//!
//! Operator policy and a client's own filters are allow-lists that narrow each
//! other. Whatever goes wrong with a command is told to the model, except for
//! a command no backend implements, which is an error.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use floway_json::string::{code_units, from_code_units, is_js_whitespace, length};
use floway_json::{Json, JsonObject, json};
use futures_util::future::join_all;
use url::Url;

use crate::backend::{ConfiguredBackend, WebSearchBackend};
use crate::domain_normalize::normalize_domain_list;
use crate::service::WebSearchService;
use crate::truncate_preserving_code_points;
use crate::types::{FetchedPage, FetchedPages, PageFailure, SearchRequest, UserLocation};

/// Results per search. Hosted search returns about 40 whatever the size, but
/// backends bill per call and results fill the context.
fn context_size_results(size: &str) -> Option<usize> {
    match size {
        "low" => Some(10),
        "medium" => Some(20),
        "high" => Some(40),
        _ => None,
    }
}

/// `maxResultsForContextSize`, with OpenAI's default for an omitted size.
/// `None` for a size there is not.
/// <https://github.com/openai/openai-python/blob/f16fbbd2bd25dc1ff150b5f78dbd15ff6bab6d91/src/openai/types/responses/web_search_tool.py#L65-L70>
pub fn max_results_for_context_size(size: Option<&str>) -> Option<usize> {
    context_size_results(size.unwrap_or("medium"))
}

/// `SearchResponseLength`: Codex' control over the number of results.
/// <https://github.com/openai/codex/blob/2f19a57704fb7b1db032bc38cf995034254eaebb/codex-rs/ext/web-search/web_run_description.md#L25-L27>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseLength {
    Short,
    Medium,
    Long,
}

impl ResponseLength {
    /// `None` for what is none.
    pub fn read(value: Option<&Json>) -> Option<Self> {
        match value?.as_str()? {
            "short" => Some(Self::Short),
            "medium" => Some(Self::Medium),
            "long" => Some(Self::Long),
            _ => None,
        }
    }

    fn max_results(self) -> usize {
        match self {
            Self::Short => 10,
            Self::Medium => 20,
            Self::Long => 40,
        }
    }
}

/// UTF-16 units of one result's text. Pages have their own limit.
const MAX_SEARCH_SNIPPET_CHARS: usize = 2_048;

/// What bounds every operation of a session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SearchFilters {
    pub allowed_domains: Option<Vec<String>>,
    pub blocked_domains: Option<Vec<String>>,
    pub user_location: UserLocation,
    pub max_results: Option<usize>,
}

/// What is wrong with an operation, in the words the model reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationError {
    InvalidRef(String),
    MissingArgument(&'static str),
}

impl OperationError {
    fn invalid_ref(ref_id: &str) -> Self {
        Self::InvalidRef(format!(
            "Error: ref_id must be a fully-qualified URL in the gateway shim (got '{ref_id}'). The gateway shim does not preserve prior-call ids across turns."
        ))
    }

    fn result(&self) -> Json {
        match self {
            Self::InvalidRef(text) => diagnostic("Invalid ref_id", text),
            Self::MissingArgument(name) => diagnostic(
                "Missing argument",
                &format!("Error: missing required argument \"{name}\"."),
            ),
        }
    }
}

/// `WebSearchOperation`: one entry of a command.
#[derive(Debug, Clone, PartialEq)]
pub enum Operation {
    Search {
        query: String,
        domains: Option<Vec<String>>,
        recency_days: Option<f64>,
        error: Option<OperationError>,
    },
    Open {
        url: String,
        error: Option<OperationError>,
    },
    Find {
        url: String,
        pattern: String,
        error: Option<OperationError>,
    },
    /// Under a key no backend implements.
    Unsupported {
        name: String,
    },
    /// In place of a list.
    WrongType {
        name: &'static str,
        actual: &'static str,
    },
}

/// `ParsedWebSearchOperations`, or `None` when the arguments were no object.
pub type ParsedOperations = Option<Vec<Operation>>;

const COMMANDS: [&str; 3] = ["search_query", "open", "find"];
const RESPONSE_LENGTH: &str = "response_length";

/// `UnsupportedLocalWebSearchFeatureError`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("The configured web search backend does not implement OpenAI search feature `{0}`.")]
pub struct UnsupportedLocalWebSearchFeature(String);

/// `assertLocalWebSearchSupport`: whether backends implement all of
/// `commands`, which OpenAI's own search would. An explicit null is absent.
/// <https://github.com/openai/codex/blob/2f19a57704fb7b1db032bc38cf995034254eaebb/codex-rs/codex-api/src/search.rs#L31-L213>
pub fn assert_local_web_search_support(commands: &JsonObject) -> Result<(), UnsupportedLocalWebSearchFeature> {
    for (name, value) in commands.iter().filter(|(_, value)| !value.is_null()) {
        let fields: &[&str] = match name.as_str() {
            "search_query" => &["q", "recency", "domains"],
            "open" => &["ref_id"],
            "find" => &["ref_id", "pattern"],
            RESPONSE_LENGTH if ResponseLength::read(Some(value)).is_some() => continue,
            _ => return Err(UnsupportedLocalWebSearchFeature(format!("commands.{name}"))),
        };
        for (index, entry) in value.as_array().unwrap_or_default().iter().enumerate() {
            for (field, value) in entry.as_object().into_iter().flatten() {
                if !value.is_null() && !fields.contains(&field.as_str()) {
                    let path = format!("commands.{name}[{index}].{field}");
                    return Err(UnsupportedLocalWebSearchFeature(path));
                }
            }
        }
    }
    Ok(())
}

/// Whether it is an `http` or `https` URL with a host.
fn is_url(text: &str) -> bool {
    Url::parse(text).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some_and(|host| !host.is_empty())
    })
}

fn json_type(value: &Json) -> &'static str {
    match value {
        Json::Null => "null",
        Json::Bool(_) => "boolean",
        Json::Number(_) => "number",
        Json::Text(_) => "string",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

impl Operation {
    /// `parseWebSearchOperations`: searches, then pages to open, then to
    /// search in, then what is not implemented.
    pub fn parse(arguments: Option<&JsonObject>) -> ParsedOperations {
        let arguments = arguments?;
        let mut operations = Vec::new();
        for name in COMMANDS {
            let Some(value) = arguments.get(name) else {
                continue;
            };
            match value.as_array() {
                None => operations.push(Self::WrongType {
                    name,
                    actual: json_type(value),
                }),
                Some(entries) => operations.extend(entries.iter().map(|entry| Self::parse_entry(name, entry))),
            }
        }
        for (name, value) in arguments {
            if !COMMANDS.contains(&name.as_str()) && name != RESPONSE_LENGTH {
                let unsupported = Self::Unsupported { name: name.clone() };
                operations.extend(std::iter::repeat_n(unsupported, value.as_array().map_or(1, <[_]>::len)));
            }
        }
        Some(operations)
    }

    fn parse_entry(name: &str, entry: &Json) -> Self {
        let text = |name: &str| entry.get(name).and_then(Json::as_str).unwrap_or_default().to_owned();
        if name == "search_query" {
            let query = text("q");
            if query.is_empty() {
                return Self::Search {
                    query,
                    domains: None,
                    recency_days: None,
                    error: Some(OperationError::MissingArgument("q")),
                };
            }
            let domains = entry.get("domains").and_then(Json::as_array).unwrap_or_default();
            let domains: Vec<_> = domains.iter().filter_map(Json::as_str).map(str::to_owned).collect();
            let recency_days = entry.get("recency").and_then(Json::as_f64);
            return Self::Search {
                query,
                domains: (!domains.is_empty()).then_some(domains),
                recency_days: recency_days.filter(|days| days.is_finite() && days.fract() == 0.0 && *days >= 0.0),
                error: None,
            };
        }
        let url = text("ref_id");
        let error = if url.is_empty() {
            Some(OperationError::MissingArgument("ref_id"))
        } else if !is_url(&url) {
            Some(OperationError::invalid_ref(&url))
        } else {
            None
        };
        if name == "open" {
            return Self::Open { url, error };
        }
        let pattern = text("pattern");
        let error = error.or_else(|| pattern.is_empty().then_some(OperationError::MissingArgument("pattern")));
        Self::Find { url, pattern, error }
    }
}

/// `WebSearchCallIR`: the action and results of a `web_search_call` item. The
/// same as JSON is kept to answer the item when a client sends it back.
#[derive(Debug, Clone, PartialEq)]
pub struct WebSearchCall {
    pub action: Json,
    pub results: Vec<Json>,
    /// What the model reads in place of the results.
    pub output_text: Option<String>,
}

fn text_result(url: &str, title: &str, snippet: &str) -> Json {
    json!({ "type": "text_result", "url": url, "title": title, "snippet": snippet })
}

fn diagnostic(title: &str, snippet: &str) -> Json {
    text_result("", title, snippet)
}

/// `actionSearchQueries`: clients send `queries`, or only `query`.
pub fn action_search_queries(action: &Json) -> Vec<Json> {
    match (action.get("queries"), action.get("query")) {
        (Some(queries), _) => queries.as_array().unwrap_or_default().to_vec(),
        (None, Some(query)) => vec![query.clone()],
        (None, None) => Vec::new(),
    }
}

/// `schemaErrorIr`: no action fits, so a search has the diagnosis.
pub fn schema_error_call(query: &str, title: &str, snippet: &str) -> WebSearchCall {
    WebSearchCall::new(search_action([query], None), vec![diagnostic(title, snippet)])
}

/// `unsupportedLocalWebSearchFeatureIr`.
pub fn unsupported_feature_call(action: Json, message: &str) -> WebSearchCall {
    WebSearchCall {
        action,
        results: vec![diagnostic("Unsupported search feature", message)],
        output_text: Some(message.to_owned()),
    }
}

/// One action for all queries. SDKs that know only the older `query` read them
/// joined.
fn search_action<'q>(queries: impl IntoIterator<Item = &'q str>, sources: Option<Vec<Json>>) -> Json {
    let queries: Vec<_> = queries.into_iter().collect();
    json!({
        "type": "search",
        "query": queries.join(" | "),
        "queries": queries.into_iter().map(Json::from).collect::<Vec<_>>(),
        "sources"?: sources,
    })
}

// The phrases of gpt-oss' own browser tool, which its models know.
// https://github.com/openai/gpt-oss/blob/285b05d96dea9ce7da52ecbbe86791f18239c510/gpt_oss/tools/simple_browser/simple_browser_tool.py#L246
// https://github.com/openai/gpt-oss/blob/285b05d96dea9ce7da52ecbbe86791f18239c510/gpt_oss/tools/simple_browser/simple_browser_tool.py#L444-L445
// https://github.com/BerriAI/litellm/blob/6a797f97b22d74cc5603ddacb16e38bf4a259858/litellm/integrations/websearch_interception/handler.py#L180-L186
fn search_failed(message: &str) -> Json {
    diagnostic("Search error", &format!("Search failed: {message}"))
}

fn open_failed(url: &str, message: &str) -> String {
    format!("Error fetching URL `{url}`: {message}")
}

fn wrong_type(name: &str, actual: &str) -> String {
    format!("Error: the `{name}` sub-property must be an array of objects; got {actual}.")
}

impl WebSearchCall {
    fn new(action: Json, results: Vec<Json>) -> Self {
        Self {
            action,
            results,
            output_text: None,
        }
    }

    /// `renderWebSearchCallOutput`: what the model reads.
    pub fn output(&self) -> String {
        if let Some(text) = &self.output_text {
            return text.clone();
        }
        let field = |value: &Json, name: &str| value.get(name).and_then(Json::as_str).unwrap_or_default().to_owned();
        let snippet = self.results.first().map(|result| field(result, "snippet"));
        match field(&self.action, "type").as_str() {
            "open_page" => snippet.unwrap_or_else(|| {
                let url = self.action.get("url").and_then(Json::as_str).unwrap_or("(no url)");
                format!("Open {url}: (no body returned)")
            }),
            "find_in_page" => snippet.unwrap_or_default(),
            _ => {
                let queries = action_search_queries(&self.action);
                let queries: Vec<_> = queries.iter().filter_map(Json::as_str).collect();
                let mut text = format!("Search results for \"{}\":", queries.join(" | "));
                for (index, result) in self.results.iter().enumerate() {
                    let [title, url, snippet] = ["title", "url", "snippet"].map(|name| field(result, name));
                    text += &format!("\n\n[{}] {title}\n{url}\n{snippet}", index + 1);
                }
                if self.results.is_empty() {
                    text += "\n\n(no results)";
                }
                text
            }
        }
    }
}

/// `isUrlAllowed`. `example.com` covers its subdomains, and not
/// `evil-example.com`.
fn is_url_allowed(url: &str, filters: &SearchFilters) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    let is_in = |domains: &[String]| {
        domains.iter().any(|domain| {
            host.strip_suffix(domain.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        })
    };
    let blocked = normalize_domain_list(filters.blocked_domains.as_deref());
    let allowed = normalize_domain_list(filters.allowed_domains.as_deref());
    !is_in(&blocked) && (allowed.is_empty() || is_in(&allowed))
}

/// `findMatches` and `formatMatches`: where a page has the pattern, in any
/// case, with some of what is around.
fn describe_matches(text: &str, pattern: &str, url: &str) -> (usize, String) {
    const MAX_MATCHES: usize = 10;
    const CONTEXT: usize = 200;
    let units = |text: &str| code_units(text).collect::<Vec<_>>();
    let original = units(text);
    // As in JavaScript, positions in the one count in the other, although a
    // few characters are longer in lower case.
    let (text, pattern_units) = (units(&text.to_lowercase()), units(&pattern.to_lowercase()));
    let slice = |from: usize, to: usize| {
        let to = to.min(original.len());
        from_code_units(&original[from.min(to)..to])
    };
    let mut count = 0;
    let mut lines = String::new();
    let mut from = 0;
    while count < MAX_MATCHES && from <= text.len() {
        let mut windows = text[from..].windows(pattern_units.len());
        let Some(at) = windows.position(|window| window == pattern_units) else {
            break;
        };
        let start = from + at;
        let end = start + pattern_units.len();
        count += 1;
        lines += &format!(
            "\nMatch {count}:\n\"...{}[{}]{}...\"\n",
            slice(start.saturating_sub(CONTEXT), start),
            slice(start, end),
            slice(end, end + CONTEXT),
        );
        from = end;
    }
    if count == 0 {
        return (0, format!("No matching `{pattern}` found on {url}."));
    }
    let noun = if count == 1 { "match" } else { "matches" };
    let text = format!("{count} {noun} for pattern: `{pattern}`\n{lines}");
    (count, text.trim_end_matches(is_js_whitespace).to_owned())
}

/// `WebSearchExecutionSession`: on whose behalf and within which bounds
/// operations run. Clones share the pages already read.
#[derive(Clone)]
pub struct SearchSession {
    service: Arc<WebSearchService>,
    key_id: Arc<str>,
    filters: Arc<SearchFilters>,
    /// Whether actions tell their sources, which clients ask for with
    /// `include: ["web_search_call.action.sources"]`.
    include_sources: bool,
    pub response_length: Option<ResponseLength>,
    pages: Arc<Mutex<HashMap<String, Arc<FetchedPage>>>>,
}

/// `WebSearchPageFetchMap`: the pages operations are about, or why there is
/// none.
pub type BatchFetch = HashMap<String, Result<Arc<FetchedPage>, String>>;

/// What one of several searches found.
#[derive(Default)]
struct Found {
    results: Vec<Json>,
    sources: Option<Vec<Json>>,
}

impl SearchSession {
    pub fn new(
        service: Arc<WebSearchService>,
        key_id: &str,
        filters: SearchFilters,
        include_sources: bool,
        response_length: Option<ResponseLength>,
    ) -> Self {
        Self {
            service,
            key_id: key_id.into(),
            filters: Arc::new(filters),
            include_sources,
            response_length,
            pages: Arc::default(),
        }
    }

    /// `resolveActiveBackend`, or why there is none.
    async fn active(&self) -> anyhow::Result<Result<&WebSearchBackend, String>> {
        Ok(match self.service.backend().await? {
            ConfiguredBackend::Enabled(backend) => Ok(backend),
            ConfiguredBackend::Disabled => Err("Web search backend is not configured on this gateway.".to_owned()),
            ConfiguredBackend::MissingCredential(name) => Err(format!(
                "Web search backend {} is missing its credential on this gateway.",
                name.as_str()
            )),
        })
    }

    async fn search_one(
        &self,
        backend: &WebSearchBackend,
        query: &str,
        domains: Option<&[String]>,
        recency_days: Option<f64>,
    ) -> Found {
        let allowed_domains = match (&self.filters.allowed_domains, domains) {
            (allowed, None) => allowed.clone(),
            (None, Some(domains)) => Some(domains.to_vec()),
            (Some(allowed), Some(domains)) => Some(
                domains
                    .iter()
                    .filter(|domain| allowed.contains(domain))
                    .cloned()
                    .collect(),
            ),
        };
        // To a backend, an empty list is no filter.
        if allowed_domains.as_ref().is_some_and(Vec::is_empty) {
            return Found::default();
        }
        let max_results = self.response_length.map(ResponseLength::max_results);
        let request = SearchRequest {
            query: query.to_owned(),
            allowed_domains,
            blocked_domains: self.filters.blocked_domains.clone(),
            user_location: self.filters.user_location.clone(),
            max_results: max_results.or(self.filters.max_results),
            recency_days,
            ..SearchRequest::default()
        };
        let found = match self.service.search(backend, &self.key_id, &request).await {
            Ok(found) => found,
            Err(error) => {
                return Found {
                    results: vec![search_failed(&error.message)],
                    sources: None,
                };
            }
        };
        let results = found.iter().map(|result| {
            let text = result.content.as_deref().unwrap_or_default();
            let mut snippet = truncate_preserving_code_points(text, MAX_SEARCH_SNIPPET_CHARS);
            if length(text) > MAX_SEARCH_SNIPPET_CHARS {
                snippet.to_mut().push('…');
            }
            text_result(&result.source, &result.title, &snippet)
        });
        let sources = found
            .iter()
            .map(|result| json!({ "type": "url", "url": result.source.as_str() }));
        Found {
            results: results.collect(),
            sources: self.include_sources.then(|| sources.collect()),
        }
    }

    /// `runBackendSearchMulti`: several searches as one call. Those that fail
    /// say so among the results of the others.
    pub async fn search_all(&self, operations: &[Operation]) -> anyhow::Result<WebSearchCall> {
        let searches: Vec<_> = operations
            .iter()
            .filter_map(|operation| match operation {
                Operation::Search {
                    query,
                    domains,
                    recency_days,
                    ..
                } => Some((query.as_str(), domains.as_deref(), *recency_days)),
                _ => None,
            })
            .collect();
        let queries = searches.iter().map(|(query, ..)| *query);
        let backend = match self.active().await? {
            Ok(backend) => backend,
            Err(message) => {
                return Ok(WebSearchCall::new(
                    search_action(queries, None),
                    vec![search_failed(&message)],
                ));
            }
        };
        let found = searches
            .iter()
            .map(|(query, domains, recency_days)| self.search_one(backend, query, *domains, *recency_days));
        let found = join_all(found).await;
        let sources = self.include_sources.then(|| {
            let sources = found.iter().filter_map(|found| found.sources.as_ref());
            sources.flatten().cloned().collect()
        });
        let results = found.into_iter().flat_map(|found| found.results).collect();
        Ok(WebSearchCall::new(search_action(queries, sources), results))
    }

    /// `startBatchFetch`: reads at once all the pages that operations open or
    /// search in. A page the filters exclude is not read and says so.
    pub async fn fetch(&self, operations: &[Operation]) -> anyhow::Result<BatchFetch> {
        let mut pages = BatchFetch::new();
        let mut needed = Vec::new();
        let mut seen = HashSet::new();
        for operation in operations {
            let (Operation::Open { url, error: None } | Operation::Find { url, error: None, .. }) = operation else {
                continue;
            };
            if !seen.insert(url) {
                continue;
            }
            if !is_url_allowed(url, &self.filters) {
                pages.insert(url.clone(), Err(open_failed(url, "Blocked by tool filters")));
            } else if let Some(page) = self.pages.lock().expect("page cache poisoned").get(url) {
                pages.insert(url.clone(), Ok(page.clone()));
            } else {
                needed.push(url.clone());
            }
        }
        if needed.is_empty() {
            return Ok(pages);
        }
        let fetched = match self.active().await? {
            Err(message) => Err(message),
            Ok(backend) => {
                let fetched = self.service.fetch_pages(backend, &self.key_id, &needed, None).await;
                fetched.map_err(|error| error.message)
            }
        };
        match fetched {
            Err(message) => {
                for url in needed {
                    let failed = open_failed(&url, &message);
                    pages.insert(url, Err(failed));
                }
            }
            Ok(fetched) => {
                for (url, outcome) in pair_outcomes(needed, fetched) {
                    let outcome = outcome.map_err(|message| open_failed(&url, &message));
                    if let Ok(page) = &outcome {
                        let mut cache = self.pages.lock().expect("page cache poisoned");
                        cache.insert(url.clone(), page.clone());
                    }
                    pages.insert(url, outcome);
                }
            }
        }
        Ok(pages)
    }

    /// `executeOperationToIr`, given the pages of [`Self::fetch`].
    pub async fn execute(&self, operation: &Operation, pages: &BatchFetch) -> anyhow::Result<WebSearchCall> {
        let page = |url: &str| pages.get(url).cloned().expect("every page was asked for");
        Ok(match operation {
            Operation::Search {
                query,
                error: Some(error),
                ..
            } => WebSearchCall::new(search_action([query.as_str()], None), vec![error.result()]),
            Operation::Search {
                query,
                domains,
                recency_days,
                error: None,
            } => match self.active().await? {
                Err(message) => {
                    WebSearchCall::new(search_action([query.as_str()], None), vec![search_failed(&message)])
                }
                Ok(backend) => {
                    let found = self.search_one(backend, query, domains.as_deref(), *recency_days).await;
                    WebSearchCall::new(search_action([query.as_str()], found.sources), found.results)
                }
            },
            // To open a page without a URL would mean nothing.
            Operation::Open {
                url,
                error: Some(error),
            } => WebSearchCall::new(search_action([url.as_str()], None), vec![error.result()]),
            Operation::Open { url, error: None } => {
                let result = match page(url) {
                    Err(message) => diagnostic("Open page error", &message),
                    Ok(page) => {
                        let mut body = page.content.clone();
                        if page.truncated {
                            body += &format!(
                                "\n\n[Content truncated; full page is {} bytes. Use the `find` sub-property with a pattern to locate specific content.]",
                                page.full_content_bytes
                            );
                        }
                        text_result(url, page.title.as_deref().unwrap_or_default(), &body)
                    }
                };
                WebSearchCall::new(json!({ "type": "open_page", "url": url.as_str() }), vec![result])
            }
            // The action stays what it was if the page could not be read.
            Operation::Find { url, pattern, error } => {
                let result = match error {
                    Some(error) => error.result(),
                    None => match page(url) {
                        Err(message) => diagnostic("Find error", &message),
                        Ok(page) => {
                            let (count, text) = describe_matches(&page.content, pattern, url);
                            text_result(url, if count == 0 { "No match" } else { "Matches" }, &text)
                        }
                    },
                };
                let action = json!({ "type": "find_in_page", "url": url.as_str(), "pattern": pattern.as_str() });
                WebSearchCall::new(action, vec![result])
            }
            Operation::Unsupported { name } => {
                return Err(UnsupportedLocalWebSearchFeature(format!("commands.{name}")).into());
            }
            Operation::WrongType { name, actual } => schema_error_call(
                &format!("wrong-type sub-property: {name}"),
                "Malformed sub-property",
                &wrong_type(name, actual),
            ),
        })
    }

    /// `executeOperationToText`, for Codex' search, which has no items.
    pub async fn execute_to_text(&self, operation: &Operation, pages: &BatchFetch) -> anyhow::Result<String> {
        if let Operation::WrongType { name, actual } = operation {
            return Ok(wrong_type(name, actual));
        }
        Ok(self.execute(operation, pages).await?.output())
    }
}

/// A URL without its fragment, which backends leave out of what they report.
fn comparable(url: &str) -> String {
    match Url::parse(url) {
        Ok(mut url) => {
            url.set_fragment(None);
            url.into()
        }
        Err(_) => url.to_owned(),
    }
}

/// Finds for each URL what came of it. Failures go before pages.
fn pair_outcomes(urls: Vec<String>, fetched: FetchedPages) -> Vec<(String, Result<Arc<FetchedPage>, String>)> {
    type Outcome = Result<Arc<FetchedPage>, String>;
    fn claim(outcomes: &mut Vec<(String, Outcome)>, url: &str) -> Option<Outcome> {
        let exact = outcomes.iter().position(|(of, _)| of == url);
        let index = exact.or_else(|| {
            let url = comparable(url);
            outcomes.iter().position(|(of, _)| comparable(of) == url)
        })?;
        Some(outcomes.remove(index).1)
    }
    let failed = |failure: PageFailure| {
        let message = failure.text().to_owned();
        (failure.url, Err(message))
    };
    let mut failures: Vec<(String, Outcome)> = fetched.failures.into_iter().map(failed).collect();
    let mut pages: Vec<(String, Outcome)> = fetched
        .pages
        .into_iter()
        .map(|page| (page.url.clone(), Ok(Arc::new(page))))
        .collect();
    let mut paired: Vec<_> = urls
        .into_iter()
        .map(|url| {
            let outcome = claim(&mut failures, &url).or_else(|| claim(&mut pages, &url));
            (url, outcome)
        })
        .collect();
    // A backend may report where a redirect led to. Only one left on each side
    // is surely a pair.
    let mut unpaired = paired.iter_mut().filter(|(_, outcome)| outcome.is_none());
    if let (Some(only), None) = (unpaired.next(), unpaired.next())
        && failures.len() + pages.len() == 1
    {
        only.1 = failures.pop().or_else(|| pages.pop()).map(|(_, outcome)| outcome);
    }
    paired
        .into_iter()
        .map(|(url, outcome)| (url, outcome.unwrap_or_else(|| Err("No page returned".to_owned()))))
        .collect()
}
