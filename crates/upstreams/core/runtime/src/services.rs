//! What an upstream call may use. Port of `UpstreamServices` in
//! `upstreams/core/runtime/src/pipeline/space.ts` and of `repo.ts`.

use std::sync::Arc;

use anyhow::Result;
use floway_http::{BoxFuture, Fetcher, WebSocketDialer};
use floway_images::ImageProcessor;
use floway_platform::FileStore;
use floway_upstream_shared::metrics::{UpstreamMetricIdentity, normalize_upstream_metric_identity};
use floway_upstream_shared::record::{UpstreamRecord, UpstreamSnapshot};
use futures_util::future::try_join_all;
use serde_json::Value;
use tokio_util::task::TaskTracker;

use crate::graceful_interrupt::GracefulInterrupt;
use crate::http::HttpCapture;
use crate::responses_session::ResponsesSessionStore;
use crate::web_socket::WebSocketSlot;

pub trait UpstreamHttp: Send + Sync {
    /// Reaches `upstream` through its proxies.
    fn fetcher(&self, upstream: &UpstreamSnapshot) -> Arc<dyn Fetcher>;

    fn web_socket_dialer(&self, upstream: &UpstreamSnapshot) -> Arc<dyn WebSocketDialer>;
}

pub type MutateState = Box<dyn FnMut(Value, i64) -> Result<Value> + Send>;

/// `UpstreamRuntimeRepo`: the state upstreams keep, such as rotated tokens.
pub trait UpstreamRuntimeRepo: Send + Sync {
    /// `Date.now()`: what the times in states and metrics are told by.
    fn now_ms(&self) -> i64;

    /// The upstream and its version.
    fn get_by_id(&self, id: &str) -> BoxFuture<'static, Result<Option<(UpstreamRecord, i64)>>>;

    /// Writes what `mutate` makes of the stored state and its version, again
    /// if another writer won. Returning the state unchanged writes nothing.
    fn save_state(&self, id: &str, mutate: MutateState) -> BoxFuture<'static, Result<()>>;

    /// Switches the upstream off, if it is on and still at `version`. Whether
    /// it did. Of this server only.
    fn disable(&self, id: &str, version: i64) -> BoxFuture<'static, Result<bool>>;

    fn record_metric(
        &self,
        upstream_id: &str,
        identity: UpstreamMetricIdentity,
        value: f64,
        timestamp: i64,
    ) -> BoxFuture<'static, Result<()>>;
}

#[derive(Clone)]
pub struct UpstreamServices {
    pub http: Arc<dyn UpstreamHttp>,
    pub capture: Option<Arc<dyn HttpCapture>>,
    pub repo: Arc<dyn UpstreamRuntimeRepo>,
    pub files: Arc<FileStore>,
    pub images: Arc<dyn ImageProcessor>,
    /// The connection a client's own WebSocket keeps. Requests that Floway
    /// makes of itself, and those over HTTP, have none.
    pub web_sockets: Option<Arc<WebSocketSlot>>,
    /// Likewise.
    pub graceful_interrupt: Option<Arc<GracefulInterrupt>>,
    pub responses_session: Option<Arc<dyn ResponsesSessionStore>>,
    /// Work that outlives the response and that the record of the request
    /// waits for.
    pub background: TaskTracker,
}

/// `UpstreamMetricObservation`.
#[derive(Debug, Clone, PartialEq)]
pub struct UpstreamMetricObservation {
    pub name: String,
    pub labels: Value,
    pub value: f64,
}

/// `recordUpstreamMetrics`.
pub async fn record_upstream_metrics(
    repo: &dyn UpstreamRuntimeRepo,
    upstream_id: &str,
    metrics: &[UpstreamMetricObservation],
    timestamp: i64,
) -> Result<()> {
    let writes = metrics
        .iter()
        .map(|metric| {
            if !metric.value.is_finite() || timestamp < 0 {
                anyhow::bail!("Invalid upstream metric observation");
            }
            let identity = normalize_upstream_metric_identity(&metric.name, &metric.labels)?;
            Ok(repo.record_metric(upstream_id, identity, metric.value, timestamp))
        })
        .collect::<Result<Vec<_>>>()?;
    try_join_all(writes).await?;
    Ok(())
}
