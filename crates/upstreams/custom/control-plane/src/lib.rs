//! Port of Floway's `upstreams/custom/control-plane`.

use anyhow::Result;
use floway_schema::{Shape, array, boolean, number, object, one_of, record, strict_object, string};
use floway_upstream_control_plane::schemas::{model_endpoints, upstream_model};
use floway_upstream_control_plane::{
    ManualModelsValidator, Secrets, Serialized, UpstreamControlPlane, has_secret, merged, picked, stateless,
};
use floway_upstream_custom::{KIND, RESPONSES_RETENTION_MAX_SECONDS, custom_config, validate_custom_manual_models};
use floway_upstream_shared::client_profiles::CLIENT_PROFILES;
use floway_upstream_shared::record::UpstreamRecord;
use serde_json::{Map, Value, json};

pub struct CustomControlPlane;

impl UpstreamControlPlane for CustomControlPlane {
    fn kind(&self) -> &'static str {
        KIND
    }

    /// The paths and the endpoint of the listing are checked with the
    /// configuration.
    fn create_fields(&self) -> Shape {
        let ingress_header_rule = strict_object(vec![("key", string()), ("value", string().nullable())]);
        let models_fetch = object(vec![
            ("enabled", boolean()),
            ("authStyle", one_of(&["bearer", "x-api-key", "x-goog-api-key"])),
            ("endpoint", string().optional()),
        ]);
        let retention_seconds = number()
            .int()
            .at_least(0.0)
            .at_most(RESPONSES_RETENTION_MAX_SECONDS as f64);
        let config = object(vec![
            ("baseUrl", string().min_length(1)),
            // None is enough for an upstream whose models tell theirs.
            ("endpoints", model_endpoints()),
            // Empty for an upstream that asks for none.
            ("apiKey", string()),
            ("pathOverrides", record(string()).nullable().optional()),
            ("clientProfile", one_of(CLIENT_PROFILES).nullable().optional()),
            ("ingressHeadersRules", array(ingress_header_rule)),
            ("modelsFetch", models_fetch.optional()),
            ("openaiResponsesRetentionSeconds", retention_seconds.optional()),
            ("openaiResponsesWebSocket", boolean().optional()),
        ]);
        vec![
            ("config", config),
            ("manual_models", array(upstream_model()).optional()),
        ]
    }

    fn normalize_config(&self, record: &UpstreamRecord) -> Result<Value> {
        Ok(custom_config(record)?.to_config())
    }

    /// `null` takes the paths or client profile back to unset.
    fn merge_config_patch(&self, existing: &UpstreamRecord, patch: &Map<String, Value>) -> Result<Value> {
        let mut config = merged(&existing.config, patch);
        if let Some(config) = config.as_object_mut() {
            if patch.get("pathOverrides") == Some(&Value::Null) {
                config.shift_remove("pathOverrides");
            }
            if patch.get("clientProfile") == Some(&Value::Null) {
                config.shift_remove("clientProfile");
            }
        }
        Ok(config)
    }

    fn manual_models_validator(&self) -> Option<ManualModelsValidator> {
        Some(validate_custom_manual_models)
    }

    fn shared_config(&self, config: &Map<String, Value>) -> Option<Map<String, Value>> {
        let mut shared = picked(
            config,
            &[
                "baseUrl",
                "endpoints",
                "ingressHeadersRules",
                "modelsFetch",
                "openaiResponsesRetentionSeconds",
                "openaiResponsesWebSocket",
            ],
        );
        // An edit leaves what it does not state.
        for optional in ["pathOverrides", "clientProfile"] {
            shared.insert(optional.to_owned(), config.get(optional).cloned().unwrap_or_default());
        }
        Some(shared)
    }

    fn serialize(&self, record: &UpstreamRecord, secrets: Secrets) -> Result<Serialized> {
        let config = custom_config(record)?;
        let mut shown = config.to_config();
        if secrets == Secrets::Hidden
            && let Some(shown) = shown.as_object_mut()
        {
            shown.shift_remove("apiKey");
            shown.insert("apiKeySet".to_owned(), has_secret(&config.api_key).into());
        }
        Ok(Serialized {
            config: shown,
            state: stateless(record)?,
        })
    }

    /// Most have an endpoint for chat like OpenAI's and list their models.
    fn blueprint(&self) -> Serialized {
        Serialized {
            config: json!({
                "baseUrl": "",
                "apiKey": "",
                "endpoints": { "openaiChatCompletions": {} },
                "ingressHeadersRules": [],
                "modelsFetch": { "enabled": true, "authStyle": "bearer" },
                "openaiResponsesRetentionSeconds": 0,
                "openaiResponsesWebSocket": false,
            }),
            state: Value::Null,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_config_patch_clears_client_profile_on_null() {
        let cp = CustomControlPlane;
        let existing = UpstreamRecord {
            id: "up-1".to_owned(),
            name: "Relay".to_owned(),
            kind: KIND.to_owned(),
            enabled: true,
            usage_refresh_interval_minutes: 0,
            sort_order: 0,
            created_at: "2026-12-23T00:00:00.000Z".to_owned(),
            updated_at: "2026-12-23T00:00:00.000Z".to_owned(),
            config: json!({
                "baseUrl": "https://relay.example.com",
                "apiKey": "sk-1",
                "endpoints": { "anthropicMessages": {} },
                "clientProfile": "claude-code",
                "ingressHeadersRules": [],
                "modelsFetch": { "enabled": false, "authStyle": "x-api-key" }
            }),
            state: Value::Null,
            option_overrides: Default::default(),
            disabled_public_model_ids: Vec::new(),
            proxy_fallback_list: Vec::new(),
            model_prefix: None,
            hue: 100,
        };
        let mut patch = Map::new();
        patch.insert("clientProfile".to_owned(), Value::Null);
        let merged = cp.merge_config_patch(&existing, &patch).unwrap();
        assert!(merged.get("clientProfile").is_none());
    }
}
