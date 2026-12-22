//! Port of `upstreams/core/runtime/src/pipeline/error.ts`.
//!
//! What the TS code ends with an `aborted` result is a dropped future or
//! stream here, and what it throws is [`OperationError::Internal`].

use anyhow::Error;
use floway_json::Json;
use floway_protocols::common::{BufferedHttpBody, ProtocolStreamError};

use crate::http::ResponseHead;

/// Why an upstream call has no response to pass on.
#[derive(Debug)]
pub enum OperationError {
    /// The upstream's error in the operation's own shape.
    Protocol { head: ResponseHead, error: Json },
    /// An error response in another shape.
    Raw { head: ResponseHead, body: BufferedHttpBody },
    /// The exchange failed, after `head` if there is one.
    Transport { head: Option<ResponseHead>, error: Error },
    /// Floway itself failed.
    Internal(Error),
}

impl OperationError {
    pub fn transport(error: impl Into<Error>) -> Self {
        Self::Transport {
            head: None,
            error: error.into(),
        }
    }

    pub fn after_head(head: &ResponseHead, error: impl Into<Error>) -> Self {
        Self::Transport {
            head: Some(head.clone()),
            error: error.into(),
        }
    }

    /// `isUnauthorizedOperationResponse`.
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Protocol { head, .. } | Self::Raw { head, .. } if head.status == 401)
    }
}

/// `OperationStreamError`: why a stream ended early. Errors a protocol has
/// events for are events.
#[derive(Debug, thiserror::Error)]
pub enum StreamFailure {
    #[error(transparent)]
    Protocol(#[from] ProtocolStreamError),
    #[error(transparent)]
    Transport(Error),
    /// Floway itself failed.
    #[error(transparent)]
    Internal(Error),
}
