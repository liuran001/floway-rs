//! `isoCrypto.verify`: signatures of the keys that authenticators make, which
//! are written as COSE keys.

use aws_lc_rs::signature::{
    self, ECDSA_P256_SHA256_ASN1, ECDSA_P256_SHA384_ASN1, ECDSA_P384_SHA256_ASN1, ECDSA_P384_SHA384_ASN1,
    ECDSA_P521_SHA256_ASN1, ECDSA_P521_SHA384_ASN1, ECDSA_P521_SHA512_ASN1, ED25519, ML_DSA_44, RsaPublicKeyComponents,
    UnparsedPublicKey, VerificationAlgorithm,
};

use crate::Error;
use crate::cbor::Cbor;
use crate::key::{ALG, KTY};

/// The curve, the modulus or the whole key; the first coordinate or the
/// exponent; the second coordinate.
const FIRST: i32 = -1;
const SECOND: i32 = -2;
const THIRD: i32 = -3;

pub fn algorithm_of(public_key: &Cbor) -> Result<f64, Error> {
    let algorithm = public_key.at(ALG).and_then(Cbor::as_number);
    algorithm.ok_or_else(|| Error::new("Credential public key was missing numeric alg"))
}

/// A DER sequence of less than 256 bytes without what follows it, which
/// `unwrapEC2Signature` does not mind.
fn without_trailer(signature: &[u8]) -> &[u8] {
    let end = match signature {
        [0x30, 0x81, length, ..] => 3 + usize::from(*length),
        [0x30, length, ..] => 2 + usize::from(*length),
        _ => signature.len(),
    };
    signature.get(..end).unwrap_or(signature)
}

/// Whether `signature` of `data` was made with the key.
pub fn verify(public_key: &Cbor, signature: &[u8], data: &[u8]) -> Result<bool, Error> {
    let number = |parameter| public_key.at(parameter).and_then(Cbor::as_number);
    let bytes = |parameter, name: &str| {
        let bytes = public_key.at(parameter).and_then(Cbor::as_bytes);
        bytes.ok_or_else(|| Error(format!("Public key was missing {name}")))
    };
    let algorithm = algorithm_of(public_key)?;
    let is_signed = |by: &'static dyn VerificationAlgorithm, key: &[u8]| {
        UnparsedPublicKey::new(by, key).verify(data, signature).is_ok()
    };
    // https://www.iana.org/assignments/cose/cose.xhtml#key-type
    match number(KTY) {
        Some(2.0) => {
            // https://www.iana.org/assignments/cose/cose.xhtml#elliptic-curves
            let curve = number(FIRST);
            let by: &'static dyn VerificationAlgorithm = match (curve, algorithm) {
                (Some(1.0), -7.0) => &ECDSA_P256_SHA256_ASN1,
                (Some(1.0), -35.0) => &ECDSA_P256_SHA384_ASN1,
                (Some(2.0), -7.0) => &ECDSA_P384_SHA256_ASN1,
                (Some(2.0), -35.0) => &ECDSA_P384_SHA384_ASN1,
                (Some(3.0), -7.0) => &ECDSA_P521_SHA256_ASN1,
                (Some(3.0), -35.0) => &ECDSA_P521_SHA384_ASN1,
                (Some(3.0), -36.0) => &ECDSA_P521_SHA512_ASN1,
                _ => {
                    let curve = curve.unwrap_or_default();
                    return Err(Error(format!("Unexpected COSE crv value of {curve} (EC2)")));
                }
            };
            let point = [&[4], bytes(SECOND, "x (EC2)")?, bytes(THIRD, "y (EC2)")?].concat();
            let signature = without_trailer(signature);
            Ok(UnparsedPublicKey::new(by, point).verify(data, signature).is_ok())
        }
        Some(3.0) if algorithm == -257.0 => {
            let unsigned = |bytes: &[u8]| {
                let zeros = bytes.iter().take_while(|byte| **byte == 0).count();
                bytes[zeros..].to_vec()
            };
            let key = RsaPublicKeyComponents {
                n: unsigned(bytes(FIRST, "n (RSA)")?),
                e: unsigned(bytes(SECOND, "e (RSA)")?),
            };
            let by = &signature::RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY;
            Ok(key.verify(by, data, signature).is_ok())
        }
        Some(1.0) => match number(FIRST) {
            Some(6.0) => Ok(is_signed(&ED25519, bytes(SECOND, "x (OKP)")?)),
            Some(curve) => Err(Error(format!("Unexpected COSE crv value of {curve} (OKP)"))),
            None => Err(Error::new("Public key was missing crv (OKP)")),
        },
        Some(7.0) if algorithm == -48.0 => Ok(is_signed(&ML_DSA_44, bytes(FIRST, "pub (AKP)")?)),
        kind => {
            let kind = kind.map_or("undefined".into(), |kind| kind.to_string());
            Err(Error(format!(
                "Signature verification with public key of kty {kind} is not supported by this method"
            )))
        }
    }
}
