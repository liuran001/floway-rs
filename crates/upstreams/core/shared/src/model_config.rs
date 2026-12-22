//! One operator-authored model row and its validation. Port of
//! `upstreams/core/shared/src/model-config.ts`.

use floway_json::read_finite;
use floway_json::string::trim;
use floway_pricing::{
    BillingMetric, ModelPricing, PricingEntry, canonicalize_selector, parse_non_negative_decimal_value,
};
use floway_protocols::decision::DecisionProtocol;
use floway_protocols::rerank::RerankProtocol;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::endpoints::{MODEL_KINDS, ModelEndpoint, ModelEndpoints, ModelKind};
use crate::error::ValidationError;
use crate::model::*;
use crate::options::{
    OptionOverridesError, UpstreamOptionOverrides, UpstreamOptionValues, validate_option_overrides_record,
};
use crate::url::validate_upstream_path;

/// `UpstreamModelConfig`: a manual row of an upstream's `config.models`, or
/// the read-only row that shows what the upstream itself emits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpstreamModelConfig {
    /// May disagree with the endpoints in rows of old; what runs follows the
    /// endpoints.
    pub kind: ModelKind,
    #[serde(default)]
    pub endpoints: ModelEndpoints,
    #[serde(rename = "display_name", default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<ModelLimits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<GenerationModelInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rerank_target: Option<RerankTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_target: Option<DecisionTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opaque_blob_compatibility_scope: Option<OpaqueBlobCompatibilityScope>,
    pub upstream_model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_model_id: Option<String>,
    /// The layer of this model over the upstream's options.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_overrides: Option<UpstreamOptionOverrides>,
}

impl UpstreamModelConfig {
    /// `publicModelId`: the id the model is exposed under.
    pub fn public_model_id(&self) -> &str {
        match trim(self.public_model_id.as_deref().unwrap_or_default()) {
            "" => &self.upstream_model_id,
            configured => configured,
        }
    }

    /// The model this row stands for, under an upstream with `overrides`. What
    /// only some vendors know of a model (targets and data of their own) is
    /// left to them.
    pub fn project(
        &self,
        defaults: &UpstreamOptionValues,
        overrides: &UpstreamOptionOverrides,
    ) -> Result<UpstreamModel, ValidationError> {
        let kind = self.endpoints.kind();
        let mut model = UpstreamModel {
            id: self.public_model_id().to_owned(),
            display_name: self.display_name.clone(),
            limits: self.limits.unwrap_or_default(),
            kind,
            pricing: self.pricing.clone(),
            generation: self.generation.clone().filter(|_| kind == ModelKind::Generation),
            endpoints: self.endpoints,
            options: defaults.resolve([Some(overrides), self.option_overrides.as_ref()])?,
            ..UpstreamModel::listed(&self.upstream_model_id)
        };
        if let Some(scope) = &self.opaque_blob_compatibility_scope {
            model.opaque_blob_compatibility_scope = scope.clone();
        }
        Ok(model)
    }
}

type Checked<T> = Result<T, ValidationError>;
type Object = Map<String, Value>;

fn malformed<T>(label: &str, reason: impl std::fmt::Display) -> Checked<T> {
    Err(ValidationError(format!("Malformed {label}: {reason}")))
}

pub fn object_field<'v>(value: &'v Value, label: &str) -> Checked<&'v Object> {
    value
        .as_object()
        .map_or_else(|| malformed(label, "must be an object"), Ok)
}

fn unknown_fields(object: &Object, known: &[&str], label: &str, what: &str) -> Checked<()> {
    let unknown = object.keys().filter(|key| !known.contains(&key.as_str()));
    let unknown: Vec<_> = unknown.map(String::as_str).collect();
    if unknown.is_empty() {
        return Ok(());
    }
    malformed(label, format_args!("unknown {what}: {}", unknown.join(", ")))
}

/// `value` as `JSON.stringify` prints it within a message.
fn shown(value: Option<&Value>) -> String {
    value.map_or_else(|| "undefined".to_owned(), Value::to_string)
}

/// `nonEmptyStringField`.
pub fn non_empty_string_field(value: Option<&Value>, label: &str) -> Checked<String> {
    match value.and_then(Value::as_str) {
        Some(text) if !trim(text).is_empty() => Ok(text.to_owned()),
        _ => malformed(label, "must be a non-empty string"),
    }
}

/// `optionalStringField`.
pub fn optional_string_field(value: Option<&Value>, label: &str) -> Checked<Option<String>> {
    match value {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => malformed(label, "must be a string"),
    }
}

/// `endpointsField`. An upstream-level fallback map may be empty.
pub fn endpoints_field(value: Option<&Value>, label: &str, allow_empty: bool) -> Checked<ModelEndpoints> {
    let entries = object_field(value.unwrap_or(&Value::Null), label)?;
    let mut endpoints = ModelEndpoints::NONE;
    for (key, metadata) in entries {
        let Some(endpoint) = ModelEndpoint::from_name(key) else {
            return malformed(label, format_args!("unsupported endpoint {key}"));
        };
        object_field(metadata, &format!("{label}.{key}"))?;
        endpoints.insert(endpoint);
    }
    if !allow_empty && endpoints.is_empty() {
        return malformed(label, "must declare at least one endpoint");
    }
    Ok(endpoints)
}

fn limits_field(value: Option<&Value>, label: &str) -> Checked<Option<ModelLimits>> {
    let Some(value) = value else { return Ok(None) };
    let record = object_field(value, label)?;
    let limit = |key: &str| match record.get(key) {
        None => Ok(None),
        Some(value) => match read_finite(value) {
            None => malformed(&format!("{label}.{key}"), "must be a finite number"),
            limit => Ok(limit),
        },
    };
    Ok(Some(ModelLimits {
        max_context_window_tokens: limit("max_context_window_tokens")?,
        max_prompt_tokens: limit("max_prompt_tokens")?,
        max_output_tokens: limit("max_output_tokens")?,
    }))
}

fn option_overrides_field(value: Option<&Value>, label: &str) -> Checked<Option<UpstreamOptionOverrides>> {
    let Some(value) = value else { return Ok(None) };
    match validate_option_overrides_record(value) {
        Ok(overrides) => Ok(Some(overrides)),
        Err(OptionOverridesError::NotObject) => malformed(label, "must be an object"),
        Err(OptionOverridesError::InvalidValue { id, reason }) => malformed(&format!("{label}.{id}"), reason),
        Err(OptionOverridesError::UnknownIds(ids)) => {
            malformed(label, format_args!("unknown option ids: {}", ids.join(", ")))
        }
    }
}

/// `pricingField`.
pub fn pricing_field(value: Option<&Value>, label: &str) -> Checked<Option<ModelPricing>> {
    let Some(value) = value else { return Ok(None) };
    let record = object_field(value, label)?;
    unknown_fields(record, &["entries"], label, "fields")?;
    let entries = record.get("entries").and_then(Value::as_array);
    let Some(entries) = entries.filter(|entries| !entries.is_empty()) else {
        return malformed(&format!("{label}.entries"), "must be a non-empty array");
    };
    let entries = entries.iter().enumerate().map(|(index, entry)| {
        let label = format!("{label}.entries[{index}]");
        let entry = object_field(entry, &label)?;
        unknown_fields(entry, &["selector", "rates"], &label, "fields")?;
        let selector = entry.get("selector");
        if let Some(selector) = selector {
            object_field(selector, &format!("{label}.selector"))?;
        }
        let selector =
            canonicalize_selector(selector).or_else(|error| malformed(&format!("{label}.selector"), error))?;
        let label = format!("{label}.rates");
        let stated = object_field(entry.get("rates").unwrap_or(&Value::Null), &label)?;
        let metrics = BillingMetric::ALL.map(BillingMetric::as_str);
        unknown_fields(stated, &metrics, &label, "metrics")?;
        let mut rates = Map::new();
        for metric in metrics {
            if let Some(rate) = stated.get(metric) {
                let rate = parse_non_negative_decimal_value(rate, &format!("{label}.{metric}"));
                let rate = rate.map_err(|error| ValidationError(error.to_string()))?;
                rates.insert(metric.to_owned(), Value::String(rate));
            }
        }
        Ok(PricingEntry {
            selector: (!selector.is_empty()).then(|| selector.to_json()),
            rates,
        })
    });
    let pricing = ModelPricing {
        entries: entries.collect::<Checked<_>>()?,
    };
    match pricing.compile() {
        Ok(_) => Ok(Some(pricing)),
        Err(error) => malformed(label, error),
    }
}

fn modalities_field(value: Option<&Value>, label: &str, allowed: &[Modality]) -> Checked<Vec<Modality>> {
    let Some(entries) = value.and_then(Value::as_array) else {
        return malformed(label, "must be an array");
    };
    let mut modalities = Vec::new();
    for entry in entries {
        let known = allowed
            .iter()
            .find(|modality| entry.as_str() == Some(modality.as_str()));
        let Some(modality) = known else {
            return malformed(label, format_args!("unknown modality {entry}"));
        };
        if !modalities.contains(modality) {
            modalities.push(*modality);
        }
    }
    if modalities.is_empty() {
        return malformed(label, "must have at least one modality");
    }
    Ok(modalities)
}

/// A flag whose `false` says the same as its absence.
fn true_field(object: &Object, key: &str, label: &str) -> Checked<Option<bool>> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::Bool(flag)) => Ok(flag.then_some(true)),
        Some(_) => malformed(&format!("{label}.{key}"), "must be a boolean"),
    }
}

fn effort_field(value: &Value, label: &str) -> Checked<ReasoningEffort> {
    let effort = object_field(value, label)?;
    let of_supported = format!("{label}.supported");
    let Some(entries) = effort.get("supported").and_then(Value::as_array) else {
        return malformed(&of_supported, "must be an array");
    };
    let mut supported: Vec<String> = Vec::new();
    for entry in entries {
        let Some(level) = entry.as_str().filter(|level| !level.is_empty()) else {
            return malformed(&of_supported, "every entry must be a non-empty string");
        };
        if level.to_lowercase() == "none" {
            let reasoning = label.trim_end_matches(".effort");
            return malformed(
                &of_supported,
                format_args!("\"none\" is declared via {reasoning}.can_disable"),
            );
        }
        if !supported.iter().any(|known| known == level) {
            supported.push(level.to_owned());
        }
    }
    if supported.is_empty() {
        return malformed(&of_supported, "must have at least one entry");
    }
    let of_default = format!("{label}.default");
    let default = effort.get("default").and_then(Value::as_str);
    let Some(default) = default.filter(|level| !level.is_empty()) else {
        return malformed(&of_default, "must be a non-empty string");
    };
    if !supported.iter().any(|known| known == default) {
        return malformed(
            &of_default,
            format_args!("{} not in effort.supported", shown(effort.get("default"))),
        );
    }
    Ok(ReasoningEffort {
        supported,
        default: default.to_owned(),
    })
}

fn reasoning_field(value: &Value, label: &str) -> Checked<Reasoning> {
    let record = object_field(value, label)?;
    let effort = record
        .get("effort")
        .map(|effort| effort_field(effort, &format!("{label}.effort")));
    let effort = effort.transpose()?;
    let budget_tokens = match record.get("budget_tokens") {
        None => None,
        Some(budget) => {
            let label = format!("{label}.budget_tokens");
            let budget = object_field(budget, &label)?;
            let bound = |key: &str| match budget.get(key) {
                None => Ok(None),
                Some(value) => match read_finite(value).filter(|bound| bound.fract() == 0.0 && *bound >= 0.0) {
                    None => malformed(&format!("{label}.{key}"), "must be a non-negative integer"),
                    bound => Ok(bound),
                },
            };
            let (min, max) = (bound("min")?, bound("max")?);
            if matches!((min, max), (Some(min), Some(max)) if max < min) {
                return malformed(&label, "max must be >= min");
            }
            Some(BudgetTokens { min, max })
        }
    };
    let adaptive = true_field(record, "adaptive", label)?;
    let can_disable = true_field(record, "can_disable", label)?;
    if effort.is_none() && budget_tokens.is_none() && adaptive.is_none() {
        return malformed(label, "must have at least one of effort, budget_tokens, adaptive");
    }
    Ok(Reasoning {
        effort,
        budget_tokens,
        adaptive,
        can_disable,
    })
}

/// `generationField`.
pub fn generation_field(value: Option<&Value>, label: &str) -> Checked<Option<GenerationModelInfo>> {
    let Some(value) = value else { return Ok(None) };
    let record = object_field(value, label)?;
    let modalities = match record.get("modalities") {
        None => None,
        Some(modalities) => {
            let label = format!("{label}.modalities");
            let modalities = object_field(modalities, &label)?;
            let all = [Modality::Text, Modality::Image, Modality::Audio];
            Some(Modalities {
                input: modalities_field(modalities.get("input"), &format!("{label}.input"), &all)?,
                output: modalities_field(modalities.get("output"), &format!("{label}.output"), &all[..2])?,
            })
        }
    };
    // `false` is a fact about the upstream here, so it stays.
    let image_detail_original = match record.get("image_detail_original") {
        None => None,
        Some(Value::Bool(flag)) => Some(*flag),
        Some(_) => return malformed(&format!("{label}.image_detail_original"), "must be a boolean"),
    };
    let reasoning = record.get("reasoning");
    let reasoning = reasoning.map(|reasoning| reasoning_field(reasoning, &format!("{label}.reasoning")));
    let info = GenerationModelInfo {
        modalities,
        image_detail_original,
        reasoning: reasoning.transpose()?,
    };
    Ok((info != GenerationModelInfo::default()).then_some(info))
}

fn kind_field(value: Option<&Value>, endpoints: ModelEndpoints, label: &str) -> Checked<ModelKind> {
    let Some(value) = value else {
        return Ok(endpoints.kind());
    };
    let kind = MODEL_KINDS
        .into_iter()
        .find(|kind| value.as_str() == Some(kind.as_str()));
    kind.map_or_else(
        || {
            let kinds = MODEL_KINDS.map(ModelKind::as_str).join(", ");
            malformed(label, format_args!("must be one of {kinds}"))
        },
        Ok,
    )
}

fn target_fields<P>(
    record: &Object,
    label: &str,
    what: &str,
    from_name: fn(&str) -> Option<P>,
) -> Checked<(P, Option<String>)> {
    let name = record.get("protocol");
    let Some(protocol) = name.and_then(Value::as_str).and_then(from_name) else {
        return malformed(
            &format!("{label}.protocol"),
            format_args!("unsupported {what} protocol {}", shown(name)),
        );
    };
    let path = record.get("path");
    let path = path.map(|path| validate_upstream_path(path, &format!("{label}.path")));
    Ok((protocol, path.transpose()?))
}

fn rerank_target_field(value: Option<&Value>, label: &str) -> Checked<Option<RerankTarget>> {
    let Some(value) = value else { return Ok(None) };
    let (protocol, path) = target_fields(object_field(value, label)?, label, "rerank", RerankProtocol::from_name)?;
    Ok(Some(RerankTarget { protocol, path }))
}

fn decision_target_field(value: Option<&Value>, label: &str) -> Checked<Option<DecisionTarget>> {
    let Some(value) = value else { return Ok(None) };
    let record = object_field(value, label)?;
    unknown_fields(record, &["protocol", "path"], label, "fields")?;
    let (protocol, path) = target_fields(record, label, "decision", DecisionProtocol::from_name)?;
    Ok(Some(DecisionTarget { protocol, path }))
}

/// `opaqueBlobCompatibilityScopeField`.
pub fn opaque_blob_compatibility_scope_field(
    value: Option<&Value>,
    label: &str,
) -> Checked<Option<OpaqueBlobCompatibilityScope>> {
    let Some(value) = value else { return Ok(None) };
    let record = object_field(value, label)?;
    unknown_fields(record, &["bindToUpstream", "key"], label, "fields")?;
    let Some(bind_to_upstream) = record.get("bindToUpstream").and_then(Value::as_bool) else {
        return malformed(&format!("{label}.bindToUpstream"), "must be a boolean");
    };
    let key = record.get("key");
    let key = key.map(|key| non_empty_string_field(Some(key), &format!("{label}.key")));
    Ok(Some(OpaqueBlobCompatibilityScope {
        bind_to_upstream,
        key: key.transpose()?,
    }))
}

fn model_field(value: &Value, label: &str) -> Checked<UpstreamModelConfig> {
    let record = object_field(value, label)?;
    let of = |field: &str| (record.get(field), format!("{label}.{field}"));
    let (value, at) = of("pricing");
    let pricing = pricing_field(value, &at)?;
    let (value, at) = of("endpoints");
    let endpoints = endpoints_field(value, &at, false)?;
    let (value, at) = of("kind");
    let kind = kind_field(value, endpoints, &at)?;
    let (value, at) = of("generation");
    let generation = generation_field(value, &at)?;
    let (value, at) = of("rerankTarget");
    let rerank_target = rerank_target_field(value, &at)?;
    let (value, at) = of("decisionTarget");
    let decision_target = decision_target_field(value, &at)?;
    if generation.is_some() && kind != ModelKind::Generation {
        return malformed(label, "generation field is only allowed when kind === 'generation'");
    }
    if let Some(modalities) = generation.as_ref().and_then(|info| info.modalities.as_ref()) {
        let reason = match validate_output_modalities(endpoints, &modalities.output) {
            Ok(()) => None,
            Err(OutputModalityViolation::MissingImageOutput) => {
                Some("OpenAI image endpoints require 'image' output modality")
            }
            Err(OutputModalityViolation::UnexpectedTextOutput) => {
                Some("OpenAI image-only endpoints cannot declare 'text' output modality")
            }
        };
        if let Some(reason) = reason {
            return malformed(&format!("{label}.generation.modalities.output"), reason);
        }
    }
    let effective = endpoints.kind();
    if effective == ModelKind::Rerank && rerank_target.is_none() {
        return malformed(label, "rerankTarget is required when endpoints select rerank");
    }
    if effective != ModelKind::Rerank && rerank_target.is_some() {
        return malformed(label, "rerankTarget is only allowed when endpoints select rerank");
    }
    if effective != ModelKind::Decision && decision_target.is_some() {
        return malformed(label, "decisionTarget is only allowed when endpoints select decision");
    }
    let (value, at) = of("display_name");
    let display_name = optional_string_field(value, &at)?;
    let (value, at) = of("limits");
    let limits = limits_field(value, &at)?;
    let (value, at) = of("opaqueBlobCompatibilityScope");
    let opaque_blob_compatibility_scope = opaque_blob_compatibility_scope_field(value, &at)?;
    let (value, at) = of("upstreamModelId");
    let upstream_model_id = non_empty_string_field(value, &at)?;
    let (value, at) = of("publicModelId");
    let public_model_id = optional_string_field(value, &at)?;
    let (value, at) = of("optionOverrides");
    let option_overrides = option_overrides_field(value, &at)?;
    Ok(UpstreamModelConfig {
        kind,
        endpoints,
        display_name,
        limits,
        pricing,
        generation,
        rerank_target,
        decision_target,
        opaque_blob_compatibility_scope,
        upstream_model_id,
        public_model_id,
        option_overrides,
    })
}

/// `modelsField`.
pub fn models_field(value: Option<&Value>, upstream_label: &str) -> Checked<Vec<UpstreamModelConfig>> {
    let Some(entries) = value.and_then(Value::as_array) else {
        return malformed(&format!("{upstream_label} upstream config"), "models must be an array");
    };
    let entries = entries.iter().enumerate();
    entries
        .map(|(index, entry)| model_field(entry, &format!("{upstream_label} models[{index}]")))
        .collect()
}
