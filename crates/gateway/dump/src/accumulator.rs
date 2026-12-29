//! What is learned about one request, for its log entry and its dump. Port of
//! `gateway/dump/src/accumulator.ts`.
//!
//! The scalar fields always collect; bodies and events only when the API key
//! keeps dumps. Log entry and dump share their id.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::Context as _;
use bytes::Bytes;
use floway_gateway_contracts::dump::{
    DumpErrorMeta, DumpMetadata, DumpTargetApi, DumpUpstreamRef, PersistedDumpMetadata,
};
use floway_gateway_contracts::request_log::{
    RequestLogAdminMeta, RequestLogFailoverAttempt, RequestLogOperation, RequestLogOutcome, RequestLogRecord,
    RequestLogUsageDetail, RequestLogUsageMetric, compute_usage_detail_cost, decimal_usd_to_nanodollars,
};
use floway_gateway_contracts::usage_metrics::{
    UsageMetricRecord, UsageQuantities, output_token_quantity, sum_input_token_quantities,
};
use floway_gateway_repo::Repo;
use floway_json::string::{is_js_whitespace, to_well_formed, truncated};
use floway_pricing::{
    BillingMetric, DecimalString, PricingError, PricingSelector, add_decimal_strings, decimal_string_to_number,
};
use floway_protocols::common::Frame;
use floway_upstream_runtime::http::HttpCapture;

use crate::broker::DumpBroker;
use crate::events::DumpEvents;
use crate::http_capture::Exchanges;
use crate::record::{
    HeaderLines, WriteBody, WriteCapture, WriteExchange, WriteRawResponse, WriteRecord, WriteUpstream,
};
use crate::spill::{CapturedBody, DumpSession, PendingBody};
use crate::store::DumpStore;
use crate::ulid::ulid;
use crate::wire::content_type_of;

const MAX_ERROR_LENGTH: usize = 500;
const MAX_FAILOVER_ATTEMPTS: usize = 16;
const MAX_UPSTREAM_REQUEST_ID_LENGTH: usize = 128;

/// Where dumps go.
#[derive(Clone)]
pub struct Dumps {
    pub store: DumpStore,
    pub broker: DumpBroker,
}

/// The client's request, described when it arrived.
#[derive(Debug, Clone)]
pub struct RequestSnapshot {
    pub method: String,
    pub path: String,
    pub headers: HeaderLines,
    pub body_length: u64,
    /// Why its body could not be read to the end.
    pub stream_error: Option<String>,
}

/// The answer the client got.
#[derive(Debug, Clone, Default)]
pub struct CapturedResponse {
    pub status: u16,
    pub headers: HeaderLines,
    /// Whether `bytes` are the answer byte for byte.
    pub raw_captured: bool,
    pub streamed: bool,
    pub bytes: Bytes,
    pub payload_bytes: u64,
    /// Why it was not sent to the end.
    pub stream_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RequestLogConfig {
    pub user_id: i64,
    pub operation: RequestLogOperation,
    pub runtime_location: String,
    pub client_ip: Option<String>,
}

/// The error an upstream answered a translated request with.
struct UpstreamApiError {
    status: u16,
    headers: HeaderLines,
    body: Option<Bytes>,
}

#[derive(Default)]
struct State {
    requested_model: Option<String>,
    model: Option<String>,
    upstream_id: Option<String>,
    input_tokens: Option<f64>,
    output_tokens: Option<f64>,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    cache_write_1h_tokens: i64,
    usage_metrics: Vec<RequestLogUsageMetric>,
    pricing_selector: Option<PricingSelector>,
    service_tier: Option<Option<String>>,
    cost_usd: Option<DecimalString>,
    ttft_ms: Option<f64>,
    tpot_us: Option<f64>,
    upstream_request_id: Option<String>,
    failover_attempts: Vec<RequestLogFailoverAttempt>,
    attempt_upstream_error: Option<String>,
    error: Option<DumpErrorMeta>,
    target_api: Option<DumpTargetApi>,
    sent_payload_bytes: u64,
    events: DumpEvents,
    upstream_events: DumpEvents,
    upstream_api_error: Option<UpstreamApiError>,
}

struct Payloads {
    dumps: Dumps,
    session: DumpSession,
    exchanges: Exchanges,
    request_body: Mutex<Option<PendingBody>>,
}

impl Payloads {
    fn take_request_body(&self) -> Option<PendingBody> {
        let mut body = self.request_body.lock().unwrap_or_else(PoisonError::into_inner);
        body.take()
    }

    /// Deletes the files of a request that is not recorded.
    async fn discard(&self) {
        // A file must be written to its end before it can be deleted. What
        // came of it does not matter any more.
        self.exchanges.take().await;
        if let Some(body) = self.take_request_body() {
            let _ = body.finish().await;
        }
        self.session.discard().await;
    }
}

/// Shared by the stages that serve one request.
pub struct DumpAccumulator {
    repo: Repo,
    api_key_id: String,
    record_id: String,
    request: RequestSnapshot,
    started_at: i64,
    request_log: Option<RequestLogConfig>,
    payloads: Option<Payloads>,
    state: Mutex<State>,
}

/// `oneLineError`.
pub fn one_line_error(message: &str) -> String {
    let words: Vec<&str> = message
        .split(is_js_whitespace)
        .filter(|word| !word.is_empty())
        .collect();
    let line = words.join(" ");
    if floway_json::string::length(&line) > MAX_ERROR_LENGTH {
        let cut = truncated(&line, MAX_ERROR_LENGTH - 3).expect("longer than the cut");
        return format!("{}…", to_well_formed(&cut));
    }
    line
}

/// How a request ended, as far as its log entry cares.
struct Ending {
    completed_at: i64,
    status: u16,
    streamed: bool,
    payload_bytes: u64,
    error: Option<DumpErrorMeta>,
    aborted: bool,
    has_dump: bool,
    upstream_id: Option<String>,
    ttft_ms: Option<f64>,
}

impl Ending {
    /// `deriveOutcome`.
    fn outcome(&self) -> RequestLogOutcome {
        if self.aborted {
            return RequestLogOutcome::Aborted;
        }
        match &self.error {
            Some(DumpErrorMeta::Upstream) => RequestLogOutcome::UpstreamError,
            Some(DumpErrorMeta::Gateway) => RequestLogOutcome::GatewayError,
            Some(DumpErrorMeta::Failed { .. }) => RequestLogOutcome::Failed,
            None if self.status < 400 => RequestLogOutcome::Ok,
            None if self.upstream_id.is_some() => RequestLogOutcome::UpstreamError,
            None => RequestLogOutcome::GatewayError,
        }
    }

    /// `deriveErrorSummary`.
    fn error_summary(&self, outcome: RequestLogOutcome, attempts: &[RequestLogFailoverAttempt]) -> Option<String> {
        match (outcome, &self.error) {
            (RequestLogOutcome::Ok, _) => return None,
            (RequestLogOutcome::Aborted, _) => return Some("Client disconnected".to_owned()),
            (_, Some(DumpErrorMeta::Failed { reason })) => return Some(reason.clone()),
            _ => {}
        }
        let last = attempts.last().and_then(|attempt| attempt.error.as_ref());
        if let Some(error) = last.filter(|error| !error.is_empty()) {
            return Some(error.clone());
        }
        let who = match outcome {
            RequestLogOutcome::UpstreamError => "Upstream",
            _ => "Gateway",
        };
        Some(format!("{who} returned HTTP {}", self.status))
    }
}

impl DumpAccumulator {
    /// Must be called within a Tokio runtime. `dumps` is absent when the API
    /// key keeps none, `request_log` when requests are not logged.
    pub fn new(
        repo: Repo,
        api_key_id: String,
        request: RequestSnapshot,
        request_body: Bytes,
        started_at: i64,
        dumps: Option<Dumps>,
        request_log: Option<RequestLogConfig>,
    ) -> Self {
        let record_id = ulid(started_at);
        let payloads = dumps.map(|dumps| {
            let session = dumps
                .store
                .open_session(api_key_id.clone(), record_id.clone(), started_at);
            let request_body = session.capture_request(request_body, content_type_of(&request.headers));
            Payloads {
                dumps,
                exchanges: Exchanges::new(session.clone()),
                session,
                request_body: Mutex::new(Some(request_body)),
            }
        });
        Self {
            repo,
            api_key_id,
            record_id,
            request,
            started_at,
            request_log,
            payloads,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn elapsed(&self) -> i64 {
        self.repo.now_ms() - self.started_at
    }

    /// Whether events and bodies are recorded.
    pub fn captures_payloads(&self) -> bool {
        self.payloads.is_some()
    }

    pub fn logs_request(&self) -> bool {
        self.request_log.is_some()
    }

    /// Records the exchanges with upstreams.
    pub fn http_capture(&self) -> Option<Arc<dyn HttpCapture>> {
        self.payloads
            .as_ref()
            .map(|payloads| Arc::new(payloads.exchanges.clone()) as Arc<dyn HttpCapture>)
    }

    pub fn requested_model(&self, model: &str) {
        let mut state = self.state();
        state.requested_model.get_or_insert_with(|| model.to_owned());
        state.model = Some(model.to_owned());
    }

    pub fn set_upstream(&self, upstream_id: &str) {
        self.state().upstream_id = Some(upstream_id.to_owned());
    }

    /// The first one stays.
    pub fn set_ttft_ms(&self, ms: f64) {
        self.state().ttft_ms.get_or_insert(ms);
    }

    pub fn set_tpot_us(&self, us: f64) {
        self.state().tpot_us = Some(us);
    }

    pub fn set_upstream_request_id(&self, id: &str) {
        if !id.is_empty() {
            let id = truncated(id, MAX_UPSTREAM_REQUEST_ID_LENGTH).unwrap_or_else(|| id.to_owned());
            self.state().upstream_request_id = Some(id);
        }
    }

    pub fn begin_failover_attempt(&self) {
        self.state().attempt_upstream_error = None;
    }

    pub fn mark_upstream_attempt_error(&self, upstream_id: &str, status: Option<u16>, error: Option<&str>) {
        let mut state = self.state();
        state.attempt_upstream_error = Some(upstream_id.to_owned());
        if state.failover_attempts.len() < MAX_FAILOVER_ATTEMPTS {
            state.failover_attempts.push(RequestLogFailoverAttempt {
                upstream_id: upstream_id.to_owned(),
                status: status.map(i64::from),
                error: error.map(one_line_error),
            });
        }
    }

    /// The upstream that failed the attempt, once.
    pub fn take_attempt_upstream_error(&self) -> Option<String> {
        self.state().attempt_upstream_error.take()
    }

    /// The answer carries an error of `upstream`.
    pub fn upstream_error(&self, upstream: &str) {
        let mut state = self.state();
        state.error = Some(DumpErrorMeta::Upstream);
        state.upstream_id = Some(upstream.to_owned());
    }

    /// The answer carries an error of Floway's own.
    pub fn gateway_error(&self) {
        self.state().error = Some(DumpErrorMeta::Gateway);
    }

    /// The turn failed otherwise; `reason` is kept as it is.
    pub fn failed(&self, reason: impl Into<String>) {
        self.state().error = Some(DumpErrorMeta::Failed { reason: reason.into() });
    }

    /// The turn failed with an error, whose message is cut to one line.
    pub fn failed_with(&self, error: &(impl std::fmt::Display + ?Sized)) {
        self.failed(one_line_error(&error.to_string()));
    }

    /// An event the client was sent.
    pub fn frame(&self, frame: &Frame) {
        if self.captures_payloads() {
            let ts = self.elapsed();
            self.state().events.push(frame, ts);
        }
    }

    /// The turn is translated from `api`.
    pub fn set_upstream_target_api(&self, api: DumpTargetApi) {
        self.state().target_api = Some(api);
    }

    /// An event before its translation.
    pub fn upstream_frame(&self, frame: &Frame) {
        if self.captures_payloads() {
            let ts = self.elapsed();
            self.state().upstream_events.push(frame, ts);
        }
    }

    /// An error answer before its translation.
    pub fn upstream_api_error(&self, status: u16, headers: HeaderLines, body: Option<Bytes>) {
        if self.captures_payloads() {
            self.state().upstream_api_error = Some(UpstreamApiError { status, headers, body });
        }
    }

    pub fn sent_payload_bytes(&self) -> u64 {
        self.state().sent_payload_bytes
    }

    pub fn record_sent_payload_bytes(&self, length: u64) {
        self.state().sent_payload_bytes += length;
    }

    /// The turn was served by `model` of `upstream`.
    pub fn success(
        &self,
        model: &str,
        upstream: &str,
        quantities: Option<&UsageQuantities>,
    ) -> Result<(), PricingError> {
        let mut state = self.state();
        state.model = Some(model.to_owned());
        state.upstream_id = Some(upstream.to_owned());
        let Some(quantities) = quantities else {
            return Ok(());
        };
        if let Some(input) = sum_input_token_quantities(quantities)? {
            *state.input_tokens.get_or_insert(0.0) += input;
        }
        if let Some(output) = output_token_quantity(quantities)? {
            *state.output_tokens.get_or_insert(0.0) += output;
        }
        let count = |metric| -> Result<i64, PricingError> {
            let quantity = quantities.get(&metric);
            let number = quantity
                .map(|quantity| decimal_string_to_number(quantity))
                .transpose()?;
            Ok(number.map_or(0, whole))
        };
        state.cache_read_tokens += count(BillingMetric::InputCacheReadTokens)?;
        state.cache_write_tokens += count(BillingMetric::InputCacheWriteTokens)?;
        state.cache_write_1h_tokens += count(BillingMetric::InputCacheWrite1hTokens)?;
        Ok(())
    }

    /// What a dispatch used and cost.
    pub fn record_usage_detail(
        &self,
        metrics: &[UsageMetricRecord],
        pricing_selector: &PricingSelector,
        service_tier: Option<Option<String>>,
    ) -> Result<(), PricingError> {
        if metrics.is_empty() {
            return Ok(());
        }
        let (priced, cost) = compute_usage_detail_cost(metrics)?;
        let mut state = self.state();
        state.usage_metrics.extend(priced);
        if !pricing_selector.is_empty() {
            state.pricing_selector = Some(pricing_selector.clone());
        }
        if service_tier.is_some() {
            state.service_tier = service_tier;
        }
        if let Some(cost) = cost {
            state.cost_usd = Some(match &state.cost_usd {
                Some(total) => add_decimal_strings(total, &cost)?,
                None => cost,
            });
        }
        Ok(())
    }

    /// Logs a request whose client left before there was an answer, if
    /// requests are logged. There is no dump of it.
    pub async fn write_aborted(&self) -> anyhow::Result<()> {
        let completed_at = self.repo.now_ms();
        let upstream_id = self.resolved_upstream_id();
        let logged = self
            .write_log(Ending {
                completed_at,
                status: 499,
                streamed: false,
                payload_bytes: 0,
                error: None,
                aborted: true,
                has_dump: false,
                upstream_id,
                ttft_ms: None,
            })
            .await;
        if let Some(payloads) = &self.payloads {
            payloads.discard().await;
        }
        logged
    }

    fn resolved_upstream_id(&self) -> Option<String> {
        let upstream_id = self.state().upstream_id.clone();
        upstream_id.or_else(|| self.payloads.as_ref()?.exchanges.last_upstream_id())
    }

    /// Writes the dump, if the key keeps any, and the log entry.
    pub async fn write_captured(&self, response: CapturedResponse) -> anyhow::Result<()> {
        let exchanges = match &self.payloads {
            Some(payloads) => payloads.exchanges.take().await,
            None => Vec::new(),
        };
        let completed_at = self.repo.now_ms();
        let upstream_id = self.resolved_upstream_id();
        let ending = {
            let state = self.state();
            let failed = |reason: &Option<String>| reason.clone().map(|reason| DumpErrorMeta::Failed { reason });
            Ending {
                completed_at,
                status: response.status,
                streamed: response.streamed,
                payload_bytes: response.payload_bytes,
                error: state
                    .error
                    .clone()
                    .or_else(|| failed(&self.request.stream_error))
                    .or_else(|| failed(&response.stream_error)),
                aborted: false,
                has_dump: self.payloads.is_some(),
                upstream_id,
                ttft_ms: state.ttft_ms.filter(|_| response.streamed),
            }
        };
        if let Some(payloads) = &self.payloads {
            let written = self.write_dump(payloads, exchanges, &ending, response).await;
            // What the record adopted stays.
            payloads.discard().await;
            written?;
        }
        self.write_log(ending).await
    }

    async fn write_dump(
        &self,
        payloads: &Payloads,
        exchanges: Vec<WriteExchange>,
        ending: &Ending,
        response: CapturedResponse,
    ) -> anyhow::Result<()> {
        let (metadata, response_body, upstream) = {
            let mut state = self.state();
            let events = std::mem::take(&mut state.events);
            let response_body = if !events.is_empty() {
                WriteBody::Stream(events)
            } else if !response.bytes.is_empty() || response.stream_error.is_some() {
                WriteBody::Bytes(response.bytes.clone())
            } else {
                WriteBody::None
            };
            let metadata = PersistedDumpMetadata {
                id: self.record_id.clone(),
                started_at: self.started_at,
                completed_at: ending.completed_at,
                method: self.request.method.clone(),
                path: self.request.path.clone(),
                status: Some(ending.status.into()),
                model: state.model.clone(),
                input_tokens: state.input_tokens,
                output_tokens: state.output_tokens,
                request_bytes: self.request.body_length,
                response_bytes: ending.payload_bytes,
                duration_ms: ending.completed_at - self.started_at,
                ttft_ms: ending.ttft_ms,
                error: ending.error.clone(),
                target_api: state.target_api,
            };
            let upstream = upstream_view(&mut state, &exchanges);
            (metadata, response_body, upstream)
        };
        let request_body = payloads
            .take_request_body()
            .context("the request was dumped already")?
            .finish()
            .await
            .context("Cannot keep the request body")?;
        let metadata = DumpMetadata {
            persisted: metadata,
            upstream: self.upstream_ref(ending.upstream_id.clone()).await?,
        };
        let raw_response = response.raw_captured.then(|| WriteRawResponse {
            body: response.bytes,
            complete: response.stream_error.is_none(),
            error: response.stream_error,
        });
        let record = WriteRecord {
            metadata: metadata.clone(),
            capture: WriteCapture {
                exchanges,
                response: raw_response,
            },
            request_headers: self.request.headers.clone(),
            request_body,
            response_headers: response.headers,
            response_body,
            upstream,
        };
        payloads.dumps.store.put(payloads.session.clone(), record).await?;
        payloads.dumps.broker.publish(&self.api_key_id, metadata);
        Ok(())
    }

    async fn upstream_ref(&self, id: Option<String>) -> anyhow::Result<Option<DumpUpstreamRef>> {
        let Some(id) = id else {
            return Ok(None);
        };
        let upstream = self.repo.call(move |repo| repo.upstreams().get_by_id(&id)).await?;
        Ok(upstream.map(|upstream| DumpUpstreamRef {
            id: upstream.record.id,
            name: upstream.record.name,
            kind: upstream.record.kind,
            hue: upstream.record.hue,
        }))
    }

    async fn write_log(&self, ending: Ending) -> anyhow::Result<()> {
        let Some(config) = &self.request_log else {
            return Ok(());
        };
        let record = {
            let state = self.state();
            let outcome = ending.outcome();
            let error_summary = ending.error_summary(outcome, &state.failover_attempts);
            let usage_detail = (!state.usage_metrics.is_empty()).then(|| RequestLogUsageDetail {
                pricing_selector: state.pricing_selector.clone(),
                service_tier: state.service_tier.clone(),
                metrics: state.usage_metrics.clone(),
            });
            let admin_meta = RequestLogAdminMeta {
                client_ip: config.client_ip.clone(),
                runtime_location: config.runtime_location.clone(),
                upstream_request_id: state.upstream_request_id.clone(),
                failover_attempts: state.failover_attempts.clone(),
                request_bytes: self.request.body_length,
                response_bytes: ending.payload_bytes,
            };
            RequestLogRecord {
                id: self.record_id.clone(),
                started_at: self.started_at,
                created_at: ending.completed_at,
                user_id: config.user_id,
                key_id: self.api_key_id.clone(),
                upstream_id: ending.upstream_id,
                method: self.request.method.clone(),
                path: self.request.path.clone(),
                operation: config.operation.as_str().to_owned(),
                requested_model: state.requested_model.clone(),
                model: state.model.clone(),
                target_api: state.target_api.map(|api| api.as_str().to_owned()),
                is_stream: ending.streamed,
                status: Some(ending.status.into()),
                outcome: outcome.as_str().to_owned(),
                duration_ms: (ending.completed_at - self.started_at).max(0),
                ttft_ms: ending.ttft_ms,
                tpot_us: state.tpot_us.filter(|_| ending.streamed),
                input_tokens: state.input_tokens.map_or(0, whole),
                output_tokens: state.output_tokens.map_or(0, whole),
                cache_read_tokens: state.cache_read_tokens,
                cache_write_tokens: state.cache_write_tokens,
                cache_write_1h_tokens: state.cache_write_1h_tokens,
                cost_nanodollars: state.cost_usd.as_deref().map(decimal_usd_to_nanodollars).transpose()?,
                cost_usd: state.cost_usd.clone(),
                usage_detail: usage_detail.map(serde_json::to_value).transpose()?,
                error_summary,
                admin_meta: Some(serde_json::to_value(admin_meta)?),
                has_dump: ending.has_dump,
            }
        };
        let write = move |repo: floway_gateway_repo::Ctx<'_>| repo.request_logs().insert(&record);
        self.repo.record_in_background(write).await
    }
}

/// `Math.round` of a count.
fn whole(number: f64) -> i64 {
    number.round() as i64
}

/// `buildTranslatedUpstreamView`: what the upstream of a translated turn
/// answered.
fn upstream_view(state: &mut State, exchanges: &[WriteExchange]) -> Option<WriteUpstream> {
    state.target_api?;
    if let Some(error) = state.upstream_api_error.take() {
        return Some(WriteUpstream {
            status: Some(error.status),
            headers: error.headers,
            body: error
                .body
                .map_or(WriteBody::None, |body| WriteBody::Bytes(CapturedBody::Bytes(body))),
        });
    }
    let winner = match &state.upstream_id {
        Some(id) => exchanges.iter().rfind(|exchange| exchange.upstream_id == *id),
        None => None,
    };
    let response = winner
        .or(exchanges.last())
        .and_then(|exchange| exchange.response.as_ref());
    if !state.upstream_events.is_empty() {
        return Some(WriteUpstream {
            status: response.map(|response| response.status),
            headers: response.map(|response| response.headers.clone()).unwrap_or_default(),
            body: WriteBody::Stream(std::mem::take(&mut state.upstream_events)),
        });
    }
    response.map(|response| WriteUpstream {
        status: Some(response.status),
        headers: response.headers.clone(),
        body: if response.body.is_empty() {
            WriteBody::None
        } else {
            WriteBody::Bytes(response.body.clone())
        },
    })
}
