//! `compareApiKeyNames` against `Intl.Collator('en', { numeric: true })` as
//! recorded by `scripts/golden/api-key-order.mts`.

use std::cmp::Ordering;

use floway_gateway_contracts::compare_api_key_names;
use serde_json::Value;

const VECTORS: &str = include_str!("api-key-order.generated.json");

#[test]
fn names_sort_like_the_typescript_collator() {
    let vectors: Value = serde_json::from_str(VECTORS).unwrap();
    let expected: Vec<&str> = vectors["sorted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let mut sorted = expected.clone();
    sorted.reverse();
    sorted.sort_by(|a, b| compare_api_key_names(a, b));
    assert_eq!(sorted, expected);

    for pair in vectors["pairs"].as_array().unwrap() {
        let (a, b) = (pair[0].as_str().unwrap(), pair[1].as_str().unwrap());
        let want = match pair[2].as_i64().unwrap() {
            -1 => Ordering::Less,
            0 => Ordering::Equal,
            _ => Ordering::Greater,
        };
        assert_eq!(compare_api_key_names(a, b), want, "{a:?} vs {b:?}");
    }
}
