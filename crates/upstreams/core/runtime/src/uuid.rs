//! What the vendors use of the package `uuid`.

pub type Uuid = [u8; 16];

/// With `version`, and the variant of RFC 9562.
pub fn versioned(mut bytes: Uuid, version: u8) -> Uuid {
    bytes[6] = (bytes[6] & 0x0f) | (version << 4);
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes
}

pub fn text(uuid: Uuid) -> String {
    let hex = floway_json::encode_hex(&uuid);
    let parts = [&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]];
    parts.join("-")
}

/// `crypto.randomUUID`.
pub fn v4() -> String {
    text(versioned(rand::random(), 4))
}
