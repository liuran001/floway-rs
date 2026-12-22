//! What Floway draws at random: ids, tokens and the raw keys of
//! `gateway/control-plane/src/shared/api-key-tokens.ts`.

use floway_gateway_repo::Ctx;
use floway_json::encode_hex;

/// `crypto.randomUUID()`.
pub fn random_uuid(repo: &Ctx<'_>) -> String {
    let mut bytes = repo.random_bytes::<16>();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = encode_hex(&bytes);
    [&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]].join("-")
}

/// `shortId`: a prefix and 24 digits of a UUID.
pub fn short_id(repo: &Ctx<'_>, prefix: &str) -> String {
    let digits = random_uuid(repo).replace('-', "");
    format!("{prefix}_{}", &digits[..24])
}

/// 32 random bytes in hexadecimal.
pub fn random_token(repo: &Ctx<'_>) -> String {
    encode_hex(&repo.random_bytes::<32>())
}

const BASE62: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// The bytes below it are as likely to be each of the 62 characters.
const SAFE_BYTES: u8 = 248;

/// `customAlphabet(BASE62, 20)` of nanoid.
///
/// <https://github.com/ai/nanoid/blob/main/index.browser.js>
fn random_base62(repo: &Ctx<'_>) -> String {
    let mut text = String::with_capacity(20);
    loop {
        for byte in repo.random_bytes::<34>().into_iter().rev() {
            if byte < SAFE_BYTES {
                text.push(char::from(BASE62[usize::from(byte) % BASE62.len()]));
                if text.len() == 20 {
                    return text;
                }
            }
        }
    }
}

pub fn generate_api_key_token(repo: &Ctx<'_>) -> String {
    let (head, tail) = (random_base62(repo), random_base62(repo));
    format!("sk-{head}T3BlbkFJ{tail}")
}
