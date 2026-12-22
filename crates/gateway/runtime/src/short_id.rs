//! Port of `gateway/runtime/src/short-id.ts`.

/// A random id with a typed prefix: 24 hex digits of a version 4 UUID, whose
/// thirteenth digit is always `4` and whose seventeenth is one of `89ab`.
pub fn short_id(prefix: &str) -> String {
    let mut bytes: [u8; 12] = rand::random();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!("{prefix}_{}", floway_json::encode_hex(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_the_shape_of_a_cut_uuid() {
        let id = short_id("up");
        let digits = id.strip_prefix("up_").unwrap();
        assert_eq!(digits.len(), 24);
        assert!(digits.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(&digits[12..13], "4");
        assert!(matches!(&digits[16..17], "8" | "9" | "a" | "b"));
        assert_ne!(short_id("up"), id);
    }
}
