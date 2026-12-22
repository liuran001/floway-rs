//! Passkeys. Port of what Floway uses of `@simplewebauthn/server` 14.2.1:
//! `verifyRegistrationResponse` and `verifyAuthenticationResponse` with one
//! origin and one RP ID, neither requiring that the user be verified.
//!
//! <https://github.com/MasterKale/SimpleWebAuthn/tree/master/packages/server>
//!
//! The statement of an attestation is not looked into: Floway asks for none
//! and keeps nothing of one, and who would forge a statement could as well send
//! none.

pub mod cbor;
mod signature;

use cbor::{Cbor, decode_first, encode};
use floway_json::string::code_units;
use floway_json::{encode_base64url, encode_hex};
use floway_platform::sha256_hex;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use url::Url;

/// Why a response was refused, as its sender is told.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct Error(pub String);

impl Error {
    fn new(message: &str) -> Self {
        Self(message.to_owned())
    }
}

/// The algorithms that are offered to authenticators, the preferred one first:
/// ML-DSA-44, ES384, EdDSA, ES256 and RS256.
///
/// <https://www.iana.org/assignments/cose/cose.xhtml#algorithms>
pub const SUPPORTED_ALGORITHMS: [i32; 5] = [-48, -35, -8, -7, -257];

/// <https://www.iana.org/assignments/webauthn/webauthn.xhtml#webauthn-attestation-statement-format-ids>
const ATTESTATION_FORMATS: [&str; 6] = ["fido-u2f", "packed", "android-safetynet", "android-key", "tpm", "apple"];

/// COSE key parameters.
///
/// <https://www.iana.org/assignments/cose/cose.xhtml#key-common-parameters>
mod key {
    pub const KTY: i32 = 1;
    pub const ALG: i32 = 3;
}

/// What a response has to be made for.
#[derive(Debug, Clone, Copy)]
pub struct Expected<'e> {
    pub challenge: &'e str,
    pub origin: &'e str,
    pub rp_id: &'e str,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Registration {
    pub credential_id: String,
    pub public_key: Vec<u8>,
    pub counter: u32,
    /// As the client gave them.
    pub transports: Option<Value>,
    pub aaguid: String,
}

/// A passkey as it was registered.
#[derive(Debug, Clone, Copy)]
pub struct Credential<'c> {
    pub public_key: &'c [u8],
    pub counter: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Authentication {
    /// Whether the signature is the credential's.
    pub verified: bool,
    pub new_counter: u32,
    pub user_verified: bool,
}

/// `value` in a template literal.
fn text_of(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => {
            let text = |item: &Value| {
                if item.is_null() {
                    String::new()
                } else {
                    text_of(Some(item))
                }
            };
            items.iter().map(text).collect::<Vec<_>>().join(",")
        }
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(other) => other.to_string(),
    }
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => floway_json::number::token_value(number) != 0.0,
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `isoBase64URL.toBuffer`: takes any text, reads what is not in the alphabet
/// as zeros and drops what does not fill a byte.
fn to_buffer(text: &str) -> Vec<u8> {
    let value = |unit: Option<&u16>| match unit.and_then(|unit| u8::try_from(*unit).ok()) {
        Some(byte @ b'A'..=b'Z') => byte - b'A',
        Some(byte @ b'a'..=b'z') => byte - b'a' + 26,
        Some(byte @ b'0'..=b'9') => byte - b'0' + 52,
        Some(b'-') => 62,
        Some(b'_') => 63,
        _ => 0,
    };
    let units: Vec<u16> = code_units(text).collect();
    let padding = units
        .iter()
        .rev()
        .take(2)
        .take_while(|unit| **unit == u16::from(b'='))
        .count();
    let length = (units.len() * 3).saturating_sub(padding * 4) / 4;
    let mut bytes = Vec::with_capacity(units.len() / 4 * 3 + 3);
    for quad in units.chunks(4) {
        let [a, b, c, d] = [0, 1, 2, 3].map(|at| value(quad.get(at)));
        bytes.extend([a << 2 | b >> 4, b << 4 | c >> 2, c << 6 | d]);
    }
    bytes.truncate(length);
    bytes
}

fn is_base64url(value: Option<&Value>) -> bool {
    let Some(text) = value.and_then(Value::as_str) else {
        return false;
    };
    let is_part = |byte: u8| byte.is_ascii_alphanumeric() || b"-_=".contains(&byte);
    text.bytes().all(is_part)
}

/// The response of an authenticator without its envelope.
fn response_of(response: &Value) -> Result<&Value, Error> {
    let id = response.get("id").filter(|id| is_truthy(id));
    let id = id.ok_or_else(|| Error::new("Missing credential ID"))?;
    if response.get("rawId") != Some(id) {
        return Err(Error::new("Credential ID was not base64url-encoded"));
    }
    let kind = response.get("type");
    if kind.and_then(Value::as_str) != Some("public-key") {
        let kind = text_of(kind);
        return Err(Error(format!(
            "Unexpected credential type {kind}, expected \"public-key\""
        )));
    }
    Ok(&response["response"])
}

/// The client data of a response of the `ceremony`, which are checked, and
/// their digest.
fn client_data(
    response: &Value,
    ceremony: &str,
    kind: &str,
    expected: &Expected<'_>,
) -> Result<(Value, [u8; 32]), Error> {
    let encoded = response["clientDataJSON"]
        .as_str()
        .ok_or_else(|| Error::new("Credential response clientDataJSON was not a string"))?;
    let bytes = to_buffer(encoded);
    let text = String::from_utf8_lossy(bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(&bytes));
    let data = floway_json::parse_as_js(&text).map_err(|error| Error(error.to_string()))?;
    if data["type"].as_str() != Some(kind) {
        let kind = text_of(data.get("type"));
        return Err(Error(format!("Unexpected {ceremony} response type: {kind}")));
    }
    if data["challenge"].as_str() != Some(expected.challenge) {
        let challenge = text_of(data.get("challenge"));
        return Err(Error(format!(
            "Unexpected {ceremony} response challenge \"{challenge}\", expected \"{}\"",
            expected.challenge
        )));
    }
    check_top_origin(&data)?;
    check_origin(data.get("origin"), expected.origin)?;
    Ok((data, Sha256::digest(&bytes).into()))
}

/// Refuses a token binding that is no object, or one with another status than
/// `statuses`.
fn check_token_binding(
    data: &Value,
    statuses: [&str; 3],
    no_object: impl FnOnce(String) -> String,
    odd_status: impl FnOnce(String) -> String,
) -> Result<(), Error> {
    let binding = &data["tokenBinding"];
    if !is_truthy(binding) {
        return Ok(());
    }
    if !(binding.is_object() || binding.is_array()) {
        return Err(Error(no_object(text_of(Some(binding)))));
    }
    let status = binding.get("status");
    let is_known = |status: &str| statuses.contains(&status);
    if !status.and_then(Value::as_str).is_some_and(is_known) {
        return Err(Error(odd_status(text_of(status))));
    }
    Ok(())
}

/// `verifyTopOrigin`, no top origin being expected.
fn check_top_origin(data: &Value) -> Result<(), Error> {
    let Some(origin) = data.get("topOrigin").filter(|origin| is_truthy(origin)) else {
        return Ok(());
    };
    let origin = text_of(Some(origin));
    Err(Error(if is_truthy(&data["crossOrigin"]) {
        format!(
            "Detected cross-origin response from top origin of \"{origin}\", but a value for `expectedTopOrigin` was not specified"
        )
    } else {
        format!(
            "Unexpected top origin of \"{origin}\" within a non-cross-origin response. This error should be reported to the browser vendor as a WebAuthn specification violation with a link to https://w3c.github.io/webauthn/#dom-collectedclientdata-toporigin"
        )
    }))
}

/// `matchExpectedOrigin`. An origin that an operator configured has to be
/// spelled as browsers do.
fn check_origin(origin: Option<&Value>, expected: &str) -> Result<(), Error> {
    if expected.starts_with("https://") {
        if expected.ends_with('/') {
            return Err(Error(format!(
                "\"{expected}\" is not a valid expected origin. Remove the trailing \"/\" and try again"
            )));
        }
        let url = Url::parse(expected).map_err(|_| Error::new("Invalid URL"))?;
        let ascii = url.origin().ascii_serialization();
        if ascii != expected {
            return Err(Error(format!(
                "\"{expected}\" is not a valid expected origin. Replace it with its ASCII punycode representation \"{ascii}\" and try again"
            )));
        }
    }
    if origin.and_then(Value::as_str) != Some(expected) {
        let origin = text_of(origin);
        return Err(Error(format!(
            "Unexpected response origin \"{origin}\", expected one of: {expected}"
        )));
    }
    Ok(())
}

/// `matchExpectedRPID`.
fn check_rp_id(hash: &[u8], expected: &str) -> Result<(), Error> {
    let url = Url::parse(&format!("https://{expected}")).map_err(|_| Error::new("Invalid URL"))?;
    let ascii = url.host_str().unwrap_or_default();
    if ascii != expected {
        return Err(Error(format!(
            "\"{expected}\" is not a valid expected RP ID. Replace it with its ASCII punycode representation \"{ascii}\" and try again"
        )));
    }
    if encode_hex(hash) != sha256_hex(expected.as_bytes()) {
        return Err(Error::new("Unexpected RP ID hash"));
    }
    Ok(())
}

/// `parseAuthenticatorData`.
struct AuthenticatorData<'d> {
    rp_id_hash: &'d [u8],
    flags: u8,
    counter: u32,
    attested: Option<Attested>,
}

struct Attested {
    aaguid: [u8; 16],
    credential_id: Vec<u8>,
    public_key: Cbor,
}

/// <https://www.w3.org/TR/webauthn-2/#flags>
mod flag {
    pub const USER_PRESENT: u8 = 1;
    pub const USER_VERIFIED: u8 = 1 << 2;
    pub const BACKUP_ELIGIBLE: u8 = 1 << 3;
    pub const BACKED_UP: u8 = 1 << 4;
    pub const ATTESTED: u8 = 1 << 6;
    pub const EXTENDED: u8 = 1 << 7;
}

impl<'d> AuthenticatorData<'d> {
    fn parse(data: &'d [u8]) -> Result<Self, Error> {
        let length = data.len();
        let Some((head, mut rest)) = data.split_at_checked(37) else {
            return Err(Error(format!(
                "Authenticator data was {length} bytes, expected at least 37 bytes"
            )));
        };
        let flags = head[32];
        let mut attested = None;
        if flags & flag::ATTESTED != 0 {
            let outside = || Error::new("Offset is outside the bounds of the DataView");
            let (aaguid, more) = rest.split_first_chunk::<16>().ok_or_else(outside)?;
            let (id_length, more) = more.split_first_chunk::<2>().ok_or_else(outside)?;
            let (credential_id, more) = more
                .split_at_checked(u16::from_be_bytes(*id_length).into())
                .unwrap_or((more, &[]));
            let public_key = public_key(more)?;
            rest = more.get(encode(&public_key).len()..).unwrap_or_default();
            attested = Some(Attested {
                aaguid: *aaguid,
                credential_id: credential_id.to_vec(),
                public_key,
            });
        }
        if flags & flag::EXTENDED != 0 {
            let extensions = encode(&decode_first(rest)?);
            let read = decode_first(&extensions)
                .map_err(|Error(error)| Error(format!("Error decoding authenticator extensions: {error}")))?;
            if !is_iterable(&read) {
                return Err(Error::new("input is not iterable"));
            }
            rest = rest.get(extensions.len()..).unwrap_or_default();
        }
        if !rest.is_empty() {
            return Err(Error::new("Leftover bytes detected while parsing authenticator data"));
        }
        Ok(Self {
            rp_id_hash: &head[..32],
            flags,
            counter: u32::from_be_bytes([head[33], head[34], head[35], head[36]]),
            attested,
        })
    }

    fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    /// `parseBackupFlags`.
    fn check_backup(&self) -> Result<(), Error> {
        if self.has(flag::BACKED_UP) && !self.has(flag::BACKUP_ELIGIBLE) {
            return Err(Error::new(
                "Single-device credential indicated that it was backed up, which should be impossible.",
            ));
        }
        Ok(())
    }
}

/// Whether JavaScript gets `[key, value]` pairs of it, which takes no more than
/// that each is iterable.
fn is_iterable(extensions: &Cbor) -> bool {
    match extensions {
        Cbor::Map(entries) => entries
            .iter()
            .all(|(_, value)| !matches!(value, Cbor::Map(_)) || is_iterable(value)),
        Cbor::Array(items) => items
            .iter()
            .all(|item| matches!(item, Cbor::Map(_) | Cbor::Array(_) | Cbor::Text(_) | Cbor::Bytes(_))),
        Cbor::Text(_) => true,
        Cbor::Bytes(bytes) => bytes.is_empty(),
        _ => false,
    }
}

fn public_key(bytes: &[u8]) -> Result<Cbor, Error> {
    // Firefox 117 says that the key of an EdDSA credential is a map of three
    // entries, which are four: `{1: "OKP", 3: -8, -1: "Ed25519"}`.
    const MISCOUNTED: &[u8] = b"\xa3\x01\x63OKP\x03\x27\x20\x67Ed25519";
    if bytes.starts_with(MISCOUNTED) {
        let mut bytes = bytes.to_vec();
        bytes[0] = 0xa4;
        return decode_first(&bytes);
    }
    decode_first(bytes)
}

fn aaguid_text(aaguid: [u8; 16]) -> String {
    let hex = encode_hex(&aaguid);
    [&hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]].join("-")
}

/// `verifyRegistrationResponse`.
pub fn verify_registration(response: &Value, expected: &Expected<'_>) -> Result<Registration, Error> {
    let answer = response_of(response)?;
    let (client, _) = client_data(answer, "registration", "webauthn.create", expected)?;
    check_token_binding(
        &client,
        ["present", "supported", "not-supported"],
        |binding| format!("Unexpected value for TokenBinding \"{binding}\""),
        |status| format!("Unexpected tokenBinding.status value of \"{status}\""),
    )?;
    // What is no text is read as an empty one.
    let attestation = answer["attestationObject"].as_str().unwrap_or_default();
    let attestation = decode_first(&to_buffer(attestation))?;
    if !matches!(attestation, Cbor::Map(_)) {
        return Err(Error::new("attestationObject was not a CBOR map"));
    }
    let data = attestation.named("authData").and_then(Cbor::as_bytes);
    let data = data.ok_or_else(|| Error::new("No authenticator data was provided by authenticator"))?;
    let data = AuthenticatorData::parse(data)?;
    if !expected.rp_id.is_empty() {
        check_rp_id(data.rp_id_hash, expected.rp_id)?;
    }
    if !data.has(flag::USER_PRESENT) {
        return Err(Error::new("User presence was required, but user was not present"));
    }
    let attested = data
        .attested
        .as_ref()
        .ok_or_else(|| Error::new("No credential ID was provided by authenticator"))?;
    let algorithm = signature::algorithm_of(&attested.public_key)?;
    if !SUPPORTED_ALGORITHMS.iter().any(|known| f64::from(*known) == algorithm) {
        let supported = SUPPORTED_ALGORITHMS.map(|known| known.to_string()).join(", ");
        return Err(Error(format!(
            "Unexpected public key alg \"{algorithm}\", expected one of \"{supported}\""
        )));
    }
    let statement = attestation.named("attStmt");
    match attestation.named("fmt") {
        Some(Cbor::Text(format)) if format == "none" => {
            if !matches!(statement, Some(Cbor::Map(entries)) if entries.is_empty()) {
                return Err(Error::new("None attestation had unexpected attestation statement"));
            }
        }
        Some(Cbor::Text(format)) if ATTESTATION_FORMATS.contains(&&**format) => {}
        format => {
            let format = match format {
                Some(Cbor::Text(format)) => format.clone(),
                Some(Cbor::Number(format)) => format.to_string(),
                _ => "undefined".into(),
            };
            return Err(Error(format!("Unsupported Attestation Format: {format}")));
        }
    }
    data.check_backup()?;
    Ok(Registration {
        credential_id: encode_base64url(&attested.credential_id),
        public_key: encode(&attested.public_key),
        counter: data.counter,
        transports: answer.get("transports").filter(|value| is_truthy(value)).cloned(),
        aaguid: aaguid_text(attested.aaguid),
    })
}

/// `verifyAuthenticationResponse`.
pub fn verify_authentication(
    response: &Value,
    expected: &Expected<'_>,
    credential: Credential<'_>,
) -> Result<Authentication, Error> {
    let answer = response_of(response)?;
    let (client, digest) = client_data(answer, "authentication", "webauthn.get", expected)?;
    for field in ["authenticatorData", "signature"] {
        if !is_base64url(answer.get(field)) {
            return Err(Error(format!("Credential response {field} was not a base64url string")));
        }
    }
    let user = &answer["userHandle"];
    if is_truthy(user) && !user.is_string() {
        return Err(Error::new("Credential response userHandle was not a string"));
    }
    check_token_binding(
        &client,
        ["present", "supported", "notSupported"],
        |_| "ClientDataJSON tokenBinding was not an object".into(),
        |status| format!("Unexpected tokenBinding status {status}"),
    )?;
    let bytes = |field: &str| to_buffer(answer[field].as_str().unwrap_or_default());
    let mut signed = bytes("authenticatorData");
    let data = AuthenticatorData::parse(&signed)?;
    check_rp_id(data.rp_id_hash, expected.rp_id)?;
    if !data.has(flag::USER_PRESENT) {
        return Err(Error::new("User not present during authentication"));
    }
    let counter = i64::from(data.counter);
    if credential.counter < 0 {
        return Err(Error(format!(
            "credential.counter was not a number greater than or equal to 0 (value: {})",
            credential.counter
        )));
    }
    // It has not gone up since: another authenticator has the same key.
    if (counter > 0 || credential.counter > 0) && counter <= credential.counter {
        return Err(Error(format!(
            "Response counter value {counter} was lower than expected {}",
            credential.counter
        )));
    }
    let public_key = decode_first(credential.public_key)?;
    signature::algorithm_of(&public_key)?;
    data.check_backup()?;
    let (new_counter, user_verified) = (data.counter, data.has(flag::USER_VERIFIED));
    signed.extend(digest);
    Ok(Authentication {
        verified: signature::verify(&public_key, &bytes("signature"), &signed)?,
        new_counter,
        user_verified,
    })
}
