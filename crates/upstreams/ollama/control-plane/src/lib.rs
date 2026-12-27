//! Port of Floway's `upstreams/ollama/control-plane`.

use std::sync::Arc;

use anyhow::Result;
use floway_schema::{Shape, array, boolean, object, string};
use floway_upstream_control_plane::actions::{Action, ActionContext, ActionResult, DraftBody, refused};
use floway_upstream_control_plane::schemas::{record_only_body, upstream_model};
use floway_upstream_control_plane::{
    ManualModelsValidator, Secrets, Serialized, UpstreamControlPlane, has_secret, picked,
};
use floway_upstream_ollama::{
    KIND, OllamaUpstreamState, Probes, ollama_config, parse_ollama_upstream_config, refresh_usage,
    validate_ollama_manual_models,
};
use floway_upstream_shared::record::UpstreamRecord;
use futures_util::future::join;
use serde_json::{Map, Value, json};

pub struct OllamaControlPlane {
    /// Those of the vendor's runtime, which must know of failures here.
    pub probes: Arc<Probes>,
}

impl UpstreamControlPlane for OllamaControlPlane {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn create_fields(&self) -> Shape {
        let config = object(vec![
            ("baseUrl", string().min_length(1)),
            // An edit takes the key away with `null`.
            ("apiKey", string().nullable().optional()),
            ("cloudUsage", boolean().optional()),
        ]);
        let manual_models = array(upstream_model()).refine(
            |models| {
                let mut models = models.as_array().into_iter().flatten();
                !models.any(|model| model["kind"] == "rerank")
            },
            "rerank models require a custom upstream",
        );
        vec![("config", config), ("manual_models", manual_models.optional())]
    }

    fn normalize_config(&self, record: &UpstreamRecord) -> Result<Value> {
        Ok(ollama_config(record)?.to_config())
    }

    fn manual_models_validator(&self) -> Option<ManualModelsValidator> {
        Some(validate_ollama_manual_models)
    }

    fn shared_config(&self, config: &Map<String, Value>) -> Option<Map<String, Value>> {
        Some(picked(config, &["baseUrl", "cloudUsage"]))
    }

    fn serialize(&self, record: &UpstreamRecord, secrets: Secrets) -> Result<Serialized> {
        let config = ollama_config(record)?;
        Ok(Serialized {
            config: match secrets {
                Secrets::Shown => config.to_config(),
                Secrets::Hidden => json!({
                    "baseUrl": config.base_url,
                    "cloudUsage": config.cloud_usage,
                    "apiKeySet": config.api_key.as_deref().is_some_and(has_secret),
                }),
            },
            state: match &record.state {
                Value::Null => Value::Null,
                state => serde_json::to_value(OllamaUpstreamState::read(state)?)?,
            },
        })
    }

    fn blueprint(&self) -> Serialized {
        Serialized {
            config: json!({ "baseUrl": "", "apiKey": "", "cloudUsage": false }),
            state: Value::Null,
        }
    }

    fn actions(&self) -> Vec<Action> {
        let probes = self.probes.clone();
        vec![Action::new("/usage", record_only_body(), move |context, body| {
            usage(probes.clone(), context, body)
        })]
    }
}

/// Reads the usage and the account of the form's key, whenever they were read
/// last. A reading of the saved key is kept too. Without the account only the
/// name is missing, so that does not fail the request.
async fn usage(probes: Arc<Probes>, context: ActionContext, DraftBody { record }: DraftBody) -> ActionResult {
    context.host.check_full_access(&record.id).await?;
    if record.kind != KIND {
        return Err(refused(400, "Upstream is not an Ollama upstream"));
    }
    let config = parse_ollama_upstream_config(&record.config).map_err(|error| refused(400, error))?;
    let fetcher = context.fetcher(record.proxy_fallback_list.as_deref(), Some(&record.id));
    let fetcher = fetcher.await.map_err(|error| refused(400, error))?;
    if !config.has_usage() {
        let problem = "This upstream does not have Ollama Cloud usage enabled with an API key";
        return Err(refused(400, problem));
    }
    let (id, repo) = (record.id.as_str(), &*context.repo);
    let (account, observation) = join(
        probes.refresh_account(id, &config, &*fetcher, repo, None),
        refresh_usage(id, &config, &*fetcher, repo, None),
    )
    .await;
    let observation = observation.map_err(|error| refused(502, error))?;
    Ok(json!({ "observation": observation, "account": account.ok() }))
}
