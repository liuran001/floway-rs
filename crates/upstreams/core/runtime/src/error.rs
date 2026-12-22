//! Port of `upstreams/core/runtime/src/pipeline/error.ts`.
//!
//! What the TS code ends with an `aborted` result is a dropped future or
//! stream here, and what it throws is [`OperationError::Internal`].

use anyhow::Error;
use floway_http::{HttpError, is_failover_transport_error};
use floway_json::Json;
use floway_protocols::common::{BufferedHttpBody, ProtocolStreamError};

use crate::http::ResponseHead;
use crate::oauth::{OAuthRefreshTimeoutError, OAuthTokenRateLimitError, find_error};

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

    /// Why an upstream could not be given credentials: what the token endpoint
    /// said to come back later with, and a network that failed, which lets
    /// other upstreams be tried.
    pub fn from_token_failure(error: Error) -> Self {
        if let Some(limit) = find_error::<OAuthTokenRateLimitError>(&error) {
            return Self::Raw {
                head: ResponseHead {
                    status: limit.status,
                    headers: limit.headers.clone(),
                },
                body: limit.body.clone(),
            };
        }
        let is_unreachable = find_error::<OAuthRefreshTimeoutError>(&error).is_some()
            || find_error::<HttpError>(&error).is_some_and(is_failover_transport_error);
        if is_unreachable {
            Self::transport(error)
        } else {
            Self::Internal(error)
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
