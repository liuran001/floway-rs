//! How administrators set up Google AI Studio. Of this server only.

use anyhow::Result;
use floway_schema::{Shape, array, boolean, object, string};
use floway_upstream_aistudio::{KIND, aistudio_config, check_has_models, validate_aistudio_manual_models};
use floway_upstream_control_plane::schemas::upstream_model;
use floway_upstream_control_plane::{
    ManualModelsValidator, Secrets, Serialized, UpstreamControlPlane, has_secret, stateless,
};
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::record::UpstreamRecord;
use serde_json::{Value, json};

pub struct AiStudioControlPlane;

impl UpstreamControlPlane for AiStudioControlPlane {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn create_fields(&self) -> Shape {
        let config = object(vec![
            ("apiKey", string().optional()),
            ("modelsFetch", object(vec![("enabled", boolean())]).optional()),
        ]);
        // Whether there has to be one is up to `check_manual_models`.
        vec![("config", config), ("manual_models", array(upstream_model()))]
    }

    fn normalize_config(&self, record: &UpstreamRecord) -> Result<Value> {
        Ok(aistudio_config(record)?.to_config())
    }

    fn manual_models_validator(&self) -> Option<ManualModelsValidator> {
        Some(validate_aistudio_manual_models)
    }

    fn check_manual_models(&self, config: &Value, manual_models: &[UpstreamModelConfig]) -> Result<()> {
        Ok(check_has_models(config, manual_models)?)
    }

    fn serialize(&self, record: &UpstreamRecord, secrets: Secrets) -> Result<Serialized> {
        let config = aistudio_config(record)?;
        let models_fetch = json!({ "enabled": config.lists_models });
        Ok(Serialized {
            config: match secrets {
                Secrets::Shown => config.to_config(),
                Secrets::Hidden => json!({ "apiKeySet": has_secret(&config.api_key), "modelsFetch": models_fetch }),
            },
            state: stateless(record)?,
        })
    }

    fn blueprint(&self) -> Serialized {
        Serialized {
            config: json!({ "apiKey": "", "modelsFetch": { "enabled": true } }),
            state: Value::Null,
        }
    }
}
