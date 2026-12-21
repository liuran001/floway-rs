//! Gateway-wide contracts. Mirrors `gateway/contracts` in the Floway TypeScript
//! tree.

pub mod gateway_paths;

pub use gateway_paths::{GATEWAY_EXACT_PATHS, GATEWAY_PATH_PREFIXES, is_gateway_path};
