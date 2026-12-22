//! Port of Floway's `upstreams/core/shared`: the upstream contracts shared by
//! the gateway and every vendor integration.

pub mod disabled_public_models;
pub mod endpoints;
pub mod error;
pub mod hue;
pub mod metrics;
pub mod model;
pub mod model_prefix;
pub mod options;
pub mod proxy_fallback_list;
pub mod record;

pub use error::ValidationError;
