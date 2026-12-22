//! Upstream URLs from a configured base and a path of each endpoint. Port of
//! `upstreams/core/shared/src/url.ts`.

use floway_json::string::{length, trim};
use serde_json::Value;

use crate::error::ValidationError;

const FORBIDDEN_PATH_SEGMENTS: [&str; 3] = ["//", "/./", "/../"];
const MAX_PATH_LENGTH: usize = 256;

/// `validateUpstreamPath`: the trimmed path.
pub fn validate_upstream_path(raw: &Value, field: &str) -> Result<String, ValidationError> {
    let fail = |reason: &str| Err(ValidationError(format!("{field} {reason}")));
    let Some(raw) = raw.as_str() else {
        return fail("must be a string");
    };
    let path = trim(raw);
    if path.is_empty() {
        return fail("is required");
    }
    if !path.starts_with('/') {
        return fail("must start with \"/\"");
    }
    if length(path) > MAX_PATH_LENGTH {
        return fail("is too long");
    }
    if let Some(segment) = FORBIDDEN_PATH_SEGMENTS.iter().find(|segment| path.contains(**segment)) {
        return fail(&format!("must not contain \"{segment}\""));
    }
    Ok(path.to_owned())
}

/// `joinBaseAndPath`. A URL resolution would drop the path of the base.
pub fn join_base_and_path(base_url: &str, path: &str) -> String {
    format!("{}{path}", base_url.trim_end_matches('/'))
}
