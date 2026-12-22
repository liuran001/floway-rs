//! Token refreshes that concurrent requests share. Port of
//! `upstreams/core/runtime/src/oauth.ts`.
//!
//! A refresh runs as a task of its own, so a client that leaves does not
//! interrupt the storing of a rotated token, as `waitUntil` did.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Error, Result, anyhow};
use floway_http::{BoxFuture, HttpHeaders};
use floway_protocols::common::BufferedHttpBody;
use futures_util::FutureExt;
use futures_util::future::Shared;

pub const OAUTH_REFRESH_TIMEOUT: Duration = Duration::from_secs(15);

/// Counts as a failure of the network, so other upstreams are tried.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("OAuth token refresh timed out after {}ms", .0.as_millis())]
pub struct OAuthRefreshTimeoutError(pub Duration);

/// The token endpoint asks to come back later.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct OAuthTokenRateLimitError {
    pub message: String,
    pub status: u16,
    pub headers: HttpHeaders,
    pub body: BufferedHttpBody,
}

impl OAuthTokenRateLimitError {
    /// A `retry_after` replaces the header of that name.
    pub fn new(
        message: impl Into<String>,
        mut headers: HttpHeaders,
        retry_after: Option<&str>,
        body: BufferedHttpBody,
    ) -> Self {
        if let Some(retry_after) = retry_after.filter(|value| !value.is_empty()) {
            headers.set("retry-after", retry_after);
        }
        Self {
            message: message.into(),
            status: 429,
            headers,
            body,
        }
    }

    pub fn retry_after(&self) -> Option<&str> {
        self.headers.get("retry-after")
    }
}

/// An error that every request waiting for the same refresh gets.
#[derive(Clone)]
pub struct SharedError(Arc<Error>);

impl fmt::Debug for SharedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Display for SharedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for SharedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// The first `E` among `error` and its causes, also when other requests share
/// it.
pub fn find_error<E: std::error::Error + Send + Sync + 'static>(error: &Error) -> Option<&E> {
    error.chain().find_map(|link| {
        link.downcast_ref::<E>()
            .or_else(|| find_error(&link.downcast_ref::<SharedError>()?.0))
    })
}

/// The error itself, when other requests share it.
pub fn unshared(error: &Error) -> &Error {
    error
        .downcast_ref::<SharedError>()
        .map_or(error, |shared| unshared(&shared.0))
}

type Flight<T> = Shared<BoxFuture<'static, Result<T, SharedError>>>;

/// `OAuthFlightRegistry`: at most one refresh per key at a time.
pub struct OAuthFlights<T> {
    in_flight: Mutex<HashMap<String, Flight<T>>>,
}

impl<T> Default for OAuthFlights<T> {
    fn default() -> Self {
        Self {
            in_flight: Mutex::new(HashMap::new()),
        }
    }
}

impl<T: Clone + Send + Sync + 'static> OAuthFlights<T> {
    /// Joins the refresh under `key`, or starts `execute` as one.
    pub async fn run<F>(self: &Arc<Self>, key: String, execute: F) -> Result<T>
    where
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let flight = {
            let mut in_flight = self.in_flight.lock().unwrap_or_else(PoisonError::into_inner);
            in_flight
                .entry(key)
                .or_insert_with_key(|key| self.start(key.clone(), execute))
                .clone()
        };
        Ok(flight.await?)
    }

    /// Called with the registry locked, so the task cannot end before its
    /// flight is there to remove.
    fn start(self: &Arc<Self>, key: String, execute: impl Future<Output = Result<T>> + Send + 'static) -> Flight<T> {
        let flights = self.clone();
        let task = tokio::spawn(async move {
            // Removes the flight however the refresh ends.
            struct Landing<T>(Arc<OAuthFlights<T>>, String);
            impl<T> Drop for Landing<T> {
                fn drop(&mut self) {
                    let mut in_flight = self.0.in_flight.lock().unwrap_or_else(PoisonError::into_inner);
                    in_flight.remove(&self.1);
                }
            }
            let _landing = Landing(flights, key);
            tokio::time::timeout(OAUTH_REFRESH_TIMEOUT, execute)
                .await
                .unwrap_or_else(|_| Err(OAuthRefreshTimeoutError(OAUTH_REFRESH_TIMEOUT).into()))
        });
        async move {
            task.await
                .unwrap_or_else(|error| Err(anyhow!(error)))
                .map_err(|error| SharedError(Arc::new(error)))
        }
        .boxed()
        .shared()
    }
}

/// `OAuthAccountState`.
#[derive(Debug, Clone)]
pub struct OAuthAccountState<T, A> {
    pub account: A,
    pub active: bool,
    pub refresh_token: Option<String>,
    pub access_token: Option<T>,
    pub access_token_usable: bool,
}

/// `OAuthTokenResolution`.
#[derive(Debug, Clone, PartialEq)]
pub struct OAuthTokenResolution<T> {
    pub entry: T,
    pub freshly_minted: bool,
}

/// How a vendor keeps and refreshes the tokens of an account.
pub trait OAuthAccount: Send + Sync + 'static {
    type Token: Clone + Send + Sync + 'static;
    type Account: Send + Sync + 'static;
    type Minted: Send + 'static;

    fn load(&self) -> impl Future<Output = Result<OAuthAccountState<Self::Token, Self::Account>>> + Send;

    /// The account as it is after a refresh another holder may have won.
    fn load_for_recovery(
        &self,
    ) -> impl Future<Output = Result<Option<OAuthAccountState<Self::Token, Self::Account>>>> + Send {
        async { Ok(self.load().await.ok()) }
    }

    /// The answer for an account without a refresh token.
    fn unrefreshable(
        &self,
        state: OAuthAccountState<Self::Token, Self::Account>,
        force: bool,
    ) -> impl Future<Output = Result<OAuthTokenResolution<Self::Token>>> + Send;

    fn mint(
        &self,
        refresh_token: &str,
        state: &OAuthAccountState<Self::Token, Self::Account>,
    ) -> impl Future<Output = Result<Self::Minted>> + Send;

    fn persist(
        &self,
        minted: Self::Minted,
        state: &OAuthAccountState<Self::Token, Self::Account>,
    ) -> impl Future<Output = Result<Self::Token>> + Send;

    /// Whether another holder may have spent the refresh token.
    fn is_refresh_race(&self, error: &Error) -> bool;

    fn on_race_recovered(&self, _reread: &OAuthAccountState<Self::Token, Self::Account>) {}

    fn on_refresh_error(
        &self,
        _error: &Error,
        _state: &OAuthAccountState<Self::Token, Self::Account>,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
}

/// `resolveOAuthAccessToken`: the stored access token while it is usable, else
/// a new one. `force` refreshes a usable one too.
pub async fn resolve_oauth_access_token<A: OAuthAccount>(
    flights: &Arc<OAuthFlights<OAuthTokenResolution<A::Token>>>,
    key: &str,
    force: bool,
    account: A,
) -> Result<OAuthTokenResolution<A::Token>> {
    let key = format!("{force} {key}");
    flights.run(key, async move { resolve(&account, force).await }).await
}

async fn resolve<A: OAuthAccount>(account: &A, mut force: bool) -> Result<OAuthTokenResolution<A::Token>> {
    let mut may_recover = true;
    loop {
        let mut state = account.load().await?;
        if !force
            && state.access_token_usable
            && let Some(entry) = state.access_token.take()
        {
            return Ok(OAuthTokenResolution {
                entry,
                freshly_minted: false,
            });
        }
        let Some(used) = state.refresh_token.clone() else {
            return account.unrefreshable(state, force).await;
        };
        let error = match account.mint(&used, &state).await {
            Ok(minted) => {
                let entry = account.persist(minted, &state).await?;
                return Ok(OAuthTokenResolution {
                    entry,
                    freshly_minted: true,
                });
            }
            Err(error) => error,
        };
        let reread = if may_recover && account.is_refresh_race(&error) {
            account.load_for_recovery().await?
        } else {
            None
        };
        let Some(reread) =
            reread.filter(|reread| reread.active && reread.refresh_token.as_ref().is_some_and(|token| *token != used))
        else {
            account.on_refresh_error(&error, &state).await?;
            return Err(error);
        };
        account.on_race_recovered(&reread);
        if let Some(entry) = reread.access_token.filter(|_| reread.access_token_usable) {
            return Ok(OAuthTokenResolution {
                entry,
                freshly_minted: false,
            });
        }
        (may_recover, force) = (false, false);
    }
}
