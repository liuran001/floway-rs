//! The routes clients call models through. Port of `gateway/data-plane`.
//!
//! What the TS code composes of pipeline stages are plain async functions
//! here, each calling the next. A client that leaves drops the future or the
//! stream, and the values that must settle do so when they are dropped.

mod codex;
pub mod hosts;
mod models;
pub mod pipelines;
mod routes;
mod shared;
mod trial;

pub use codex::CodexCatalogs;
pub use pipelines::chat::anthropic_messages::sticky::StickySessionStore;
pub use pipelines::common::Environment;
pub use routes::data_plane_routes;
pub use trial::{Trial, try_model};
