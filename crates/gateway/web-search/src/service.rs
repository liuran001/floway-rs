//! Searching on behalf of an API key, which is charged for it. Port of
//! `service.ts`, `search.ts`, `fetch-page.ts` and `usage.ts` in
//! `gateway/web-search/src`.

use std::sync::Arc;

use floway_gateway_contracts::usage_metrics::{WebSearchUsageAction, WebSearchUsageRecord};
use floway_gateway_repo::Repo;
use floway_gateway_repo::settings::WebSearchConfig;
use floway_gateway_repo::time::iso_string;
use floway_http::Fetcher;
use tokio::sync::OnceCell;

use crate::backend::{ConfiguredBackend, WebSearchBackend};
use crate::config::load_web_search_config;
use crate::types::{
    BackendError, DEFAULT_FETCH_PAGE_MAX_BYTES, FetchedPages, ImageResult, SearchRequest, SearchResult,
};

/// `LocalWebSearchService`: what one request searches with. The configuration
/// is read once, when it is first needed.
pub struct WebSearchService {
    repo: Repo,
    fetcher: Arc<dyn Fetcher>,
    config: OnceCell<WebSearchConfig>,
    backend: OnceCell<ConfiguredBackend>,
}

impl WebSearchService {
    pub fn new(repo: Repo, fetcher: Arc<dyn Fetcher>) -> Self {
        Self {
            repo,
            fetcher,
            config: OnceCell::new(),
            backend: OnceCell::new(),
        }
    }

    pub async fn config(&self) -> anyhow::Result<&WebSearchConfig> {
        self.config.get_or_try_init(|| load_web_search_config(&self.repo)).await
    }

    /// `resolveBackend`.
    pub async fn backend(&self) -> anyhow::Result<&ConfiguredBackend> {
        self.backend
            .get_or_try_init(|| async { ConfiguredBackend::resolve(self.config().await?, self.fetcher.clone()) })
            .await
    }

    pub async fn search(
        &self,
        backend: &WebSearchBackend,
        key_id: &str,
        request: &SearchRequest,
    ) -> Result<Vec<SearchResult>, BackendError> {
        let usage = self.usage(backend, key_id, WebSearchUsageAction::Search, 1);
        let result = backend.search(request).await;
        usage.record().await;
        result
    }

    pub async fn search_images(
        &self,
        backend: &WebSearchBackend,
        key_id: &str,
        request: &SearchRequest,
    ) -> Result<Vec<ImageResult>, BackendError> {
        let usage = self.usage(backend, key_id, WebSearchUsageAction::Search, 1);
        let result = backend.search_images(request).await;
        usage.record().await;
        result
    }

    /// Reads pages, each counted, to `max_bytes` or the default.
    pub async fn fetch_pages(
        &self,
        backend: &WebSearchBackend,
        key_id: &str,
        urls: &[String],
        max_bytes: Option<usize>,
    ) -> Result<FetchedPages, BackendError> {
        let usage = self.usage(backend, key_id, WebSearchUsageAction::FetchPage, urls.len());
        let result = backend
            .fetch_pages(urls, max_bytes.unwrap_or(DEFAULT_FETCH_PAGE_MAX_BYTES))
            .await;
        usage.record().await;
        result
    }

    fn usage(
        &self,
        backend: &WebSearchBackend,
        key_id: &str,
        action: WebSearchUsageAction,
        requests: usize,
    ) -> PendingUsage {
        PendingUsage(Some((
            self.repo.clone(),
            WebSearchUsageRecord {
                backend: backend.name,
                key_id: key_id.to_owned(),
                action,
                hour: String::new(),
                requests: i64::try_from(requests).unwrap_or(i64::MAX),
            },
        )))
    }
}

/// Usage counted however the backend's work ends, a client that leaves
/// included.
struct PendingUsage(Option<(Repo, WebSearchUsageRecord)>);

impl PendingUsage {
    async fn record(mut self) {
        if let Some((repo, record)) = self.0.take() {
            record_usage(repo, record).await;
        }
    }
}

impl Drop for PendingUsage {
    fn drop(&mut self) {
        let Some((repo, record)) = self.0.take() else {
            return;
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(record_usage(repo, record));
        }
    }
}

/// A failure is logged and never hides what the backend found.
async fn record_usage(repo: Repo, mut record: WebSearchUsageRecord) {
    record.hour = iso_string(repo.now_ms())[..13].to_owned();
    if let Err(error) = repo.call(move |repo| repo.web_search_usage().record(&record)).await {
        tracing::error!("Web search usage record error: {error:?}");
    }
}
