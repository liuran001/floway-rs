//! Compares verdicts on passkeys with those of `@simplewebauthn/server`
//! (`scripts/golden/webauthn.mts`).

use floway_json::{decode_canonical_base64, encode_base64};
use floway_webauthn::{Credential, Error, Expected, verify_authentication, verify_registration};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Deserialize)]
struct Case {
    kind: String,
    expected: Wanted,
    #[serde(default)]
    response: Value,
    credential: Option<Stored>,
    verdict: Verdict,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Wanted {
    challenge: String,
    origin: String,
    rp_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    public_key: String,
    counter: i64,
}

#[derive(Deserialize)]
struct Verdict {
    ok: Option<Value>,
    /// Absent when the runtime itself failed.
    error: Option<String>,
}

fn judge(case: &Case) -> Result<Value, Error> {
    let expected = Expected {
        challenge: &case.expected.challenge,
        origin: &case.expected.origin,
        rp_id: &case.expected.rp_id,
    };
    if let Some(stored) = &case.credential {
        let public_key = decode_canonical_base64(&stored.public_key).unwrap();
        let credential = Credential {
            public_key: &public_key,
            counter: stored.counter,
        };
        let done = verify_authentication(&case.response, &expected, credential)?;
        return Ok(json!({
            "verified": done.verified, "newCounter": done.new_counter, "userVerified": done.user_verified,
        }));
    }
    let done = verify_registration(&case.response, &expected)?;
    Ok(json!({
        "verified": true, "id": done.credential_id, "publicKey": encode_base64(&done.public_key),
        "counter": done.counter, "transports": done.transports.map(|transports| transports.to_string()),
        "aaguid": done.aaguid,
    }))
}

fn check(vectors: &str) {
    let cases: Vec<Case> = serde_json::from_str(vectors).unwrap();
    let mut differences = 0;
    for (at, case) in cases.iter().enumerate() {
        let judged = judge(case);
        let is_same = match (&judged, &case.verdict) {
            (Ok(done), Verdict { ok: Some(known), .. }) => done == known,
            // A signature that is no signature at all.
            (Ok(done), Verdict { ok: None, .. }) => done["verified"] == false,
            (Err(Error(message)), Verdict { ok: None, error }) => error.as_ref().is_none_or(|known| known == message),
            (Err(_), _) => false,
        };
        if !is_same {
            differences += 1;
            println!(
                "{at} {}: {judged:?}\n  instead of {:?} {:?}",
                case.kind, case.verdict.ok, case.verdict.error
            );
        }
    }
    assert_eq!(differences, 0, "differences of {}", cases.len());
}

#[test]
fn judges_responses_alike() {
    check(include_str!("webauthn.generated.json"));
}

#[test]
fn judges_responses_of_a_given_file_alike() {
    if let Ok(path) = std::env::var("FLOWAY_WEBAUTHN_VECTORS") {
        check(&std::fs::read_to_string(path).unwrap());
    }
}
