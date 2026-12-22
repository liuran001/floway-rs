//! The access tokens of upstreams: remembered for a minute, and kept in the
//! state of the upstream. Port of `acquireVertexAccessToken` and
//! `invalidateVertexAccessToken` in `upstreams/vertex/runtime/src/credentials.ts`.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use floway_upstream_runtime::oauth::{OAuthFlights, OAuthTokenResolution};
use floway_upstream_runtime::services::{UpstreamRuntimeRepo, UpstreamServices};
use floway_upstream_shared::record::UpstreamSnapshot;
use parking_lot::Mutex;

use crate::config::VertexUpstreamConfig;
use crate::state::{AccessToken, VertexUpstreamState};

/// A token this close to its end is not used any more.
const REFRESH_SKEW_MS: f64 = 5.0 * 60.0 * 1000.0;

const REMEMBERED_MS: i64 = 60_000;

/// `isAccessTokenFresh`.
fn is_fresh(token: &AccessToken, now: i64) -> bool {
    token.expires_at > now as f64 + REFRESH_SKEW_MS
}

struct Remembered {
    token: AccessToken,
    at: i64,
    /// Of the upstream, whose edits may change the credentials.
    version: i64,
}

#[derive(Default)]
pub struct AccessTokens {
    /// By upstream.
    remembered: Mutex<HashMap<String, Remembered>>,
    flights: Arc<OAuthFlights<OAuthTokenResolution<AccessToken>>>,
}

impl AccessTokens {
    fn remember(&self, upstream_id: &str, version: i64, token: &AccessToken, now: i64) {
        let entry = Remembered {
            token: token.clone(),
            at: now,
            version,
        };
        self.remembered.lock().insert(upstream_id.to_owned(), entry);
    }

    fn known(&self, upstream: &UpstreamSnapshot, now: i64) -> Option<AccessToken> {
        let remembered = self.remembered.lock();
        let entry = remembered.get(&upstream.id)?;
        let is_usable =
            entry.version == upstream.version && is_fresh(&entry.token, now) && now - entry.at < REMEMBERED_MS;
        is_usable.then(|| entry.token.clone())
    }

    /// `acquireVertexAccessToken`. `force` has a new token minted. Tokens are
    /// asked for outside of the request's record, as they are secrets.
    pub async fn acquire(
        self: &Arc<Self>,
        upstream: &UpstreamSnapshot,
        config: &Arc<VertexUpstreamConfig>,
        services: &UpstreamServices,
        force: bool,
    ) -> Result<OAuthTokenResolution<AccessToken>> {
        let known = if force {
            None
        } else {
            self.known(upstream, services.repo.now_ms())
        };
        if let Some(entry) = known {
            return Ok(OAuthTokenResolution {
                entry,
                freshly_minted: false,
            });
        }
        let (tokens, config, repo) = (self.clone(), config.clone(), services.repo.clone());
        let (id, version) = (upstream.id.clone(), upstream.version);
        let fetcher = services.http.fetcher(upstream);
        let key = format!("{version} {force} {id}");
        let refresh = async move {
            if !force {
                let stored = repo.get_by_id(&id).await?;
                let (stored, stored_version) =
                    stored.with_context(|| format!("Vertex upstream {id} disappeared mid-token-refresh"))?;
                let token = VertexUpstreamState::read(&stored.state)?.access_token;
                let is_usable = |token: &AccessToken| stored_version == version && is_fresh(token, repo.now_ms());
                if let Some(entry) = token.filter(is_usable) {
                    tokens.remember(&id, version, &entry, repo.now_ms());
                    return Ok(OAuthTokenResolution {
                        entry,
                        freshly_minted: false,
                    });
                }
            }
            let entry = config.credentials.mint(&*fetcher, repo.now_ms()).await?;
            tokens.remember(&id, version, &entry, repo.now_ms());
            // The request goes on with a token that could not be kept.
            if let Err(error) = persist(&*repo, &id, version, entry.clone()).await {
                tracing::warn!("Failed to persist Vertex access token for {id}: {error:#}");
            }
            Ok(OAuthTokenResolution {
                entry,
                freshly_minted: true,
            })
        };
        self.flights.run(key, refresh).await
    }

    /// `invalidateVertexAccessToken`. A refusal that comes late leaves a newer
    /// token alone.
    pub async fn invalidate(&self, upstream_id: &str, rejected: &str, repo: &dyn UpstreamRuntimeRepo) -> Result<()> {
        {
            let mut remembered = self.remembered.lock();
            if remembered
                .get(upstream_id)
                .is_some_and(|entry| entry.token.token == rejected)
            {
                remembered.remove(upstream_id);
            }
        }
        let rejected = rejected.to_owned();
        let forget = move |current: serde_json::Value, _| {
            let state = VertexUpstreamState::read(&current)?;
            Ok(match state.access_token {
                Some(entry) if entry.token == rejected => VertexUpstreamState::default().to_value(),
                _ => current,
            })
        };
        repo.save_state(upstream_id, Box::new(forget)).await
    }
}

async fn persist(repo: &dyn UpstreamRuntimeRepo, id: &str, version: i64, token: AccessToken) -> Result<()> {
    let keep = move |current: serde_json::Value, current_version| {
        if current_version != version {
            return Ok(current);
        }
        VertexUpstreamState::read(&current)?;
        let state = VertexUpstreamState {
            access_token: Some(token.clone()),
        };
        Ok(state.to_value())
    };
    repo.save_state(id, Box::new(keep)).await
}
