//! Port of `pipelines/common/stages/early-stream.ts`.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use anyhow::anyhow;
use async_stream::stream;
use floway_http::HttpHeaders;
use floway_upstream_runtime::ops::{OperationOk, OperationResult, Reply};
use floway_upstream_runtime::{OperationError, ResponseHead, StreamFailure};
use futures_util::StreamExt;

use super::services::Services;

/// How long an upstream may take before the client is promised a stream. What
/// fails at once, here or upstream, keeps its status and headers, such as
/// `Retry-After`; only slow first bytes are waited for within a 200.
pub const EARLY_STREAM_GRACE_PERIOD: Duration = Duration::from_secs(5);

/// A response, and whether it was `early`: promised before the upstream
/// answered.
pub struct Committed<T, S> {
    pub response: OperationResult<Reply<T, S>>,
    pub early: bool,
}

pub type Pending<T, S> = Pin<Box<dyn Future<Output = OperationResult<Reply<T, S>>> + Send>>;

/// Waits for `response`. A client that wants a stream and whose settings ask
/// for it gets one after [the grace period](EARLY_STREAM_GRACE_PERIOD), into
/// which `to_event` puts the error if there is one.
pub async fn early_stream<T, S>(
    services: &Services,
    protocol: &'static str,
    wants_stream: bool,
    mut response: Pending<T, S>,
    to_event: impl FnOnce(OperationError) -> Result<S, StreamFailure> + Send + 'static,
) -> Committed<T, S>
where
    T: Send + 'static,
    S: Send + 'static,
{
    let settings = &services.caller.client_settings.early_stream_response;
    if !wants_stream || !settings.for_protocol(protocol) {
        return Committed {
            response: response.await,
            early: false,
        };
    }
    if let Ok(response) = tokio::time::timeout(EARLY_STREAM_GRACE_PERIOD, &mut response).await {
        return Committed { response, early: false };
    }
    let events = stream! {
        match response.await {
            Ok(OperationOk { body: Reply::Stream(mut events), .. }) => {
                while let Some(event) = events.next().await {
                    yield event;
                }
            }
            Ok(OperationOk { body: Reply::Body(_), .. }) => {
                yield Err(StreamFailure::Internal(anyhow!(
                    "Expected streaming response after early-stream commit for {protocol}"
                )));
            }
            Err(OperationError::Internal(error)) => yield Err(StreamFailure::Internal(error)),
            Err(OperationError::Transport { error, .. }) => yield Err(StreamFailure::Transport(error)),
            Err(error) => yield to_event(error),
        }
    };
    Committed {
        response: Ok(OperationOk {
            head: ResponseHead {
                status: 200,
                headers: HttpHeaders::new(),
            },
            body: Reply::Stream(Box::pin(events)),
        }),
        early: true,
    }
}
