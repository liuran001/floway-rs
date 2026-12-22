//! Reads the usage and the owner of an account. Port of `probe.ts` and
//! `pipelines/stages/arm-probes.ts` in `upstreams/kimi-code/runtime/src`.
//!
//! The official client asks both with the bearer it has.
//! <https://github.com/MoonshotAI/kimi-code/blob/fec742878d73678082b304c887e4fb1564088c54/packages/oauth/src/managed-usage.ts#L218-L233>
//! <https://github.com/MoonshotAI/kimi-code/blob/fec742878d73678082b304c887e4fb1564088c54/packages/oauth/src/managed-userinfo.ts#L163-L178>

use std::sync::Arc;

use anyhow::{Result, anyhow};
use floway_http::Fetcher;
use floway_upstream_runtime::ResponseHead;
use floway_upstream_runtime::probes::RunningProbes;
use floway_upstream_runtime::registry::{UpstreamAccess, is_usage_refresh_due};
use floway_upstream_runtime::services::{UpstreamRuntimeRepo, UpstreamServices, record_upstream_metrics};
use floway_upstream_shared::record::{UpstreamRecord, UpstreamSnapshot};
use futures_util::future::join;
use parking_lot::Mutex;
use serde_json::Value;

use crate::config::{KimiCodeUpstreamConfig, kimi_code_config};
use crate::state::{KimiCodeUpstreamState, Observation, Probe, read_kimi_code_account};
use crate::usage::{metrics, read_kimi_code_usage};

/// How old the last attempt has to be before a request makes another: a minute
/// for the usage and a day for the owner. A 403 or 429 has the usage read at
/// any time. That is Floway's own choice.
const USAGE_INTERVAL_MS: f64 = 60_000.0;
const ACCOUNT_INTERVAL_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeKind {
    Usage,
    /// Only for display: quota and inference go without.
    /// <https://github.com/MoonshotAI/kimi-code/blob/fec742878d73678082b304c887e4fb1564088c54/packages/oauth/src/managed-userinfo.ts#L43-L47>
    Account,
}

impl ProbeKind {
    fn path(self) -> &'static str {
        match self {
            Self::Usage => "/usages",
            Self::Account => "/me",
        }
    }

    fn slot(self, state: &mut KimiCodeUpstreamState) -> &mut Option<Probe> {
        match self {
            Self::Usage => &mut state.usage_probe,
            Self::Account => &mut state.account_probe,
        }
    }

    /// `isKimiCodeUsageProbeDue` and `isKimiCodeAccountProbeDue`.
    fn is_due(self, state: &KimiCodeUpstreamState, now: i64) -> bool {
        let (probe, interval) = match self {
            Self::Usage => (&state.usage_probe, USAGE_INTERVAL_MS),
            Self::Account => (&state.account_probe, ACCOUNT_INTERVAL_MS),
        };
        probe
            .as_ref()
            .is_none_or(|probe| now as f64 - probe.attempted_at >= interval)
    }

    async fn read(self, config: &KimiCodeUpstreamConfig, fetcher: &dyn Fetcher) -> Result<Value> {
        let told = config.ask(self.path(), fetcher).await?;
        match self {
            Self::Usage => {
                read_kimi_code_usage(Some(&told))?;
                Ok(told)
            }
            Self::Account => Ok(read_kimi_code_account(Some(&told))?),
        }
    }
}

/// `persistProbe`: whether the reading was kept. Neither older attempts nor
/// those of another version replace what is there.
async fn persist(
    repo: &dyn UpstreamRuntimeRepo,
    id: &str,
    version: i64,
    kind: ProbeKind,
    attempted_at: i64,
    read: Result<Observation, String>,
) -> Result<bool> {
    let is_accepted = Arc::new(Mutex::new(false));
    let accepted = is_accepted.clone();
    let keep = move |current: Value, current_version| {
        *accepted.lock() = false;
        if current_version != version {
            return Ok(current);
        }
        let mut state = KimiCodeUpstreamState::read(&current)?;
        let attempted_at = attempted_at as f64;
        let slot = kind.slot(&mut state);
        if slot.as_ref().is_some_and(|probe| probe.attempted_at > attempted_at) {
            return Ok(current);
        }
        *accepted.lock() = true;
        let (observation, error) = match &read {
            Ok(observation) => (Some(observation.clone()), None),
            Err(error) => (slot.take().and_then(|probe| probe.observation), Some(error.clone())),
        };
        *slot = Some(Probe {
            attempted_at,
            observation,
            error,
        });
        Ok(state.to_value())
    };
    repo.save_state(id, Box::new(keep)).await?;
    let is_accepted = *is_accepted.lock();
    Ok(is_accepted)
}

/// `refreshKimiCodeUsageProbe` and `refreshKimiCodeAccountProbe`: asks Kimi and
/// keeps how that went. `version` is that of the stored upstream, if the caller
/// knows it.
pub async fn refresh(
    kind: ProbeKind,
    id: &str,
    config: &KimiCodeUpstreamConfig,
    fetcher: &dyn Fetcher,
    repo: &dyn UpstreamRuntimeRepo,
    version: Option<i64>,
) -> Result<Observation> {
    let attempted_at = repo.now_ms();
    // The dashboard may ask with a key that is not saved. What that tells is
    // not kept.
    let version = match version {
        _ if id.is_empty() => None,
        Some(version) => Some(version),
        None => match repo.get_by_id(id).await? {
            Some((saved, version)) => (kimi_code_config(&saved)? == *config).then_some(version),
            None => None,
        },
    };
    let read = kind.read(config, fetcher).await.map(|data| Observation {
        fetched_at: repo.now_ms() as f64,
        data,
    });
    let Some(version) = version else {
        return read;
    };
    let outcome = read.as_ref().map(Clone::clone).map_err(ToString::to_string);
    let persisted = persist(repo, id, version, kind, attempted_at, outcome).await;
    match (read, persisted) {
        (Ok(observation), persisted) => {
            if persisted? && kind == ProbeKind::Usage {
                let metrics = metrics(&read_kimi_code_usage(Some(&observation.data))?);
                record_upstream_metrics(repo, id, &metrics, observation.fetched_at as i64).await?;
            }
            Ok(observation)
        }
        (Err(error), Ok(_)) => Err(error),
        (Err(error), Err(unsaved)) => {
            let message = error.to_string();
            Err(anyhow!("{error:#}; {unsaved:#}").context(message))
        }
    }
}

async fn run(
    running: &RunningProbes,
    upstream: &UpstreamSnapshot,
    config: &KimiCodeUpstreamConfig,
    services: &UpstreamServices,
    is_refused: bool,
) -> Result<()> {
    let start = |kind: ProbeKind| running.start(upstream, kind.path());
    let (reading_usage, reading_account) = (start(ProbeKind::Usage), start(ProbeKind::Account));
    let repo = &*services.repo;
    let id = upstream.id.as_str();
    let Some((saved, version)) = repo.get_by_id(id).await? else {
        return Ok(());
    };
    if version != upstream.version || kimi_code_config(&saved)? != *config {
        return Ok(());
    }
    let state = KimiCodeUpstreamState::read(&saved.state)?;
    let now = repo.now_ms();
    let fetcher = &*services.http.fetcher(upstream);
    let probe = async |kind: ProbeKind, what: &str, is_due: bool| {
        if is_due && let Err(error) = refresh(kind, id, config, fetcher, repo, Some(version)).await {
            tracing::warn!("Failed to refresh Kimi Code {what} for {id}: {error:#}");
        }
    };
    let is_due = |kind: ProbeKind| kind.is_due(&state, now);
    let is_usage_due = is_refused || reading_usage.is_some() && is_due(ProbeKind::Usage);
    let is_account_due = reading_account.is_some() && is_due(ProbeKind::Account);
    join(
        probe(ProbeKind::Usage, "usage", is_usage_due),
        probe(ProbeKind::Account, "account", is_account_due),
    )
    .await;
    Ok(())
}

/// `kimiCodeArmProbesStage`: has the account of an upstream read that was just
/// used, if that is due. These exchanges are not part of the request's record.
/// <https://www.kimi.com/code/docs/en/kimi-code/error-reference.html>
pub fn arm(
    running: &Arc<RunningProbes>,
    upstream: &Arc<UpstreamSnapshot>,
    config: Arc<KimiCodeUpstreamConfig>,
    services: &UpstreamServices,
    answered: &ResponseHead,
) {
    let is_refused = matches!(answered.status, 403 | 429);
    if upstream.id.is_empty() || !(answered.is_success() || is_refused) {
        return;
    }
    let (running, upstream, services) = (running.clone(), upstream.clone(), services.clone());
    services.background.clone().spawn(async move {
        if let Err(error) = run(&running, &upstream, &config, &services, is_refused).await {
            tracing::error!("background work of a request failed: {error:#}");
        }
    });
}

/// `runKimiCodeScheduledTask`.
pub async fn run_scheduled_task(record: &UpstreamRecord, access: UpstreamAccess) -> Result<()> {
    let config = kimi_code_config(record)?;
    let state = KimiCodeUpstreamState::read(&record.state)?;
    let (fetcher, repo) = (&*access.fetcher, &*access.repo);
    let observation = state.usage_probe.as_ref().and_then(|probe| probe.observation.as_ref());
    let last_observed_at = observation.map(|observation| observation.fetched_at as i64);
    let now = repo.now_ms();
    if !is_usage_refresh_due(record, last_observed_at, now) {
        return Ok(());
    }
    let probe = async |kind: ProbeKind, is_due: bool| match is_due {
        true => refresh(kind, &record.id, &config, fetcher, repo, None).await.err(),
        false => None,
    };
    let (usage, account) = join(
        probe(ProbeKind::Usage, true),
        probe(ProbeKind::Account, ProbeKind::Account.is_due(&state, now)),
    )
    .await;
    let failures: Vec<_> = [usage, account]
        .into_iter()
        .flatten()
        .map(|error| format!("{error:#}"))
        .collect();
    match failures.is_empty() {
        true => Ok(()),
        false => Err(anyhow!(failures.join("; ")).context("Kimi Code scheduled probes failed")),
    }
}
