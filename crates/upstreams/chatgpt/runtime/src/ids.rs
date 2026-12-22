//! Port of `upstreams/chatgpt/runtime/src/ids.ts`, and of what it and
//! `responses-lite.ts` use of the package `uuid`.

use anyhow::Result;
use floway_json::Json;
use floway_protocols::openai_responses::content_hash::OpenAIResponsesHasher;
use floway_protocols::openai_responses::hash_framing::{
    HashByteSink as _, HashStream as _, StreamHasher as _, write_value,
};
use sha1::{Digest as _, Sha1};

pub type Uuid = [u8; 16];

/// Of session ids, which are thereby others than anything else that is made of
/// a client's hashes.
const SESSION_ID_NAMESPACE: Uuid = 0x3f6d8a52_91b4_4c0e_8d2a_7e5b0c1f9a64_u128.to_be_bytes();
const SESSION_ID_HASH_DOMAIN: &[u8] = b"floway:chatgpt-session-id:v1\n";
/// <https://www.rfc-editor.org/rfc/rfc9562.html#name-namespace-id-usage-and-allo>
pub const NAMESPACE_OID: Uuid = 0x6ba7b812_9dad_11d1_80b4_00c04fd430c8_u128.to_be_bytes();

/// With `version`, and the variant of RFC 9562.
fn versioned(mut bytes: Uuid, version: u8) -> Uuid {
    bytes[6] = (bytes[6] & 0x0f) | (version << 4);
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes
}

pub fn text(uuid: Uuid) -> String {
    let hex = floway_json::encode_hex(&uuid);
    let parts = [&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]];
    parts.join("-")
}

pub fn v5(name: &str, namespace: Uuid) -> Uuid {
    let hash = Sha1::new().chain_update(namespace).chain_update(name).finalize();
    versioned(std::array::from_fn(|index| hash[index]), 5)
}

pub fn v4() -> String {
    text(versioned(rand::random(), 4))
}

pub fn v7(now_ms: i64) -> String {
    let mut bytes: Uuid = rand::random();
    bytes[..6].copy_from_slice(&now_ms.to_be_bytes()[2..]);
    text(versioned(bytes, 7))
}

/// `contentSessionId`: an id in the shape of a random one that the same content
/// always has. Stored text counts by its digest, so none is read.
pub fn content_session_id(hasher: &OpenAIResponsesHasher, value: &Json) -> Result<String> {
    let mut stream = hasher.stream();
    stream.write_bytes(SESSION_ID_HASH_DOMAIN)?;
    write_value(value, &mut stream)?;
    let hash = hasher.finalize(&stream.checkpoint())?;
    Ok(text(versioned(v5(&hash, SESSION_ID_NAMESPACE), 4)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn makes_ids_of_names() {
        // https://www.rfc-editor.org/rfc/rfc9562.html#name-example-of-a-uuidv5-value
        let dns = 0x6ba7b810_9dad_11d1_80b4_00c04fd430c8_u128.to_be_bytes();
        assert_eq!(text(v5("www.example.com", dns)), "2ed6657d-e927-568b-95e1-2665a8aea6a2");
    }

    #[test]
    fn states_the_time_and_the_version() {
        let id = v7(0x017f_22e2_79b0);
        assert!(id.starts_with("017f22e2-79b0-7"), "{id}");
        assert!(matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'), "{id}");
        assert_eq!(v4().as_bytes()[14], b'4');
    }
}
