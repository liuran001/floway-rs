//! Reaches upstreams through the transports their fallback lists name. Port of
//! `gateway/dial`.
//!
//! The Node target has no Cloudflare CONNECT rejections to answer with a
//! `fetch`, so that fallback is not here.

mod catalog;
mod fallback;
mod fetcher;

use std::sync::Arc;

use floway_gateway_repo::Repo;
use floway_http::{Fetcher, HttpError, PooledFetcher, WebSocketDialer};
use floway_proxy::DialOptions;
use floway_upstream_shared::proxy_fallback_list::{
    ProxyFallbackEntry, is_direct_fallback_id, normalize_proxy_fallback_list,
};

use catalog::ProxyCatalog;
pub use catalog::ProxyEntry;
pub use fallback::classify_transport_error;
use fallback::{FallbackDial, entry_matches_colo};
use fetcher::FallbackFetcher;
pub use fetcher::{NetworkTransport, Transport};

/// `InvalidProxyConfigurationError`: a fallback list that cannot be dialed.
#[derive(Debug, thiserror::Error)]
pub enum DialPolicyError {
    #[error("{0}")]
    InvalidProxy(String),
    #[error(transparent)]
    Repository(#[from] anyhow::Error),
}

/// `UpstreamDialTarget`: whose upstream it is and what its list says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamDialTarget {
    pub id: String,
    pub proxy_fallback_list: Vec<ProxyFallbackEntry>,
}

/// What dialing needs of the process.
#[derive(Clone)]
pub struct DialEnvironment {
    pub repo: Repo,
    pub transport: Arc<dyn Transport>,
    /// Where the process says it runs, for entries scoped to locations.
    pub runtime_location: Option<String>,
}

impl DialEnvironment {
    pub fn new(repo: Repo, runtime_location: Option<String>) -> Self {
        let transport = NetworkTransport {
            fetcher: PooledFetcher::default(),
            options: DialOptions::default(),
        };
        Self {
            repo,
            transport: Arc::new(transport),
            runtime_location,
        }
    }

    fn fallback(&self, upstream_id: Option<&str>, list: &[ProxyFallbackEntry], catalog: ProxyCatalog) -> FallbackDial {
        FallbackDial {
            repo: self.repo.clone(),
            upstream_id: upstream_id.map(str::to_owned),
            list: fallback::plan(list, self.runtime_location.as_deref()),
            catalog,
        }
    }

    fn fetcher(&self, fallback: FallbackDial) -> Arc<dyn Fetcher> {
        Arc::new(FallbackFetcher {
            fallback: Ok(fallback),
            transport: self.transport.clone(),
        })
    }

    fn matched<'l>(&self, list: &'l [ProxyFallbackEntry]) -> impl Iterator<Item = &'l ProxyFallbackEntry> {
        let location = self.runtime_location.clone();
        list.iter()
            .filter(move |entry| entry_matches_colo(entry, location.as_deref()))
    }

    /// `createDetachedFetcher`: for a list that no saved upstream owns, such as
    /// the one in an edit form. Every proxy in it must resolve, and nothing is
    /// recorded about them.
    pub async fn detached_fetcher(&self, list: &[ProxyFallbackEntry]) -> Result<Arc<dyn Fetcher>, DialPolicyError> {
        let list = normalize_proxy_fallback_list(list);
        let catalog = ProxyCatalog::load(&self.repo, proxy_ids(&list)).await?;
        for id in proxy_ids(&list) {
            match catalog.get(&id) {
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    return Err(DialPolicyError::InvalidProxy(format!("malformed proxy {id}: {error}")));
                }
                None => return Err(unknown_proxy(&id)),
            }
        }
        Ok(self.fetcher(self.fallback(None, &list, catalog)))
    }

    /// `createValidatedPerRequestFetcher` for one upstream: every proxy in its
    /// list must resolve, those for other locations too.
    pub async fn validated_fetcher(&self, upstream: &UpstreamDialTarget) -> Result<Arc<dyn Fetcher>, DialPolicyError> {
        let list = &upstream.proxy_fallback_list;
        let catalog = ProxyCatalog::load(&self.repo, proxy_ids(list)).await?;
        if let Some(message) = malformed(&upstream.id, list.iter(), &catalog) {
            return Err(DialPolicyError::InvalidProxy(message));
        }
        if let Some(id) = proxy_ids(list).into_iter().find(|id| catalog.get(id).is_none()) {
            return Err(unknown_proxy(&id));
        }
        Ok(self.fetcher(self.fallback(Some(&upstream.id), list, catalog)))
    }
}

fn unknown_proxy(id: &str) -> DialPolicyError {
    DialPolicyError::InvalidProxy(format!("unknown proxy id in fallback list: {id}"))
}

fn proxy_ids<'l>(list: impl IntoIterator<Item = &'l ProxyFallbackEntry>) -> Vec<String> {
    let ids = list.into_iter().map(|entry| &entry.id);
    ids.filter(|id| !is_direct_fallback_id(id)).cloned().collect()
}

fn malformed<'l>(
    upstream: &str,
    mut list: impl Iterator<Item = &'l ProxyFallbackEntry>,
    catalog: &ProxyCatalog,
) -> Option<String> {
    list.find_map(|entry| match catalog.get(&entry.id) {
        Some(Err(error)) => Some(format!(
            "upstream {upstream} references malformed proxy {}: {error}",
            entry.id
        )),
        _ => None,
    })
}

/// `createOnDemandDialFactory`: the fetchers of one request, which reads the
/// proxies when the first upstream needs one, and only once. A malformed proxy
/// fails the upstreams that name it and no other.
pub struct RequestDial {
    environment: DialEnvironment,
    proxies: tokio::sync::OnceCell<ProxyCatalog>,
}

impl RequestDial {
    pub fn new(environment: DialEnvironment) -> Self {
        let proxies = tokio::sync::OnceCell::new();
        Self { environment, proxies }
    }

    async fn catalog(&self, ids: &[String]) -> anyhow::Result<ProxyCatalog> {
        if ids.is_empty() {
            return Ok(ProxyCatalog::default());
        }
        let load = || ProxyCatalog::load_all(&self.environment.repo);
        self.proxies.get_or_try_init(load).await.cloned()
    }

    async fn fallback(&self, upstream: &UpstreamDialTarget) -> anyhow::Result<Result<FallbackDial, HttpError>> {
        let list = &upstream.proxy_fallback_list;
        let catalog = self.catalog(&proxy_ids(self.environment.matched(list))).await?;
        if let Some(message) = malformed(&upstream.id, self.environment.matched(list), &catalog) {
            return Ok(Err(HttpError::Local(message)));
        }
        Ok(Ok(self.environment.fallback(Some(&upstream.id), list, catalog)))
    }

    /// How the request reaches the upstream over HTTP. A malformed proxy shows
    /// when it is used.
    pub async fn fetcher(&self, upstream: &UpstreamDialTarget) -> anyhow::Result<Arc<dyn Fetcher>> {
        Ok(Arc::new(self.dialer(upstream).await?))
    }

    /// How the request reaches the upstream over a WebSocket.
    pub async fn web_socket_dialer(&self, upstream: &UpstreamDialTarget) -> anyhow::Result<Arc<dyn WebSocketDialer>> {
        Ok(Arc::new(self.dialer(upstream).await?))
    }

    async fn dialer(&self, upstream: &UpstreamDialTarget) -> anyhow::Result<FallbackFetcher> {
        Ok(FallbackFetcher {
            fallback: self.fallback(upstream).await?,
            transport: self.environment.transport.clone(),
        })
    }
}
