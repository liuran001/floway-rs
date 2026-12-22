//! The upstream validators against `scripts/golden/upstream-shared.mts`.
//! Results compare as text so key order counts.

use floway_upstream_shared::ValidationError;
use floway_upstream_shared::disabled_public_models::{
    normalize_disabled_public_model_ids_json, parse_disabled_public_model_ids_wire,
};
use floway_upstream_shared::hue::normalize_upstream_hue;
use floway_upstream_shared::metrics::normalize_upstream_metric_identity;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::model_prefix::normalize_model_prefix;
use floway_upstream_shared::options::{
    UPSTREAM_OPTION_SPECS, UpstreamOptionSpec, normalize_option_overrides, parse_option_overrides_wire,
};
use floway_upstream_shared::proxy_fallback_list::{
    ProxyFallbackEntry, is_direct_fallback_id, normalize_proxy_fallback_list,
};
use floway_upstream_shared::record::assert_upstream_kind;
use serde::Serialize;
use serde_json::{Value, json};

fn vectors() -> Value {
    floway_json::parse_as_js(include_str!("upstream-shared.generated.json")).unwrap()
}

fn cases(section: &str) -> Vec<Value> {
    let cases = vectors()[section].as_array().unwrap().clone();
    assert!(!cases.is_empty(), "{section}");
    cases
}

fn outcome<T: Serialize>(result: Result<T, ValidationError>) -> Value {
    match result {
        Ok(value) => json!({ "ok": value }),
        Err(error) => json!({ "error": error.to_string() }),
    }
}

fn check(section: &str, f: impl Fn(&Value) -> Value) {
    for case in cases(section) {
        let mut expected = case.clone();
        let input = expected.as_object_mut().unwrap().shift_remove("input").unwrap();
        assert_eq!(f(&input).to_string(), expected.to_string(), "{section} {input}");
    }
}

#[test]
fn hues() {
    check("hue", |input| outcome(normalize_upstream_hue(input)));
}

#[test]
fn kinds() {
    check("kind", |input| {
        let kind = input.as_str().unwrap();
        outcome(assert_upstream_kind(kind).map(|()| kind))
    });
}

#[test]
fn disabled_public_model_ids() {
    check("disabled", |input| {
        outcome(normalize_disabled_public_model_ids_json(input.as_array().unwrap()))
    });
    check("disabledWire", |input| {
        outcome(parse_disabled_public_model_ids_wire(Some(input)))
    });
    assert_eq!(parse_disabled_public_model_ids_wire(None), Ok(vec![]));
}

#[test]
fn proxy_fallback_lists() {
    check("proxyFallback", |input| {
        let entries: Vec<ProxyFallbackEntry> = serde_json::from_value(input.clone()).unwrap();
        outcome(Ok(normalize_proxy_fallback_list(&entries)))
    });
    for case in cases("directFallback") {
        assert_eq!(is_direct_fallback_id(case[0].as_str().unwrap()), case[1], "{case}");
    }
}

#[test]
fn model_prefixes() {
    check("modelPrefix", |input| outcome(normalize_model_prefix(input)));
}

#[test]
fn public_model_ids() {
    for case in cases("publicModelId") {
        let mut row = case[0].clone();
        row["kind"] = json!("generation");
        let row: UpstreamModelConfig = serde_json::from_value(row).unwrap();
        assert_eq!(row.public_model_id(), case[1], "{case}");
    }
}

#[test]
fn metric_identities() {
    check("metricIdentity", |input| {
        outcome(normalize_upstream_metric_identity(
            input["name"].as_str().unwrap(),
            &input["labels"],
        ))
    });
    // JSON.parse reads 1e999 as Infinity.
    let overflow = serde_json::from_str(r#"{"a":1e999}"#).unwrap();
    assert_eq!(
        normalize_upstream_metric_identity("m", &overflow)
            .unwrap_err()
            .to_string(),
        "Upstream metric number labels must be finite"
    );
}

#[test]
fn option_catalog() {
    let actual: Vec<Value> = UPSTREAM_OPTION_SPECS
        .iter()
        .map(|(id, spec)| {
            let spec = match spec {
                UpstreamOptionSpec::Boolean => json!({ "kind": "boolean" }),
                UpstreamOptionSpec::Enum(values) => json!({ "kind": "enum", "values": values }),
                UpstreamOptionSpec::PresetOrString { presets, min_length } => {
                    json!({ "kind": "presetOrString", "presets": presets, "minLength": min_length })
                }
            };
            json!([id, spec])
        })
        .collect();
    assert_eq!(Value::Array(actual).to_string(), vectors()["optionSpecs"].to_string());
}

#[test]
fn option_overrides() {
    for case in cases("options") {
        let input = &case["input"];
        assert_eq!(
            outcome(normalize_option_overrides(input)).to_string(),
            case["stored"].to_string(),
            "{input}"
        );
        assert_eq!(
            outcome(parse_option_overrides_wire(input)).to_string(),
            case["wire"].to_string(),
            "{input}"
        );
    }
}
