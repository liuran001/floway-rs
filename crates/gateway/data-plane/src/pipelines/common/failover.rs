//! From a model's name to an upstream's answer. Port of the
//! `resolve-candidates`, `run-failover`, `dispatch-upstream` and
//! `apply-translation-dump` stages.

use std::future::Future;
use std::sync::Arc;
use std::time::SystemTime;

use anyhow::anyhow;
use bytes::Bytes;
use floway_gateway_catalog::{GatewayModelCandidate, ModelCandidates, ModelQuery, enumerate_model_candidates};
use floway_gateway_contracts::dump::DumpTargetApi;
use floway_gateway_dump::record::HeaderLines;
use floway_http::HttpHeaders;
use floway_json::string;
use floway_upstream_runtime::ops::{OperationOk, OperationResult, ProtocolOp, UpstreamCall};
use floway_upstream_runtime::send::Exchange;
use floway_upstream_runtime::web_socket::WebSocketOwner;
use floway_upstream_runtime::{OperationError, ResponseHead};
use floway_upstream_shared::endpoints::ModelKind;

use super::errors::response_head;
use super::services::Services;

/// Why a model has no candidates, in the client's protocol.
#[derive(Clone, Copy)]
pub struct CandidateErrors<'e> {
    /// Nobody offers the model.
    pub missing: &'e (dyn Fn(&str) -> OperationError + Sync),
    /// It is offered, but not for this.
    pub unsupported: &'e (dyn Fn(&str) -> OperationError + Sync),
}

/// `createResolveCandidatesStage`.
pub async fn resolve_candidates(
    services: &Services,
    model: String,
    kind: ModelKind,
    supports: impl Fn(&GatewayModelCandidate) -> bool,
    errors: CandidateErrors<'_>,
) -> Result<Vec<GatewayModelCandidate>, OperationError> {
    if let Some(dump) = &services.dump {
        dump.requested_model(&model);
    }
    let caller = services.caller.clone();
    let trial = services.trial.clone();
    let query = move |repo: floway_gateway_repo::Ctx<'_>| {
        if let Some(candidate) = trial {
            let found = ModelCandidates {
                candidates: vec![candidate],
                saw_model: true,
            };
            return Ok((found, model));
        }
        let found = enumerate_model_candidates(
            repo,
            &ModelQuery {
                subject: &caller.user,
                upstream_ids: caller.api_key.upstream_ids.as_deref(),
                randomize_upstreams: caller.client_settings.randomize_upstreams.value,
                model: &model,
                kind,
            },
        );
        Ok((found?, model))
    };
    let (mut found, model) = services.repo().call(query).await.map_err(OperationError::Internal)?;
    found.candidates.retain(supports);
    if !found.candidates.is_empty() {
        return Ok(found.candidates);
    }
    if let Some(dump) = &services.dump {
        dump.gateway_error();
    }
    Err(if found.saw_model {
        (errors.unsupported)(&model)
    } else {
        (errors.missing)(&model)
    })
}

/// `UpstreamTranslationMeta`: what the dump says of an attempt whose upstream
/// speaks another protocol than the client.
pub struct TranslationRecord {
    pub target_api: DumpTargetApi,
    /// The error the client got translated.
    pub error: Option<(u16, HeaderLines, Option<Bytes>)>,
}

pub struct Attempted<T> {
    pub outcome: OperationResult<T>,
    pub translation: Option<TranslationRecord>,
}

impl<T> From<OperationResult<T>> for Attempted<T> {
    fn from(outcome: OperationResult<T>) -> Self {
        Self {
            outcome,
            translation: None,
        }
    }
}

/// `retryTimeForHead`: when to try again, in milliseconds since 1970, as
/// delta-seconds or an HTTP date say.
/// <https://www.rfc-editor.org/rfc/rfc9110.html#section-10.2.3>
fn retry_time(head: &ResponseHead, now_ms: i64) -> Option<f64> {
    let value = string::trim(head.headers.get("retry-after")?);
    let now = now_ms as f64;
    let is_digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    let (whole, fraction) = value.split_once('.').unwrap_or((value, "0"));
    if is_digits(whole) && is_digits(fraction) {
        let time = now + value.parse::<f64>().ok()? * 1e3;
        return time.is_finite().then_some(time);
    }
    let date = httpdate::parse_http_date(value).ok()?;
    // What is past means now.
    let elapsed = date.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    Some((elapsed.as_secs_f64() * 1e3).max(now))
}

/// The best failure so far.
struct Selected<T> {
    attempt: Attempted<T>,
    upstream_error: Option<String>,
    retry_time: Option<f64>,
}

/// `runFailoverStage` below `applyTranslationDumpStage`: tries the candidates
/// in order until one answers. If all fail, the client gets the failure that
/// may be tried again the soonest.
pub async fn run_failover<T, F>(
    services: &Services,
    candidates: Vec<GatewayModelCandidate>,
    attempt: impl Fn(GatewayModelCandidate) -> F,
) -> OperationResult<T>
where
    F: Future<Output = Attempted<T>>,
{
    let dump = services.dump.as_deref();
    let mut selected: Option<Selected<T>> = None;
    for candidate in candidates {
        if let Some(dump) = dump {
            dump.begin_failover_attempt();
        }
        let upstream = candidate.upstream.clone();
        let attempt = attempt(candidate).await;
        let upstream_error = dump.and_then(|dump| dump.take_attempt_upstream_error());
        let retry_time = match &attempt.outcome {
            Ok(_) => {
                if let Some(dump) = dump {
                    dump.set_upstream(&upstream.id);
                }
                return finish(services, attempt);
            }
            Err(OperationError::Internal(_)) => return attempt.outcome,
            // The upstream did the work, and it was recorded.
            Err(OperationError::Transport { head: Some(head), .. }) if head.is_success() => return attempt.outcome,
            Err(OperationError::Transport { .. }) => None,
            Err(OperationError::Protocol { head, .. } | OperationError::Raw { head, .. }) => {
                retry_time(head, services.repo().now_ms())
            }
        };
        let earliest = selected.as_ref().and_then(|selected| selected.retry_time);
        let is_later = |earliest| retry_time.is_none_or(|time| time >= earliest);
        if earliest.is_none_or(|earliest| !is_later(earliest)) {
            selected = Some(Selected {
                attempt,
                upstream_error,
                retry_time,
            });
        }
    }

    let Some(selected) = selected else {
        return Err(OperationError::Internal(anyhow!(
            "Invariant broken: failover exhausted candidates with neither success nor failure"
        )));
    };
    if let (Some(dump), Err(OperationError::Protocol { .. } | OperationError::Raw { .. })) =
        (dump, &selected.attempt.outcome)
    {
        match &selected.upstream_error {
            Some(upstream) => dump.upstream_error(upstream),
            None => dump.gateway_error(),
        }
    }
    finish(services, selected.attempt)
}

fn finish<T>(services: &Services, attempt: Attempted<T>) -> OperationResult<T> {
    if let (Some(dump), Some(translation)) = (&services.dump, attempt.translation)
        && !matches!(attempt.outcome, Err(OperationError::Transport { .. }))
    {
        dump.set_upstream_target_api(translation.target_api);
        if let Some((status, headers, body)) = translation.error {
            dump.upstream_api_error(status, headers, body);
        }
    }
    attempt.outcome
}

const UPSTREAM_REQUEST_ID_HEADERS: [&str; 5] = [
    "x-request-id",
    "request-id",
    "anthropic-request-id",
    "x-amzn-requestid",
    "apim-request-id",
];

/// `recordAttemptOutcome`.
fn record_attempt<T>(services: &Services, upstream: &str, outcome: &OperationResult<T>) {
    let Some(dump) = &services.dump else { return };
    let head = response_head(outcome);
    let request_id = head.and_then(|head| {
        UPSTREAM_REQUEST_ID_HEADERS.iter().find_map(|name| {
            let mut values = head.headers.get_all(name).map(string::trim);
            values.find(|value| !value.is_empty())
        })
    });
    if let Some(id) = request_id {
        dump.set_upstream_request_id(id);
    }
    let status = head.map(|head| head.status);
    match outcome {
        Ok(_) | Err(OperationError::Internal(_)) => {}
        Err(OperationError::Transport { error, .. }) => {
            dump.mark_upstream_attempt_error(upstream, status, Some(&error.to_string()));
        }
        Err(OperationError::Protocol { head, .. } | OperationError::Raw { head, .. }) => {
            let reason = format!("Upstream HTTP {}", head.status);
            dump.mark_upstream_attempt_error(upstream, status, Some(&reason));
        }
    }
}

/// `createDispatchUpstreamStage`: has the candidate's upstream do the
/// operation. `unsupported` answers for upstreams that do not know it.
pub async fn dispatch<Op: ProtocolOp>(
    services: &Services,
    candidate: &GatewayModelCandidate,
    headers: &Arc<HttpHeaders>,
    request: Op::Request,
    unsupported: impl FnOnce(&str, &str) -> OperationError,
) -> Exchange<OperationOk<Op::Response>> {
    let upstream = &candidate.upstream;
    let integration = services.environment.upstreams.find(&upstream.kind);
    let Some(handler) = integration.and_then(|integration| Op::handler(integration.pipelines())) else {
        return Exchange::undialed(unsupported(Op::NAME, &upstream.kind));
    };
    if let Some(slot) = &services.upstream.web_sockets {
        slot.evict_mismatched(&WebSocketOwner {
            upstream_id: upstream.id.clone(),
            upstream_version: upstream.version,
            operation: Op::NAME,
        });
    }
    let exchange = handler(UpstreamCall {
        upstream: upstream.clone(),
        model: candidate.model.clone(),
        headers: headers.clone(),
        request,
        services: services.upstream.clone(),
    })
    .await;
    record_attempt(services, &upstream.id, &exchange.outcome);
    exchange
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_when_to_try_again() {
        let at = |value: &str| {
            let head = ResponseHead {
                status: 429,
                headers: HttpHeaders::from_iter([("Retry-After", value)]),
            };
            retry_time(&head, 1_700_000_000_000)
        };
        assert_eq!(at(" 30 "), Some(1_700_000_030_000.0));
        assert_eq!(at("1.5"), Some(1_700_000_001_500.0));
        assert_eq!(at("Tue, 14 Nov 2023 22:14:20 GMT"), Some(1_700_000_060_000.0));
        assert_eq!(at("Tue, 14 Nov 2023 22:00:00 GMT"), Some(1_700_000_000_000.0));
        for value in ["", "soon", "-1", "1.", ".5", "1e3"] {
            assert_eq!(at(value), None, "{value}");
        }
    }
}
