//! JS object property order.
//!
//! A JS object enumerates its array-index keys (`"0"` … `"4294967294"`)
//! first, in ascending numeric order, and every other key in insertion order;
//! `JSON.stringify` writes them in that order.

use serde_json::{Map, Value};

/// Whether `key` is an ECMAScript array index: a canonical decimal integer
/// below 2³² − 1.
pub fn is_array_index(key: &str) -> bool {
    let canonical = key == "0" || (!key.starts_with('0') && !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit()));
    canonical && key.parse::<u64>().is_ok_and(|n| n < u64::from(u32::MAX))
}

/// Reorders every object in `value` the way a JS object would enumerate it.
pub fn normalize_js_key_order(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(normalize_js_key_order),
        Value::Object(map) => {
            map.values_mut().for_each(normalize_js_key_order);
            if map.keys().any(|key| is_array_index(key)) {
                let mut entries: Vec<(String, Value)> = std::mem::take(map).into_iter().collect();
                // Stable: non-index keys keep their insertion order.
                entries.sort_by_key(|(key, _)| {
                    if is_array_index(key) {
                        (0, key.parse::<u64>().unwrap_or(0))
                    } else {
                        (1, 0)
                    }
                });
                *map = entries.into_iter().collect::<Map<String, Value>>();
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_array_indices() {
        for key in ["0", "1", "10", "4294967294"] {
            assert!(is_array_index(key), "{key}");
        }
        for key in ["", "01", "-1", "1.0", "4294967295", "1e3", " 1", "a"] {
            assert!(!is_array_index(key), "{key}");
        }
    }

    #[test]
    fn moves_index_keys_first_in_numeric_order() {
        let mut value: Value = serde_json::from_str(r#"{"b":1,"10":2,"a":{"2":0,"z":0,"1":0},"2":3,"01":4}"#).unwrap();
        normalize_js_key_order(&mut value);
        assert_eq!(
            serde_json::to_string(&value).unwrap(),
            r#"{"2":3,"10":2,"b":1,"a":{"1":0,"2":0,"z":0},"01":4}"#
        );
    }
}
