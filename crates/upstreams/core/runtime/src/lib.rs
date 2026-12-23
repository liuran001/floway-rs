//! Port of Floway's `upstreams/core/runtime`: what every vendor integration
//! builds its calls from.
//!
//! The TS package composes calls from pipeline stages that share a key-value
//! space. Here a call is an async function over [`ops::UpstreamCall`], and the
//! stages are functions it uses: [`send::exchange`] sends and reads,
//! [`ops::decode_response`] decodes.

pub mod body;
pub mod client_profiles;
pub mod compose;
pub mod error;
pub mod graceful_interrupt;
pub mod http;
pub mod models_fetch;
pub mod oauth;
pub mod opaque_trailer;
pub mod ops;
pub mod registry;
pub mod responses_session;
pub mod responses_turn;
pub mod send;
pub mod services;
pub mod state;
mod upload;
pub mod uuid;
pub mod web_socket;

pub use error::{OperationError, StreamFailure};
pub use http::{OutboundHttpRequest, ResponseHead, UpstreamContractError};
