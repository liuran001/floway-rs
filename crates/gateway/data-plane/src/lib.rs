//! The routes clients call models through. Port of `gateway/data-plane`.
//!
//! What the TS code composes of pipeline stages are plain async functions
//! here, each calling the next. A client that leaves drops the future or the
//! stream, and the values that must settle do so when they are dropped.

pub mod hosts;
pub mod pipelines;
mod routes;
mod shared;

pub use pipelines::common::Environment;
pub use routes::data_plane_routes;
