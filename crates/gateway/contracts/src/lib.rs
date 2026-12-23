//! Gateway-wide contracts. Mirrors `gateway/contracts` in the Floway TypeScript
//! tree.

pub mod aliases;
pub mod api_key;
mod ascii_collation;
pub mod client_settings;
pub mod dump;
pub mod gateway_paths;
pub mod metrics;
pub mod metrics_time;
pub mod performance;
pub mod preferences;
pub mod public_models;
pub mod request_log;
pub mod retention;
mod root_collation;
pub mod usage_metrics;
pub mod web_search;

pub use api_key::{compare_api_key_names, compare_api_keys_by_name, locale_compare};
pub use gateway_paths::{GATEWAY_EXACT_PATHS, GATEWAY_PATH_PREFIXES, is_gateway_path};
