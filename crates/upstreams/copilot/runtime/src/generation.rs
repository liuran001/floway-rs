//! What a model can do, as Copilot states it. Port of `generation-from-raw.ts`
//! and of the limits in `merge-variants.ts` of `upstreams/copilot/runtime/src`.

use floway_json::read_finite;
use floway_upstream_shared::model::{
    BudgetTokens, GenerationModelInfo, Modalities, Modality, ModelLimits, Reasoning, ReasoningEffort,
};
use serde_json::Value;

use crate::raw_model::RawModel;

/// `COPILOT_AUDIO_INPUT_MODELS`. Copilot takes audio in Responses from models
/// that can hear, and tells of none that they can. Once it does, this has to
/// go rather than to grow.
///
/// - <https://developers.openai.com/api/docs/models/gpt-6.3-astra>
/// - <https://github.com/openai/codex/blob/58a34cdec07973026e933ce8ee6d436df11d22b9/codex-rs/models-manager/models.json>
const HEARING: [&str; 1] = ["gpt-6.3-astra"];

/// `generationFromCopilotRaw`, of the model `id` whose lanes are `family`.
pub fn generation(id: &str, base: RawModel<'_>, family: &[RawModel<'_>]) -> Option<GenerationModelInfo> {
    let is_set = |key: &str| base.supported(key) == Some(&Value::Bool(true));
    let mut input = vec![Modality::Text];
    if is_set("vision") {
        input.push(Modality::Image);
    }
    if HEARING.contains(&id) {
        input.push(Modality::Audio);
    }
    let modalities = (input.len() > 1).then(|| Modalities {
        input,
        output: vec![Modality::Text],
    });

    let mut supported: Vec<String> = Vec::new();
    for effort in family.iter().filter_map(|model| model.efforts()).flatten() {
        if !supported.iter().any(|own| own == effort) {
            supported.push(effort.to_owned());
        }
    }
    let has_none = supported.iter().any(|effort| effort == "none");
    supported.retain(|effort| effort != "none");
    let medium = supported.iter().find(|effort| *effort == "medium");
    let default = medium.or(supported.first()).cloned();
    let effort = default.map(|default| ReasoningEffort { supported, default });
    let budget = |key: &str| base.supported(key).and_then(read_finite);
    let (min, max) = (budget("min_thinking_budget"), budget("max_thinking_budget"));
    let budget_tokens = min.or(max).map(|_| BudgetTokens { min, max });
    let adaptive = is_set("adaptive_thinking").then_some(true);
    let has_reasoning = effort.is_some() || budget_tokens.is_some() || adaptive.is_some();
    // Models of OpenAI's list `none` where reasoning can be off. Those with a
    // budget are reached by Messages, where `thinking` is left out.
    // https://github.com/microsoft/vscode-copilot-chat/blob/5863f5a7088958050792b5dccbe8b46c6e13eccc/src/platform/endpoint/node/messagesApi.ts#L144-L168
    let can_disable = has_none || budget_tokens.is_some() || adaptive.is_some();
    let reasoning = has_reasoning.then(|| Reasoning {
        effort,
        budget_tokens,
        adaptive,
        can_disable: can_disable.then_some(true),
    });
    let generation = GenerationModelInfo {
        modalities,
        image_detail_original: None,
        reasoning,
    };
    (!generation.is_empty()).then_some(generation)
}

/// The most that any lane of a model takes.
pub fn limits(family: &[RawModel<'_>]) -> ModelLimits {
    let most = |key: &str| family.iter().filter_map(|model| model.limit(key)).reduce(f64::max);
    ModelLimits {
        max_output_tokens: most("max_output_tokens"),
        max_context_window_tokens: most("max_context_window_tokens"),
        max_prompt_tokens: most("max_prompt_tokens"),
    }
}
