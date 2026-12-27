//! Port of Floway's `upstreams/vertex/control-plane`.

use anyhow::Result;
use floway_schema::{Shape, array, object, string};
use floway_upstream_control_plane::schemas::upstream_model;
use floway_upstream_control_plane::{
    ManualModelsValidator, Secrets, Serialized, UpstreamControlPlane, has_secret, picked,
};
use floway_upstream_shared::record::UpstreamRecord;
use floway_upstream_vertex::{
    KIND, VertexUpstreamState, parse_vertex_upstream_config, state_survives_config_change,
    validate_vertex_manual_models, vertex_config,
};
use serde_json::{Map, Value, json};

pub struct VertexControlPlane;

impl UpstreamControlPlane for VertexControlPlane {
    fn kind(&self) -> &'static str {
        KIND
    }

    /// `credentials` is the text of `application_default_credentials.json`. A
    /// blank `projectId` stands for the project named there.
    fn create_fields(&self) -> Shape {
        let config = object(vec![
            ("projectId", string().optional()),
            ("location", string().min_length(1)),
            ("credentials", string().optional()),
        ]);
        let manual_models = array(upstream_model()).refine(
            |models| models.as_array().is_some_and(|models| !models.is_empty()),
            "manual_models must be a non-empty array",
        );
        vec![("config", config), ("manual_models", manual_models)]
    }

    fn normalize_config(&self, record: &UpstreamRecord) -> Result<Value> {
        Ok(vertex_config(record)?.to_config())
    }

    fn state_survives_config_change(&self, previous: &Value, next: &Value) -> Result<bool> {
        let next = parse_vertex_upstream_config(next)?;
        Ok(state_survives_config_change(previous, &next)?)
    }

    fn manual_models_validator(&self) -> Option<ManualModelsValidator> {
        Some(validate_vertex_manual_models)
    }

    fn shared_config(&self, config: &Map<String, Value>) -> Option<Map<String, Value>> {
        Some(picked(config, &["location"]))
    }

    fn serialize(&self, record: &UpstreamRecord, secrets: Secrets) -> Result<Serialized> {
        let config = vertex_config(record)?;
        let state = match &record.state {
            Value::Null => None,
            state => Some(VertexUpstreamState::read(state)?.to_value()),
        };
        if secrets == Secrets::Shown {
            return Ok(Serialized {
                config: config.to_config(),
                state: state.unwrap_or_default(),
            });
        }
        let state = state.map(|state| {
            let token = state.get("accessToken").filter(|token| !token.is_null());
            json!({ "accessToken": token.map(|token| json!({ "expiresAt": token["expiresAt"] })) })
        });
        Ok(Serialized {
            config: json!({
                "projectId": config.project_id,
                "location": config.location,
                "credentialsSet": has_secret(&config.credentials_text),
            }),
            state: state.unwrap_or_default(),
        })
    }

    /// Google recommends the global endpoint for its availability.
    /// <https://platform.claude.com/docs/en/build-with-claude/claude-models-on-google-cloud/google-managed#global-multi-region-and-regional-endpoints>
    fn blueprint(&self) -> Serialized {
        Serialized {
            config: json!({ "projectId": "", "location": "global", "credentials": "" }),
            state: Value::Null,
        }
    }
}
