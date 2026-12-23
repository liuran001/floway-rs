//! Port of Floway's `upstreams/core/shared`: the upstream contracts shared by
//! the gateway and every vendor integration.

pub mod client_profiles;
pub mod disabled_public_models;
pub mod endpoints;
pub mod error;
pub mod hue;
pub mod js_number;
pub mod metrics;
pub mod model;
pub mod model_config;
pub mod model_prefix;
pub mod options;
pub mod proxy_fallback_list;
pub mod record;
pub mod url;

pub use error::ValidationError;
