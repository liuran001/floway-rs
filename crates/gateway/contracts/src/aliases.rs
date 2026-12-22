//! An alias is a named virtual model that stands for one of several target
//! models, with rules laid over the request on its way there. Port of
//! `gateway/contracts/src/aliases.ts`.

use floway_upstream_shared::js_number;
use floway_upstream_shared::model::{GenerationModelInfo, ModelLimits};
use serde::{Deserialize, Serialize};

/// The order targets are tried in. Later ones are what earlier ones fail over
/// to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AliasSelection {
    Random,
    FirstAvailable,
}

impl AliasSelection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Random => "random",
            Self::FirstAvailable => "first-available",
        }
    }
}

/// `AliasRules`: what replaces the request's own values. The words are the
/// upstream's; Floway forwards any.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AliasRules {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<AliasReasoningRules>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<String>,
    #[serde(default, rename = "serviceTier", skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AliasReasoningRules {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, with = "js_number", skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adaptive: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AliasTarget {
    pub target_model_id: String,
    pub rules: AliasRules,
}

/// What the operator announces of an alias instead of what its targets have in
/// common. Each block replaces the computed one as a whole.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AnnouncedMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<ModelLimits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<GenerationModelInfo>,
}

/// `formatAliasRulesInline`: the rules in a line, empty when there are none.
pub fn format_alias_rules_inline(rules: &AliasRules) -> String {
    let mut parts = Vec::new();
    if let Some(reasoning) = &rules.reasoning {
        parts.extend(reasoning.effort.as_ref().map(|effort| format!("{effort} effort")));
        let budget = reasoning.budget_tokens;
        parts.extend(budget.map(|tokens| format!("{}tok budget", floway_json::js_number(tokens))));
        parts.extend(reasoning.adaptive.map(|adaptive| match adaptive {
            true => "adaptive".to_owned(),
            false => "non-adaptive".to_owned(),
        }));
        parts.extend(reasoning.summary.as_ref().map(|summary| format!("summary: {summary}")));
    }
    parts.extend(
        rules
            .verbosity
            .as_ref()
            .map(|verbosity| format!("{verbosity} verbosity")),
    );
    parts.extend(rules.service_tier.as_ref().map(|tier| format!("{tier} tier")));
    parts.join(", ")
}

/// `composeAliasDisplayName`: the name of an alias with a single target.
pub fn compose_alias_display_name(target_model_id: &str, rules: &AliasRules) -> String {
    match format_alias_rules_inline(rules) {
        inline if inline.is_empty() => target_model_id.to_owned(),
        inline => format!("{target_model_id} ({inline})"),
    }
}
