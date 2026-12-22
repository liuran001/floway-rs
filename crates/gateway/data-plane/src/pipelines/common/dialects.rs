//! What rerank and decision share: a model's upstream may speak another
//! dialect than the client. Port of their `filter-candidates` and
//! `translate-response` stages.

use std::error::Error as StdError;

use floway_gateway_catalog::GatewayModelCandidate;
use floway_json::{Json, JsonObject};
use floway_upstream_runtime::ops::{OperationOk, OperationResult};
use floway_upstream_runtime::{OperationError, ResponseHead, UpstreamContractError};

use super::services::Services;

/// The candidates whose dialect can express the request. `incompatibility`
/// says why one's cannot, and `refuse` puts why none can into the client's
/// protocol.
pub fn compatible_candidates(
    services: &Services,
    mut candidates: Vec<GatewayModelCandidate>,
    request: &str,
    incompatibility: impl Fn(&GatewayModelCandidate) -> anyhow::Result<Option<String>>,
    refuse: impl FnOnce(&str) -> OperationError,
) -> Result<Vec<GatewayModelCandidate>, OperationError> {
    let model = candidates.first().map(|candidate| candidate.model.id.clone());
    let mut reasons: Vec<String> = Vec::new();
    let mut failure = None;
    candidates.retain(|candidate| match incompatibility(candidate) {
        Ok(None) => true,
        Ok(Some(reason)) => {
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
            false
        }
        Err(error) => {
            failure.get_or_insert(error);
            false
        }
    });
    if let Some(error) = failure {
        return Err(OperationError::Internal(error));
    }
    if !candidates.is_empty() {
        return Ok(candidates);
    }
    if let Some(dump) = &services.dump {
        dump.gateway_error();
    }
    Err(refuse(&format!(
        "Model {} does not support this {request} request: {}.",
        model.unwrap_or_default(),
        reasons.join("; ")
    )))
}

/// An upstream's answer in the client's dialect. One that cannot be expressed
/// was billed already, so no other upstream is asked.
pub fn rendered<E: StdError + Send + Sync + 'static>(
    head: ResponseHead,
    body: Result<JsonObject, E>,
) -> OperationResult<Json> {
    match body {
        Ok(body) => Ok(OperationOk {
            head,
            body: body.into(),
        }),
        Err(error) => {
            let mut violation = UpstreamContractError::new(error.to_string(), &head, "");
            violation.source = Some(error.into());
            Err(OperationError::Internal(violation.into()))
        }
    }
}
