//! Model rows, modalities and options against
//! `scripts/golden/upstream-models.mts`.

use floway_upstream_shared::endpoints::ModelEndpoints;
use floway_upstream_shared::model::*;
use floway_upstream_shared::model_config::{UpstreamModelConfig, models_field};
use floway_upstream_shared::options::{UpstreamOptionOverrides, UpstreamOptionValues};
use floway_upstream_shared::url::{join_base_and_path, validate_upstream_path};
use serde_json::{Value, json};

fn vectors() -> Value {
    floway_json::parse_as_js(include_str!("upstream-models.generated.json")).unwrap()
}

fn list(value: &Value) -> &[Value] {
    value.as_array().unwrap()
}

/// `base` with the part at `path` replaced, or gone.
fn replaced(base: &Value, path: &[Value], value: &Value) -> Value {
    let mut row = base.clone();
    let Some((last, parents)) = path.split_last() else {
        return row;
    };
    let mut at = &mut row;
    for key in parents {
        at = match key.as_str() {
            Some(key) => &mut at[key],
            None => &mut at[key.as_u64().unwrap() as usize],
        };
    }
    match (last.as_str(), value.as_str()) {
        (Some(key), Some("@deleted")) => {
            at.as_object_mut().unwrap().shift_remove(key);
        }
        (Some(key), _) => at[key] = value.clone(),
        (None, _) => at[last.as_u64().unwrap() as usize] = value.clone(),
    }
    row
}

#[test]
fn reads_and_refuses_model_rows() {
    let vectors = vectors();
    for row in list(&vectors["rows"]) {
        let base = &vectors["bases"][row[0].as_u64().unwrap() as usize];
        let model = replaced(base, list(&row[1]), &row[2]);
        let result = match models_field(Some(&json!([model])), "Custom") {
            Ok(models) => {
                let stored = serde_json::to_value(&models).unwrap();
                let read: Vec<UpstreamModelConfig> = serde_json::from_value(stored.clone()).unwrap();
                assert_eq!(read, models);
                json!({ "ok": stored })
            }
            Err(error) => json!({ "error": error.to_string() }),
        };
        assert_eq!(result, row[3], "{} = {}", row[1], row[2]);
    }
    let error = models_field(None, "Custom").unwrap_err();
    assert_eq!(
        error.to_string(),
        "Malformed Custom upstream config: models must be an array"
    );
}

#[test]
fn fits_modalities_to_endpoints() {
    for case in list(&vectors()["reconciled"]) {
        let endpoints: ModelEndpoints = serde_json::from_value(case["endpoints"].clone()).unwrap();
        let generation: GenerationModelInfo = serde_json::from_value(case["generation"].clone()).unwrap();
        assert_eq!(serde_json::to_value(endpoints).unwrap(), case["endpoints"]);
        assert_eq!(endpoints.kind().as_str(), case["kind"]);
        let output = generation
            .modalities
            .as_ref()
            .map_or(&[][..], |modalities| &modalities.output);
        let violation = match validate_output_modalities(endpoints, output) {
            Ok(()) => Value::Null,
            Err(OutputModalityViolation::MissingImageOutput) => json!("missing-image-output"),
            Err(OutputModalityViolation::UnexpectedTextOutput) => json!("unexpected-text-output"),
        };
        assert_eq!(violation, case["violation"], "{case}");
        let output = effective_output_modalities(endpoints.kind(), endpoints, Some(&generation));
        assert_eq!(serde_json::to_value(&output).unwrap(), case["output"], "{case}");
        let chats = output.contains(&Modality::Text) && endpoints.has_chat();
        assert_eq!(chats, case["chats"], "{case}");
        let reconciled = reconcile_generation(Some(generation), endpoints);
        assert_eq!(serde_json::to_value(reconciled).unwrap(), case["reconciled"], "{case}");
    }
    assert_eq!(reconcile_generation(None, ModelEndpoints::NONE), None);
}

#[test]
fn lays_options_over_each_other() {
    for case in list(&vectors()["options"]) {
        let defaults: UpstreamOptionValues = serde_json::from_value(case["defaults"].clone()).unwrap();
        let layers: Vec<UpstreamOptionOverrides> = serde_json::from_value(case["layers"].clone()).unwrap();
        let layers = std::iter::once(None).chain(layers.iter().map(Some));
        let resolved = defaults.resolve(layers).unwrap();
        assert_eq!(serde_json::to_string(&resolved).unwrap(), case["resolved"].to_string());
    }
    let unknown = serde_json::from_value::<UpstreamOptionOverrides>(json!({ "gone": 1 })).unwrap();
    assert_eq!(
        UpstreamOptionValues::default().resolve([Some(&unknown)]),
        Ok(UpstreamOptionValues::default())
    );
    assert!(serde_json::from_value::<UpstreamOptionOverrides>(json!({ "instructionRole": "x" })).is_err());
}

#[test]
fn checks_and_joins_paths() {
    let vectors = vectors();
    for case in list(&vectors["paths"]) {
        let result = match validate_upstream_path(&case[0], "path") {
            Ok(path) => json!({ "ok": true, "value": path }),
            Err(error) => json!({ "ok": false, "error": error.to_string() }),
        };
        assert_eq!(result, case[1], "{}", case[0]);
    }
    for case in list(&vectors["joined"]) {
        assert_eq!(join_base_and_path(case[0].as_str().unwrap(), "/v1"), case[1]);
    }
}
