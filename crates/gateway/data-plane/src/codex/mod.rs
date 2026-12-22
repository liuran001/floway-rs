//! The models as Codex lists them, for the handler of all model lists. Port of
//! `gateway/data-plane/src/codex/models.ts`.
//!
//! Codex replaces its bundled catalog with this one when it is signed in with
//! ChatGPT. The shape is its own `ModelsResponse`, not OpenAI's list. Each
//! model that can chat starts from the entry of the client's catalog that its
//! id matches, else from a bundled one, else from instructions made for it.

mod base_instructions;
mod catalog;
mod synthesize;

use std::collections::HashMap;

use anyhow::{Context as _, Result};
use floway_gateway_catalog::{
    AddressableIdEntry, AliasListing, InternalModel, ModelContribution, listed_real_models, load_model_listing,
    merge_aliases_into_models,
};
use floway_gateway_contracts::client_settings::select_codex_auto_approval_model;
use floway_gateway_runtime::ApiKeyCaller;
use floway_json::{Json, JsonObject, ObjectExt, json};
use floway_upstream_shared::model::supports_text_chat;

pub use catalog::{CodexCatalogs, CodexVersion};

use crate::pipelines::common::services::Environment;
use catalog::{BUNDLED, CodexClient};
use synthesize::{Source, synthesize_entry};

/// The entry of the client's catalog for a model id. The last segment comes
/// first, so that `openrouter/gpt-5.5/gpt-5.4` is `gpt-5.4`. A variant after a
/// colon, as OpenRouter has them, is a segment that no entry is named after.
fn entry_for<'c>(client: &'c CodexClient, id: &str) -> Option<&'c JsonObject> {
    let id = id.to_lowercase();
    let mut segments = id.rsplit(['/', ':']);
    segments.find_map(|slug| client.catalog.model(slug).or_else(|| BUNDLED.model(slug)))
}

/// `assembleCodexCatalog`.
fn assemble(
    client: &CodexClient,
    models: &[(InternalModel, Vec<ModelContribution>)],
    auto_approval_models: &[String],
) -> Result<Json> {
    let mut entries: Vec<JsonObject> = Vec::new();
    for (model, contributions) in models {
        if !supports_text_chat(model.kind, model.endpoints, model.generation.as_ref()) {
            continue;
        }
        let chat = contributions
            .iter()
            .filter(|contribution| contribution.model.supports_text_chat());
        let sources: Vec<Source<'_>> = chat.map(Source::new).collect::<Result<_>>()?;
        // A prefix or another name may hide the slug. The upstream's own id
        // helps if all of them serve the same model.
        let underlying = || {
            let id = sources.first()?.model.upstream_model_id.as_str();
            let is_same = !id.is_empty() && sources.iter().all(|source| source.model.upstream_model_id == id);
            entry_for(client, id).filter(|_| is_same)
        };
        let base = entry_for(client, &model.id).or_else(underlying);
        let entry = synthesize_entry(model, base, client, &sources);
        if !catalog::items(&entry, "input_modalities").is_empty() {
            entries.push(entry);
        }
    }
    // Codex asks the model at hand for the one that reviews, before it takes
    // its own default.
    // <https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/ext/guardian-reviewer/src/model.rs#L41-L55>
    let slugs = entries.iter().filter_map(|entry| entry.get("slug")?.as_str());
    let slugs: Vec<String> = slugs.map(str::to_owned).collect();
    let reviewer = select_codex_auto_approval_model(&slugs, auto_approval_models);
    let reviewer = reviewer.map_or(Json::Null, Json::from);
    for entry in &mut entries {
        entry.set("auto_review_model_override", &reviewer);
    }
    let entries = entries.into_iter().map(Json::from).collect();
    Ok(json!({ "models": Json::array(entries) }))
}

/// Every model that is listed, with what upstreams have under its id.
fn listed_models(
    repo: floway_gateway_repo::Ctx<'_>,
    caller: &ApiKeyCaller,
) -> Result<Vec<(InternalModel, Vec<ModelContribution>)>> {
    let (surfaces, aliases) = load_model_listing(repo, &caller.user, caller.api_key.upstream_ids.as_deref())?;
    let merged = merge_aliases_into_models(
        listed_real_models(&surfaces.caller),
        &AliasListing {
            aliases: &aliases,
            gateway: &surfaces.gateway,
            caller: &surfaces.caller,
            narrow_targets: true,
        },
    )?;
    let by_id: HashMap<&str, &AddressableIdEntry> = surfaces
        .caller
        .iter()
        .map(|entry| (entry.model.id.as_str(), entry))
        .collect();
    let with_contributions = |model: InternalModel| {
        let contributions = match &model.aliased_from {
            // The targets are those that the caller may use. One that only a
            // prefix reaches has no row of its own, but serves an alias.
            Some(alias) => {
                let ids = alias
                    .targets
                    .iter()
                    .filter_map(|target| target["target_model_id"].as_str());
                let entries = ids.filter_map(|id| by_id.get(id));
                entries.flat_map(|entry| &entry.contributions).cloned().collect()
            }
            None => {
                let entry = by_id.get(model.id.as_str()).filter(|entry| entry.listed);
                let entry = entry
                    .with_context(|| format!("Codex catalog model {} has no listed addressable entry", model.id))?;
                entry.contributions.clone()
            }
        };
        Ok((model, contributions))
    };
    merged.into_iter().map(with_contributions).collect()
}

/// `loadCodexCatalog`.
pub async fn load_codex_catalog(
    environment: &Environment,
    caller: ApiKeyCaller,
    version: CodexVersion,
) -> Result<Json> {
    let settings = caller.client_settings.clone();
    let (client, models) = tokio::join!(
        environment.codex_catalogs.resolve(&*environment.external, version),
        environment.repo.call(move |repo| listed_models(repo, &caller)),
    );
    let (client, models) = (client?, models?);
    assemble(&client, &models, &settings.codex_auto_approval_models.value)
}
