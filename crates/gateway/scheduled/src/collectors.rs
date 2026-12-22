//! Old request logs, response ids of upstreams, files no row owns and images.
//! Port of `request-logs.ts`, `upstream-responses-state.ts` and
//! `spilled-files.ts` in `gateway/scheduled/src`.

use floway_gateway_repo::Ctx;

use crate::Maintenance;
use crate::expiration_sweeps::MAX_FILES_RETIRED_PER_TICK;

const DAY_MS: i64 = 86_400_000;
const DELETE_BATCH_SIZE: i64 = 500;
const REQUEST_LOG_MAX_BATCHES: usize = 4;
const UPSTREAM_RESPONSES_STATE_MAX_BATCHES: usize = 20;
const FILE_CLAIM_TIMEOUT_MS: i64 = 60 * 60 * 1000;

impl Maintenance {
    /// Until a batch is not full, letting others at the database in between.
    async fn delete_in_batches(
        &self,
        max_batches: usize,
        delete: impl Fn(Ctx<'_>) -> anyhow::Result<i64> + Copy + Send + 'static,
    ) -> anyhow::Result<()> {
        for _ in 0..max_batches {
            if self.repo().call(delete).await? < DELETE_BATCH_SIZE {
                break;
            }
        }
        Ok(())
    }

    pub(crate) async fn sweep_expired_request_logs(&self, now: i64) -> anyhow::Result<()> {
        let settings = self.repo().call(|repo| repo.site_settings().get()).await?;
        let Some(retention_days) = settings.request_logs.retention_days else {
            return Ok(());
        };
        let cutoff = now - retention_days * DAY_MS;
        self.delete_in_batches(REQUEST_LOG_MAX_BATCHES, move |repo| {
            repo.request_logs().delete_before_batch(cutoff, DELETE_BATCH_SIZE)
        })
        .await
    }

    pub(crate) async fn sweep_upstream_responses_state(&self, now: i64) -> anyhow::Result<()> {
        self.delete_in_batches(UPSTREAM_RESPONSES_STATE_MAX_BATCHES, move |repo| {
            repo.upstream_responses_state()
                .delete_expired_batch(now, DELETE_BATCH_SIZE)
        })
        .await
    }

    /// `collectSpilledFiles`: the rows go once the files are gone.
    pub(crate) async fn collect_spilled_files(&self, now: i64) -> anyhow::Result<()> {
        let token = self.token();
        let claimed = token.clone();
        let claim = move |repo: Ctx<'_>| {
            let stale = now - FILE_CLAIM_TIMEOUT_MS;
            repo.spilled_files()
                .claim_collectible(&claimed, now, stale, MAX_FILES_RETIRED_PER_TICK)
        };
        let keys = self.repo().call(claim).await?;
        if keys.is_empty() {
            return Ok(());
        }
        self.repo().files().delete_keys(&keys).await?;
        let acknowledged = self
            .repo()
            .call(move |repo| repo.spilled_files().acknowledge(&token))
            .await?;
        anyhow::ensure!(
            usize::try_from(acknowledged)? == keys.len(),
            "Spilled-file collection acknowledged {acknowledged} of {} claimed files",
            keys.len()
        );
        Ok(())
    }

    pub(crate) async fn sweep_image_cache(&self, now: i64) -> anyhow::Result<()> {
        self.repo()
            .call(move |repo| repo.image_cache().sweep_expired(now))
            .await
    }
}
