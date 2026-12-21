//! Keyed byte-level associative polynomial hash over the prime field
//! GF(2^130 - 5), paired with Wegman-Carter HMAC-SHA-256 PRF finalization.
//! Port of Floway's `libs/poly-hash`; every output is bit-identical to it
//! (`tests/vectors.generated.json` comes from the TypeScript implementation).
//!
//! `H(m) = sum m_i * r^(len - 1 - i) mod p`, so `H(a || b) = H(a) * r^len(b) + H(b)`.
//! Each 1024-byte block accumulates in four integer limbs (33 + 33 + 32 + 32
//! bits; every sum stays below 2^51) followed by one big-integer reduction.
//!
//! References:
//! - Bernstein (2005), prime field `2^130 - 5`: <https://cr.yp.to/mac.html>
//! - RFC 2104, HMAC-SHA-256 keyed PRF finalization: <https://datatracker.ietf.org/doc/html/rfc2104>
//! - RFC 8439 §2.5 (byte-level evaluation for associative concatenation):
//!   <https://datatracker.ietf.org/doc/html/rfc8439#section-2.5>

use std::sync::LazyLock;

use hmac::{Hmac, KeyInit, Mac};
use num_bigint::BigUint;
use sha2::{Digest, Sha256};

const BLOCK_SIZE: usize = 1024;
const POW2_BITS: usize = 53;
/// `Number.MAX_SAFE_INTEGER`: byte lengths are JS safe integers in the TS
/// implementation and in stored digests.
pub const MAX_BYTE_LENGTH: u64 = (1 << 53) - 1;
const DIGEST_HASH_BYTES: usize = 17;
const KDF_R_TAG: &[u8] = b"floway:poly130:r:v1";
const KDF_FINALIZE_TAG: &[u8] = b"floway:poly130:f:v1";
const MASK33: u64 = (1 << 33) - 1;
const MASK32: u64 = (1 << 32) - 1;

static PRIME: LazyLock<BigUint> = LazyLock::new(|| (BigUint::from(1u8) << 130u32) - 5u8);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolyHashError {
    #[error("PolyHash secret must not be empty")]
    EmptySecret,
    #[error("PolyHashDigest.hash must be in [0, 2^130 - 6]")]
    HashOutOfRange,
    #[error("PolyHashDigest.byteLength must be a non-negative safe integer")]
    ByteLengthOutOfRange,
    #[error("PolyHashDigest with byteLength 0 must have hash 0n")]
    NonZeroEmptyHash,
    #[error("PolyHash byteLength exceeds Number.MAX_SAFE_INTEGER")]
    ByteLengthOverflow,
    #[error("PolyHash digest hex must be 1 to 33 lowercase hex characters")]
    InvalidHex,
}

/// Polynomial state bound to the key that produced it. Combine digests only
/// under the same key and expose them only through [`PolyHashKey::finalize_hex`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PolyHashDigest {
    hash: BigUint,
    byte_length: u64,
}

impl PolyHashDigest {
    pub const EMPTY: PolyHashDigest = PolyHashDigest {
        hash: BigUint::ZERO,
        byte_length: 0,
    };

    pub fn byte_length(&self) -> u64 {
        self.byte_length
    }

    /// Lowercase hex of the raw polynomial value, without padding (`0` for empty).
    pub fn to_hex(&self) -> String {
        self.hash.to_str_radix(16)
    }

    /// Inverse of [`PolyHashDigest::to_hex`], as stored in `ExternalBlobRef.textHash`.
    pub fn from_hex(hex: &str, byte_length: u64) -> Result<Self, PolyHashError> {
        let valid =
            (1..=33).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !valid {
            return Err(PolyHashError::InvalidHex);
        }
        let hash = BigUint::parse_bytes(hex.as_bytes(), 16).ok_or(PolyHashError::InvalidHex)?;
        let digest = Self { hash, byte_length };
        digest.validate()?;
        Ok(digest)
    }

    fn validate(&self) -> Result<(), PolyHashError> {
        if self.hash >= *PRIME {
            return Err(PolyHashError::HashOutOfRange);
        }
        if self.byte_length > MAX_BYTE_LENGTH {
            return Err(PolyHashError::ByteLengthOutOfRange);
        }
        if self.byte_length == 0 && self.hash != BigUint::ZERO {
            return Err(PolyHashError::NonZeroEmptyHash);
        }
        Ok(())
    }
}

pub struct PolyHashKey {
    /// Index `BLOCK_SIZE - k` holds the four limbs of `r^k mod p`, `k = 0..=BLOCK_SIZE`.
    limbs: Box<[[u64; 4]]>,
    /// `r_powers[k] = r^k mod p`, `k = 0..=BLOCK_SIZE`.
    r_powers: Box<[BigUint]>,
    /// `pow2_powers[k] = r^(2^k) mod p`, `k = 0..53`.
    pow2_powers: Box<[BigUint]>,
    finalize_key: [u8; 32],
}

impl std::fmt::Debug for PolyHashKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PolyHashKey(..)")
    }
}

fn derive_subkey(tag: &[u8], domain: &[u8], secret: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(tag);
    hasher.update((domain.len() as u32).to_be_bytes());
    hasher.update(domain);
    hasher.update((secret.len() as u32).to_be_bytes());
    hasher.update(secret);
    hasher.finalize().into()
}

impl PolyHashKey {
    pub fn derive(secret: impl AsRef<[u8]>, domain: &str) -> Result<Self, PolyHashError> {
        let secret = secret.as_ref();
        if secret.is_empty() {
            return Err(PolyHashError::EmptySecret);
        }
        let r_seed = derive_subkey(KDF_R_TAG, domain.as_bytes(), secret);
        let finalize_key = derive_subkey(KDF_FINALIZE_TAG, domain.as_bytes(), secret);
        // Reduce 256 bits modulo (p - 1) and add 1 so r lies in [1, p - 1].
        let r = BigUint::from_bytes_be(&r_seed) % (&*PRIME - 1u8) + 1u8;

        let mut limbs = vec![[0u64; 4]; BLOCK_SIZE + 1];
        let mut r_powers = Vec::with_capacity(BLOCK_SIZE + 1);
        let mut cur = BigUint::from(1u8);
        for power in 0..=BLOCK_SIZE {
            limbs[BLOCK_SIZE - power] = [
                low_u64(&cur) & MASK33,
                low_u64(&(&cur >> 33u32)) & MASK33,
                low_u64(&(&cur >> 66u32)) & MASK32,
                low_u64(&(&cur >> 98u32)),
            ];
            let next = if power < BLOCK_SIZE {
                (&cur * &r) % &*PRIME
            } else {
                BigUint::ZERO
            };
            r_powers.push(std::mem::replace(&mut cur, next));
        }

        let mut pow2_powers = Vec::with_capacity(POW2_BITS);
        let mut sq = r;
        for _ in 0..POW2_BITS {
            let next = (&sq * &sq) % &*PRIME;
            pow2_powers.push(std::mem::replace(&mut sq, next));
        }

        Ok(Self {
            limbs: limbs.into_boxed_slice(),
            r_powers: r_powers.into_boxed_slice(),
            pow2_powers: pow2_powers.into_boxed_slice(),
            finalize_key,
        })
    }

    pub fn hash_bytes(&self, bytes: &[u8]) -> PolyHashDigest {
        let mut hasher = self.hasher();
        hasher.update_bytes(bytes).expect("a slice length is a safe integer");
        hasher.digest()
    }

    pub fn hash_str(&self, text: &str) -> PolyHashDigest {
        self.hash_bytes(text.as_bytes())
    }

    pub fn hasher(&self) -> PolyHasher<'_> {
        PolyHasher {
            key: self,
            state: PolyHashDigest::EMPTY,
            buf: Box::new([0; BLOCK_SIZE]),
            buf_len: 0,
        }
    }

    pub fn hasher_from(&self, initial: PolyHashDigest) -> Result<PolyHasher<'_>, PolyHashError> {
        initial.validate()?;
        Ok(PolyHasher {
            key: self,
            state: initial,
            buf: Box::new([0; BLOCK_SIZE]),
            buf_len: 0,
        })
    }

    /// `H(left || right)` from the two digests.
    pub fn combine(&self, left: &PolyHashDigest, right: &PolyHashDigest) -> Result<PolyHashDigest, PolyHashError> {
        left.validate()?;
        right.validate()?;
        if left.byte_length == 0 {
            return Ok(right.clone());
        }
        if right.byte_length == 0 {
            return Ok(left.clone());
        }
        let mut state = left.clone();
        self.combine_into(&mut state, right)?;
        Ok(state)
    }

    /// HMAC-SHA-256 over the 17-byte big-endian hash and the 8-byte big-endian
    /// byte length, as lowercase hex.
    pub fn finalize_hex(&self, digest: &PolyHashDigest) -> Result<String, PolyHashError> {
        digest.validate()?;
        let mut msg = [0u8; DIGEST_HASH_BYTES + 8];
        let hash = digest.hash.to_bytes_be();
        msg[DIGEST_HASH_BYTES - hash.len()..DIGEST_HASH_BYTES].copy_from_slice(&hash);
        msg[DIGEST_HASH_BYTES..].copy_from_slice(&digest.byte_length.to_be_bytes());
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.finalize_key).expect("HMAC takes any key length");
        mac.update(&msg);
        Ok(hex(&mac.finalize().into_bytes()))
    }

    /// Folds `bytes` (1..=BLOCK_SIZE of them) into `state` as one block.
    fn absorb_block(&self, state: &mut PolyHashDigest, bytes: &[u8]) {
        let len = bytes.len();
        debug_assert!((1..=BLOCK_SIZE).contains(&len));
        let base = BLOCK_SIZE + 1 - len;
        let mut v = [0u64; 4];
        for (i, &b) in bytes.iter().enumerate() {
            let limbs = &self.limbs[base + i];
            let b = u64::from(b);
            v[0] += b * limbs[0];
            v[1] += b * limbs[1];
            v[2] += b * limbs[2];
            v[3] += b * limbs[3];
        }
        let block = BigUint::from(v[0])
            + (BigUint::from(v[1]) << 33u32)
            + (BigUint::from(v[2]) << 66u32)
            + (BigUint::from(v[3]) << 98u32);
        state.hash = (&state.hash * &self.r_powers[len] + block) % &*PRIME;
        state.byte_length += len as u64;
    }

    fn combine_into(&self, state: &mut PolyHashDigest, right: &PolyHashDigest) -> Result<(), PolyHashError> {
        add_length(state.byte_length, right.byte_length)?;
        state.byte_length += right.byte_length;
        if state.hash == BigUint::ZERO {
            state.hash = right.hash.clone();
            return Ok(());
        }
        let shift = if right.byte_length as usize <= BLOCK_SIZE {
            self.r_powers[right.byte_length as usize].clone()
        } else {
            let mut shift = BigUint::from(1u8);
            for bit in 0..POW2_BITS {
                if right.byte_length >> bit & 1 == 1 {
                    shift = (shift * &self.pow2_powers[bit]) % &*PRIME;
                }
            }
            shift
        };
        state.hash = (&state.hash * shift + &right.hash) % &*PRIME;
        Ok(())
    }
}

pub struct PolyHasher<'k> {
    key: &'k PolyHashKey,
    state: PolyHashDigest,
    buf: Box<[u8; BLOCK_SIZE]>,
    buf_len: usize,
}

impl PolyHasher<'_> {
    fn logical_length(&self) -> u64 {
        self.state.byte_length + self.buf_len as u64
    }

    pub fn update_bytes(&mut self, mut bytes: &[u8]) -> Result<&mut Self, PolyHashError> {
        if bytes.is_empty() {
            return Ok(self);
        }
        add_length(self.logical_length(), bytes.len() as u64)?;
        if self.buf_len > 0 {
            let needed = BLOCK_SIZE - self.buf_len;
            if bytes.len() < needed {
                self.buf[self.buf_len..self.buf_len + bytes.len()].copy_from_slice(bytes);
                self.buf_len += bytes.len();
                return Ok(self);
            }
            self.buf[self.buf_len..].copy_from_slice(&bytes[..needed]);
            self.key.absorb_block(&mut self.state, &self.buf[..]);
            self.buf_len = 0;
            bytes = &bytes[needed..];
        }
        let (blocks, rest) = bytes.as_chunks::<BLOCK_SIZE>();
        for block in blocks {
            self.key.absorb_block(&mut self.state, block);
        }
        self.buf[..rest.len()].copy_from_slice(rest);
        self.buf_len = rest.len();
        Ok(self)
    }

    /// UTF-8 of `text`, identical to WHATWG `TextEncoder` for every Rust string.
    pub fn update_str(&mut self, text: &str) -> Result<&mut Self, PolyHashError> {
        self.update_bytes(text.as_bytes())
    }

    /// Appends a digest produced under the same key.
    pub fn update_digest(&mut self, digest: &PolyHashDigest) -> Result<&mut Self, PolyHashError> {
        digest.validate()?;
        if digest.byte_length == 0 {
            return Ok(self);
        }
        add_length(self.logical_length(), digest.byte_length)?;
        self.flush();
        self.key.combine_into(&mut self.state, digest)?;
        Ok(self)
    }

    pub fn digest(&mut self) -> PolyHashDigest {
        self.flush();
        self.state.clone()
    }

    fn flush(&mut self) {
        if self.buf_len > 0 {
            let len = self.buf_len;
            self.key.absorb_block(&mut self.state, &self.buf[..len]);
            self.buf_len = 0;
        }
    }
}

impl Drop for PolyHasher<'_> {
    /// The buffer may hold plaintext; wipe it like the TS scratch buffers.
    fn drop(&mut self) {
        self.buf.fill(0);
    }
}

fn add_length(current: u64, delta: u64) -> Result<(), PolyHashError> {
    if delta > MAX_BYTE_LENGTH - current.min(MAX_BYTE_LENGTH) {
        return Err(PolyHashError::ByteLengthOverflow);
    }
    Ok(())
}

fn low_u64(value: &BigUint) -> u64 {
    value.iter_u64_digits().next().unwrap_or(0)
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 15)] as char);
    }
    out
}
