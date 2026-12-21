//! Port of `gateway/repo/src/server-secret.ts`: every cryptographic consumer
//! derives a domain-separated subkey from an API key's root `serverSecret`
//! (HKDF-SHA256, RFC 5869) so the root bytes are never used directly.

use hkdf::Hkdf;
use sha2::Sha256;

const SALT: &[u8] = b"floway:server-secret:v1";

/// The closed set of purposes allowed to derive subkeys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerSecretDomain {
    Affinity,
    ResponsesContent,
    Sidecar,
}

impl ServerSecretDomain {
    fn info(self) -> &'static [u8] {
        match self {
            ServerSecretDomain::Affinity => b"floway:server-secret:subkey:v1:affinity",
            ServerSecretDomain::ResponsesContent => b"floway:server-secret:subkey:v1:responses-content",
            ServerSecretDomain::Sidecar => b"floway:server-secret:subkey:v1:sidecar",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{field} must be exactly 64 lowercase hexadecimal characters")]
pub struct InvalidServerSecret {
    pub field: String,
}

/// `parseServerSecret`: exactly 64 lowercase hex characters.
pub fn parse_server_secret<'a>(value: &'a str, field: &str) -> Result<&'a str, InvalidServerSecret> {
    let valid = value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if valid {
        Ok(value)
    } else {
        Err(InvalidServerSecret {
            field: field.to_owned(),
        })
    }
}

/// `deriveServerSecretSubkey`: a 32-byte subkey for `domain`.
pub fn derive_server_secret_subkey(
    server_secret: &str,
    domain: ServerSecretDomain,
) -> Result<[u8; 32], InvalidServerSecret> {
    let secret = parse_server_secret(server_secret, "serverSecret")?;
    let ikm = floway_json::decode_hex(secret).expect("validated hex");
    let mut subkey = [0u8; 32];
    Hkdf::<Sha256>::new(Some(SALT), &ikm)
        .expand(domain.info(), &mut subkey)
        .expect("32 bytes is a valid HKDF-SHA256 length");
    Ok(subkey)
}

/// `generateServerSecret`: 32 random bytes as lowercase hex.
pub fn generate_server_secret() -> String {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes);
    floway_json::encode_hex(&bytes)
}
