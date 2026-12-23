//! Keeps the stored model listings current. Port of
//! `gateway/catalog/src/upstreams/models-refresh.ts` and
//! `models-cache-contract.ts`.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::anyhow;
use floway_gateway_dial::{DialEnvironment, DialPolicyError, RequestDial, UpstreamDialTarget};
use floway_gateway_repo::Repo;
use floway_gateway_repo::upstreams::{
    EnabledUpstreamModelsCacheRow, ModelsRefreshFailureInput, ModelsRefreshSuccessInput, StoredUpstreamRecord,
    UpstreamModelEntry, UpstreamModelSource, UpstreamModelsCacheError, UpstreamModelsCacheState,
};
use floway_http::{BoxFuture, FetchRequest, Fetcher, HttpError, HttpResponse};
use floway_json::string::{to_well_formed, truncated};
use floway_upstream_runtime::models_fetch::{UpstreamModelsFailureResponse, UpstreamModelsUnavailableError};
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess, UpstreamRegistry};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::record::UpstreamCatalogMode;
use futures_util::future::join_all;

use crate::redaction::RedactingFetcher;
use crate::runtime_repo::UpstreamState;

/// Stored models hold what code derived from the listing. Raise this whenever
/// that or its form changes, so that rows of older versions are listed again.
/// It is TypeScript's, which reads the same rows.
pub const MODEL_CATALOG_REVISION: i64 = 45;

const AUTOMATIC_REFRESH_INTERVAL_MS: i64 = 10 * 60_000;
const BACKOFF_DELAYS_MS: [i64; 4] = [60_000, 5 * 60_000, 30 * 60_000, 2 * 60 * 60_000];
const MAX_STORED_MODEL_ERROR_LENGTH: usize = 16_384;

pub fn is_models_cache_due(cache: &UpstreamModelsCacheState, now: i64, requires_network: bool) -> bool {
    match cache.fetched_at {
        Some(fetched_at) if cache.revision == Some(MODEL_CATALOG_REVISION) => {
            requires_network && now - fetched_at >= AUTOMATIC_REFRESH_INTERVAL_MS
        }
        _ => true,
    }
}

fn is_backing_off(cache: &UpstreamModelsCacheState, now: i64) -> bool {
    let retry_at = |error: &UpstreamModelsCacheError| {
        let failures = usize::try_from(error.failure_count - 1).unwrap_or(0);
        error.at + BACKOFF_DELAYS_MS[failures.min(BACKOFF_DELAYS_MS.len() - 1)]
    };
    cache.last_error.as_ref().is_some_and(|error| retry_at(error) > now)
}

fn stored_error_message(message: String) -> String {
    if floway_json::string::length(&message) <= MAX_STORED_MODEL_ERROR_LENGTH {
        return message;
    }
    let cut = truncated(&message, MAX_STORED_MODEL_ERROR_LENGTH - 1).unwrap_or_default();
    format!("{}…", to_well_formed(&cut))
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModelsRefreshOutcome {
    Discovered {
        entries: Vec<UpstreamModelEntry>,
        publication: Publication,
    },
    Backoff,
    NotDue,
    /// The upstream changed or is gone.
    Superseded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publication {
    Published { version: i64 },
    LostRace,
}

/// Why a listing could not be refreshed. Credentials that went out are
/// redacted from all of it.
#[derive(Debug, thiserror::Error)]
pub enum ModelsRefreshError {
    /// The upstream refused, or did not answer with a listing.
    #[error("{message}")]
    Unavailable {
        message: String,
        response: Option<UpstreamModelsFailureResponse>,
    },
    /// `InvalidProxyConfigurationError`.
    #[error("{0}")]
    InvalidProxy(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// `modelsRefreshErrorMessage` of a refusal.
fn unavailable_message(error: &UpstreamModelsUnavailableError) -> String {
    let Some(response) = &error.display else {
        return error
            .source
            .as_ref()
            .map_or_else(|| error.to_string(), ToString::to_string);
    };
    let summary = match floway_json::string::trim(&response.body) {
        "" => format!("HTTP {}", response.status),
        body => format!("HTTP {}: {body}", response.status),
    };
    let headers = response.headers.iter().map(|(name, value)| format!("{name}: {value}"));
    match headers.collect::<Vec<_>>().join("\n") {
        headers if headers.is_empty() => summary,
        headers => format!("{summary}\n\n{headers}"),
    }
}

impl ModelsRefreshError {
    fn redacted(error: anyhow::Error, redact: impl Fn(&str) -> String) -> Self {
        if let Some(unavailable) = error.downcast_ref::<UpstreamModelsUnavailableError>() {
            let redacted = |response: &UpstreamModelsFailureResponse| UpstreamModelsFailureResponse {
                body: redact(&response.body),
                ..response.clone()
            };
            return Self::Unavailable {
                message: redact(&unavailable_message(unavailable)),
                response: unavailable.display.as_ref().map(redacted),
            };
        }
        // The chain is worth keeping when nothing in it is secret.
        let details = format!("{error:?}");
        if redact(&details) == details {
            Self::Other(error)
        } else {
            Self::Other(anyhow!(redact(&error.to_string())))
        }
    }
}

struct LocalOnly;

impl Fetcher for LocalOnly {
    fn fetch(&self, _request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        let message = "Unexpected network fetch while refreshing a local-only upstream catalog";
        Box::pin(async move { Err(HttpError::Local(message.into())) })
    }
}

/// `tagModelEntries`.
fn tagged(
    mode: UpstreamCatalogMode,
    manual: &[UpstreamModelConfig],
    models: Vec<UpstreamModel>,
) -> Vec<UpstreamModelEntry> {
    let manual: HashSet<&str> = manual.iter().map(|model| model.upstream_model_id.as_str()).collect();
    let is_manual = |model: &UpstreamModel| match mode {
        UpstreamCatalogMode::LocalManual => true,
        UpstreamCatalogMode::Remote => false,
        UpstreamCatalogMode::Hybrid => manual.contains(model.upstream_model_id.as_str()),
    };
    let entries = models.into_iter().map(|model| UpstreamModelEntry {
        source: match is_manual(&model) {
            true => UpstreamModelSource::Manual,
            false => UpstreamModelSource::Auto,
        },
        model,
    });
    entries.collect()
}

#[derive(Clone)]
pub struct ModelsRefresher {
    pub registry: UpstreamRegistry,
    pub dial: DialEnvironment,
}

impl ModelsRefresher {
    fn repo(&self) -> &Repo {
        &self.dial.repo
    }

    /// `refreshModels`: lists the models again if that is due.
    pub async fn refresh(&self, id: &str, version: i64) -> Result<ModelsRefreshOutcome, ModelsRefreshError> {
        self.run(id, version, false).await
    }

    /// `refreshModelsExplicit`: when the operator asks.
    pub async fn refresh_now(&self, id: &str, version: i64) -> Result<ModelsRefreshOutcome, ModelsRefreshError> {
        self.run(id, version, true).await
    }

    async fn run(&self, id: &str, version: i64, explicit: bool) -> Result<ModelsRefreshOutcome, ModelsRefreshError> {
        let id = id.to_owned();
        let stored = self.repo().call(move |repo| repo.upstreams().get_by_id(&id)).await?;
        let Some(stored) = stored.filter(|stored| stored.version == version) else {
            return Ok(ModelsRefreshOutcome::Superseded);
        };
        let upstream = match explicit {
            true => self.registry.get(&stored.kind).map_err(anyhow::Error::from)?,
            false => match self.registry.find(&stored.kind) {
                Some(upstream) => upstream,
                None => return Ok(ModelsRefreshOutcome::NotDue),
            },
        };
        let requires_network = upstream.requires_network_for_models(&stored.config)?;
        if !explicit {
            let now = self.repo().now_ms();
            if !is_models_cache_due(&stored.models_cache, now, requires_network) {
                return Ok(ModelsRefreshOutcome::NotDue);
            }
            if is_backing_off(&stored.models_cache, now) {
                return Ok(ModelsRefreshOutcome::Backoff);
            }
        }
        let manual = match upstream.catalog_mode() {
            UpstreamCatalogMode::Remote => Vec::new(),
            _ => {
                let id = stored.id.clone();
                let list = move |repo: floway_gateway_repo::Ctx<'_>| repo.upstream_models().list_manual_models(&id);
                self.repo().call(list).await?
            }
        };

        let models = match self.list(upstream, &stored, &manual, requires_network, explicit).await {
            Ok(models) => models,
            Err(error @ ModelsRefreshError::InvalidProxy(_)) if explicit => return Err(error),
            Err(error) => return Err(self.record_failure(&stored, error).await),
        };
        let entries = tagged(upstream.catalog_mode(), &manual, models);
        let input = ModelsRefreshSuccessInput {
            id: stored.id.clone(),
            version,
            revision: MODEL_CATALOG_REVISION,
            fetched_at: self.repo().now_ms(),
            models: entries.clone(),
        };
        let publish = move |repo: floway_gateway_repo::Ctx<'_>| repo.upstreams().publish_models_refresh(&input);
        let publication = match self.repo().call(publish).await? {
            Some(version) => Publication::Published { version },
            None => Publication::LostRace,
        };
        Ok(ModelsRefreshOutcome::Discovered { entries, publication })
    }

    async fn list(
        &self,
        upstream: &Arc<dyn Upstream>,
        stored: &StoredUpstreamRecord,
        manual: &[UpstreamModelConfig],
        requires_network: bool,
        explicit: bool,
    ) -> Result<Vec<UpstreamModel>, ModelsRefreshError> {
        let target = UpstreamDialTarget {
            id: stored.id.clone(),
            proxy_fallback_list: stored.proxy_fallback_list.clone(),
        };
        let fetcher = match (requires_network, explicit) {
            (false, _) => Arc::new(LocalOnly),
            (true, true) => self
                .dial
                .validated_fetcher(&target)
                .await
                .map_err(|error| match error {
                    DialPolicyError::InvalidProxy(message) => ModelsRefreshError::InvalidProxy(message),
                    DialPolicyError::Repository(error) => ModelsRefreshError::Other(error),
                })?,
            (true, false) => RequestDial::new(self.dial.clone()).fetcher(&target).await?,
        };
        let fetcher = RedactingFetcher::new(fetcher);
        let access = UpstreamAccess {
            fetcher: Arc::new(fetcher.clone()),
            repo: Arc::new(UpstreamState(self.repo().clone())),
        };
        let models = upstream.get_models(stored, manual, access).await;
        models.map_err(|error| ModelsRefreshError::redacted(error, |text| fetcher.redact(text)))
    }

    /// Stores why the refresh failed. If that fails too, the error tells of
    /// both.
    async fn record_failure(&self, stored: &StoredUpstreamRecord, error: ModelsRefreshError) -> ModelsRefreshError {
        let input = ModelsRefreshFailureInput {
            id: stored.id.clone(),
            version: stored.version,
            error: floway_gateway_repo::upstreams::ModelsRefreshError {
                message: stored_error_message(error.to_string()),
                at: self.repo().now_ms(),
            },
        };
        let record = move |repo: floway_gateway_repo::Ctx<'_>| repo.upstreams().record_models_refresh_failure(&input);
        match self.repo().call(record).await {
            Ok(_) => error,
            Err(second) => ModelsRefreshError::Other(second.context(error.to_string())),
        }
    }

    fn is_due(&self, row: &EnabledUpstreamModelsCacheRow, now: i64) -> anyhow::Result<bool> {
        let Some(upstream) = self.registry.find(&row.kind) else {
            return Ok(false);
        };
        Ok(!is_backing_off(&row.models_cache, now)
            && is_models_cache_due(
                &row.models_cache,
                now,
                upstream.requires_network_for_models(&row.config)?,
            ))
    }

    /// `refreshAllUpstreamModels`: every listing that is due, at once.
    pub async fn refresh_all(&self) -> anyhow::Result<()> {
        let list = |repo: floway_gateway_repo::Ctx<'_>| repo.upstreams().list_enabled_models_cache_rows();
        let rows = self.repo().call(list).await?;
        let now = self.repo().now_ms();
        let mut due = Vec::new();
        for row in &rows {
            if self.is_due(row, now)? {
                due.push(async move {
                    if let Err(error) = self.refresh(&row.id, row.version).await {
                        tracing::error!("[models-refresh] scheduled refresh failed for {}: {error:?}", row.id);
                    }
                });
            }
        }
        join_all(due).await;
        Ok(())
    }

    /// `scheduleUpstreamModelsRefresh`: after an upstream was saved, without
    /// waiting for the outcome.
    pub fn schedule(&self, stored: &StoredUpstreamRecord) -> anyhow::Result<()> {
        let Some(upstream) = self.registry.find(&stored.kind) else {
            return Ok(());
        };
        if !stored.enabled || !upstream.requires_network_for_models(&stored.config)? {
            return Ok(());
        }
        let (refresher, id, version) = (self.clone(), stored.id.clone(), stored.version);
        tokio::spawn(async move {
            if let Err(error) = refresher.refresh(&id, version).await {
                tracing::error!("[models-refresh] background refresh failed for {id}: {error:?}");
            }
        });
        Ok(())
    }
}
