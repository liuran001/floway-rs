//! Canonical JSON for stored gateway rows. Port of
//! `gateway/repo/src/upstreams/json.ts`: keys are sorted recursively so two
//! writes of the same data produce the same bytes, which lets `save_state`
//! detect no-op mutations and the `upstream_models` upsert skip unchanged rows.

use floway_json::string::compare_code_units;
use floway_json::{normalize_as_js_numbers, normalize_js_key_order};
use serde::Serialize;
use serde_json::{Map, Value};

fn sort_keys(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(sort_keys).collect()),
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|(left, _), (right, _)| compare_code_units(left, right));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key.clone(), sort_keys(value)))
                    .collect::<Map<_, _>>(),
            )
        }
        scalar => scalar.clone(),
    }
}

/// `JSON.stringify(canonicalizeStoredJson(value))`. `Object.fromEntries`
/// enumerates array-index keys first whatever order they were added in.
pub(super) fn canonical_json(value: &Value) -> String {
    let mut value = sort_keys(value);
    normalize_as_js_numbers(&mut value);
    normalize_js_key_order(&mut value);
    value.to_string()
}

/// `serializeStoredState`: `state_json` is nullable and a null state is SQL NULL.
pub(super) fn serialize_stored_state(value: &Value) -> Option<String> {
    (!value.is_null()).then(|| canonical_json(value))
}

/// Whether both are stored as the same JSON.
pub fn stored_alike<T: Serialize + ?Sized>(left: &T, right: &T) -> serde_json::Result<bool> {
    Ok(canonical_json(&serde_json::to_value(left)?) == canonical_json(&serde_json::to_value(right)?))
}

#[cfg(test)]
mod tests {
    use super::canonical_json;

    /// Values that never went through `parse_as_js` may hold numbers
    /// JavaScript prints differently.
    #[test]
    fn numbers_print_as_javascript_prints_them() {
        let value = serde_json::from_str(r#"{"b":[1.0,1e2,1e21],"a":-0.0}"#).unwrap();
        assert_eq!(canonical_json(&value), r#"{"a":0,"b":[1,100,1e+21]}"#);
    }
}
