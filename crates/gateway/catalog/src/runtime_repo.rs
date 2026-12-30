//! The state upstream integrations keep in the repository. Port of
//! `createUpstreamRuntimeRepo` in `upstreams/core/runtime/src/repo.ts`.

use floway_gateway_repo::Repo;
use floway_gateway_repo::upstreams::UpstreamMetricRecord;
use floway_http::BoxFuture;
use floway_upstream_runtime::services::{MutateState, UpstreamRuntimeRepo};
use floway_upstream_shared::metrics::UpstreamMetricIdentity;
use floway_upstream_shared::record::UpstreamRecord;

#[derive(Clone)]
pub struct UpstreamState(pub Repo);

impl UpstreamRuntimeRepo for UpstreamState {
    fn now_ms(&self) -> i64 {
        self.0.now_ms()
    }

    fn get_by_id(&self, id: &str) -> BoxFuture<'static, anyhow::Result<Option<(UpstreamRecord, i64)>>> {
        let (repo, id) = (self.0.clone(), id.to_owned());
        Box::pin(async move {
            let stored = repo.read(move |repo| repo.upstreams().get_by_id(&id)).await?;
            Ok(stored.map(|stored| (stored.record, stored.version)))
        })
    }

    fn save_state(&self, id: &str, mut mutate: MutateState) -> BoxFuture<'static, anyhow::Result<()>> {
        let (repo, id) = (self.0.clone(), id.to_owned());
        Box::pin(async move {
            let save = move |repo: floway_gateway_repo::Ctx<'_>| repo.upstreams().save_state(&id, &mut mutate);
            repo.call(save).await
        })
    }

    fn disable(&self, id: &str, version: i64) -> BoxFuture<'static, anyhow::Result<bool>> {
        let (repo, id) = (self.0.clone(), id.to_owned());
        Box::pin(async move { repo.call(move |repo| repo.upstreams().disable(&id, version)).await })
    }

    fn record_metric(
        &self,
        upstream_id: &str,
        identity: UpstreamMetricIdentity,
        value: f64,
        timestamp: i64,
    ) -> BoxFuture<'static, anyhow::Result<()>> {
        let repo = self.0.clone();
        let record = UpstreamMetricRecord {
            upstream_id: upstream_id.to_owned(),
            name: identity.name,
            labels: identity.labels,
            value,
            timestamp,
        };
        Box::pin(async move {
            repo.record_in_background(move |repo| repo.upstream_metrics().record(&record))
                .await
        })
    }
}
