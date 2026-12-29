//! Port of `gateway/control-plane/src/shared/passwords.ts`. New hashes are
//! PBKDF2; the bcrypt and argon2id ones that new-api left are checked as they
//! are until their users change the password.

use std::collections::HashMap;
use std::num::NonZeroU32;

use anyhow::{Context as _, anyhow};
use argon2::{Algorithm, Argon2, Params, Version};
use aws_lc_rs::pbkdf2::{PBKDF2_HMAC_SHA256, derive};
use floway_json::{decode_forgiving_base64, decode_forgiving_base64url, encode_base64, to_number};
use floway_platform::timing_safe_equal;

/// What the hashes of the TypeScript server have, whose Workers target allows
/// no more.
const ITERATIONS: u32 = 100_000;
const HASH_BYTES: usize = 32;
const PASSWORD_HASH_SCHEME: &str = "pbkdf2-sha256";

/// Has no password: takes a login without an account the time of one with.
const DUMMY_HASH: &str = "pbkdf2-sha256$100000$AAAAAAAAAAAAAAAAAAAAAA==$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

fn derive_bits(plaintext: &str, salt: &[u8], iterations: u32) -> [u8; HASH_BYTES] {
    let mut bits = [0; HASH_BYTES];
    let iterations = NonZeroU32::new(iterations).expect("at least a thousand");
    derive(PBKDF2_HMAC_SHA256, iterations, salt, plaintext.as_bytes(), &mut bits);
    bits
}

pub fn hash_password(plaintext: &str, salt: [u8; 16]) -> String {
    let bits = derive_bits(plaintext, &salt, ITERATIONS);
    let (salt, bits) = (encode_base64(&salt), encode_base64(&bits));
    format!("{PASSWORD_HASH_SCHEME}${ITERATIONS}${salt}${bits}")
}

/// Whether an import may bring `encoded`: a hash of this server, or one that
/// `isLegacyPasswordHash` knows.
pub fn is_password_hash(encoded: &str) -> bool {
    let is_own = encoded.strip_prefix(PASSWORD_HASH_SCHEME);
    is_own.is_some_and(|rest| rest.starts_with('$')) || is_bcrypt(encoded) || encoded.starts_with("$argon2id$")
}

pub fn is_bcrypt(encoded: &str) -> bool {
    ["$2a$", "$2b$", "$2y$"]
        .iter()
        .any(|scheme| encoded.starts_with(scheme))
}

fn verify_argon2id(plaintext: &str, encoded: &str) -> anyhow::Result<bool> {
    let parts: Vec<&str> = encoded.split('$').collect();
    let [_, "argon2id", version, params, salt, expected] = parts[..] else {
        return Ok(false);
    };
    let mut given = HashMap::new();
    for pair in params.split(',') {
        let Some((key, value)) = pair.split_once('=').filter(|(key, _)| !key.is_empty()) else {
            return Ok(false);
        };
        let value = to_number(value.split('=').next().unwrap_or_default());
        if value.fract() != 0.0 || value < 0.0 {
            return Ok(false);
        }
        given.insert(key, value);
    }
    let (Some(&t), Some(&m), Some(&p)) = (given.get("t"), given.get("m"), given.get("p")) else {
        return Ok(false);
    };
    if t < 1.0 || m < 1.0 || p < 1.0 || m > 4.0 * 1024.0 * 1024.0 || p > 64.0 {
        return Ok(false);
    }
    // `decodeBase64Any`: argon2 itself writes the alphabet with `+` and `/`.
    let decode = |text: &str| decode_forgiving_base64url(&text.replace('+', "-").replace('/', "_"));
    let (Ok(salt), Ok(expected)) = (decode(salt), decode(expected)) else {
        return Ok(false);
    };
    if salt.len() < 8 || !(16..=128).contains(&expected.len()) {
        return Ok(false);
    }
    let version = match version {
        "v=19" => Version::V0x13,
        "v=16" => Version::V0x10,
        _ => return Ok(false),
    };
    let mut actual = vec![0; expected.len()];
    Params::new(m as u32, t as u32, p as u32, Some(expected.len()))
        .and_then(|params| {
            Argon2::new(Algorithm::Argon2id, version, params).hash_password_into(
                plaintext.as_bytes(),
                &salt,
                &mut actual,
            )
        })
        .map_err(|error| anyhow!("{error}"))
        .context("A stored argon2id hash cannot be checked")?;
    Ok(timing_safe_equal(&actual, &expected))
}

/// False also for a hash that is broken: telling would only help to find out
/// which accounts there are.
pub fn verify_password(plaintext: &str, encoded: &str) -> anyhow::Result<bool> {
    if is_bcrypt(encoded) {
        return Ok(bcrypt::verify(plaintext, encoded).unwrap_or(false));
    }
    if encoded.starts_with("$argon2id$") {
        return verify_argon2id(plaintext, encoded);
    }
    let parts: Vec<&str> = encoded.split('$').collect();
    let [PASSWORD_HASH_SCHEME, iterations, salt, expected] = parts[..] else {
        return Ok(false);
    };
    let iterations = to_number(iterations);
    if !(1000.0..=10_000_000.0).contains(&iterations) {
        return Ok(false);
    }
    let (Ok(salt), Ok(expected)) = (decode_forgiving_base64(salt), decode_forgiving_base64(expected)) else {
        return Ok(false);
    };
    if expected.len() != HASH_BYTES {
        return Ok(false);
    }
    let actual = derive_bits(plaintext, &salt, iterations as u32);
    Ok(timing_safe_equal(&actual, &expected))
}

/// Works as long as [`verify_password`] does, for a login without an account
/// or without a password.
pub fn burn_password_check(plaintext: &str) -> anyhow::Result<()> {
    verify_password(plaintext, DUMMY_HASH).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As New API 1.0.0-rc.53 stored it, and in the alphabet of base64url.
    #[test]
    fn argon2id_hashes_are_read_in_either_alphabet() {
        let stored =
            "$argon2id$v=19$m=19456,t=2,p=1$+GhYb07FcjKK+LwAoyH8xQ$YSNO9fNlOfCRBFFtl/pn5nz91NKKQ3YmaXCyzPFy6PI";
        for hash in [stored.to_owned(), stored.replace('+', "-").replace('/', "_")] {
            assert!(verify_password("ming-pass-12", &hash).unwrap());
            assert!(!verify_password("ming-pass-13", &hash).unwrap());
        }
    }
}
