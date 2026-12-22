//! Port of Floway's `upstreams/core/runtime`: what every vendor integration
//! builds its calls from.
//!
//! The TS package composes calls from pipeline stages that share a key-value
//! space. Here a call is an async function over [`ops::UpstreamCall`], and the
//! stages are functions it uses: [`send::exchange`] sends and reads,
//! [`ops::decode_response`] decodes.

pub mod body;
pub mod error;
pub mod http;
pub mod models_fetch;
pub mod oauth;
pub mod opaque_trailer;
pub mod ops;
pub mod registry;
pub mod send;
pub mod services;
mod upload;

pub use error::{OperationError, StreamFailure};
pub use http::{OutboundHttpRequest, ResponseHead, UpstreamContractError};
