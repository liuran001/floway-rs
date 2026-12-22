//! What the readers of vendors' stored states have in common.

use anyhow::{Result, bail};
use serde_json::{Map, Value};

/// `assertClosedObject`: the object at `path` of a state. Whatever is in a
/// state is written back, so nothing but `keys` may be.
pub fn closed_object<'v>(value: &'v Value, path: &str, keys: &[&str]) -> Result<&'v Map<String, Value>> {
    let Some(object) = value.as_object() else {
        bail!("{path} must be a plain object");
    };
    if let Some(key) = object.keys().find(|key| !keys.contains(&key.as_str())) {
        bail!("{path} has unexpected key '{key}'");
    }
    Ok(object)
}
