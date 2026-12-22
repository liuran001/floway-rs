//! Port of `openai-responses/lib/persistent-effort.ts` and of the
//! `remap-persistent-effort` stage.

use anyhow::{Result, ensure};
use floway_gateway_catalog::GatewayModelCandidate;
use floway_json::{Json, JsonObject, ObjectExt, json_object, string};
use floway_upstream_shared::endpoints::ModelEndpoint;
use floway_upstream_shared::model::{ReasoningEffort, UpstreamModel};
use floway_upstream_shared::options::{EffortPreset, PersistentEffort};

/// Codex puts `ReasoningEffort::Persistent` on the wire as `disabled`.
/// <https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/protocol/src/openai_models/reasoning_effort.rs#L36-L37>
pub const CODEX_PERSISTENT_WIRE_EFFORT: &str = "disabled";

fn is_preset(effort: &str) -> bool {
    matches!(effort, "ultra" | "persistent" | CODEX_PERSISTENT_WIRE_EFFORT)
}

fn efforts(model: &UpstreamModel) -> Option<&ReasoningEffort> {
    model.generation.as_ref()?.reasoning.as_ref()?.effort.as_ref()
}

/// `readChatGPTSupportsDisabledReasoning`: whether a model takes the wire
/// effort of Codex's Persistent, if ChatGPT's catalog says so. The public list
/// of efforts leaves presets of clients out.
/// <https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/protocol/src/openai_models/reasoning_effort.rs#L36-L37>
pub fn chatgpt_supports_disabled_reasoning(kind: &str, model: &UpstreamModel) -> Result<Option<bool>> {
    let data = model.upstream_data.as_ref().filter(|_| kind == "chatgpt");
    let Some(flag) = data.and_then(|data| data.get("supportsDisabledReasoning")) else {
        return Ok(None);
    };
    let flag = flag.as_bool();
    ensure!(flag.is_some(), "Invalid supportsDisabledReasoning flag");
    Ok(flag)
}

/// `modelSupportsNativePersistent`, for an upstream of that kind.
pub fn supports_native_persistent(kind: &str, model: &UpstreamModel) -> Result<bool> {
    if !model.endpoints.has(ModelEndpoint::OpenaiResponses) {
        return Ok(false);
    }
    let is_persistent = |effort: &String| effort == CODEX_PERSISTENT_WIRE_EFFORT || effort == "persistent";
    let is_listed = efforts(model).is_some_and(|efforts| efforts.supported.iter().any(is_persistent));
    Ok(chatgpt_supports_disabled_reasoning(kind, model)? == Some(true) || is_listed)
}

fn default_effort(model: &UpstreamModel) -> Option<&str> {
    let effort = efforts(model)?.default.as_str();
    (!is_preset(effort)).then_some(effort)
}

/// The effort Codex's `/models` stands Ultra for: a list goes from the lowest
/// effort to the highest.
fn highest_effort(model: &UpstreamModel) -> Option<&str> {
    let mut supported = efforts(model)?.supported.iter().map(String::as_str);
    supported.rfind(|effort| *effort != "none" && !is_preset(effort))
}

/// `remapPersistentReasoningEffort`: the effort a model gets that does not
/// know Persistent.
pub fn remap_persistent_effort(payload: &mut JsonObject, candidate: &GatewayModelCandidate) -> Result<()> {
    let model = &candidate.model;
    let Some(reasoning) = payload.get("reasoning").and_then(Json::as_object) else {
        return Ok(());
    };
    if reasoning.get("effort").and_then(Json::as_str) != Some(CODEX_PERSISTENT_WIRE_EFFORT)
        || supports_native_persistent(&candidate.upstream.kind, model)?
    {
        return Ok(());
    }
    let effort = match &model.options.openai_responses_persistent_effort {
        PersistentEffort::Preset(EffortPreset::Off) => return Ok(()),
        PersistentEffort::Preset(EffortPreset::Default) => default_effort(model),
        PersistentEffort::Preset(EffortPreset::Highest) => highest_effort(model).or_else(|| default_effort(model)),
        PersistentEffort::Value(effort) => match string::trim(effort) {
            "" => return Ok(()),
            effort => Some(effort),
        },
    };
    let reasoning = match effort {
        Some(effort) => json_object!(..reasoning, "effort": effort),
        None => {
            let mut rest = reasoning.clone();
            rest.shift_remove("effort");
            rest
        }
    };
    if reasoning.is_empty() {
        payload.shift_remove("reasoning");
    } else {
        payload.set("reasoning", reasoning);
    }
    Ok(())
}
