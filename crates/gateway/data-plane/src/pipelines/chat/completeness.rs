//! Port of `pipelines/chat/common/stages/enforce-stream-completeness.ts`.

use floway_json::Json;
use floway_protocols::common::ProtocolStreamError;
use floway_upstream_runtime::StreamFailure;
use floway_upstream_runtime::ops::EventStream;

use crate::pipelines::common::transform::{Transform, transform};

/// Notices the end that a response has in its own protocol:
/// `StreamCompletenessTracker`.
pub trait Completeness: Send + 'static {
    fn observe(&mut self, event: &Json);
    fn is_complete(&self) -> bool;
}

struct Enforced<C> {
    completeness: C,
    missing_terminal: &'static str,
}

impl<C: Completeness> Transform for Enforced<C> {
    fn event(&mut self, event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        self.completeness.observe(&event);
        out.push(event);
        Ok(())
    }

    fn end(&mut self, _: &mut Vec<Json>) -> Result<(), StreamFailure> {
        if self.completeness.is_complete() {
            return Ok(());
        }
        Err(ProtocolStreamError::Incomplete(self.missing_terminal).into())
    }
}

/// Fails a stream that ends before its response did.
pub fn enforce_completeness(
    events: EventStream,
    missing_terminal: &'static str,
    completeness: impl Completeness,
) -> EventStream {
    transform(
        events,
        Enforced {
            completeness,
            missing_terminal,
        },
    )
}
