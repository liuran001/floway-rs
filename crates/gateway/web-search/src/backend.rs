//! The configured backend. Port of `gateway/web-search/src/backend.ts`.

use std::sync::Arc;

use floway_gateway_contracts::web_search::WebSearchBackendName;
use floway_gateway_repo::settings::WebSearchConfig;
use floway_http::Fetcher;
use floway_json::string::truncated;
use serde_json::{Value, json};

use crate::backends::{jina, microsoft_web_iq, tavily};
use crate::config::DISABLED;
use crate::types::{BackendError, FetchedPages, ImageResult, SearchRequest, SearchResult};

const TEST_QUERY: &str = "React documentation";

/// Its key and how to reach it.
#[derive(Clone)]
pub struct WebSearchBackend {
    pub name: WebSearchBackendName,
    pub(crate) api_key: String,
    pub(crate) fetcher: Arc<dyn Fetcher>,
}

impl WebSearchBackend {
    pub async fn search(&self, request: &SearchRequest) -> Result<Vec<SearchResult>, BackendError> {
        match self.name {
            WebSearchBackendName::Tavily => tavily::search(self, request).await,
            WebSearchBackendName::MicrosoftWebIq => microsoft_web_iq::search(self, request).await,
            WebSearchBackendName::Jina => jina::search(self, request).await,
        }
    }

    pub async fn search_images(&self, request: &SearchRequest) -> Result<Vec<ImageResult>, BackendError> {
        match self.name {
            WebSearchBackendName::Tavily => tavily::search_images(self, request).await,
            WebSearchBackendName::MicrosoftWebIq => microsoft_web_iq::search_images(self, request).await,
            WebSearchBackendName::Jina => jina::search_images(self, request).await,
        }
    }

    /// Reads pages, each cut to `max_bytes` of UTF-8.
    pub async fn fetch_pages(&self, urls: &[String], max_bytes: usize) -> Result<FetchedPages, BackendError> {
        match self.name {
            WebSearchBackendName::Tavily => tavily::fetch_pages(self, urls, max_bytes).await,
            WebSearchBackendName::MicrosoftWebIq => microsoft_web_iq::fetch_pages(self, urls, max_bytes).await,
            WebSearchBackendName::Jina => jina::fetch_pages(self, urls, max_bytes).await,
        }
    }
}

/// `ConfiguredWebSearchBackend`.
pub enum ConfiguredBackend {
    Disabled,
    MissingCredential(WebSearchBackendName),
    Enabled(WebSearchBackend),
}

impl ConfiguredBackend {
    /// `resolveConfiguredWebSearchBackend`.
    pub fn resolve(config: &WebSearchConfig, fetcher: Arc<dyn Fetcher>) -> anyhow::Result<Self> {
        if config.backend == DISABLED {
            return Ok(Self::Disabled);
        }
        let name = config.backend.parse()?;
        let api_key = match name {
            WebSearchBackendName::Tavily => &config.tavily,
            WebSearchBackendName::MicrosoftWebIq => &config.microsoft_web_iq,
            WebSearchBackendName::Jina => &config.jina,
        };
        if api_key.api_key.is_empty() {
            return Ok(Self::MissingCredential(name));
        }
        Ok(Self::Enabled(WebSearchBackend {
            name,
            api_key: api_key.api_key.clone(),
            fetcher,
        }))
    }
}

/// `testWebSearchConfigConnection`: what the dashboard shows of a trial
/// search.
pub async fn test_connection(config: &WebSearchConfig, fetcher: Arc<dyn Fetcher>) -> anyhow::Result<Value> {
    let backend = &config.backend;
    let failed = |code: &str, message: &str| json!({ "ok": false, "backend": backend, "query": TEST_QUERY, "error": { "code": code, "message": message } });
    let resolved = match ConfiguredBackend::resolve(config, fetcher)? {
        ConfiguredBackend::Disabled => return Ok(failed("disabled", "Search backend is disabled.")),
        ConfiguredBackend::MissingCredential(name) => {
            let message = format!("Missing API key for {}.", name.as_str());
            return Ok(failed("missing_credential", &message));
        }
        ConfiguredBackend::Enabled(resolved) => resolved,
    };
    let request = SearchRequest {
        query: TEST_QUERY.to_owned(),
        ..SearchRequest::default()
    };
    let results = match resolved.search(&request).await {
        Ok(results) => results,
        Err(error) => return Ok(failed(error.code.as_str(), &error.message)),
    };
    let preview = |result: &SearchResult| {
        let text = result.content.as_deref().unwrap_or_default();
        let mut preview = json!({ "title": result.title, "url": result.source });
        if let Some(page_age) = &result.page_age {
            preview["pageAge"] = page_age.as_str().into();
        }
        preview["previewText"] = truncated(text, 280).unwrap_or_else(|| text.to_owned()).into();
        preview
    };
    let previews: Vec<_> = results.iter().take(3).map(preview).collect();
    if previews.is_empty() {
        return Ok(failed("no_results", "Search returned no preview results."));
    }
    Ok(json!({ "ok": true, "backend": backend, "query": TEST_QUERY, "results": previews }))
}
