//! Golden vectors from the TypeScript implementation on Node.js
//! (`scripts/golden/json.mts`).

use floway_json::*;
use serde_json::Value;

fn golden() -> Value {
    serde_json::from_str(include_str!("vectors.generated.json")).unwrap()
}

fn outcome(result: Result<Option<Vec<u8>>, DecodeError>) -> Value {
    match result {
        Ok(Some(bytes)) => serde_json::json!({ "hex": encode_hex(&bytes) }),
        Ok(None) => serde_json::json!({ "null": true }),
        Err(_) => serde_json::json!({ "error": "SyntaxError" }),
    }
}

/// `1E2` → `1e+2`, `1e-2` unchanged: serde_json's exponent spelling.
fn exponent_normalized(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == 'e' || c == 'E' {
            out.push('e');
            if chars.peek().is_some_and(|n| n.is_ascii_digit()) {
                out.push('+');
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[test]
fn numbers_match_v8() {
    let golden = golden();
    let numbers = golden["numbers"].as_array().unwrap();
    assert!(numbers.len() > 30);
    for n in numbers {
        let token = n["token"].as_str().unwrap();
        let text = format!("[{token}]");
        let parsed = parse_with_raw_numbers(&text).unwrap();
        // Intentional departure (docs/compat-contract.md): serde_json writes the
        // exponent marker as `e` with an explicit sign; the digits stay verbatim.
        let expected = exponent_normalized(n["rawRoundTrip"].as_str().unwrap());
        assert_eq!(
            serde_json::to_string(&parsed).unwrap(),
            expected,
            "raw round trip of {token}"
        );
        let Value::Number(number) = &parsed[0] else {
            panic!("{token} is not a number")
        };
        // A token whose exponent spelling serde_json rewrites is judged on the
        // rewritten spelling (same departure).
        if exponent_normalized(token) == token {
            assert_eq!(
                is_raw_token(number),
                n["isRaw"].as_bool().unwrap(),
                "isRawNumber({token})"
            );
        }
        assert_eq!(
            read_finite(&parsed[0]),
            n["finite"].as_f64(),
            "readFiniteJsonNumber({token})"
        );
        let mut plain = parsed.clone();
        normalize_as_js_numbers(&mut plain);
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            n["plainRoundTrip"].as_str().unwrap(),
            "plain round trip of {token}"
        );
    }
    for c in golden["computed"].as_array().unwrap() {
        let bits = decode_hex(c["bits"].as_str().unwrap()).unwrap();
        let value = f64::from_le_bytes(bits.try_into().unwrap());
        assert_eq!(
            serde_json::to_string(&js_number(value)).unwrap(),
            c["json"].as_str().unwrap(),
            "JSON.stringify({value})"
        );
    }
}

#[test]
fn base64_and_hex_match_tc39_methods() {
    let golden = golden();
    for b in golden["base64"].as_array().unwrap() {
        let input = b["input"].as_str().unwrap();
        assert_eq!(
            outcome(decode_forgiving_base64(input).map(Some)),
            b["forgiving"],
            "forgiving {input:?}"
        );
        assert_eq!(
            outcome(decode_forgiving_base64url(input).map(Some)),
            b["forgivingUrl"],
            "forgiving url {input:?}"
        );
        assert_eq!(
            outcome(Ok(decode_canonical_base64(input))),
            b["canonical"],
            "canonical {input:?}"
        );
        assert_eq!(
            outcome(Ok(decode_canonical_base64url(input))),
            b["canonicalUrl"],
            "canonical url {input:?}"
        );
    }
    for h in golden["hex"].as_array().unwrap() {
        let input = h["input"].as_str().unwrap();
        assert_eq!(outcome(decode_hex(input).map(Some)), h["decoded"], "fromHex {input:?}");
    }
    for e in golden["encode"].as_array().unwrap() {
        let bytes = decode_hex(e["hex"].as_str().unwrap()).unwrap();
        assert_eq!(encode_base64(&bytes), e["base64"].as_str().unwrap());
        assert_eq!(encode_base64url(&bytes), e["base64url"].as_str().unwrap());
        assert_eq!(encode_hex(&bytes), e["encodeHex"].as_str().unwrap());
    }
}
