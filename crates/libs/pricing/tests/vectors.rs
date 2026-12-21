//! Golden vectors from the TypeScript implementation (`scripts/golden/pricing.mts`).

use floway_pricing::*;
use serde_json::{Value, json};

fn golden() -> Value {
    serde_json::from_str(include_str!("vectors.generated.json")).unwrap()
}

/// `{ ok }` or `{ error: "<Name>: <message>" }`, as the generator records it.
/// SyntaxError messages come from V8's JSON parser, so only the class is compared.
fn assert_outcome(actual: Result<Value, PricingError>, expected: &Value, what: &str) {
    match (actual, expected.get("ok")) {
        (Ok(value), Some(ok)) => assert_eq!(&value, ok, "{what}"),
        (Err(error), None) => {
            let expected = expected["error"].as_str().unwrap();
            if error.name == "SyntaxError" {
                assert!(
                    expected.starts_with("SyntaxError: "),
                    "{what}: expected {expected}, got SyntaxError"
                );
            } else {
                assert_eq!(format!("{}: {}", error.name, error.message), expected, "{what}");
            }
        }
        (actual, _) => panic!("{what}: expected {expected}, got {actual:?}"),
    }
}

/// `String(number)`.
fn js_string(n: f64) -> String {
    floway_json::js_number_string(n).unwrap_or_else(|| {
        if n.is_nan() {
            "NaN".into()
        } else if n > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    })
}

#[test]
fn decimals_match_big_js() {
    let golden = golden();
    for d in golden["decimals"].as_array().unwrap() {
        let value = d["value"].as_str().unwrap();
        assert_outcome(
            parse_decimal_string(value, "decimal").map(Value::from),
            &d["parse"],
            &format!("parse {value:?}"),
        );
        assert_outcome(
            parse_non_negative_decimal_string(value, "decimal").map(Value::from),
            &d["nonNegative"],
            &format!("nonNegative {value:?}"),
        );
        assert_outcome(
            decimal_string_is_zero(value).map(Value::from),
            &d["isZero"],
            &format!("isZero {value:?}"),
        );
        assert_outcome(
            decimal_string_to_number(value).map(|n| Value::from(js_string(n))),
            &d["toNumber"],
            &format!("toNumber {value:?}"),
        );
    }
    for a in golden["arithmetic"].as_array().unwrap() {
        let (x, y) = (a["a"].as_str().unwrap(), a["b"].as_str().unwrap());
        assert_outcome(
            add_decimal_strings(x, y).map(Value::from),
            &a["add"],
            &format!("{x} + {y}"),
        );
        assert_outcome(
            multiply_decimal_strings(x, y).map(Value::from),
            &a["multiply"],
            &format!("{x} * {y}"),
        );
        assert_outcome(
            divide_decimal_string(x, y).map(Value::from),
            &a["divide"],
            &format!("{x} / {y}"),
        );
    }
}

#[test]
fn selectors_and_tiers_match() {
    let golden = golden();
    let metrics: Vec<&str> = BillingMetric::ALL.iter().map(|m| m.as_str()).collect();
    assert_eq!(json!(metrics), golden["metrics"]);
    for t in golden["tiers"].as_array().unwrap() {
        assert_eq!(
            billable_service_tier(t["tier"].as_str())
                .map(Value::from)
                .unwrap_or(Value::Null),
            t["billable"],
            "tier {}",
            t["tier"]
        );
    }
    for s in golden["selectors"].as_array().unwrap() {
        let selector = s["selector"].clone();
        let input = (!selector.is_null()).then_some(&selector);
        assert_outcome(
            canonical_selector_key(input).map(Value::from),
            &s["key"],
            &format!("key of {selector}"),
        );
    }
    for k in golden["selectorKeys"].as_array().unwrap() {
        let key = k["key"].as_str().unwrap();
        assert_outcome(
            parse_selector_key(key).map(|s| s.to_json()),
            &k["parsed"],
            &format!("parse key {key}"),
        );
    }
}

fn catalog_of(value: &Value) -> ModelPricing {
    ModelPricing {
        entries: value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| PricingEntry {
                selector: e.get("selector").cloned(),
                rates: e["rates"].as_object().unwrap().clone(),
            })
            .collect(),
    }
}

fn issue_json(issue: &ModelPricingIssue) -> Value {
    let names = |m: &[BillingMetric]| json!(m.iter().map(|m| m.as_str()).collect::<Vec<_>>());
    let mut out = match issue {
        ModelPricingIssue::EmptyCatalog { .. } => json!({}),
        ModelPricingIssue::EmptyRates { entry_index, .. } | ModelPricingIssue::InvalidSelector { entry_index, .. } => {
            json!({ "entryIndex": entry_index })
        }
        ModelPricingIssue::InvalidRate {
            entry_index, metric, ..
        } => json!({ "entryIndex": entry_index, "metric": metric.as_str() }),
        ModelPricingIssue::BaseCount { entry_indexes, .. } => json!({ "entryIndexes": entry_indexes }),
        ModelPricingIssue::RateMetrics {
            entry_index,
            base_index,
            missing,
            added,
            ..
        } => json!({
            "entryIndex": entry_index, "baseIndex": base_index, "missingMetrics": names(missing), "addedMetrics": names(added),
        }),
        ModelPricingIssue::DuplicateSelector {
            selector,
            selector_key,
            entry_indexes,
            ..
        } => json!({
            "selector": selector.to_json(), "selectorKey": selector_key, "entryIndexes": entry_indexes,
        }),
        ModelPricingIssue::ThresholdOperatorConflict {
            axis_id,
            value,
            entry_indexes,
            ..
        } => {
            json!({ "axisId": axis_id, "value": value, "entryIndexes": entry_indexes })
        }
    };
    out["code"] = json!(issue.code());
    out["message"] = json!(issue.message());
    out
}

fn priced_json(priced: &PricedRequest) -> Value {
    json!({ "selector": priced.selector.to_json(), "rates": priced.rates.clone().map(Value::Object).unwrap_or(Value::Null) })
}

fn context_of(value: &Value) -> PricingContext<'_> {
    PricingContext {
        service_tier: value["serviceTier"].as_str(),
        input_tokens: value["inputTokens"].as_u64(),
    }
}

/// Compares objects ignoring key order (the generator spreads `code` last).
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(v, w)| same(v, w)),
        _ => a == b,
    }
}

#[test]
fn catalogs_validate_and_price_like_typescript() {
    let golden = golden();
    for c in golden["catalogs"].as_array().unwrap() {
        let name = c["name"].as_str().unwrap();
        let catalog = catalog_of(&c["catalog"]);
        let issues: Vec<Value> = catalog.issues().iter().map(issue_json).collect();
        assert!(
            same(&json!(issues), &c["issues"]),
            "{name} issues:\n rust {}\n ts   {}",
            json!(issues),
            c["issues"]
        );
        if !issues.is_empty() {
            assert!(catalog.compile().is_err(), "{name} must not compile");
            continue;
        }
        let compiled = catalog.compile().unwrap();
        for p in c["priced"].as_array().unwrap() {
            let priced = price_request(Some(&compiled), &context_of(&p["context"])).unwrap();
            assert!(
                same(&priced_json(&priced), &p["priced"]),
                "{name} at {}: {} vs {}",
                p["context"],
                priced_json(&priced),
                p["priced"]
            );
        }
    }
    for p in golden["nullPricing"].as_array().unwrap() {
        let priced = price_request(None, &context_of(&p["context"])).unwrap();
        assert!(
            same(&priced_json(&priced), &p["priced"]),
            "null pricing at {}",
            p["context"]
        );
    }
    let per_million = per_million_token_rates(&[
        (BillingMetric::InputTokens, "2.5"),
        (BillingMetric::OutputTokens, "10"),
        (BillingMetric::InputCacheReadTokens, "0.3"),
        (BillingMetric::InputAudioSeconds, "0.1"),
    ])
    .unwrap();
    assert_eq!(Value::Object(per_million), golden["perMillion"]);
}
