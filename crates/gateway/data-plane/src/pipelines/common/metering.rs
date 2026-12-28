//! What a request used and how long it took. Port of
//! `pipelines/common/lib/metering.ts` and the `record-metering` stage.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use anyhow::Result;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_contracts::request_log::REFUSED_REQUEST_STATUSES;
use floway_gateway_contracts::usage_metrics::{
    TokenUsage, UsageQuantities, merge_usage_quantities, output_token_quantity, token_usage_quantities,
};
use floway_json::Json;
use floway_upstream_runtime::ops::{EventStream, OperationOk, OperationResult, Reply};
use floway_upstream_runtime::send::Exchange;
use floway_upstream_runtime::{OperationError, ResponseHead, StreamFailure};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::record::UpstreamSnapshot;
use futures_util::{Stream, StreamExt};

use super::services::Services;
use crate::shared::performance::{OutputTiming, PerformanceContext, persist_performance_sample, round, tpot_us};
use crate::shared::usage::{price_usage, record_usage};

/// Part of what an attempt used. Each entry is recorded as a request of its
/// own.
#[derive(Debug, Clone)]
pub struct UsageEntry {
    pub upstream: Arc<UpstreamSnapshot>,
    pub model: Arc<UpstreamModel>,
    pub quantities: UsageQuantities,
    pub service_tier: Option<String>,
}

/// How a response came to its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ending {
    Completed,
    /// The upstream broke it off.
    Failed,
    /// The client left.
    Aborted,
    /// Floway failed.
    Panicked,
}

/// Reads the usage from a stream's events: `StreamUsageAccumulator` with
/// `isFirstOutputToken` and `isInBandError`.
pub trait StreamMeter<T = Json>: Send {
    /// Whether output began with this event.
    fn is_output(&self, _event: &T) -> bool {
        false
    }

    /// Whether the event says that the response failed.
    fn is_error(&self, _event: &T) -> bool {
        false
    }

    fn observe(&mut self, event: &T) -> Result<()>;

    /// The usage, and none if there was no response worth recording.
    fn finish(&mut self, ending: Ending) -> Result<Vec<Measured>>;
}

/// `UsageMeasurement`.
#[derive(Debug, Clone, Default)]
pub struct Measured {
    pub quantities: UsageQuantities,
    pub service_tier: Option<String>,
}

impl From<TokenUsage> for Measured {
    /// `tokenUsageMeasurement`.
    fn from(usage: TokenUsage) -> Self {
        Self {
            quantities: token_usage_quantities(&usage),
            service_tier: usage.tier,
        }
    }
}

/// One attempt at one upstream.
#[derive(Clone)]
pub struct Metered {
    pub services: Services,
    pub upstream: Arc<UpstreamSnapshot>,
    pub model: Arc<UpstreamModel>,
    pub operation: PerformanceOperation,
    /// Whether a response counts as a request when only its head came.
    counts_lost_bodies: bool,
}

fn output_tokens(entries: &[UsageEntry]) -> Result<f64> {
    let mut total = 0.0;
    for entry in entries {
        total += output_token_quantity(&entry.quantities)?.unwrap_or(0.0);
    }
    Ok(total)
}

struct Sample {
    context: PerformanceContext,
    failed: bool,
    timing: Option<OutputTiming>,
    output_tokens: f64,
}

/// `emitUsageEntries`, with the performance sample that is recorded along.
fn record(services: &Services, entries: Vec<UsageEntry>, sample: Option<Sample>) -> Result<()> {
    if services.trial.is_some() {
        return Ok(());
    }
    let mut usage = Vec::with_capacity(entries.len());
    if let (Some(dump), Some(last)) = (&services.dump, entries.last()) {
        let merged = merge_usage_quantities(entries.iter().map(|entry| &entry.quantities))?;
        let merged = Some(&merged).filter(|merged| !merged.is_empty());
        dump.success(&last.model.id, &last.upstream.id, merged)?;
    }
    for entry in entries {
        let priced = price_usage(
            entry.model.pricing.as_ref(),
            &entry.quantities,
            entry.service_tier.as_deref(),
        )?;
        if let Some(dump) = &services.dump {
            dump.record_usage_detail(&priced.metrics, &priced.selector, entry.service_tier.map(Some))?;
        }
        usage.push((entry.model, entry.upstream, priced));
    }
    if usage.is_empty() && sample.is_none() {
        return Ok(());
    }
    let (repo, api_key) = (services.repo().clone(), services.caller.api_key.clone());
    services.detach(async move {
        let write = move |repo: floway_gateway_repo::Ctx<'_>| {
            let mut failed = None;
            for (model, upstream, priced) in usage {
                let recorded = record_usage(repo, &api_key.id, &model.id, &upstream.id, priced);
                failed = failed.or(recorded.err());
            }
            if let Some(sample) = sample {
                let recorded = persist_performance_sample(
                    repo,
                    sample.context,
                    sample.failed,
                    sample.timing,
                    sample.output_tokens,
                );
                failed = failed.or(recorded.err());
            }
            failed.map_or(Ok(()), Err)
        };
        repo.record_in_background(write).await
    });
    Ok(())
}

impl Metered {
    fn entries(&self, measured: Vec<Measured>) -> Vec<UsageEntry> {
        let entry = |measured: Measured| UsageEntry {
            upstream: self.upstream.clone(),
            model: self.model.clone(),
            quantities: measured.quantities,
            service_tier: measured.service_tier,
        };
        measured.into_iter().map(entry).collect()
    }

    fn context(&self) -> PerformanceContext {
        PerformanceContext {
            key_id: self.services.caller.api_key.id.clone(),
            model: self.model.id.clone(),
            upstream: self.upstream.id.clone(),
            operation: self.operation,
            runtime_location: self.services.environment.runtime_location.clone(),
        }
    }

    /// `recordScalarMetering`: records a response that came at once, or none.
    pub fn record(&self, failed: bool, measured: Vec<Measured>) -> Result<()> {
        let entries = self.entries(measured);
        let sample = Sample {
            context: self.context(),
            failed,
            timing: None,
            output_tokens: if failed { 0.0 } else { output_tokens(&entries)? },
        };
        record(&self.services, entries, Some(sample))
    }

    /// `requestOnlyUsageEntry`: records a request that no upstream was asked.
    pub fn record_request(&self) -> Result<()> {
        record(&self.services, self.entries(vec![Measured::default()]), None)
    }

    /// `wrapMeteredStream`: records the response when its last event passed,
    /// or when the client is gone. Without `dial_started_at` no timing is
    /// taken.
    pub fn stream<T: Send + 'static>(
        self,
        events: EventStream<T>,
        dial_started_at: Option<Instant>,
        meter: impl StreamMeter<T> + 'static,
    ) -> EventStream<T> {
        Box::pin(MeteredStream {
            events,
            meter: Box::new(meter),
            settlement: Settlement {
                metered: self,
                dial_started_at,
                first_output: None,
                saw_error: false,
            },
            is_settled: false,
        })
    }
}

struct Settlement {
    metered: Metered,
    dial_started_at: Option<Instant>,
    /// When it came, and how long it took.
    first_output: Option<(Instant, f64)>,
    saw_error: bool,
}

impl Settlement {
    fn settle<T>(&self, meter: &mut dyn StreamMeter<T>, ending: Ending) -> Result<()> {
        let (measured, unreadable) = match meter.finish(ending) {
            Ok(measured) => (measured, None),
            Err(error) => (Vec::new(), Some(error)),
        };
        let metered = &self.metered;
        let entries = metered.entries(measured);
        let sample = if matches!(ending, Ending::Completed | Ending::Failed) {
            let output_tokens = output_tokens(&entries)?;
            let timing = self.first_output.map(|(at, ttft_ms)| OutputTiming {
                ttft_ms,
                decoding: at.elapsed(),
            });
            let tpot = timing.and_then(|timing| tpot_us(timing.decoding, output_tokens));
            if let (Some(tpot), Some(dump)) = (tpot, &metered.services.dump) {
                dump.set_tpot_us(tpot);
            }
            Some(Sample {
                context: metered.context(),
                failed: ending == Ending::Failed || self.saw_error,
                timing,
                output_tokens,
            })
        } else {
            None
        };
        record(&metered.services, entries, sample)?;
        match unreadable {
            Some(error) if ending != Ending::Panicked => Err(error),
            _ => Ok(()),
        }
    }
}

struct MeteredStream<T> {
    events: EventStream<T>,
    meter: Box<dyn StreamMeter<T>>,
    settlement: Settlement,
    is_settled: bool,
}

impl<T> MeteredStream<T> {
    fn settle(&mut self, ending: Ending) -> Result<()> {
        self.is_settled = true;
        self.settlement.settle(&mut *self.meter, ending)
    }

    fn observe(&mut self, event: &T) -> Result<()> {
        let settlement = &mut self.settlement;
        if let Some(dialed) = settlement.dial_started_at
            && settlement.first_output.is_none()
            && self.meter.is_output(event)
        {
            let now = Instant::now();
            let ttft_ms = round(now.saturating_duration_since(dialed).as_secs_f64() * 1e3);
            settlement.first_output = Some((now, ttft_ms));
            if let Some(dump) = &settlement.metered.services.dump {
                dump.set_ttft_ms(ttft_ms);
            }
        }
        settlement.saw_error |= self.meter.is_error(event);
        self.meter.observe(event)
    }
}

impl<T> Stream for MeteredStream<T> {
    type Item = Result<T, StreamFailure>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.is_settled {
            return Poll::Ready(None);
        }
        let Poll::Ready(step) = self.events.poll_next_unpin(cx) else {
            return Poll::Pending;
        };
        Poll::Ready(match step {
            Some(Ok(event)) => match self.observe(&event) {
                Ok(()) => Some(Ok(event)),
                Err(error) => {
                    let _ = self.settle(Ending::Panicked);
                    Some(Err(StreamFailure::Internal(error)))
                }
            },
            Some(Err(failure)) => {
                let ending = match failure {
                    StreamFailure::Internal(_) => Ending::Panicked,
                    StreamFailure::Protocol(_) | StreamFailure::Transport(_) => Ending::Failed,
                };
                match self.settle(ending) {
                    Err(error) if ending == Ending::Failed => Some(Err(StreamFailure::Internal(error))),
                    _ => Some(Err(failure)),
                }
            }
            None => self
                .settle(Ending::Completed)
                .err()
                .map(|error| Err(StreamFailure::Internal(error))),
        })
    }
}

impl<T> Drop for MeteredStream<T> {
    fn drop(&mut self) {
        if !self.is_settled
            && let Err(error) = self.settle(Ending::Aborted)
        {
            tracing::error!("recording an aborted response failed: {error:#}");
        }
    }
}

/// Whether the upstream refused the request as the client's mistake. Such an
/// attempt is no sample of how well the upstream serves, as little as one whose
/// client left. The TypeScript records it as an error.
fn is_refused_request(error: &OperationError) -> bool {
    match error {
        OperationError::Protocol { head, .. } | OperationError::Raw { head, .. } => {
            REFUSED_REQUEST_STATUSES.contains(&head.status)
        }
        OperationError::Transport { .. } | OperationError::Internal(_) => false,
    }
}

impl Metered {
    pub fn new(services: &Services, candidate: &GatewayModelCandidate, operation: PerformanceOperation) -> Self {
        Self {
            services: services.clone(),
            upstream: candidate.upstream.clone(),
            model: candidate.model.clone(),
            operation,
            counts_lost_bodies: false,
        }
    }

    /// Records a request for a successful response whose body did not come.
    /// The upstream may well bill it.
    pub fn counting_lost_bodies(self) -> Self {
        Self {
            counts_lost_bodies: true,
            ..self
        }
    }

    /// Records an attempt that answers at once. `measure` reads its usage;
    /// what it cannot read fails the request.
    pub fn body<T>(
        &self,
        exchange: Exchange<OperationOk<T>>,
        measure: impl FnOnce(&T) -> Result<Vec<Measured>>,
    ) -> OperationResult<T> {
        let ok = exchange.outcome.map_err(|error| self.failed(error))?;
        let measured = measure(&ok.body).and_then(|measured| self.record(false, measured));
        measured.map_err(OperationError::Internal)?;
        Ok(ok)
    }

    /// Records an attempt that answers with events.
    pub fn events<S: Send + 'static, M: StreamMeter<S> + 'static>(
        self,
        exchange: Exchange<OperationOk<EventStream<S>>>,
        meter: impl FnOnce() -> M,
    ) -> OperationResult<EventStream<S>> {
        let Exchange {
            outcome,
            dial_started_at,
        } = exchange;
        match outcome {
            Ok(OperationOk { head, body }) => Ok(OperationOk {
                head,
                body: self.stream(body, dial_started_at, meter()),
            }),
            Err(error) => Err(self.failed(error)),
        }
    }

    /// Records an attempt that failed before it had a response, and passes its
    /// error on.
    fn failed(&self, error: OperationError) -> OperationError {
        if matches!(error, OperationError::Internal(_)) || is_refused_request(&error) {
            return error;
        }
        let head = match &error {
            OperationError::Transport { head, .. } => head.as_ref(),
            _ => None,
        };
        let is_lost = self.counts_lost_bodies && head.is_some_and(ResponseHead::is_success);
        let measured = if is_lost { vec![Measured::default()] } else { Vec::new() };
        match self.record(true, measured) {
            Ok(()) => error,
            Err(error) => OperationError::Internal(error),
        }
    }

    /// Records an attempt that may answer with events.
    pub fn reply<T, S: Send + 'static, M: StreamMeter<S> + 'static>(
        self,
        exchange: Exchange<OperationOk<Reply<T, S>>>,
        measure: impl FnOnce(&T) -> Result<Vec<Measured>>,
        meter: impl FnOnce() -> M,
    ) -> OperationResult<Reply<T, S>> {
        match exchange.outcome {
            Ok(OperationOk {
                head,
                body: Reply::Stream(events),
            }) => Ok(OperationOk {
                head,
                body: Reply::Stream(self.stream(events, exchange.dial_started_at, meter())),
            }),
            Ok(OperationOk {
                head,
                body: Reply::Body(body),
            }) => {
                let exchange = Exchange {
                    outcome: Ok(OperationOk { head, body }),
                    dial_started_at: exchange.dial_started_at,
                };
                self.body(exchange, measure).map(|ok| OperationOk {
                    head: ok.head,
                    body: Reply::Body(ok.body),
                })
            }
            Err(error) => Err(self.failed(error)),
        }
    }
}
