//! Portable platform contracts shared by every gateway crate.
//!
//! Mirrors `libs/platform` in the Floway TypeScript tree, plus the filesystem
//! file store the Node platform supplies (`platforms/node/src/fs-file-store.ts`),
//! since the binary is the only platform.

pub mod env;
pub mod file_store;
pub mod gzip;
pub mod verified_blob;

pub use env::{Env, EnvError};
pub use file_store::{FileStore, FileStoreError};
pub use verified_blob::{VerifiedBlobDescriptor, VerifiedBlobError, VerifiedBlobStream, verify_blob_stream};

use sha2::{Digest, Sha256};

/// `sha256Hex`: lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    sha256_hex_of(Sha256::digest(bytes).as_slice())
}

pub(crate) fn sha256_hex_of(digest: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    digest
        .iter()
        .flat_map(|b| [DIGITS[usize::from(b >> 4)] as char, DIGITS[usize::from(b & 15)] as char])
        .collect()
}

/// `timingSafeEqual`: false on length mismatch, otherwise a comparison whose
/// time does not depend on where the inputs differ.
pub fn timing_safe_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let difference = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(difference) == 0
}
