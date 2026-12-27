//! Port of Floway's `upstreams/azure/control-plane`.

use anyhow::Result;
use floway_schema::{Shape, array, object, string};
use floway_upstream_azure::{KIND, azure_config, validate_azure_manual_models};
use floway_upstream_control_plane::schemas::upstream_model;
use floway_upstream_control_plane::{
    ManualModelsValidator, Secrets, Serialized, UpstreamControlPlane, has_secret, picked, stateless,
};
use floway_upstream_shared::record::UpstreamRecord;
use serde_json::{Map, Value, json};

pub struct AzureControlPlane;

impl UpstreamControlPlane for AzureControlPlane {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn create_fields(&self) -> Shape {
        let config = object(vec![
            ("endpoint", string().min_length(1)),
            ("apiKey", string().optional()),
        ]);
        let manual_models = array(upstream_model())
            .refine(
                |models| models.as_array().is_some_and(|models| !models.is_empty()),
                "manual_models must be a non-empty array",
            )
            .refine(
                |models| {
                    let mut models = models.as_array().into_iter().flatten();
                    !models.any(|model| model["kind"] == "rerank")
                },
                "rerank models require a custom upstream",
            );

        vec![("config", config), ("manual_models", manual_models)]
    }

    fn normalize_config(&self, record: &UpstreamRecord) -> Result<Value> {
        Ok(azure_config(record)?.to_config())
    }

    fn manual_models_validator(&self) -> Option<ManualModelsValidator> {
        Some(validate_azure_manual_models)
    }

    fn shared_config(&self, config: &Map<String, Value>) -> Option<Map<String, Value>> {
        Some(picked(config, &["endpoint"]))
    }

    fn serialize(&self, record: &UpstreamRecord, secrets: Secrets) -> Result<Serialized> {
        let config = azure_config(record)?;
        Ok(Serialized {
            config: match secrets {
                Secrets::Shown => config.to_config(),
                Secrets::Hidden => json!({ "endpoint": config.endpoint, "apiKeySet": has_secret(&config.api_key) }),
            },
            state: stateless(record)?,
        })
    }

    fn blueprint(&self) -> Serialized {
        Serialized {
            config: json!({ "endpoint": "", "apiKey": "" }),
            state: Value::Null,
        }
    }
}
