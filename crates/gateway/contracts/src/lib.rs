//! Gateway-wide contracts. Mirrors `gateway/contracts` in the Floway TypeScript
//! tree.

pub mod api_key;
pub mod client_settings;
pub mod gateway_paths;
pub mod js;
pub mod preferences;

pub use api_key::{compare_api_key_names, compare_api_keys_by_name};
pub use gateway_paths::{GATEWAY_EXACT_PATHS, GATEWAY_PATH_PREFIXES, is_gateway_path};
