//! Client settings against `scripts/golden/client-settings.mts`. Values
//! compare as text so key order counts.

use floway_gateway_contracts::client_settings::{
    ClientSettingsLayers, ClientSettingsOverrides, match_codex_auto_approval_model, parse_client_settings_overrides,
    resolve_client_settings, serialize_client_settings_overrides,
};
use serde_json::{Value, json};

const VECTORS: &str = include_str!("client-settings.generated.json");

fn vectors() -> Value {
    serde_json::from_str(VECTORS).unwrap()
}

fn normalized(mut value: Value) -> Value {
    floway_json::normalize_as_js_numbers(&mut value);
    value
}

#[test]
fn parses_like_typescript() {
    for case in vectors()["parse"].as_array().unwrap() {
        let actual = match parse_client_settings_overrides(&case["input"]) {
            Ok(parsed) => json!({ "ok": parsed }),
            Err(error) => json!({ "error": error.0 }),
        };
        assert_eq!(
            normalized(actual),
            normalized(case["result"].clone()),
            "input {}",
            case["input"]
        );
    }
}

#[test]
fn serializes_like_typescript() {
    for case in vectors()["serialize"].as_array().unwrap() {
        let input: ClientSettingsOverrides = serde_json::from_value(case["input"].clone()).unwrap();
        let actual = serialize_client_settings_overrides(&input);
        assert_eq!(
            actual.as_deref(),
            case["serialized"].as_str(),
            "input {}",
            case["input"]
        );
    }
}

#[test]
fn resolves_like_typescript() {
    for case in vectors()["resolve"].as_array().unwrap() {
        let layers: ClientSettingsLayers = serde_json::from_value(case["layers"].clone()).unwrap();
        let actual = serde_json::to_value(resolve_client_settings(&layers)).unwrap();
        assert_eq!(
            normalized(actual),
            normalized(case["resolved"].clone()),
            "layers {}",
            case["layers"]
        );
    }
}

#[test]
fn matches_auto_approval_models_like_typescript() {
    for case in vectors()["match"].as_array().unwrap() {
        let slugs: Vec<String> = serde_json::from_value(case["slugs"].clone()).unwrap();
        let patterns: Vec<String> = serde_json::from_value(case["patterns"].clone()).unwrap();
        let actual = serde_json::to_value(match_codex_auto_approval_model(&slugs, &patterns)).unwrap();
        assert_eq!(actual.to_string(), case["result"].to_string(), "{slugs:?} {patterns:?}");
    }
}
