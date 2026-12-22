//! One model of a Codex catalog. Port of
//! `gateway/data-plane/src/codex/synthesize.ts`.
//!
//! An entry of the client's catalog keeps its instructions and the fields
//! Floway does not know. Floway's own metadata decides on identity, service
//! tiers that are priced, inputs, reasoning levels and the context window.

use std::sync::LazyLock;

use anyhow::Result;
use floway_gateway_catalog::{InternalModel, ModelContribution};
use floway_json::string::trim;
use floway_json::{Json, JsonObject, ObjectExt, json, json_object};
use floway_upstream_shared::endpoints::ModelEndpoint;
use floway_upstream_shared::model::{GenerationModelInfo, Modality, ReasoningEffort, UpstreamModel};
use floway_upstream_shared::options::{EffortPreset, PersistentEffort};

use super::base_instructions::synthesized_base_instructions;
use super::catalog::{CodexClient, PersistentProfile, items, named};
use crate::pipelines::chat::openai_responses::persistent_effort::{
    CODEX_PERSISTENT_WIRE_EFFORT, chatgpt_supports_disabled_reasoning, supports_native_persistent,
};

/// The context window of a model whose provider names no limit. Operators can
/// state one.
const DEFAULT_CONTEXT_WINDOW: f64 = 128_000.0;

/// Tools of the client that Codex's instructions for Persistent refer to.
/// <https://github.com/openai/codex/blob/58a34cdec07973026e933ce8ee6d436df11d22b9/codex-rs/core/src/tools/spec_plan.rs#L1610-L1745>
const PERSISTENT_TOOLS: [&str; 3] = ["clock", "send_message_to_user_async", "request_user_input_async"];

/// A model that no entry is known of, with the fields older clients read.
/// <https://github.com/openai/codex/blob/15fd656ddb55bd82a208fb9f00681880523f5260/codex-rs/protocol/src/openai_models.rs#L404-L511>
/// <https://github.com/openai/codex/blob/15fd656ddb55bd82a208fb9f00681880523f5260/codex-rs/protocol/src/openai_models.rs#L838-L943>
/// <https://github.com/openai/codex/blob/7ca611348db9446711ed16ed81c84095e3721cee/codex-rs/protocol/src/openai_models.rs#L283-L337>
static BASELINE: LazyLock<JsonObject> = LazyLock::new(|| {
    json_object!(
        "slug": "",
        "description": "",
        "truncation_policy": json!({ "mode": "tokens", "limit": 10_000_u64 }),
        "input_modalities": json!(["text"]),
        "supports_image_detail_original": false,
        "web_search_tool_type": "text",
        "supports_parallel_tool_calls": true,
        "supported_reasoning_levels": json!([]),
        // Codex chooses its local tools for agents by this version.
        // <https://github.com/openai/codex/blob/29eb79e9866b3262a777fdf8195c1b9e63684c91/codex-rs/core/src/session/mod.rs#L5046-L5057>
        "multi_agent_version": "v2",
        "shell_type": "shell_command",
        // As the flagships have it, since the instructions speak of
        // `functions.exec` and `ALL_TOOLS`. `apply_patch` is then a tool
        // within `exec` and not one beside it. `supports_search_tool` stays
        // false: with it Codex sends `tool_search` and tools with
        // `defer_loading`, which other models do not know and Floway's
        // translation of Responses refuses.
        // <https://github.com/openai/codex/blob/2d42293d1d32079068f1e4ed8aa70fdbf146ec01/codex-rs/protocol/src/openai_models.rs#L509-L514>
        // <https://github.com/openai/codex/blob/2d42293d1d32079068f1e4ed8aa70fdbf146ec01/codex-rs/core/src/tools/spec_plan.rs#L268-L276>
        // <https://github.com/openai/codex/blob/2d42293d1d32079068f1e4ed8aa70fdbf146ec01/codex-rs/core/src/tools/spec_plan.rs#L397-L403>
        // <https://github.com/openai/codex/blob/2d42293d1d32079068f1e4ed8aa70fdbf146ec01/codex-rs/core/src/tools/spec_plan.rs#L863-L873>
        // <https://github.com/openai/codex/blob/2d42293d1d32079068f1e4ed8aa70fdbf146ec01/codex-rs/core/src/tools/spec_plan.rs#L1407-L1410>
        "tool_mode": "code_mode_only",
        "supports_search_tool": false,
        // The instructions say how skills, plugins and apps are used. Without
        // these Codex would say it again.
        // <https://github.com/openai/codex/blob/2d42293d1d32079068f1e4ed8aa70fdbf146ec01/codex-rs/protocol/src/openai_models.rs#L450-L455>
        "include_skills_usage_instructions": false,
        "include_plugin_usage_instructions": false,
        "include_apps_usage_instructions": false,
        "support_verbosity": false,
        "default_verbosity": Json::Null,
        "supported_in_api": true,
        // Clients of today send the parameter unless this says not to; the
        // older `supports_reasoning_summaries` does not stop them.
        // <https://github.com/openai/codex/blob/15fd656ddb55bd82a208fb9f00681880523f5260/codex-rs/core/src/client.rs#L873-L887>
        "supports_reasoning_summary_parameter": false,
        "supports_reasoning_summaries": false,
        "apply_patch_tool_type": "freeform",
        "default_reasoning_summary": "none",
        "model_messages": json!({ "instructions_template": "" }),
        "experimental_supported_tools": json!([]),
        "additional_speed_tiers": json!([]),
        "service_tiers": json!([]),
        "priority": 0_u64,
        "visibility": "list",
        "availability_nux": Json::Null,
        "upgrade": Json::Null,
        // Codex then derives the threshold from the window in use, which the
        // user may have set.
        // <https://github.com/openai/codex/blob/15fd656ddb55bd82a208fb9f00681880523f5260/codex-rs/protocol/src/openai_models.rs#L524-L537>
        "auto_compact_token_limit": Json::Null,
        "context_window": DEFAULT_CONTEXT_WINDOW,
    )
});

fn efforts(generation: Option<&GenerationModelInfo>) -> Option<&ReasoningEffort> {
    generation?.reasoning.as_ref()?.effort.as_ref()
}

fn reads(generation: Option<&GenerationModelInfo>, modality: Modality) -> bool {
    let modalities = generation.and_then(|generation| generation.modalities.as_ref());
    modalities.is_some_and(|modalities| modalities.input.contains(&modality))
}

/// `CodexModelSource`: what an upstream has under the id of a model.
pub struct Source<'m> {
    pub model: &'m UpstreamModel,
    /// Whether the upstream declared its choices itself. The levels of an
    /// entry then do not stand in for those it has not.
    declares_choices: bool,
    has_persistent: bool,
    maps_persistent: bool,
}

impl<'m> Source<'m> {
    pub fn new(contribution: &'m ModelContribution) -> Result<Self> {
        let (kind, model) = (&contribution.upstream.kind, &*contribution.model);
        let has_persistent = supports_native_persistent(kind, model)?;
        let is_mapped = match &model.options.openai_responses_persistent_effort {
            PersistentEffort::Value(effort) => !trim(effort).is_empty(),
            PersistentEffort::Preset(preset) => *preset != EffortPreset::Off,
        };
        Ok(Self {
            model,
            declares_choices: chatgpt_supports_disabled_reasoning(kind, model)?.is_some(),
            has_persistent,
            maps_persistent: !has_persistent && is_mapped,
        })
    }

    /// Whether the upstream takes a level that the public list has.
    fn takes(&self, effort: &str) -> bool {
        match efforts(self.model.generation.as_ref()) {
            Some(efforts) => efforts.supported.iter().any(|known| known == effort),
            None => !self.declares_choices,
        }
    }
}

/// `deriveServiceTiers`: every tier that is priced apart. Codex names a slash
/// command after a tier (`priority`, called `Fast`, is `/fast`), so what the
/// model's entry says of it comes first, then what the catalog says.
/// <https://github.com/openai/codex/blob/be2951ea34f0d295ed0becf97079f92fa5f6950e/codex-rs/tui/src/chatwidget/service_tiers.rs#L76-L104>
fn service_tiers(model: &InternalModel, of_entry: &[Json], client: &CodexClient) -> Vec<Json> {
    let entries = model.pricing.iter().flat_map(|pricing| &pricing.entries);
    let mut ids: Vec<&str> = Vec::new();
    for id in entries.filter_map(|entry| entry.selector.as_ref()?.get("serviceTier")?.as_str()) {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let describe = |id: &str| {
        // The last of an entry, the first of the catalog.
        let known = named(of_entry.iter().rev(), "id", id).or_else(|| client.catalog.tier(id));
        known
            .cloned()
            .unwrap_or_else(|| json!({ "id": id, "name": id, "description": "" }))
    };
    ids.into_iter().map(describe).collect()
}

fn effort_of(level: &Json) -> Option<&str> {
    level.get("effort").and_then(Json::as_str)
}

fn level(effort: &str) -> Json {
    json!({ "effort": effort, "description": "" })
}

fn has_level(levels: &[Json], effort: &str) -> bool {
    named(levels.iter(), "effort", effort).is_some()
}

/// `applyReasoning`. Codex's catalog knows presets only; Floway makes budgets
/// or adaptive thinking of them when they are asked for. Returns what the
/// client knows of Persistent if Floway stands in for it upstream.
/// <https://github.com/openai/codex/blob/f66d793a2d78287c8c28a5f41f39c58ac49bcc25/codex-rs/protocol/src/openai_models.rs#L356-L357>
fn apply_reasoning<'c>(
    entry: &mut JsonObject,
    model: &InternalModel,
    sources: &[Source<'_>],
    client: &'c CodexClient,
    is_compatible: bool,
) -> Option<&'c PersistentProfile> {
    let of_entry = items(entry, "supported_reasoning_levels").to_vec();
    let registry = efforts(model.generation.as_ref());
    // What an alias announces is what its targets and rules leave. The entry
    // cannot bring back a choice that an alias or an upstream left out.
    let inherits = model.aliased_from.is_none() && !sources.iter().any(|source| source.declares_choices);
    let levels: Vec<Json> = match registry {
        Some(efforts) => {
            let reasoning = model
                .generation
                .as_ref()
                .and_then(|generation| generation.reasoning.as_ref());
            let can_disable = reasoning.is_some_and(|reasoning| reasoning.can_disable == Some(true));
            let none = can_disable.then(|| level("none"));
            none.into_iter()
                .chain(efforts.supported.iter().map(|effort| level(effort)))
                .collect()
        }
        None if inherits => of_entry.clone(),
        None => Vec::new(),
    };
    // <https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/protocol/src/openai_models/reasoning_effort.rs#L9-L39>
    let on_wire = |effort: &&str| !matches!(*effort, "ultra" | "persistent");
    let wire: Vec<&str> = levels.iter().filter_map(effort_of).filter(on_wire).collect();
    // The public list may be the first upstream's. Codex resolves Ultra before
    // a request is routed, so what it stands for has to work on all of them.
    let is_thinking = |effort: &&str| {
        !matches!(*effort, "none" | CODEX_PERSISTENT_WIRE_EFFORT) && sources.iter().all(|source| source.takes(effort))
    };
    let thinking: Vec<&str> = wire.iter().copied().filter(is_thinking).collect();

    // Older clients of the second version always send Max for Ultra. From
    // 0.151.0 Codex reads the mapping of a model and knows Persistent.
    // <https://github.com/openai/codex/blob/rust-v0.150.0/codex-rs/core/src/client.rs#L179-L184>
    // <https://github.com/openai/codex/blob/rust-v0.151.0/codex-rs/core/src/client.rs#L182-L215>
    let is_legacy = !client.version.meets("0.151.0");
    let ultra_effort = if is_legacy {
        thinking.iter().find(|effort| **effort == "max")
    } else {
        thinking.last()
    };
    // Only the catalog of the very version can tell that it knows Ultra.
    let ultra = ultra_effort.zip(client.ultra.as_ref());

    let is_pinned = |target: &serde_json::Value| target.pointer("/rules/reasoning/effort").is_some();
    let pins_effort = model
        .aliased_from
        .as_ref()
        .is_some_and(|alias| alias.targets.iter().any(is_pinned));

    // Persistent takes a Responses upstream that knows it on every way the
    // request may go. Operators can map it to another effort elsewhere.
    // <https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/protocol/src/openai_models/reasoning_effort.rs#L9-L39>
    let may_persist = !pins_effort && !sources.is_empty();
    let is_native = may_persist
        && !is_legacy
        && is_compatible
        && model.endpoints.has(ModelEndpoint::OpenaiResponses)
        && sources.iter().all(|source| source.has_persistent);
    let mapped_profile = client.persistent.as_ref().filter(|_| {
        may_persist
            && !is_native
            && sources.iter().any(|source| source.maps_persistent)
            && sources
                .iter()
                .all(|source| source.has_persistent || source.maps_persistent)
    });
    let is_persistent = is_native || mapped_profile.is_some();

    let is_supported = |level: &&Json| match effort_of(level) {
        Some("ultra") => ultra.is_some(),
        Some("persistent") => is_persistent,
        _ => true,
    };
    let mut supported: Vec<Json> = levels.iter().filter(is_supported).cloned().collect();
    if let Some((_, ultra)) = ultra
        && !has_level(&supported, "ultra")
    {
        supported.push(ultra.clone());
    }
    if is_persistent && !has_level(&supported, "persistent") {
        let known = named(of_entry.iter(), "effort", "persistent");
        let known = known.or(client.persistent.as_ref().map(|profile| &profile.reasoning_level));
        supported.push(known.cloned().unwrap_or_else(|| level("persistent")));
    }
    entry.set("supported_reasoning_levels", supported.clone());

    if let Some((ultra_effort, _)) = ultra {
        if !entry.contains_key("multi_agent_version") {
            entry.set("multi_agent_version", "v2");
        }
        // Null has Codex try Max and then the last level before Ultra. That is
        // kept only if it is an effort the model thinks with.
        let mapped = match entry.get("multi_agent_reasoning_effort") {
            Some(Json::Null) => wire.iter().copied().find(|effort| *effort == "max").or_else(|| {
                let mut efforts = supported.iter().filter_map(effort_of);
                efforts.rfind(|effort| *effort != "ultra")
            }),
            mapped => mapped.and_then(Json::as_str),
        };
        if is_legacy || !mapped.is_some_and(|mapped| thinking.contains(&mapped)) {
            entry.set("multi_agent_reasoning_effort", *ultra_effort);
        }
    }

    if let Some(efforts) = registry {
        entry.set("default_reasoning_level", efforts.default.as_str());
    }
    if let Some(preferred) = entry.get("default_reasoning_level").and_then(Json::as_str)
        && !(supported.is_empty() && preferred == "none")
        && !has_level(&supported, preferred)
    {
        let first = wire.first().map_or(Json::Null, |effort| Json::from(*effort));
        entry.set("default_reasoning_level", first);
    }
    mapped_profile
}

/// The instructions and the tools of a model that Floway stands in for
/// Persistent on.
fn add_persistent(entry: &mut JsonObject, profile: &PersistentProfile) {
    let messages = entry.get("model_messages").and_then(Json::as_object);
    let mut messages = messages.cloned().unwrap_or_default();
    for (name, value) in [
        ("persistent_instructions", &profile.instructions),
        ("persistent_turn_budget", &profile.turn_budget),
    ] {
        if let Some(value) = value {
            messages.set(name, value);
        }
    }
    entry.set("model_messages", messages);
    let tools = items(entry, "experimental_supported_tools").iter();
    let mut tools: Vec<Json> = tools.filter(|tool| tool.as_str().is_some()).cloned().collect();
    for tool in PERSISTENT_TOOLS {
        if !tools.iter().any(|known| known.as_str() == Some(tool)) {
            tools.push(tool.into());
        }
    }
    entry.set("experimental_supported_tools", tools);
}

/// `synthesizeCatalogEntry`, from the entry `candidate` of the client's
/// catalog if its version is new enough for it.
pub fn synthesize_entry(
    model: &InternalModel,
    candidate: Option<&JsonObject>,
    client: &CodexClient,
    sources: &[Source<'_>],
) -> JsonObject {
    let minimum = candidate.and_then(|candidate| candidate.get("minimal_client_version"));
    let is_compatible = minimum
        .and_then(Json::as_str)
        .is_none_or(|minimum| client.version.meets(minimum));
    let base = candidate.filter(|_| is_compatible);
    let mut entry = base.unwrap_or(&BASELINE).clone();
    // From 0.147.0 Codex reads `model_messages.instructions_template` instead.
    // <https://github.com/openai/codex/blob/df72fdb415ee7d21b19aaf3d0e8f30101273273d/codex-rs/protocol/src/openai_models.rs#L633-L685>
    entry.shift_remove("base_instructions");

    // An alias announces its own inputs and its own original detail.
    let direct = if model.aliased_from.is_none() {
        Some(sources)
    } else {
        None
    };
    let generation = model.generation.as_ref();
    let hears = |endpoints: floway_upstream_shared::endpoints::ModelEndpoints, generation| {
        endpoints.has(ModelEndpoint::OpenaiResponses) && reads(generation, Modality::Audio)
    };
    let takes_audio = client.accepts_audio
        && hears(model.endpoints, generation)
        && direct.is_none_or(|sources| {
            let mut models = sources.iter().map(|source| source.model);
            models.all(|model| hears(model.endpoints, model.generation.as_ref()))
        });
    let input: Vec<Json> = match generation.and_then(|generation| generation.modalities.as_ref()) {
        Some(modalities) => modalities
            .input
            .iter()
            .map(|modality| Json::from(modality.as_str()))
            .collect(),
        None => match entry.get("input_modalities").and_then(Json::as_array) {
            Some(input) => input.to_vec(),
            None => vec!["text".into()],
        },
    };
    let is_taken = |modality: &Json| takes_audio || modality.as_str() != Some("audio");
    let input: Vec<Json> = input.into_iter().filter(is_taken).collect();
    let has_image = input.iter().any(|modality| modality.as_str() == Some("image"));
    let takes_original = |generation: Option<&GenerationModelInfo>| {
        generation.is_some_and(|generation| generation.image_detail_original == Some(true))
    };
    let takes_original = match direct {
        Some(sources) if !sources.is_empty() => sources
            .iter()
            .all(|source| takes_original(source.model.generation.as_ref())),
        _ => takes_original(generation),
    };

    let limits = [model.limits.max_context_window_tokens, model.limits.max_prompt_tokens];
    let window = match limits.into_iter().flatten().reduce(f64::min) {
        Some(limit) => Json::from(limit),
        None => {
            let known = entry.get("context_window").filter(|window| !window.is_null());
            known.cloned().unwrap_or_else(|| DEFAULT_CONTEXT_WINDOW.into())
        }
    };
    let tiers = service_tiers(model, items(&entry, "service_tiers"), client);
    let is_fast = named(tiers.iter(), "id", "priority").is_some();
    let name = match &model.display_name {
        Some(name) => Json::from(name.as_str()),
        None => {
            let known = entry.get("display_name").filter(|name| !name.is_null());
            known.cloned().unwrap_or_else(|| model.id.as_str().into())
        }
    };
    entry.set("slug", model.id.as_str());
    entry.set("display_name", name);
    entry.set("input_modalities", input);
    entry.set("supports_image_detail_original", takes_original);
    entry.set(
        "web_search_tool_type",
        if has_image { "text_and_image" } else { "text" },
    );
    entry.set("service_tiers", tiers);
    entry.set(
        "additional_speed_tiers",
        if is_fast { json!(["fast"]) } else { json!([]) },
    );
    entry.set("context_window", &window);
    entry.set("max_context_window", window);

    let mapped_profile = apply_reasoning(&mut entry, model, sources, client, is_compatible);
    if base.is_none() {
        let name = model.display_name.as_ref().unwrap_or(&model.id);
        let instructions = synthesized_base_instructions(&model.id, name);
        entry.set("model_messages", json!({ "instructions_template": instructions }));
    }
    let has_own = base.is_some_and(|base| has_level(items(base, "supported_reasoning_levels"), "persistent"));
    if let Some(profile) = mapped_profile.filter(|_| !has_own) {
        add_persistent(&mut entry, profile);
    }
    entry
}
