//! Reads the usage and the owner of an Ollama Cloud account. Port of
//! `usage-probe.ts`, `account-probe.ts` and `pipelines/stages/arm-probes.ts` in
//! `upstreams/ollama/runtime/src`.
//!
//! <https://github.com/ollama/ollama/blob/eab97e9f92b9a25c2d52d2cc6c1b1c99bd9fae21/docs/api/cloud-usage.mdx>
//! <https://github.com/ollama/ollama/blob/eab97e9f92b9a25c2d52d2cc6c1b1c99bd9fae21/docs/api/balance.mdx>

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use floway_http::Fetcher;
use floway_upstream_runtime::registry::{UpstreamAccess, is_usage_refresh_due};
use floway_upstream_runtime::services::{UpstreamRuntimeRepo, UpstreamServices, record_upstream_metrics};
use floway_upstream_shared::record::{UpstreamRecord, UpstreamSnapshot};
use futures_util::future::join;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::account_usage::{metrics, read_account_usage};
use crate::api::ask;
use crate::config::{OllamaUpstreamConfig, ollama_config};
use crate::state::{Account, OllamaUpstreamState, UsageObservation, UsageProbe};

/// `OLLAMA_USAGE_PROBE_MIN_INTERVAL_MS`: as often as Ollama says to ask.
/// <https://github.com/ollama/ollama/blob/eab97e9f92b9a25c2d52d2cc6c1b1c99bd9fae21/docs/api/cloud-usage.mdx>
const USAGE_PROBE_MIN_INTERVAL_MS: f64 = 60_000.0;

/// `OLLAMA_ACCOUNT_PROBE_MIN_INTERVAL_MS`: subscriptions change with a bill at
/// most.
const ACCOUNT_PROBE_MIN_INTERVAL_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

/// `OLLAMA_ACCOUNT_FAILURE_COOLDOWN_MS`.
const ACCOUNT_FAILURE_COOLDOWN_MS: i64 = 60_000;

struct Failure {
    version: i64,
    at: i64,
}

#[derive(Default)]
pub struct Probes {
    /// The upstreams whose accounts could not be read lately. The state has no
    /// place for that, and requests must not ask again each.
    account_failures: Mutex<HashMap<String, Failure>>,
    /// The upstreams, by id and version, that requests are having read. TS lets
    /// requests that end meanwhile ask once more.
    running: Mutex<HashSet<(String, i64)>>,
}

struct Running<'p> {
    probes: &'p Probes,
    upstream: (String, i64),
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.probes.running.lock().remove(&self.upstream);
    }
}

/// `resolvePersistVersion`: the version of the stored upstream that a reading
/// belongs to. `None` for a configuration that is not stored (as it is).
async fn stored_version(
    id: &str,
    config: &OllamaUpstreamConfig,
    repo: &dyn UpstreamRuntimeRepo,
    expected: Option<i64>,
) -> Result<Option<i64>> {
    if id.is_empty() || expected.is_some() {
        return Ok(expected.filter(|_| !id.is_empty()));
    }
    let Some((stored, version)) = repo.get_by_id(id).await? else {
        return Ok(None);
    };
    Ok((ollama_config(&stored)? == *config).then_some(version))
}

/// `persistUsageReading`. Neither older attempts nor those of another version
/// replace what is there.
async fn save_usage(
    repo: &dyn UpstreamRuntimeRepo,
    id: &str,
    version: i64,
    attempted_at: i64,
    read: Result<UsageObservation, String>,
) -> Result<()> {
    let observed = read.as_ref().ok().cloned();
    let is_accepted = Arc::new(Mutex::new(false));
    let accepted = is_accepted.clone();
    repo.save_state(
        id,
        Box::new(move |current, current_version| {
            *accepted.lock() = false;
            if current_version != version {
                return Ok(current);
            }
            let mut state = OllamaUpstreamState::read(&current)?;
            let attempted_at = attempted_at as f64;
            let previous = state.usage_probe.take();
            if previous.as_ref().is_some_and(|probe| probe.attempted_at > attempted_at) {
                return Ok(current);
            }
            *accepted.lock() = true;
            state.usage_probe = Some(UsageProbe {
                attempted_at,
                observation: read
                    .as_ref()
                    .ok()
                    .cloned()
                    .or_else(|| previous.and_then(|probe| probe.observation)),
                error: read.as_ref().err().cloned(),
            });
            Ok(serde_json::to_value(state)?)
        }),
    )
    .await?;
    let is_accepted = *is_accepted.lock();
    if let Some(observation) = observed.filter(|_| is_accepted) {
        let metrics = metrics(&read_account_usage(Some(&observation.data))?);
        record_upstream_metrics(repo, id, &metrics, observation.fetched_at as i64).await?;
    }
    Ok(())
}

async fn read_usage(
    config: &OllamaUpstreamConfig,
    fetcher: &dyn Fetcher,
    repo: &dyn UpstreamRuntimeRepo,
) -> Result<UsageObservation> {
    let (usage, balance) = join(
        ask(config, "/api/usage", None, fetcher),
        ask(config, "/api/balance", None, fetcher),
    )
    .await;
    let data = json!({ "usage": usage?, "balance": balance? });
    read_account_usage(Some(&data))?;
    Ok(UsageObservation {
        fetched_at: repo.now_ms() as f64,
        data,
    })
}

/// `refreshOllamaUsageProbe`: reads the usage and keeps how that went.
/// `version` is that of the stored upstream, if the caller knows it.
pub async fn refresh_usage(
    id: &str,
    config: &OllamaUpstreamConfig,
    fetcher: &dyn Fetcher,
    repo: &dyn UpstreamRuntimeRepo,
    version: Option<i64>,
) -> Result<UsageObservation> {
    let attempted_at = repo.now_ms();
    let version = stored_version(id, config, repo, version).await?;
    let read = read_usage(config, fetcher, repo).await;
    if let Some(version) = version {
        let outcome = read.as_ref().map(Clone::clone).map_err(ToString::to_string);
        let saved = save_usage(repo, id, version, attempted_at, outcome).await;
        if let Err(unsaved) = saved {
            return Err(match read {
                Ok(_) => unsaved,
                Err(error) => {
                    let both = format!("{error:#}; {unsaved:#}");
                    anyhow::anyhow!(both).context("Ollama usage refresh and outcome persistence failed")
                }
            });
        }
    }
    read
}

fn text(answer: &Map<String, Value>, key: &str) -> Option<String> {
    let text = answer.get(key)?.as_str()?;
    (!text.is_empty()).then(|| text.to_owned())
}

/// `fetchOllamaAccount`. The keys have capitals and are more than the client's
/// `UserResponse` declares, as an untagged Go struct is printed. GET is not
/// allowed. The avatar is left out: showing it would have the operator's
/// browser ask ollama.com for it.
/// <https://github.com/ollama/ollama/blob/f0078ae4766d0d570e196158f20dde309bd96124/api/types.go#L939-L949>
async fn read_account(
    config: &OllamaUpstreamConfig,
    fetcher: &dyn Fetcher,
    repo: &dyn UpstreamRuntimeRepo,
) -> Result<Account> {
    let answer = ask(config, "/api/me", Some(json!({})), fetcher).await?;
    Ok(Account {
        fetched_at: repo.now_ms() as f64,
        plan: text(&answer, "Plan"),
        name: text(&answer, "Name"),
        email: text(&answer, "Email"),
    })
}

/// `persistAccountEntry`. The later reading wins, whichever is written first.
async fn save_account(repo: &dyn UpstreamRuntimeRepo, id: &str, version: i64, account: Account) -> Result<()> {
    let save = move |current: Value, current_version: i64| {
        if current_version != version {
            return Ok(current);
        }
        let mut state = OllamaUpstreamState::read(&current)?;
        if matches!(&state.account, Some(known) if known.fetched_at > account.fetched_at) {
            return Ok(current);
        }
        state.account = Some(account.clone());
        Ok(serde_json::to_value(state)?)
    };
    repo.save_state(id, Box::new(save)).await
}

impl Probes {
    /// `refreshOllamaAccount`.
    pub async fn refresh_account(
        &self,
        id: &str,
        config: &OllamaUpstreamConfig,
        fetcher: &dyn Fetcher,
        repo: &dyn UpstreamRuntimeRepo,
        version: Option<i64>,
    ) -> Result<Account> {
        let version = stored_version(id, config, repo, version).await?;
        let read = read_account(config, fetcher, repo).await;
        if let Some(version) = version {
            match &read {
                Ok(account) => {
                    self.account_failures.lock().remove(id);
                    save_account(repo, id, version, account.clone()).await?;
                }
                Err(_) => {
                    let failure = Failure {
                        version,
                        at: repo.now_ms(),
                    };
                    self.account_failures.lock().insert(id.to_owned(), failure);
                }
            }
        }
        read
    }

    /// `isOllamaAccountProbeDue`.
    fn is_account_due(&self, state: &OllamaUpstreamState, now: i64, upstream: &UpstreamSnapshot) -> bool {
        let is_known = |account: &Account| now as f64 - account.fetched_at < ACCOUNT_PROBE_MIN_INTERVAL_MS;
        let failed =
            |failure: &Failure| failure.version == upstream.version && now - failure.at < ACCOUNT_FAILURE_COOLDOWN_MS;
        !state.account.as_ref().is_some_and(is_known)
            && !self.account_failures.lock().get(&upstream.id).is_some_and(failed)
    }

    async fn run(
        &self,
        upstream: &UpstreamSnapshot,
        config: &OllamaUpstreamConfig,
        services: &UpstreamServices,
    ) -> Result<()> {
        let running = (upstream.id.clone(), upstream.version);
        if !self.running.lock().insert(running.clone()) {
            return Ok(());
        }
        let _running = Running {
            probes: self,
            upstream: running,
        };
        let repo = &*services.repo;
        let id = upstream.id.as_str();
        let Some((stored, version)) = repo.get_by_id(id).await? else {
            return Ok(());
        };
        if version != upstream.version {
            return Ok(());
        }
        let state = OllamaUpstreamState::read(&stored.state)?;
        let now = repo.now_ms();
        let fetcher = &*services.http.fetcher(upstream);
        // `isOllamaUsageProbeDue`.
        let is_usage_due = state
            .usage_probe
            .as_ref()
            .is_none_or(|probe| now as f64 - probe.attempted_at >= USAGE_PROBE_MIN_INTERVAL_MS);
        let is_account_due = self.is_account_due(&state, now, upstream);
        let usage = async {
            if is_usage_due && let Err(error) = refresh_usage(id, config, fetcher, repo, Some(version)).await {
                tracing::warn!("Failed to refresh Ollama usage for {id}: {error:#}");
            }
        };
        let account = async {
            if is_account_due && let Err(error) = self.refresh_account(id, config, fetcher, repo, Some(version)).await {
                tracing::warn!("Failed to refresh Ollama account for {id}: {error:#}");
            }
        };
        join(usage, account).await;
        Ok(())
    }

    /// `armOllamaProbes`: has the account of an upstream read that was just
    /// used, if that is due. These exchanges are not part of the request's
    /// record.
    pub fn arm(
        self: &Arc<Self>,
        upstream: &Arc<UpstreamSnapshot>,
        config: Arc<OllamaUpstreamConfig>,
        services: &UpstreamServices,
    ) {
        if !config.has_usage() || upstream.id.is_empty() {
            return;
        }
        let (probes, upstream, services) = (self.clone(), upstream.clone(), services.clone());
        services.background.clone().spawn(async move {
            if let Err(error) = probes.run(&upstream, &config, &services).await {
                tracing::error!("background work of a request failed: {error:#}");
            }
        });
    }
}

/// `runOllamaScheduledTask`.
pub async fn run_scheduled_task(record: &UpstreamRecord, access: UpstreamAccess) -> Result<()> {
    let config = ollama_config(record)?;
    if !config.has_usage() {
        return Ok(());
    }
    let state = OllamaUpstreamState::read(&record.state)?;
    let observation = state.usage_probe.and_then(|probe| probe.observation);
    let last_observed_at = observation.map(|observation| observation.fetched_at as i64);
    if is_usage_refresh_due(record, last_observed_at, access.repo.now_ms()) {
        refresh_usage(&record.id, &config, &*access.fetcher, &*access.repo, None).await?;
    }
    Ok(())
}
