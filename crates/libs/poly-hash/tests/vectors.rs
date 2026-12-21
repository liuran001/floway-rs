//! Golden vectors produced by the TypeScript implementation
//! (`scripts/golden/poly-hash.mts`).

use floway_poly_hash::{PolyHashDigest, PolyHashError, PolyHashKey};
use serde_json::Value;

fn bytes_of(length: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    (0..length)
        .map(|_| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (x >> 24) as u8
        })
        .collect()
}

fn check(key: &PolyHashKey, digest: &PolyHashDigest, expected: &Value, what: &str) {
    assert_eq!(digest.to_hex(), expected["hex"].as_str().unwrap(), "{what}: raw hash");
    assert_eq!(
        digest.byte_length(),
        expected["byteLength"].as_u64().unwrap(),
        "{what}: byte length"
    );
    assert_eq!(
        key.finalize_hex(digest).unwrap(),
        expected["final"].as_str().unwrap(),
        "{what}: finalized"
    );
    let parsed = PolyHashDigest::from_hex(&digest.to_hex(), digest.byte_length()).unwrap();
    assert_eq!(&parsed, digest, "{what}: hex round trip");
}

#[test]
fn matches_typescript_vectors() {
    let golden: Value = serde_json::from_str(include_str!("vectors.generated.json")).unwrap();
    let vectors = golden["vectors"].as_array().unwrap();
    assert_eq!(vectors.len(), 3);
    for v in vectors {
        let key = PolyHashKey::derive(v["secret"].as_str().unwrap(), v["domain"].as_str().unwrap()).unwrap();
        check(&key, &PolyHashDigest::EMPTY, &v["empty"], "empty");
        for b in v["bytes"].as_array().unwrap() {
            let input = bytes_of(
                b["length"].as_u64().unwrap() as usize,
                b["seed"].as_u64().unwrap() as u32,
            );
            check(&key, &key.hash_bytes(&input), b, &format!("bytes {}", input.len()));
        }
        for s in v["strings"].as_array().unwrap() {
            let text = s["text"].as_str().unwrap();
            check(
                &key,
                &key.hash_str(text),
                s,
                &format!("string {:?}", text.chars().take(12).collect::<String>()),
            );
        }
        let whole = bytes_of(5000, 99);
        for s in v["streamed"].as_array().unwrap() {
            let mut hasher = key.hasher();
            let mut offset = 0;
            for size in s["sizes"].as_array().unwrap() {
                let size = size.as_u64().unwrap() as usize;
                hasher.update_bytes(&whole[offset..offset + size]).unwrap();
                offset += size;
            }
            hasher.update_bytes(&whole[offset..]).unwrap();
            check(&key, &hasher.digest(), s, &format!("streamed {}", s["sizes"]));
        }
        for c in v["combined"].as_array().unwrap() {
            let at = c["at"].as_u64().unwrap() as usize;
            let left = key.hash_bytes(&whole[..at]);
            let right = key.hash_bytes(&whole[at..]);
            check(
                &key,
                &key.combine(&left, &right).unwrap(),
                &c["combine"],
                &format!("combine at {at}"),
            );
            let mut hasher = key.hasher();
            hasher
                .update_bytes(&whole[..at])
                .unwrap()
                .update_digest(&right)
                .unwrap();
            check(
                &key,
                &hasher.digest(),
                &c["viaHasher"],
                &format!("update_digest at {at}"),
            );
        }
        let big = key.hash_bytes(&bytes_of(70_000, 5));
        let mut hasher = key.hasher();
        hasher
            .update_str("prefix ")
            .unwrap()
            .update_digest(&big)
            .unwrap()
            .update_str(" suffix")
            .unwrap();
        check(&key, &hasher.digest(), &v["prefixedLarge"], "prefixed large digest");
    }
}

#[test]
fn rejects_what_the_typescript_implementation_rejects() {
    assert_eq!(PolyHashKey::derive("", "d").unwrap_err(), PolyHashError::EmptySecret);
    assert_eq!(PolyHashDigest::from_hex("", 1).unwrap_err(), PolyHashError::InvalidHex);
    assert_eq!(
        PolyHashDigest::from_hex("ABC", 1).unwrap_err(),
        PolyHashError::InvalidHex
    );
    assert_eq!(
        PolyHashDigest::from_hex(&"f".repeat(34), 1).unwrap_err(),
        PolyHashError::InvalidHex
    );
    // p itself (2^130 - 5) is out of range.
    assert_eq!(
        PolyHashDigest::from_hex("3fffffffffffffffffffffffffffffffb", 1).unwrap_err(),
        PolyHashError::HashOutOfRange
    );
    assert_eq!(
        PolyHashDigest::from_hex("1", 0).unwrap_err(),
        PolyHashError::NonZeroEmptyHash
    );
    assert_eq!(
        PolyHashDigest::from_hex("1", 1 << 53).unwrap_err(),
        PolyHashError::ByteLengthOutOfRange
    );
    let key = PolyHashKey::derive("s", "d").unwrap();
    let huge = PolyHashDigest::from_hex("1", (1 << 53) - 1).unwrap();
    let mut hasher = key.hasher();
    hasher.update_bytes(b"x").unwrap();
    assert_eq!(
        hasher.update_digest(&huge).err(),
        Some(PolyHashError::ByteLengthOverflow)
    );
}
