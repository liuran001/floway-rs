//! The proxies that fallback lists name. Port of
//! `gateway/dial/src/proxy-catalog.ts`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use floway_gateway_repo::Repo;
use floway_proxy::{ProxyConfig, ProxyUriError, parse_proxy_uri};

/// `ProxyEntry`.
#[derive(Debug, Clone)]
pub struct ProxyEntry {
    pub config: ProxyConfig,
    /// The operator's deadline for this proxy instead of the default.
    pub dial_timeout: Option<Duration>,
}

type Parsed = Result<ProxyEntry, ProxyUriError>;

/// `ProxyCatalog`: each proxy, or why its URL does not parse.
#[derive(Clone, Default)]
pub(crate) struct ProxyCatalog(Arc<HashMap<String, Parsed>>);

impl ProxyCatalog {
    pub(crate) fn get(&self, id: &str) -> Option<&Parsed> {
        self.0.get(id)
    }

    /// `loadProxyCatalog`.
    pub(crate) async fn load(repo: &Repo, ids: Vec<String>) -> anyhow::Result<Self> {
        match ids.is_empty() {
            true => Ok(Self::default()),
            false => Self::load_all(repo).await,
        }
    }

    pub(crate) async fn load_all(repo: &Repo) -> anyhow::Result<Self> {
        let records = repo.call(|repo| repo.proxies().list()).await?;
        let parsed = records.into_iter().map(|record| {
            let seconds = record
                .dial_timeout_seconds
                .and_then(|seconds| u64::try_from(seconds).ok());
            let entry = parse_proxy_uri(&record.url).map(|config| ProxyEntry {
                config,
                dial_timeout: seconds.map(Duration::from_secs),
            });
            (record.id, entry)
        });
        Ok(Self(Arc::new(parsed.collect())))
    }
}
