//! What the vendors' control planes share. Port of
//! `upstreams/core/control-plane`.

pub mod actions;
mod registration;
pub mod schemas;

pub use registration::{
    ManualModelsValidator, Secrets, Serialized, UpstreamControlPlane, UpstreamControlPlanes, has_secret, merged,
    picked, stateless,
};
