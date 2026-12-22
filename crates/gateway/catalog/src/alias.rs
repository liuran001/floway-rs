//! Aliases in listings. Port of `gateway/catalog/src/listing/alias.ts`.
//!
//! An alias announces what holds whichever target a request goes to: the
//! smallest limits, the common reasoning efforts, and nothing of what its rules
//! already decide. That is computed over the targets on any upstream, so that
//! everyone sees the same; what the caller may reach decides only whether they
//! see the alias. An alias named as a real model takes its place.

use std::collections::{HashMap, HashSet};

use anyhow::Context as _;
use floway_gateway_contracts::aliases::{AliasRules, AliasTarget, AnnouncedMetadata, compose_alias_display_name};
use floway_gateway_contracts::locale_compare;
use floway_gateway_contracts::public_models::AliasedFrom;
use floway_gateway_repo::model_aliases::ModelAliasRecord;
use floway_upstream_shared::endpoints::{ModelEndpoints, ModelKind};
use floway_upstream_shared::model::{
    BudgetTokens, GenerationModelInfo, Modalities, ModelLimits, OpaqueBlobCompatibilityScope, Reasoning,
    ReasoningEffort,
};
use serde_json::Value;

use crate::addressable::AddressableIdEntry;
use crate::merge::InternalModel;

pub struct AliasListing<'l> {
    pub aliases: &'l [ModelAliasRecord],
    pub gateway: &'l [AddressableIdEntry],
    pub caller: &'l [AddressableIdEntry],
    /// Whether to leave out the targets the caller cannot reach. Only the
    /// administrator's dashboard shows them all, for editing.
    pub narrow_targets: bool,
}

/// The targets of an alias, which the repository keeps as they were written.
pub(crate) fn targets_of(alias: &ModelAliasRecord) -> anyhow::Result<Vec<AliasTarget>> {
    let targets = alias.targets.as_array().into_iter().flatten();
    let targets = targets.map(|target| serde_json::from_value(target.clone()));
    let targets: Result<_, _> = targets.collect();
    targets.with_context(|| format!("model_aliases.targets are malformed for id={}", alias.id))
}

/// `intersectField`: what `merge` makes of a field that everyone states.
fn intersect<S, R, M>(
    items: &[S],
    pick: impl Fn(&S) -> Option<R>,
    merge: impl FnOnce(Vec<R>) -> Option<M>,
) -> Option<M> {
    let picked: Vec<R> = items.iter().map(pick).collect::<Option<_>>()?;
    if picked.is_empty() { None } else { merge(picked) }
}

/// `intersectArrays`, in the order of the first.
fn common<T: PartialEq + Clone>(lists: &[&Vec<T>]) -> Vec<T> {
    let Some((first, rest)) = lists.split_first() else {
        return Vec::new();
    };
    let in_all = |value: &&T| rest.iter().all(|list| list.contains(value));
    first.iter().filter(in_all).cloned().collect()
}

/// `effectiveGenerationForIntersection`: without what the rules decide.
fn left_to_the_caller(generation: &GenerationModelInfo, rules: &AliasRules) -> Option<GenerationModelInfo> {
    let mut generation = generation.clone();
    if let (Some(rules), Some(reasoning)) = (&rules.reasoning, &mut generation.reasoning) {
        if rules.effort.is_some() {
            reasoning.effort = None;
        }
        if rules.budget_tokens.is_some() {
            reasoning.budget_tokens = None;
        }
        if rules.adaptive == Some(true) {
            reasoning.adaptive = None;
        }
        if reasoning.effort.is_none() && reasoning.budget_tokens.is_none() && reasoning.adaptive != Some(true) {
            generation.reasoning = None;
            return (!generation.is_empty()).then_some(generation);
        }
    }
    Some(generation)
}

fn smallest(values: Vec<f64>) -> Option<f64> {
    values.into_iter().reduce(f64::min)
}

fn intersect_reasoning(all: Vec<&Reasoning>) -> Option<Reasoning> {
    let effort = |reasoning: &&Reasoning| reasoning.effort.clone();
    let effort = intersect(&all, effort, |efforts| {
        let supported = common(&efforts.iter().map(|effort| &effort.supported).collect::<Vec<_>>());
        let agreed = &efforts[0].default;
        let is_agreed = efforts.iter().all(|effort| effort.default == *agreed) && supported.contains(agreed);
        let default = if is_agreed {
            agreed.clone()
        } else {
            supported.first()?.clone()
        };
        Some(ReasoningEffort { supported, default })
    });
    let budget_tokens = |reasoning: &&Reasoning| reasoning.budget_tokens;
    let budget_tokens = intersect(&all, budget_tokens, |budgets| {
        let min = intersect(&budgets, |budget| budget.min, |all| all.into_iter().reduce(f64::max))?;
        let max = intersect(&budgets, |budget| budget.max, smallest)?;
        (min <= max).then_some(BudgetTokens {
            min: Some(min),
            max: Some(max),
        })
    });
    let adaptive = intersect(&all, |reasoning| reasoning.adaptive, |_| Some(true));
    if effort.is_none() && budget_tokens.is_none() && adaptive.is_none() {
        return None;
    }
    Some(Reasoning {
        effort,
        budget_tokens,
        adaptive,
        can_disable: intersect(&all, |reasoning| reasoning.can_disable, |_| Some(true)),
    })
}

fn intersect_generation(all: &[GenerationModelInfo]) -> Option<GenerationModelInfo> {
    let all: Vec<&GenerationModelInfo> = all.iter().collect();
    let modalities = |generation: &&GenerationModelInfo| generation.modalities.clone();
    let result = GenerationModelInfo {
        modalities: intersect(&all, modalities, |modalities| {
            let input = common(
                &modalities
                    .iter()
                    .map(|modalities| &modalities.input)
                    .collect::<Vec<_>>(),
            );
            let output = common(
                &modalities
                    .iter()
                    .map(|modalities| &modalities.output)
                    .collect::<Vec<_>>(),
            );
            (!input.is_empty() && !output.is_empty()).then_some(Modalities { input, output })
        }),
        image_detail_original: intersect(
            &all,
            |generation| generation.image_detail_original,
            |answers| Some(answers.into_iter().all(|answer| answer)),
        ),
        reasoning: intersect(&all, |generation| generation.reasoning.as_ref(), intersect_reasoning),
    };
    (!result.is_empty()).then_some(result)
}

type Available<'l> = [(&'l AliasTarget, &'l InternalModel)];

/// `computeAutomaticMetadata`.
fn common_metadata(available: &Available<'_>, kind: ModelKind) -> (ModelLimits, Option<GenerationModelInfo>) {
    let limits: Vec<ModelLimits> = available.iter().map(|(_, model)| model.limits).collect();
    let limits = ModelLimits {
        max_output_tokens: intersect(&limits, |limits| limits.max_output_tokens, smallest),
        max_context_window_tokens: intersect(&limits, |limits| limits.max_context_window_tokens, smallest),
        max_prompt_tokens: intersect(&limits, |limits| limits.max_prompt_tokens, smallest),
    };
    if kind != ModelKind::Generation {
        return (limits, None);
    }
    let generations = available
        .iter()
        .map(|(target, model)| left_to_the_caller(model.generation.as_ref()?, &target.rules));
    let generations: Option<Vec<_>> = generations.collect();
    (limits, generations.and_then(|all| intersect_generation(&all)))
}

/// `commonOpaqueBlobCompatibilityScope`.
fn common_scope(available: &Available<'_>) -> OpaqueBlobCompatibilityScope {
    let mut scopes = available
        .iter()
        .map(|(_, model)| &model.opaque_blob_compatibility_scope);
    match scopes.next() {
        Some(scope) if scopes.all(|other| other == scope) => scope.clone(),
        _ => OpaqueBlobCompatibilityScope {
            bind_to_upstream: true,
            key: None,
        },
    }
}

/// `synthesizeOne`: `None` when no target is served, or none to the caller.
fn synthesize(
    alias: &ModelAliasRecord,
    gateway: &HashMap<&str, &InternalModel>,
    caller: &HashSet<&str>,
    narrow_targets: bool,
) -> anyhow::Result<Option<InternalModel>> {
    let targets = targets_of(alias)?;
    let available = targets.iter().filter_map(|target| {
        let model = *gateway.get(target.target_model_id.as_str())?;
        (model.kind == alias.kind).then_some((target, model))
    });
    let available: Vec<_> = available.collect();
    let reaches = |target: &AliasTarget| caller.contains(target.target_model_id.as_str());
    if !available.iter().any(|(target, _)| reaches(target)) {
        return Ok(None);
    }

    let (limits, generation) = common_metadata(&available, alias.kind);
    let announced: Option<AnnouncedMetadata> = alias
        .announced_metadata
        .clone()
        .map(serde_json::from_value)
        .transpose()
        .with_context(|| format!("model_aliases.announced_metadata_json is malformed for id={}", alias.id))?;
    let announced = announced.unwrap_or_default();
    let stored = alias.targets.as_array().into_iter().flatten().zip(&targets);
    let shown = stored.filter(|(_, target)| !narrow_targets || reaches(target));
    let shown: Vec<Value> = shown.map(|(stored, _)| stored.clone()).collect();
    Ok(Some(InternalModel {
        id: alias.name.clone(),
        display_name: Some(match (&alias.display_name, targets.as_slice()) {
            (Some(name), _) => name.clone(),
            (None, [target]) => compose_alias_display_name(&target.target_model_id, &target.rules),
            (None, _) => alias.name.clone(),
        }),
        owned_by: None,
        created: None,
        limits: announced.limits.unwrap_or(limits),
        kind: alias.kind,
        endpoints: available
            .iter()
            .fold(ModelEndpoints::NONE, |all, (_, model)| all.union(model.endpoints)),
        // Rates of several targets have no common value.
        pricing: match available.as_slice() {
            [(_, model)] => model.pricing.clone(),
            _ => None,
        },
        generation: announced.generation.or(generation),
        opaque_blob_compatibility_scope: common_scope(&available),
        aliased_from: Some(AliasedFrom {
            selection: alias.selection,
            targets: shown,
        }),
    }))
}

/// `mergeAliasesIntoModels`: the real models, then the aliases that are
/// listed. Hidden ones still resolve.
pub fn merge_aliases_into_models(
    mut models: Vec<InternalModel>,
    listing: &AliasListing<'_>,
) -> anyhow::Result<Vec<InternalModel>> {
    let visible = listing.aliases.iter().filter(|alias| alias.visible_in_models_list);
    let mut visible: Vec<&ModelAliasRecord> = visible.collect();
    if visible.is_empty() {
        return Ok(models);
    }
    visible.sort_by(|left, right| {
        let order = left.sort_order.cmp(&right.sort_order);
        order.then_with(|| locale_compare(&left.name, &right.name))
    });
    let gateway = listing.gateway.iter();
    let gateway = gateway.map(|entry| (entry.model.id.as_str(), &entry.model)).collect();
    let caller = listing.caller.iter().map(|entry| entry.model.id.as_str()).collect();
    let mut aliases = Vec::new();
    for alias in visible {
        aliases.extend(synthesize(alias, &gateway, &caller, listing.narrow_targets)?);
    }
    let names: HashSet<&str> = aliases.iter().map(|alias| alias.id.as_str()).collect();
    models.retain(|model| !names.contains(model.id.as_str()));
    models.extend(aliases);
    Ok(models)
}
