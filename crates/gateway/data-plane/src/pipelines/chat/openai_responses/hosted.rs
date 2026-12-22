//! Tools that Floway runs itself. Port of the `run-hosted-tools` and
//! `remap-persistent-effort` stages.

use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::ops::{EventStream, ResponsesRequest};

use super::persistent_effort::remap_persistent_effort;
use super::route;
use crate::pipelines::chat::Attempt;
use crate::pipelines::common::Attempted;

pub async fn ask(attempt: Attempt<'_>, mut request: ResponsesRequest) -> Attempted<EventStream> {
    if let Some(payload) = request.payload.as_object_mut()
        && let Err(error) = remap_persistent_effort(payload, attempt.candidate)
    {
        return Attempted::from(Err(OperationError::Internal(error)));
    }
    route(attempt, request).await
}
