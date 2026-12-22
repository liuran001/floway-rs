//! Work done every minute, whoever asks for what: expired rows and files go,
//! listings are refreshed and upstreams do their own chores. Port of
//! `gateway/scheduled` and of `platforms/node/src/scheduled-maintenance.ts`.

mod collectors;
mod expiration_sweeps;
mod upstreams;

use std::pin::pin;
use std::time::Duration;

use floway_gateway_catalog::ModelsRefresher;
use floway_gateway_dump::DumpStore;
use floway_gateway_repo::Repo;
use floway_http::BoxFuture;
use tokio::time::{Instant, Interval, MissedTickBehavior, interval_at};

const STARTUP_DELAY: Duration = Duration::from_secs(30);
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60);
const MAINTENANCE_CLAIM_TIMEOUT_MS: i64 = 5 * 60 * 1000;
const MAINTENANCE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

/// What maintenance works on.
#[derive(Clone)]
pub struct Maintenance {
    pub refresher: ModelsRefresher,
    pub dumps: DumpStore,
}

impl Maintenance {
    fn repo(&self) -> &Repo {
        &self.refresher.dial.repo
    }

    /// `startScheduledMaintenance`: runs until the task is aborted. A run that
    /// takes long does not hold up the next.
    pub fn start(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let started = Instant::now();
            let mut every_minute = interval_at(started + MAINTENANCE_INTERVAL, MAINTENANCE_INTERVAL);
            every_minute.set_missed_tick_behavior(MissedTickBehavior::Skip);
            tokio::time::sleep_until(started + STARTUP_DELAY).await;
            loop {
                let maintenance = self.clone();
                tokio::spawn(async move {
                    if let Err(error) = maintenance.run().await {
                        tracing::error!("[scheduled-maintenance] sweep failed: {error:?}");
                    }
                });
                every_minute.tick().await;
            }
        })
    }

    /// `runScheduledMaintenance`: does what is due now.
    pub async fn run(&self) -> anyhow::Result<()> {
        let now = self.repo().now_ms();
        let upstreams = report("upstreams.tasks", self.run_upstream_tasks());
        let models = report("models.refresh", self.refresher.refresh_all());
        let (_, _, storage) = tokio::join!(upstreams, models, self.maintain_storage(now));
        storage
    }

    /// Cleans up, unless another run is at it.
    async fn maintain_storage(&self, now: i64) -> anyhow::Result<()> {
        let token = self.token();
        let claimed = token.clone();
        let claim = move |repo: floway_gateway_repo::Ctx<'_>| {
            repo.scheduled_maintenance()
                .try_claim(&claimed, now, now - MAINTENANCE_CLAIM_TIMEOUT_MS)
        };
        if !self.repo().call(claim).await? {
            return Ok(());
        }
        let done = self.run_phases(&token, now).await;
        let release = move |repo: floway_gateway_repo::Ctx<'_>| repo.scheduled_maintenance().release(&token);
        match (done, self.repo().call(release).await) {
            (Err(first), Err(second)) => {
                Err(anyhow::anyhow!("{second:#}").context(format!("Scheduled maintenance failed: {first:#}")))
            }
            (done, released) => done.and(released),
        }
    }

    /// One after the other, for as long as the lease is held. A phase that
    /// fails does not stop the next.
    async fn run_phases(&self, token: &str, now: i64) -> anyhow::Result<()> {
        let phases: [(&str, BoxFuture<'_, anyhow::Result<()>>); 5] = [
            ("expirations.sweep", Box::pin(self.sweep_expirations(now))),
            ("requestLogs.sweep", Box::pin(self.sweep_expired_request_logs(now))),
            (
                "upstreamResponsesState.sweep",
                Box::pin(self.sweep_upstream_responses_state(now)),
            ),
            ("spilledFiles.collect", Box::pin(self.collect_spilled_files(now))),
            ("imageCacheStore.sweepExpired", Box::pin(self.sweep_image_cache(now))),
        ];
        let first_beat = Instant::now() + MAINTENANCE_HEARTBEAT_INTERVAL;
        let mut heartbeat = interval_at(first_beat, MAINTENANCE_HEARTBEAT_INTERVAL);
        for (index, (name, phase)) in phases.into_iter().enumerate() {
            if index > 0 {
                self.renew(token).await?;
            }
            self.keep_lease(token, &mut heartbeat, report(name, phase)).await?;
        }
        Ok(())
    }

    /// Runs `phase` to its end, renewing the lease meanwhile. Fails if that
    /// did.
    async fn keep_lease(
        &self,
        token: &str,
        heartbeat: &mut Interval,
        phase: impl Future<Output = ()>,
    ) -> anyhow::Result<()> {
        let mut phase = pin!(phase);
        loop {
            tokio::select! {
                () = &mut phase => return Ok(()),
                _ = heartbeat.tick() => {
                    if let Err(error) = self.renew(token).await {
                        phase.await;
                        return Err(error);
                    }
                }
            }
        }
    }

    async fn renew(&self, token: &str) -> anyhow::Result<()> {
        let token = token.to_owned();
        self.repo()
            .call(move |repo| repo.scheduled_maintenance().renew(&token, repo.now_ms()))
            .await
    }

    /// Tells the holder of a claim from others.
    fn token(&self) -> String {
        floway_json::encode_hex(&self.repo().random_bytes::<16>())
    }
}

async fn report(name: &str, work: impl Future<Output = anyhow::Result<()>>) {
    if let Err(error) = work.await {
        tracing::error!("[scheduled] {name} failed: {error:?}");
    }
}
