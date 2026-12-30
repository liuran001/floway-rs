//! Port of Floway's `upstreams/cloudflare/control-plane`.

use anyhow::Result;
use floway_schema::{Shape, array, boolean, object, string};
use floway_upstream_cloudflare::{KIND, check_has_models, cloudflare_config, validate_cloudflare_manual_models};
use floway_upstream_control_plane::schemas::upstream_model;
use floway_upstream_control_plane::{
    ManualModelsValidator, Secrets, Serialized, UpstreamControlPlane, has_secret, stateless,
};
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::record::UpstreamRecord;
use serde_json::{Value, json};

pub struct CloudflareControlPlane;

impl UpstreamControlPlane for CloudflareControlPlane {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn create_fields(&self) -> Shape {
        let config = object(vec![
            ("accountId", string().min_length(1)),
            ("apiKey", string().optional()),
            ("gatewayId", string().nullable().optional()),
            ("modelsFetch", object(vec![("enabled", boolean())]).optional()),
            ("disableAtCapacity", boolean().optional()),
        ]);
        // Whether there has to be one is up to `check_manual_models`.
        let manual_models = array(upstream_model()).refine(
            |models| {
                let mut models = models.as_array().into_iter().flatten();
                !models.any(|model| model["kind"] == "rerank" || model["kind"] == "decision")
            },
            "rerank and decision models require a custom upstream",
        );

        vec![("config", config), ("manual_models", manual_models)]
    }

    fn normalize_config(&self, record: &UpstreamRecord) -> Result<Value> {
        Ok(cloudflare_config(record)?.to_config())
    }

    fn manual_models_validator(&self) -> Option<ManualModelsValidator> {
        Some(validate_cloudflare_manual_models)
    }

    fn check_manual_models(&self, config: &Value, manual_models: &[UpstreamModelConfig]) -> Result<()> {
        Ok(check_has_models(config, manual_models)?)
    }

    fn serialize(&self, record: &UpstreamRecord, secrets: Secrets) -> Result<Serialized> {
        let config = cloudflare_config(record)?;
        let mut shown = match secrets {
            Secrets::Shown => json!({ "accountId": config.account_id, "apiKey": config.api_key }),
            Secrets::Hidden => json!({ "accountId": config.account_id, "apiKeySet": has_secret(&config.api_key) }),
        };
        for (name, value) in config.optional_fields() {
            shown[name] = value;
        }
        Ok(Serialized {
            config: shown,
            state: stateless(record)?,
        })
    }

    fn blueprint(&self) -> Serialized {
        Serialized {
            config: json!({ "accountId": "", "apiKey": "", "modelsFetch": { "enabled": true } }),
            state: Value::Null,
        }
    }
}
