//! Of this server only: an upstream may be switched off when Workers AI answers
//! several requests in a row that it has no capacity left, so that others get
//! the requests at once. Someone has to switch it on again.

use std::collections::HashMap;
use std::sync::Arc;

use floway_upstream_runtime::body::body_snippet;
use floway_upstream_runtime::error::OperationError;
use floway_upstream_runtime::ops::{Handler, ProtocolOp, UpstreamPipelines};
use floway_upstream_runtime::services::UpstreamServices;
use floway_upstream_shared::record::UpstreamSnapshot;
use parking_lot::Mutex;

use crate::{KIND, parse_cloudflare_upstream_config};

/// How many refusals in a row switch an upstream off.
const MAX_REFUSALS: u32 = 3;

/// By upstream, its version and how many requests it refused since it last
/// answered one. An edit starts anew.
#[derive(Default)]
struct Refusals(Mutex<HashMap<String, (i64, u32)>>);

impl Refusals {
    /// Whether this one is the last that the upstream is allowed.
    fn count(&self, upstream: &UpstreamSnapshot) -> bool {
        let mut refusals = self.0.lock();
        let (version, count) = refusals.entry(upstream.id.clone()).or_default();
        if *version != upstream.version {
            (*version, *count) = (upstream.version, 0);
        }
        *count += 1;
        let is_last = *count >= MAX_REFUSALS;
        if is_last {
            refusals.remove(&upstream.id);
        }
        is_last
    }

    fn forget(&self, upstream: &UpstreamSnapshot) {
        self.0.lock().remove(&upstream.id);
    }
}

/// Code 3040, "Capacity temporarily exceeded, please try again." or "Service
/// temporarily at capacity". Of the other 429, code 3036, only the daily
/// allocation of the account is used up.
/// <https://developers.cloudflare.com/workers-ai/platform/errors/>
fn is_at_capacity(error: &OperationError) -> bool {
    let (head, text) = match error {
        OperationError::Protocol { head, error } => (head, error.stringify().ok()),
        OperationError::Raw { head, body } => (head, Some(body_snippet(body))),
        OperationError::Transport { .. } | OperationError::Internal(_) => return false,
    };
    head.status == 429 && text.is_some_and(|text| text.to_ascii_lowercase().contains("capacity"))
}

/// Aside, since the request goes on to other upstreams meanwhile.
fn disable(services: &UpstreamServices, upstream: &UpstreamSnapshot) {
    let (repo, id, version) = (services.repo.clone(), upstream.id.clone(), upstream.version);
    services.background.spawn(async move {
        match repo.disable(&id, version).await {
            Ok(true) => tracing::warn!("switched off upstream {id}: at capacity {MAX_REFUSALS} times in a row"),
            // Edited, deleted or switched off meanwhile.
            Ok(false) => {}
            Err(error) => tracing::error!("switching off upstream {id}, which is at capacity, failed: {error:#}"),
        }
    });
}

fn watched<Op: ProtocolOp>(refusals: &Arc<Refusals>, handler: Option<Handler<Op>>) -> Option<Handler<Op>> {
    let (refusals, handler) = (refusals.clone(), handler?);
    Some(Arc::new(move |call| {
        let (upstream, services) = (call.upstream.clone(), call.services.clone());
        let (refusals, answer) = (refusals.clone(), handler(call));
        Box::pin(async move {
            let exchange = answer.await;
            let config = upstream.config(KIND, parse_cloudflare_upstream_config);
            if config.is_ok_and(|config| config.disables_at_capacity) {
                match &exchange.outcome {
                    Ok(_) => refusals.forget(&upstream),
                    Err(error) if is_at_capacity(error) => {
                        if refusals.count(&upstream) {
                            disable(&services, &upstream);
                        }
                    }
                    // Says nothing of the capacity.
                    Err(_) => {}
                }
            }
            exchange
        })
    }))
}

pub fn watched_pipelines(pipelines: UpstreamPipelines) -> UpstreamPipelines {
    let refusals = Arc::new(Refusals::default());
    UpstreamPipelines {
        openai_chat_completions: watched(&refusals, pipelines.openai_chat_completions),
        openai_embeddings: watched(&refusals, pipelines.openai_embeddings),
        openai_responses: watched(&refusals, pipelines.openai_responses),
        anthropic_messages: watched(&refusals, pipelines.anthropic_messages),
        openai_audio_transcriptions: watched(&refusals, pipelines.openai_audio_transcriptions),
        openai_images_generations: watched(&refusals, pipelines.openai_images_generations),
        openai_images_edits: watched(&refusals, pipelines.openai_images_edits),
        rerank: watched(&refusals, pipelines.rerank),
        decision: watched(&refusals, pipelines.decision),
        ..pipelines
    }
}
