//! Deletes dumps and stored Responses state that outlived their retention.
//! Port of `gateway/scheduled/src/expiration-sweeps.ts`.

use floway_gateway_repo::Ctx;
use floway_gateway_repo::expiration_sweeps::{ExpirationDomain, ExpirationSweepCompletion};
use floway_gateway_repo::openai_responses::OPENAI_RESPONSES_REFRESH_GRANULARITY_MS;

use crate::Maintenance;

const CLAIM_TIMEOUT_MS: i64 = 60 * 60 * 1000;
const ERROR_RETRY_MS: i64 = 60 * 1000;
const PARTIAL_RETRY_MS: i64 = 1;
const OPENAI_RESPONSES_DELETE_BATCH_SIZE: i64 = 100;
const DUMP_DELETE_BATCH_SIZE: i64 = 50;
const SWEEP_UNITS_PER_TICK: i64 = 4;
const BACKFILL_ROWS_PER_TICK: i64 = 500;

/// The files whose owners one run may delete. A dump has two.
pub(crate) const MAX_FILES_RETIRED_PER_TICK: i64 = SWEEP_UNITS_PER_TICK
    * if OPENAI_RESPONSES_DELETE_BATCH_SIZE > DUMP_DELETE_BATCH_SIZE * 2 {
        OPENAI_RESPONSES_DELETE_BATCH_SIZE
    } else {
        DUMP_DELETE_BATCH_SIZE * 2
    };

fn next_openai_responses_cleanup_at(repo: Ctx<'_>, key_id: &str) -> anyhow::Result<Option<i64>> {
    let Some(key) = repo.api_keys().get_by_id(key_id)? else {
        return Ok(None);
    };
    let layers = repo.client_settings().get_effective_layers(key.user_id, &key.id)?;
    let retention_seconds = layers.resolve().openai_responses_retention_seconds.value;
    if retention_seconds == 0 {
        return Ok(None);
    }
    let item = repo.openai_responses_items().find_oldest_refreshed_at(key_id)?;
    let snapshot = repo.openai_responses_snapshots().find_oldest_refreshed_at(key_id)?;
    let oldest = item.into_iter().chain(snapshot).min();
    Ok(oldest.map(|oldest| oldest + retention_seconds * 1000 + OPENAI_RESPONSES_REFRESH_GRANULARITY_MS + 1))
}

impl Maintenance {
    async fn sweep_openai_responses(&self, key_id: String, now: i64) -> anyhow::Result<ExpirationSweepCompletion> {
        const BATCH: i64 = OPENAI_RESPONSES_DELETE_BATCH_SIZE;
        let key = key_id.clone();
        let snapshots = self
            .repo()
            .call(move |repo| repo.openai_responses_snapshots().delete_expired_batch(&key, now, BATCH))
            .await?;
        self.repo()
            .call(move |repo| {
                let items = repo
                    .openai_responses_items()
                    .delete_expired_batch(&key_id, now, BATCH)?;
                if snapshots == BATCH || items == BATCH {
                    return Ok(ExpirationSweepCompletion::Partial {
                        retry_at: now + PARTIAL_RETRY_MS,
                    });
                }
                let next_due_at = next_openai_responses_cleanup_at(repo, &key_id)?;
                Ok(ExpirationSweepCompletion::Drained { next_due_at })
            })
            .await
    }

    async fn sweep_dumps(&self, key_id: String, now: i64) -> anyhow::Result<ExpirationSweepCompletion> {
        let deleted = self
            .dumps
            .delete_expired_batch(key_id.clone(), now, DUMP_DELETE_BATCH_SIZE)
            .await?;
        if deleted == DUMP_DELETE_BATCH_SIZE {
            return Ok(ExpirationSweepCompletion::Partial {
                retry_at: now + PARTIAL_RETRY_MS,
            });
        }
        let id = key_id.clone();
        let key = self.repo().call(move |repo| repo.api_keys().get_by_id(&id)).await?;
        let next_due_at = match key.and_then(|key| key.dump_retention_seconds) {
            None => None,
            Some(retention_seconds) => {
                let oldest = self.dumps.find_oldest_created_at(key_id).await?;
                oldest.map(|oldest| oldest + retention_seconds * 1000 + 1)
            }
        };
        Ok(ExpirationSweepCompletion::Drained { next_due_at })
    }

    /// `sweepExpirations`: a batch of each of the longest overdue keys.
    pub(crate) async fn sweep_expirations(&self, now: i64) -> anyhow::Result<()> {
        self.repo()
            .call(|repo| {
                repo.expiration_sweeps()
                    .backfill_cleanup_tracking(BACKFILL_ROWS_PER_TICK)
            })
            .await?;
        for _ in 0..SWEEP_UNITS_PER_TICK {
            let token = self.token();
            let claimed = token.clone();
            let claim = move |repo: Ctx<'_>| repo.expiration_sweeps().claim(&claimed, now, now - CLAIM_TIMEOUT_MS);
            let Some(claim) = self.repo().call(claim).await? else {
                break;
            };
            let swept = match claim.domain {
                ExpirationDomain::Responses => self.sweep_openai_responses(claim.key_id.clone(), now).await,
                ExpirationDomain::Dumps => self.sweep_dumps(claim.key_id.clone(), now).await,
            };
            // What a key cannot complete is as much its failure as what it
            // cannot delete.
            let completed = match swept {
                Ok(completion) => self.complete(&token, claim.revision, completion).await,
                Err(error) => Err(error),
            };
            if let Err(error) = completed {
                let retry_at = now + ERROR_RETRY_MS;
                self.complete(&token, claim.revision, ExpirationSweepCompletion::Partial { retry_at })
                    .await?;
                let domain = claim.domain.as_str();
                tracing::error!("[scheduled] {domain} expiration failed {}: {error:?}", claim.key_id);
            }
        }
        Ok(())
    }

    async fn complete(&self, token: &str, revision: i64, completion: ExpirationSweepCompletion) -> anyhow::Result<()> {
        let token = token.to_owned();
        self.repo()
            .call(move |repo| repo.expiration_sweeps().complete(&token, revision, completion))
            .await
    }
}
