//! Portable platform contracts shared by every gateway crate.
//!
//! Mirrors `libs/platform` in the Floway TypeScript tree.

pub mod env;

pub use env::{Env, EnvError};
