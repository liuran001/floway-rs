//! The npm package repairs the same texts in the same way.
//! `FLOWAY_REPAIR_VECTORS` names a file of others.

use floway_json_repair::repair;

fn check(vectors: &str) {
    let vectors: Vec<(String, Option<String>)> = serde_json::from_str(vectors).unwrap();
    assert!(!vectors.is_empty());
    let mut differences = Vec::new();
    for (text, expected) in &vectors {
        let actual = repair(text);
        if actual != *expected {
            differences.push(format!("{text:?}\n  expected {expected:?}\n  actual   {actual:?}"));
        }
    }
    let count = differences.len();
    differences.truncate(12);
    assert!(count == 0, "{count} differ:\n{}", differences.join("\n"));
}

#[test]
fn texts_are_repaired_alike() {
    check(include_str!("vectors.generated.json"));
}

#[test]
fn other_texts_are_repaired_alike() {
    if let Ok(path) = std::env::var("FLOWAY_REPAIR_VECTORS") {
        check(&std::fs::read_to_string(path).unwrap());
    }
}

#[test]
fn nesting_has_an_end() {
    assert_eq!(repair(&"[".repeat(100_000)), None);
    assert_eq!(repair(&"\"a\"+".repeat(100_000)), None);
    assert_eq!(repair(&"[".repeat(100)).unwrap().len(), 200);
}
