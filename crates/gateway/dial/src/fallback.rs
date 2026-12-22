//! Which transports a request tries and in what order. Port of
//! `gateway/dial/src/{fallback,colo-match,transport-error}.ts`.

use std::collections::HashSet;

use floway_gateway_repo::Repo;
use floway_gateway_repo::proxies::ProxyDialBackoffPolicy;
use floway_http::{DialStage, HttpError, find_body_source_error, is_failover_transport_error};
use floway_upstream_shared::proxy_fallback_list::{
    DIRECT_CONNECT_ID, DIRECT_FETCH_ID, ProxyFallbackEntry, is_direct_fallback_id,
};

use crate::catalog::{ProxyCatalog, ProxyEntry};

/// The cooldown of a proxy for an upstream, doubled with each failure.
const PROXY_DIAL_BACKOFF_POLICY: ProxyDialBackoffPolicy = ProxyDialBackoffPolicy {
    initial_delay_seconds: 60,
    max_delay_seconds: 3600,
};

/// `entryMatchesColo`: without a known location only entries for every
/// location match.
pub(crate) fn entry_matches_colo(entry: &ProxyFallbackEntry, location: Option<&str>) -> bool {
    let has = |colos: &Vec<String>| location.is_some_and(|location| colos.iter().any(|colo| colo == location));
    entry.colos.as_ref().is_none_or(has)
}

/// `resolveFallbackPlan`: a list with nothing for this location dials
/// directly, like an empty one.
pub(crate) fn plan(list: &[ProxyFallbackEntry], location: Option<&str>) -> Vec<String> {
    let matched = list.iter().filter(|entry| entry_matches_colo(entry, location));
    let ids: Vec<String> = matched.map(|entry| entry.id.clone()).collect();
    match ids.is_empty() {
        true => vec![DIRECT_CONNECT_ID.to_owned()],
        false => ids,
    }
}

/// `runUpstreamTransport`: only failures of the network call itself let
/// another upstream try. A failure of the request's own body is no such thing
/// and comes out by itself.
pub fn classify_transport_error(error: HttpError) -> HttpError {
    if matches!(error, HttpError::BodySource { .. }) {
        return error;
    }
    if let Some(body) = find_body_source_error(&error) {
        let message = body.to_string();
        let source = Some(Box::new(error) as _);
        return HttpError::BodySource { message, source };
    }
    match error {
        HttpError::Dial { .. } | HttpError::UpgradeRejected { .. } | HttpError::Aborted(_) => error,
        error if is_failover_transport_error(&error) => error,
        error => HttpError::transport(error),
    }
}

/// One entry of the list to try.
#[derive(Clone, Copy)]
pub(crate) enum Route<'c> {
    DirectFetch,
    DirectConnect,
    Proxied(&'c ProxyEntry),
}

/// `FallbackDialConfig`.
pub(crate) struct FallbackDial {
    pub(crate) repo: Repo,
    /// Whose cooldowns to keep; none for a list that is not saved.
    pub(crate) upstream_id: Option<String>,
    pub(crate) list: Vec<String>,
    pub(crate) catalog: ProxyCatalog,
}

impl FallbackDial {
    /// `runTwoPassDial`: first the entries without a cooldown, then the
    /// others, so that no failure counts twice.
    pub(crate) async fn run<T, F>(&self, attempt: impl Fn(Route<'_>) -> F) -> Result<T, HttpError>
    where
        F: Future<Output = Result<T, HttpError>>,
    {
        let cooling = self.cooling().await?;
        let mut errors = Vec::new();
        let (first, second): (Vec<&String>, Vec<&String>) = self.list.iter().partition(|id| !cooling.contains(*id));
        for id in first.into_iter().chain(second) {
            if let Some(value) = self.try_entry(id, &attempt, &mut errors).await? {
                return Ok(value);
            }
        }
        match <[HttpError; 1]>::try_from(errors) {
            Ok([error]) => Err(error),
            Err(errors) => Err(HttpError::Aggregate {
                message: "all proxies failed at the dial layer".to_owned(),
                errors,
            }),
        }
    }

    async fn cooling(&self) -> Result<HashSet<String>, HttpError> {
        // Lists without proxies have no cooldowns to read.
        let Some(upstream) = &self.upstream_id else {
            return Ok(HashSet::new());
        };
        if self.list.iter().all(|id| is_direct_fallback_id(id)) {
            return Ok(HashSet::new());
        }
        let upstream = upstream.clone();
        let read = self.repo.call(move |repo| {
            let now = repo.now_ms().div_euclid(1000);
            let rows = repo.proxy_backoffs().list_for_upstream(&upstream)?;
            let active = rows.into_iter().filter(|row| row.expires_at > now);
            Ok(active.map(|row| row.proxy_id).collect())
        });
        read.await.map_err(|error| HttpError::Local(format!("{error:#}")))
    }

    /// `tryEntry`: nothing if the next entry is to be tried.
    async fn try_entry<T, F>(
        &self,
        id: &str,
        attempt: &impl Fn(Route<'_>) -> F,
        errors: &mut Vec<HttpError>,
    ) -> Result<Option<T>, HttpError>
    where
        F: Future<Output = Result<T, HttpError>>,
    {
        let route = match id {
            DIRECT_FETCH_ID => Route::DirectFetch,
            DIRECT_CONNECT_ID => Route::DirectConnect,
            _ => match self.catalog.get(id) {
                Some(Ok(entry)) => Route::Proxied(entry),
                _ => {
                    let message = format!("unknown proxy id in fallback list: {id}");
                    errors.push(HttpError::dial(DialStage::Config, message, None));
                    return Ok(None);
                }
            },
        };
        let error = match attempt(route).await {
            Ok(value) => {
                if matches!(route, Route::Proxied(_)) {
                    self.record(id, None).await;
                }
                return Ok(Some(value));
            }
            Err(error) => error,
        };
        match (route, &error) {
            // The request's own body and an answer to the upgrade are no fault
            // of the way there.
            (_, HttpError::BodySource { .. } | HttpError::UpgradeRejected { .. } | HttpError::Aborted(_)) => {
                return Err(error);
            }
            (Route::DirectFetch, _) | (Route::DirectConnect, HttpError::Dial { .. }) => {}
            (Route::Proxied(_), HttpError::Dial { stage, message, .. }) => {
                self.record(id, Some(format!("[{}] {message}", stage.as_str()))).await;
            }
            _ => return Err(error),
        }
        errors.push(error);
        Ok(None)
    }

    /// Clears the proxy's cooldown, or lengthens it for a failure. The request
    /// goes on if that fails.
    async fn record(&self, id: &str, failure: Option<String>) {
        let Some(upstream) = &self.upstream_id else { return };
        let (proxy, upstream) = (id.to_owned(), upstream.clone());
        let recorded = self.repo.call(move |repo| match failure {
            None => repo.proxy_backoffs().record_dial_success(&proxy, &upstream),
            Some(failure) => {
                let policy = PROXY_DIAL_BACKOFF_POLICY;
                repo.proxy_backoffs()
                    .record_dial_failure(&proxy, &upstream, &failure, policy)
            }
        });
        if let Err(error) = recorded.await {
            let upstream = self.upstream_id.as_deref();
            tracing::warn!(proxy = id, upstream, "failed to record a proxy's cooldown: {error:#}");
        }
    }
}
