//! What upstreams do between requests, such as refreshing quotas. Port of
//! `gateway/scheduled/src/upstreams.ts`.

use std::sync::Arc;

use floway_gateway_catalog::UpstreamState;
use floway_gateway_dial::{RequestDial, UpstreamDialTarget};
use floway_gateway_repo::upstreams::StoredUpstreamRecord;
use floway_upstream_runtime::registry::UpstreamAccess;
use futures_util::future::join_all;

use crate::Maintenance;

impl Maintenance {
    /// `runUpstreamScheduledTasks`: all at once; one failure stops none of the
    /// others.
    pub(crate) async fn run_upstream_tasks(&self) -> anyhow::Result<()> {
        let upstreams = self.repo().call(|repo| repo.upstreams().list()).await?;
        let tasks = upstreams.iter().map(|record| async move {
            let done = self.run_upstream_task(record).await;
            done.err()
                .map(|error| format!("Scheduled upstream task failed for {}: {error:#}", record.id))
        });
        let failures: Vec<_> = join_all(tasks).await.into_iter().flatten().collect();
        anyhow::ensure!(
            failures.is_empty(),
            "Upstream scheduled tasks failed\n{}",
            failures.join("\n")
        );
        Ok(())
    }

    async fn run_upstream_task(&self, record: &StoredUpstreamRecord) -> anyhow::Result<()> {
        if !record.enabled || record.usage_refresh_interval_minutes == 0 {
            return Ok(());
        }
        let Some(upstream) = self.refresher.registry.find(&record.kind) else {
            return Ok(());
        };
        let target = UpstreamDialTarget {
            id: record.id.clone(),
            proxy_fallback_list: record.proxy_fallback_list.clone(),
        };
        let access = UpstreamAccess {
            fetcher: RequestDial::new(self.refresher.dial.clone()).fetcher(&target).await?,
            repo: Arc::new(UpstreamState(self.repo().clone())),
        };
        match upstream.run_scheduled_task(record, access, self.repo().now_ms()) {
            None => Ok(()),
            Some(task) => task.await,
        }
    }
}
