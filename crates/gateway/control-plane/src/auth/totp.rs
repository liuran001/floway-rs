//! Port of `gateway/control-plane/src/auth/totp.ts`: codes of authenticator
//! apps (RFC 6238) and recovery codes.

use floway_gateway_repo::Ctx;
use floway_json::string::{encode_uri_component, is_js_whitespace, trim};
use floway_platform::{sha256_hex, timing_safe_equal};
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha1::Sha1;

use crate::shared::passwords::{is_bcrypt, verify_password};

const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

fn base32_encode(bytes: &[u8]) -> String {
    let (mut bits, mut value) = (0, 0u32);
    let mut output = String::new();
    let mut push = |index: u32| output.push(char::from(BASE32_ALPHABET[(index & 31) as usize]));
    for byte in bytes {
        value = value << 8 | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            push(value >> (bits - 5));
            bits -= 5;
        }
    }
    if bits > 0 {
        push(value << (5 - bits));
    }
    output
}

fn base32_decode(encoded: &str) -> Option<Vec<u8>> {
    let upper = encoded.to_uppercase();
    let (mut bits, mut value) = (0, 0u32);
    let mut bytes = Vec::new();
    for character in upper.trim_end_matches('=').chars().filter(|c| !is_js_whitespace(*c)) {
        let index = BASE32_ALPHABET
            .iter()
            .position(|known| char::from(*known) == character)?;
        value = value << 5 | index as u32;
        bits += 5;
        if bits >= 8 {
            bytes.push((value >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    Some(bytes)
}

pub fn generate_totp_secret(repo: &Ctx<'_>) -> String {
    base32_encode(&repo.random_bytes::<20>())
}

pub fn totp_auth_url(issuer: &str, account_name: &str, secret: &str) -> String {
    let label = format!(
        "{}:{}",
        encode_uri_component(issuer),
        encode_uri_component(account_name)
    );
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("secret", secret),
            ("issuer", issuer),
            ("algorithm", "SHA1"),
            ("digits", "6"),
            ("period", "30"),
        ])
        .finish();
    format!("otpauth://totp/{label}?{query}")
}

fn generate_totp_code(key: &[u8], step: i64) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(&step.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = usize::from(digest[19] & 0x0f);
    let bytes: [u8; 4] = digest[offset..offset + 4].try_into().expect("four bytes");
    let binary = u32::from_be_bytes(bytes) & 0x7fff_ffff;
    format!("{:06}", binary % 1_000_000)
}

/// Whether it looks like a code of an app, not like a recovery code.
pub fn is_totp_code(code: &str) -> bool {
    code.len() == 6 && code.bytes().all(|byte| byte.is_ascii_digit())
}

/// The step of thirty seconds that a code belongs to: the current one or a
/// neighbour.
pub fn verify_totp_code(secret: &str, code: &str, now: i64) -> Option<i64> {
    let normalized: String = code.chars().filter(|c| !is_js_whitespace(*c)).collect();
    if !is_totp_code(&normalized) {
        return None;
    }
    let key = base32_decode(secret)?;
    let current = now.div_euclid(30_000);
    (current - 1..=current + 1)
        .find(|step| *step >= 0 && timing_safe_equal(normalized.as_bytes(), generate_totp_code(&key, *step).as_bytes()))
}

const RECOVERY_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

pub fn generate_recovery_codes(repo: &Ctx<'_>) -> Vec<String> {
    let code = |_| {
        let bytes = repo.random_bytes::<10>();
        let characters = bytes.map(|byte| char::from(RECOVERY_ALPHABET[usize::from(byte) % 32]));
        let (head, tail) = characters.split_at(5);
        format!("{}-{}", String::from_iter(head), String::from_iter(tail))
    };
    (0..8).map(code).collect()
}

fn normalize_recovery_code(code: &str) -> String {
    let upper = code.to_uppercase();
    upper
        .chars()
        .filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        .collect()
}

pub fn hash_recovery_code(code: &str) -> String {
    sha256_hex(normalize_recovery_code(code).as_bytes())
}

pub fn verify_recovery_code(stored_hash: &str, code: &str) -> bool {
    if !is_bcrypt(stored_hash) {
        return stored_hash == hash_recovery_code(code);
    }
    let trimmed = trim(code);
    let normalized = normalize_recovery_code(code);
    let mut candidates = vec![trimmed.to_owned(), trimmed.to_uppercase()];
    // new-api hashes codes of eight characters as `XXXX-XXXX`.
    if let length @ (8 | 10) = normalized.len() {
        let (head, tail) = normalized.split_at(length / 2);
        candidates.push(format!("{head}-{tail}"));
    }
    candidates.push(normalized);
    candidates.dedup();
    candidates
        .iter()
        .any(|candidate| !candidate.is_empty() && verify_password(candidate, stored_hash).unwrap_or(false))
}
