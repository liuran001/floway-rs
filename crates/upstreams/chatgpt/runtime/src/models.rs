//! The models that an account may use, as ChatGPT lists them for Codex. Port of
//! `upstreams/chatgpt/runtime/src/models.ts`.

use anyhow::{Context as _, Result, bail};
use floway_http::{FetchRequest, Fetcher, HttpHeaders};
use floway_json::string::trim;
use floway_json::{parse_as_js, read_finite};
use floway_upstream_runtime::models_fetch::UpstreamModelsUnavailableError;
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints};
use floway_upstream_shared::model::{
    GenerationModelInfo, Modalities, Modality, OpaqueBlobCompatibilityScope, Reasoning, ReasoningEffort, UpstreamModel,
};
use floway_upstream_shared::options::UpstreamOptionValues;
use serde_json::{Map, Value};

use crate::constants::{BACKEND_BASE, CLI_VERSION, IMAGE_MODEL_ID, MODELS_PATH, ORIGINATOR, USER_AGENT};
use crate::pricing::{gpt_image_2_pricing, pricing_for_public_model};
use crate::validation::text;

const RESPONSES: ModelEndpoints = ModelEndpoints::of(&[ModelEndpoint::OpenaiResponses]);
const IMAGES: ModelEndpoints =
    ModelEndpoints::of(&[ModelEndpoint::OpenaiImagesGenerations, ModelEndpoint::OpenaiImagesEdits]);

/// What a client may refer to in later requests is known to every account of
/// OpenAI's, but not to that of another upstream.
fn blob_scope() -> OpaqueBlobCompatibilityScope {
    OpaqueBlobCompatibilityScope {
        bind_to_upstream: true,
        key: Some("openai".to_owned()),
    }
}

/// `chatgptModelUsesResponsesLite`: which of two forms a model's requests have.
pub fn uses_responses_lite(model: &UpstreamModel) -> Result<bool> {
    let Some(data) = &model.upstream_data else {
        return Ok(false);
    };
    let data = data.as_object();
    let data = data.with_context(|| format!("ChatGPT model {} upstreamData is not an object", model.id))?;
    let Some(value) = data.get("useResponsesLite") else {
        return Ok(false);
    };
    let value = value.as_bool();
    value.with_context(|| {
        format!(
            "ChatGPT model {} upstreamData.useResponsesLite is not a boolean",
            model.id
        )
    })
}

/// `chatgptPlanSupportsImages`: every plan but the free one, also one that is
/// not known.
/// <https://github.com/router-for-me/CLIProxyAPI/blob/2e6b1d83f6c304a102aa33c1faf0a4f94d0d331e/internal/runtime/executor/codex_executor_request.go#L381-L449>
/// <https://github.com/router-for-me/CLIProxyAPI/blob/2e6b1d83f6c304a102aa33c1faf0a4f94d0d331e/sdk/cliproxy/auth/conductor_execution.go#L1036-L1066>
pub fn plan_supports_images(plan: Option<&str>) -> bool {
    plan.is_none_or(|plan| trim(plan).to_lowercase() != "free")
}

/// `chatgptImageUpstreamModel`.
fn image_model(options: &UpstreamOptionValues) -> UpstreamModel {
    UpstreamModel {
        display_name: Some("GPT-Image-2".to_owned()),
        owned_by: Some("openai".to_owned()),
        endpoints: IMAGES,
        pricing: Some(gpt_image_2_pricing()),
        generation: Some(GenerationModelInfo {
            modalities: Some(Modalities {
                input: vec![Modality::Text, Modality::Image],
                output: vec![Modality::Image],
            }),
            ..GenerationModelInfo::default()
        }),
        opaque_blob_compatibility_scope: blob_scope(),
        upstream_data: None,
        options: options.clone(),
        ..UpstreamModel::listed(IMAGE_MODEL_ID)
    }
}

/// An entry of the catalog. A field that is not as Codex has it is an error,
/// rather than a model that seems to be able to do less.
struct Entry<'v> {
    slug: &'v str,
    fields: &'v Map<String, Value>,
}

impl<'v> Entry<'v> {
    fn refusal(&self, problem: &str) -> String {
        format!("ChatGPT model entry {} {problem}", self.slug)
    }

    fn flag(&self, key: &str) -> Result<Option<bool>> {
        let flag = self.fields.get(key).map(|flag| {
            let flag = flag.as_bool();
            flag.with_context(|| self.refusal(&format!("{key} not a boolean")))
        });
        flag.transpose()
    }

    fn context_window(&self, key: &str) -> Result<f64> {
        let window = self.fields.get(key).and_then(read_finite);
        let window = window.filter(|size| (1.0..=9_007_199_254_740_991.0).contains(size) && size.fract() == 0.0);
        window.with_context(|| self.refusal(&format!("{key} must be a positive safe integer")))
    }

    /// Texts that `read` finds in the items of a list, each once.
    fn texts(
        &self,
        key: &str,
        read: fn(&'v Value) -> Option<&'v str>,
        malformed: &str,
    ) -> Result<Option<Vec<&'v str>>> {
        let Some(items) = self.fields.get(key) else {
            return Ok(None);
        };
        let items = items.as_array();
        let items = items.with_context(|| self.refusal(&format!("{key} not an array")))?;
        let mut texts = Vec::new();
        for item in items {
            let text = read(item).filter(|text| !text.is_empty());
            let text = text.with_context(|| self.refusal(malformed))?;
            if !texts.contains(&text) {
                texts.push(text);
            }
        }
        Ok(Some(texts))
    }
}

/// `assertRawModel` and `chatgptRawToUpstreamModel`.
fn listed_model(
    listed: &Value,
    options: &UpstreamOptionValues,
    lite_options: &UpstreamOptionValues,
) -> Result<UpstreamModel> {
    let fields = listed.as_object().context("ChatGPT model entry is not an object")?;
    let slug = fields.get("slug").and_then(Value::as_str);
    let slug = slug.context("ChatGPT model entry missing slug")?;
    let entry = Entry { slug, fields };
    let display_name = fields.get("display_name").and_then(Value::as_str);
    let display_name = display_name.with_context(|| entry.refusal("missing display_name"))?;
    let mut window = entry.context_window("context_window")?;
    // https://github.com/openai/codex/blob/15fd656ddb55bd82a208fb9f00681880523f5260/codex-rs/models-manager/src/model_info.rs#L19-L31
    if fields.get("max_context_window").is_some_and(|window| !window.is_null()) {
        let max = entry.context_window("max_context_window")?;
        if window > max {
            bail!("ChatGPT model {slug} context_window exceeds max_context_window");
        }
        window = max;
    }
    let malformed = "input_modalities entry must be a non-empty string";
    // https://github.com/openai/codex/blob/rust-v0.169.0/codex-rs/protocol/src/openai_models.rs#L178-L185
    let modalities = entry.texts("input_modalities", Value::as_str, malformed)?;
    fn effort(level: &Value) -> Option<&str> {
        level.as_object()?.get("effort")?.as_str()
    }
    let efforts = entry.texts("supported_reasoning_levels", effort, "reasoning level entry malformed")?;
    let efforts = efforts.unwrap_or_default();
    let has_image_detail = entry.flag("supports_image_detail_original")?;
    let default_effort = text(fields, "default_reasoning_level");
    if fields.contains_key("default_reasoning_level") && default_effort.is_none() {
        bail!(entry.refusal("default_reasoning_level malformed"));
    }
    // https://github.com/openai/codex/blob/3d2ee51ca2d5db578f328aa75e20aa22c0197c9a/codex-rs/protocol/src/openai_models.rs#L458-L463
    let is_lite = entry.flag("use_responses_lite")?.unwrap_or_default();
    if !efforts.is_empty() && default_effort.is_some_and(|effort| !efforts.contains(&effort)) {
        bail!("ChatGPT model {slug}: default_reasoning_level not in supported_reasoning_levels");
    }

    // Codex itself makes something else of `ultra` and `persistent`, and `none`
    // is stated by `can_disable`.
    // https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/protocol/src/openai_models/reasoning_effort.rs#L9-L39
    let can_disable = efforts.contains(&"none");
    let is_persistent = efforts.contains(&"persistent");
    let is_client_only = is_persistent || efforts.contains(&"ultra");
    let supported: Vec<_> = efforts
        .iter()
        .filter(|effort| !matches!(**effort, "ultra" | "persistent" | "none"))
        .map(|effort| (*effort).to_owned())
        .collect();
    let mut data = Map::from_iter([("useResponsesLite".to_owned(), is_lite.into())]);
    if is_client_only || (can_disable && supported.is_empty()) {
        data.insert("supportsDisabledReasoning".to_owned(), is_persistent.into());
    }
    let is_supported = |effort: &&str| supported.iter().any(|own| own == effort);
    let default = default_effort.filter(is_supported);
    let default = default.or(Some("medium").filter(is_supported)).map(str::to_owned);
    let default = default.or_else(|| supported.first().cloned());
    let reasoning = default.map(|default| Reasoning {
        effort: Some(ReasoningEffort { supported, default }),
        budget_tokens: None,
        adaptive: None,
        can_disable: can_disable.then_some(true),
    });
    let modality = |name: &str| match name {
        "text" => Some(Modality::Text),
        "image" => Some(Modality::Image),
        "audio" => Some(Modality::Audio),
        _ => None,
    };
    let modalities = modalities.map(|names| Modalities {
        input: names.into_iter().filter_map(modality).collect(),
        output: vec![Modality::Text],
    });
    let mut model = UpstreamModel {
        display_name: Some(display_name.to_owned()),
        owned_by: Some("openai".to_owned()),
        endpoints: RESPONSES,
        pricing: pricing_for_public_model(slug),
        generation: Some(GenerationModelInfo {
            modalities,
            // Left out it means `false`.
            // https://github.com/openai/codex/blob/f66d793a2d78287c8c28a5f41f39c58ac49bcc25/codex-rs/protocol/src/openai_models.rs#L383-L385
            image_detail_original: Some(has_image_detail.unwrap_or_default()),
            reasoning,
        }),
        opaque_blob_compatibility_scope: blob_scope(),
        upstream_data: Some(data.into()),
        options: if is_lite { lite_options } else { options }.clone(),
        ..UpstreamModel::listed(slug)
    };
    model.limits.max_context_window_tokens = Some(window);
    Ok(model)
}

/// The options of the models of an upstream, by the form of their requests.
pub struct CatalogOptions {
    pub standard: UpstreamOptionValues,
    pub lite: UpstreamOptionValues,
}

/// `fetchChatGPTCatalog`, with the model of images if the plan has it.
pub async fn fetch_models(
    access_token: &str,
    account_id: Option<&str>,
    plan: Option<&str>,
    fetcher: &dyn Fetcher,
    options: &CatalogOptions,
) -> Result<Vec<UpstreamModel>> {
    let mut headers = HttpHeaders::new();
    headers.set_secret("authorization", format!("Bearer {access_token}"));
    // Without one ChatGPT takes the account of the token.
    if let Some(account_id) = account_id {
        headers.set("chatgpt-account-id", account_id);
    }
    headers.set("originator", ORIGINATOR);
    headers.set("user-agent", USER_AGENT);
    headers.set("version", CLI_VERSION);
    headers.set("accept", "application/json");
    let response = fetcher
        .fetch(FetchRequest {
            url: format!("{BACKEND_BASE}{MODELS_PATH}?client_version={CLI_VERSION}"),
            method: "GET".to_owned(),
            headers: headers.to_request(),
            body: None,
        })
        .await?;
    let status = response.status;
    let headers = HttpHeaders::from_response(&response.headers);
    let body = response.body.text().await?;
    if !(200..300).contains(&status) {
        return Err(UpstreamModelsUnavailableError::answered(status, headers, body).into());
    }
    let listing = parse_as_js(&body)?;
    let listed = listing.get("models").and_then(Value::as_array);
    let listed = listed.context("ChatGPT /models response missing models array")?;
    let models = listed
        .iter()
        .map(|entry| listed_model(entry, &options.standard, &options.lite));
    let mut models = models.collect::<Result<Vec<_>>>()?;
    if plan_supports_images(plan) {
        models.push(image_model(&options.standard));
    }
    Ok(models)
}
