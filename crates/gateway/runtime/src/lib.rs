//! Gateway runtime helpers: who is calling, from where, and how answers and
//! failures are written. Mirrors `gateway/runtime` in the Floway TypeScript
//! tree.

pub mod auth;
pub mod client_ip;
pub mod content_encoding;
pub mod encoded_json;
pub mod headers;
pub mod images;
pub mod internal_error;
pub mod short_id;

pub use auth::{ApiKeyCaller, Auth, AuthFailure, AuthFailureReason, AuthMethod, Caller, Credential, query_parameter};
pub use client_ip::client_ip;
pub use content_encoding::negotiate_content_encoding;
pub use encoded_json::encoded_json_response;
pub use headers::header_text;
pub use images::CachedImageProcessor;
pub use internal_error::{DebugError, InternalError, internal_errors};
pub use short_id::short_id;
