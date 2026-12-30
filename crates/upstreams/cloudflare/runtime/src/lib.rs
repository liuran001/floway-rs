//! Port of Floway's `upstreams/cloudflare/{shared,runtime}`: Cloudflare Workers
//! AI. The operator states the models.
//!
//! Of this server only: the upstream may list the models of Workers AI
//! ([`models`]), name an AI Gateway, be switched off when Workers AI has no
//! capacity left ([`capacity`]), and serve what the TypeScript integration does
//! not (see [`pipelines`]).

mod capacity;
mod models;
mod pipelines;

use anyhow::Result;
use floway_http::BoxFuture;
use floway_json::string::trim;
use floway_upstream_runtime::ops::UpstreamPipelines;
use floway_upstream_runtime::registry::{Upstream, UpstreamAccess};
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::endpoints::ModelKind;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_config::{UpstreamModelConfig, models_field, non_empty_string_field};
use floway_upstream_shared::options::{ResponsesCompaction, Support, UpstreamOptionValues};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};
use serde_json::{Value, json};

pub const KIND: &str = "cloudflare";

/// `CLOUDFLARE_DEFAULT_OPTIONS`. Workers AI is compatible with OpenAI rather
/// than OpenAI itself, so everything that may be missing is shimmed.
pub fn default_options() -> UpstreamOptionValues {
    UpstreamOptionValues {
        openai_chat_completions_custom_tools: Support::Shim,
        openai_responses_compaction: ResponsesCompaction::Shim,
        openai_responses_web_search: Support::Shim,
        openai_responses_image_generation: Support::Shim,
        openai_responses_collaboration: Support::Shim,
        openai_responses_custom_tools: Support::Shim,
        openai_responses_null_unresolved_function_call_namespace: true,
        anthropic_messages_web_search: Support::Shim,
        anthropic_messages_strip_billing_attribution: true,
        gemini_generate_content_web_search: Support::Shim,
        gemini_generate_content_url_context: Support::Shim,
        ..UpstreamOptionValues::default()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct CloudflareUpstreamConfig {
    pub account_id: String,
    pub api_key: String,
    /// The AI Gateway that requests go through. Without one, Workers AI is
    /// asked directly, and models of others use the account's default gateway.
    /// <https://developers.cloudflare.com/ai-gateway/usage/rest-api/#specify-a-gateway>
    pub gateway_id: Option<String>,
    /// Whether the models Workers AI lists are offered beside the operator's.
    pub lists_models: bool,
    /// Whether the upstream is switched off when it says often enough in a row
    /// that it is at capacity.
    pub disables_at_capacity: bool,
}

impl CloudflareUpstreamConfig {
    /// The configuration as it is stored.
    pub fn to_config(&self) -> Value {
        let mut config = json!({ "accountId": self.account_id, "apiKey": self.api_key });
        for (name, value) in self.optional_fields() {
            config[name] = value;
        }
        config
    }

    /// What only this server knows. It is left out where it says nothing, so
    /// that the Node target finds what it would have stored itself.
    pub fn optional_fields(&self) -> impl Iterator<Item = (&'static str, Value)> {
        let gateway_id = self.gateway_id.as_deref().map(|id| ("gatewayId", id.into()));
        let models_fetch = self.lists_models.then(|| ("modelsFetch", json!({ "enabled": true })));
        let at_capacity = self.disables_at_capacity.then(|| ("disableAtCapacity", true.into()));
        gateway_id.into_iter().chain(models_fetch).chain(at_capacity)
    }
}

fn malformed<T>(reason: &str) -> Result<T, ValidationError> {
    Err(ValidationError(format!(
        "Malformed cloudflare upstream config: {reason}"
    )))
}

/// `validateCloudflareManualModels`, but for [`check_has_models`].
pub fn validate_cloudflare_manual_models(value: Option<&Value>) -> Result<Vec<UpstreamModelConfig>, ValidationError> {
    let models = models_field(value, KIND)?;
    if models
        .iter()
        .any(|model| matches!(model.kind, ModelKind::Rerank | ModelKind::Decision))
    {
        return malformed("rerank and decision models require a custom upstream");
    }
    Ok(models)
}

/// Only an upstream that lists the models of Workers AI can do without any of
/// the operator's.
pub fn check_has_models(config: &Value, manual_models: &[UpstreamModelConfig]) -> Result<(), ValidationError> {
    if manual_models.is_empty() && !parse_cloudflare_upstream_config(config)?.lists_models {
        return malformed("models must be a non-empty array");
    }
    Ok(())
}

/// `isCloudflareAccountId`. The id becomes one segment of a path.
fn is_account_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn gateway_id(value: Option<&Value>) -> Result<Option<String>, ValidationError> {
    let id = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(id)) => trim(id),
        Some(_) => return malformed("gatewayId must be a string"),
    };
    match id {
        "" => Ok(None),
        id if is_account_id(id) => Ok(Some(id.to_owned())),
        _ => malformed("gatewayId may only have letters, digits, \"-\" and \"_\""),
    }
}

fn lists_models(value: Option<&Value>) -> Result<bool, ValidationError> {
    match value {
        None | Some(Value::Null) => Ok(false),
        Some(fetch) => match fetch.get("enabled") {
            Some(Value::Bool(enabled)) => Ok(*enabled),
            _ => malformed("modelsFetch.enabled must be a boolean"),
        },
    }
}

fn disables_at_capacity(value: Option<&Value>) -> Result<bool, ValidationError> {
    match value {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(disables)) => Ok(*disables),
        Some(_) => malformed("disableAtCapacity must be a boolean"),
    }
}

/// Whether a configuration, maybe not a valid one, has the listing on.
fn asks_for_listing(config: &Value) -> bool {
    config["modelsFetch"]["enabled"] == Value::Bool(true)
}

/// `parseCloudflareUpstreamConfig`.
pub fn parse_cloudflare_upstream_config(config: &Value) -> Result<CloudflareUpstreamConfig, ValidationError> {
    let Some(config) = config.as_object() else {
        return malformed("config must be an object");
    };
    let account_id = non_empty_string_field(config.get("accountId"), "cloudflare upstream config: accountId")?;
    let account_id = trim(&account_id).to_owned();
    if !is_account_id(&account_id) {
        return malformed("accountId must be a safe path segment");
    }
    Ok(CloudflareUpstreamConfig {
        account_id,
        api_key: non_empty_string_field(config.get("apiKey"), "cloudflare upstream config: apiKey")?,
        gateway_id: gateway_id(config.get("gatewayId"))?,
        lists_models: lists_models(config.get("modelsFetch"))?,
        disables_at_capacity: disables_at_capacity(config.get("disableAtCapacity"))?,
    })
}

/// `assertCloudflareUpstreamRecord`: the configuration of a record of this
/// kind.
pub fn cloudflare_config(record: &UpstreamRecord) -> Result<CloudflareUpstreamConfig, ValidationError> {
    if record.kind != KIND {
        return Err(ValidationError(format!(
            "Expected cloudflare upstream record, got {}",
            record.kind
        )));
    }
    parse_cloudflare_upstream_config(&record.config)
}

/// `cloudflareUpstreamRegistration`.
pub struct CloudflareUpstream {
    pipelines: UpstreamPipelines,
}

impl Default for CloudflareUpstream {
    fn default() -> Self {
        Self {
            pipelines: capacity::watched_pipelines(pipelines::cloudflare_pipelines()),
        }
    }
}

impl Upstream for CloudflareUpstream {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn default_options(&self) -> UpstreamOptionValues {
        default_options()
    }

    fn catalog_mode(&self) -> UpstreamCatalogMode {
        UpstreamCatalogMode::Hybrid
    }

    fn pipelines(&self) -> &UpstreamPipelines {
        &self.pipelines
    }

    fn requires_network_for_models(&self, config: &Value) -> Result<bool> {
        Ok(asks_for_listing(config))
    }

    fn same_remote_connection(&self, previous: &UpstreamRecord, next: &UpstreamRecord) -> Result<bool> {
        if !asks_for_listing(&previous.config) || !asks_for_listing(&next.config) {
            return Ok(false);
        }
        let (previous, next) = (cloudflare_config(previous)?, cloudflare_config(next)?);
        Ok(previous.account_id == next.account_id && previous.api_key == next.api_key)
    }

    fn get_models<'c>(
        &'c self,
        record: &'c UpstreamRecord,
        manual_models: &'c [UpstreamModelConfig],
        access: UpstreamAccess,
    ) -> BoxFuture<'c, Result<Vec<UpstreamModel>>> {
        Box::pin(async move { models::get_models(record, manual_models, &*access.fetcher).await })
    }

    fn project_manual_models(
        &self,
        record: &UpstreamRecord,
        manual_models: &[UpstreamModelConfig],
    ) -> Result<Vec<UpstreamModel>> {
        models::project_manual_models(record, manual_models)
    }
}
