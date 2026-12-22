//! OpenAI's legacy text completions. Port of
//! `pipelines/completions/openai-completions`.

use std::sync::Arc;

use anyhow::Error;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_contracts::usage_metrics::TokenUsage;
use floway_gateway_dump::DumpAccumulator;
use floway_json::{Json, JsonObject, ObjectExt, json_object};
use floway_pricing::billable_service_tier;
use floway_protocols::common::{
    Frame, OpenAIErrorExtra, SseFrame, SseWritable, is_openai_usage_only_event_shape, split_inclusive_input_tokens,
};
use floway_protocols::openai_completions::is_error_event;
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::OpenAICompletions;
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelKind};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::options::CachedTokensAccounting;
use floway_upstream_shared::record::UpstreamSnapshot;

use super::common::metering::{Ending, Measured, StreamMeter};
use super::common::openai_errors::{
    local_api_error, missing_model, openai_error_event, openai_sse_failure, openai_unsupported_upstream,
    read_model_request, wrap_api_error,
};
use super::common::sse::default_keep_alive;
use super::common::stamp::{hex_id, stamp_response_id};
use super::common::{
    Attempted, CandidateErrors, ClientReply, InboundRequest, InboundResponse, Metered, Services, SseEncoder, dispatch,
    early_stream, encode_reply, resolve_candidates, run_failover, wrapping,
};
use crate::shared::usage::{
    CachedTokenCounts, count, folds_exclusive_cache_tokens, number, openai_cache_tokens, token_usage,
};

/// How an upstream counts the tokens it read from its cache.
#[derive(Clone)]
struct Accounting {
    declared_exclusive: bool,
    identity: String,
}

impl Accounting {
    fn of(upstream: &UpstreamSnapshot, model: &UpstreamModel) -> Self {
        Self {
            declared_exclusive: model.options.usage_cached_tokens_accounting == CachedTokensAccounting::Exclusive,
            identity: format!("{}/{}", upstream.id, model.id),
        }
    }

    /// `tokenUsageFromOpenAICompletionsUsage`.
    fn read(&self, usage: Option<&Json>, service_tier: Option<&str>) -> Result<Measured, Error> {
        let count_of = |name| number(usage?.get(name));
        let (Some(usage), Some(input), Some(output)) =
            (usage, count_of("prompt_tokens"), count_of("completion_tokens"))
        else {
            return Ok(Measured::default());
        };
        let cache = openai_cache_tokens(usage);
        let counts = CachedTokenCounts {
            input,
            output,
            total: count_of("total_tokens"),
            cache,
        };
        let total = if folds_exclusive_cache_tokens(self.declared_exclusive, &counts, &self.identity)? {
            input + cache.read + cache.write
        } else {
            input
        };
        let split = split_inclusive_input_tokens(total, Some(cache.read), Some(cache.write))?;
        Ok(token_usage(TokenUsage {
            input: Some(split.input),
            input_cache_read: Some(split.cache_read),
            input_cache_write: Some(split.cache_write),
            output: count(output),
            tier: billable_service_tier(service_tier).map(str::to_owned),
            ..TokenUsage::default()
        })
        .into())
    }
}

struct Meter {
    accounting: Accounting,
    usage: Option<Json>,
    service_tier: Option<String>,
}

impl StreamMeter for Meter {
    fn is_error(&self, event: &Json) -> bool {
        is_error_event(event)
    }

    fn observe(&mut self, event: &Json) -> Result<(), Error> {
        if is_error_event(event) {
            return Ok(());
        }
        if let Some(tier) = event.get("service_tier") {
            self.service_tier = tier.as_str().map(str::to_owned);
        }
        if is_openai_usage_only_event_shape(event) {
            self.usage = event.get("usage").cloned();
        }
        Ok(())
    }

    fn finish(&mut self, ending: Ending) -> Result<Vec<Measured>, Error> {
        Ok(match &self.usage {
            Some(usage) => vec![self.accounting.read(Some(usage), self.service_tier.as_deref())?],
            None if ending == Ending::Completed => vec![Measured::default()],
            None => Vec::new(),
        })
    }
}

struct Encoder {
    dump: Option<Arc<DumpAccumulator>>,
    include_usage: bool,
    saw_error: bool,
}

impl SseEncoder for Encoder {
    fn event(&mut self, event: Json, out: &mut Vec<SseWritable>) -> Result<(), Error> {
        let is_error = is_error_event(&event);
        if is_error || self.include_usage || !is_openai_usage_only_event_shape(&event) {
            out.push(SseWritable::Event(SseFrame::new(event.stringify()?)));
        }
        self.saw_error |= is_error;
        if let Some(dump) = &self.dump {
            dump.frame(&Frame::Event(event));
            if is_error {
                dump.failed("Upstream SSE reported an error");
            }
        }
        Ok(())
    }

    fn end(&mut self, out: &mut Vec<SseWritable>) -> Result<(), Error> {
        if !self.saw_error {
            if let Some(dump) = &self.dump {
                dump.frame(&Frame::Done);
            }
            out.push(SseWritable::Event(SseFrame::new("[DONE]")));
        }
        Ok(())
    }

    fn error(&mut self, error: &Error, out: &mut Vec<SseWritable>) {
        out.push(openai_sse_failure(error, self.dump.as_deref()));
    }
}

fn unsupported_model(model: &str) -> OperationError {
    let message = format!("Model {model} does not support the /completions endpoint.");
    local_api_error(400, &message, OpenAIErrorExtra::default())
}

/// Has the upstream report the usage of a stream, which Floway bills by
/// whether or not the client asked for it.
fn force_stream_usage(payload: &mut JsonObject) {
    let asked = payload.get("stream_options").and_then(Json::as_object);
    let options = json_object!(..&asked.cloned().unwrap_or_default(), "include_usage": true);
    payload.set("stream_options", options);
}

async fn respond(
    services: Services,
    headers: Arc<floway_http::HttpHeaders>,
    model: String,
    payload: Json,
) -> ClientReply {
    let candidates = resolve_candidates(
        &services,
        model,
        ModelKind::Generation,
        |candidate| {
            let model = &candidate.model;
            model.endpoints.has(ModelEndpoint::OpenaiCompletions) && model.supports_text_output()
        },
        CandidateErrors {
            missing: &missing_model,
            unsupported: &unsupported_model,
        },
    )
    .await?;
    let attempt = |candidate| {
        let (services, headers, payload) = (&services, &headers, payload.clone());
        async move {
            let exchange =
                dispatch::<OpenAICompletions>(services, &candidate, headers, payload, openai_unsupported_upstream)
                    .await;
            let accounting = Accounting::of(&candidate.upstream, &candidate.model);
            let measure = |body: &Json| {
                let tier = body.get("service_tier").and_then(Json::as_str);
                Ok(vec![accounting.read(body.get("usage"), tier)?])
            };
            let meter = || Meter {
                accounting: accounting.clone(),
                usage: None,
                service_tier: None,
            };
            let metered = Metered::new(services, &candidate, PerformanceOperation::TextCompletion);
            Attempted::from(metered.reply(exchange, measure, meter))
        }
    };
    let response = run_failover(&services, candidates, attempt).await?;
    Ok(stamp_response_id(response, &hex_id("cmpl-"), is_error_event))
}

pub async fn openai_completions(services: Services, request: InboundRequest) -> Result<InboundResponse, Error> {
    let InboundRequest { headers, body, .. } = request;
    let (model, mut payload) = match read_model_request(&services, "OpenAI Completions", body) {
        Ok(read) => read,
        Err(refusal) => return Ok(refusal),
    };
    let is = |value: Option<&Json>| value.and_then(Json::as_bool) == Some(true);
    let options = payload.get("stream_options");
    let include_usage = is(options.and_then(|options| options.get("include_usage")));
    let streams = is(payload.get("stream"));
    if streams
        && !include_usage
        && let Some(payload) = payload.as_object_mut()
    {
        force_stream_usage(payload);
    }
    let response = Box::pin(respond(services.clone(), headers, model, payload));
    let reply = early_stream(&services, "openaiCompletions", streams, response, openai_error_event).await;
    let encoder = || Encoder {
        dump: services.dump.clone(),
        include_usage,
        saw_error: false,
    };
    encode_reply(
        reply,
        services.dump.as_ref(),
        default_keep_alive(),
        encoder,
        wrapping(wrap_api_error),
    )
}
