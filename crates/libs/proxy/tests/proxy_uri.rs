//! `parse_proxy_uri` against vectors recorded from the TS `parseProxyUri`
//! (scripts/golden/proxy-uri.mts).

use floway_proxy::{Base64Error, base64_decode, base64url_decode, parse_proxy_uri};
use serde_json::Value;

fn vectors() -> Value {
    serde_json::from_str(include_str!("proxy-uri.generated.json")).unwrap()
}

#[test]
fn matches_parse_proxy_uri() {
    let cases = vectors()["uris"].as_array().unwrap().clone();
    assert!(cases.len() > 50);
    for case in &cases {
        let uri = case["uri"].as_str().unwrap();
        match (parse_proxy_uri(uri), case.get("error")) {
            (Ok(config), None) => assert_eq!(serde_json::to_value(&config).unwrap(), case["config"], "{uri:?}"),
            (Err(error), Some(expected)) => {
                assert_eq!(expected["name"], "ProxyUriError", "{uri:?}");
                assert_eq!(error.to_string(), expected["message"].as_str().unwrap(), "{uri:?}");
            }
            (Ok(config), Some(expected)) => panic!("{uri:?}: expected {expected}, got {config:?}"),
            (Err(error), None) => panic!("{uri:?}: unexpected error {error}"),
        }
    }
}

fn check_decoder(section: &str, decode: fn(&str) -> Result<Vec<u8>, Base64Error>) {
    for case in vectors()[section].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        match (decode(input), case.get("error")) {
            (Ok(bytes), None) => {
                let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
                assert_eq!(hex, case["hex"].as_str().unwrap(), "{section} {input:?}");
            }
            (Err(error), Some(expected)) => {
                assert_eq!(error.to_string(), expected.as_str().unwrap(), "{section} {input:?}")
            }
            (result, expected) => panic!("{section} {input:?}: got {result:?}, expected {expected:?}"),
        }
    }
}

#[test]
fn matches_base64_decode_bytes() {
    check_decoder("base64", base64_decode);
    check_decoder("base64url", base64url_decode);
}
