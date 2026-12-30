//! What Google's documentation says of its models and the listing does not: the
//! rates, the levels of thinking and what draws.
//!
//! A model that Google serves by another one has the rates and levels of that
//! one: `gemini-2.5-pro` is answered by `gemini-3.8-flash`. The `-latest` names
//! stand for what answered to them on 2026-12-31.
//!
//! - <https://ai.google.dev/gemini-api/docs/pricing>
//! - <https://ai.google.dev/gemini-api/docs/thinking#thinking-levels>
//! - <https://ai.google.dev/gemini-api/docs/deprecations>

use floway_pricing::{BillingMetric, ModelPricing, token_pricing_entry};
use floway_upstream_shared::model::{BudgetTokens, Reasoning, ReasoningEffort};
use serde_json::{Map, Value, json};

use Tier::{Flex, Priority, Standard};

#[derive(Clone, Copy)]
enum Tier {
    Standard,
    Flex,
    Priority,
}

/// Dollars per million tokens of the paid tier: of input, of cache reads, of
/// output with thoughts, and of pictures drawn. Empty where there is no rate.
/// Input of sound has a rate of its own with some models, but Floway counts no
/// such tokens of GenerateContent.
type Rates = [&'static str; 4];

/// The tier, and how many tokens of input the request must be over.
type Lane = (Tier, u32, Rates);

/// The rates that count from 2027-01-01 for the Flash models and Robotics-ER,
/// which are half of these until then.
#[rustfmt::skip]
const PRICING: &[(&[&str], &[Lane])] = &[
    (&["gemini-4-carbon", "gemini-4-argon"], &[
        (Standard, 0, ["4", "0.2", "20", ""]),
        (Flex, 0, ["2", "0.1", "10", ""]),
        (Priority, 0, ["7.2", "0.36", "36", ""]),
    ]),
    (&["gemini-4-neon"], &[
        (Standard, 0, ["3", "0.15", "15", ""]),
        (Flex, 0, ["1.5", "0.075", "7.5", ""]),
        (Priority, 0, ["5.4", "0.27", "27", ""]),
    ]),
    (&["gemini-helium", "gemini-4-helium", "gemini-4-hydrogen"], &[
        (Standard, 0, ["1.5", "0.075", "7.5", ""]),
        (Flex, 0, ["0.75", "0.0375", "3.75", ""]),
        (Priority, 0, ["2.7", "0.135", "13.5", ""]),
    ]),
    (&["gemini-3.8-flash", "gemini-3.7-flash", "gemini-3.6-flash", "gemini-3.5-flash", "gemini-2.5-pro", "gemini-flash-latest"], &[
        (Standard, 0, ["1.5", "0.15", "7.5", ""]),
        (Flex, 0, ["0.75", "0.075", "3.75", ""]),
        (Priority, 0, ["2.7", "0.27", "13.5", ""]),
    ]),
    (&["gemini-3.5-flash-lite", "gemini-2.5-flash", "gemini-flash-lite-latest"], &[
        (Standard, 0, ["0.3", "0.03", "2.5", ""]),
        (Flex, 0, ["0.15", "0.02", "1.25", ""]),
        (Priority, 0, ["0.54", "0.05", "4.5", ""]),
    ]),
    (&["gemini-3.1-flash-lite", "gemini-3.1-flash-lite-preview"], &[
        (Standard, 0, ["0.25", "0.025", "1.5", ""]),
        (Flex, 0, ["0.125", "0.0125", "0.75", ""]),
        (Priority, 0, ["0.45", "0.045", "2.7", ""]),
    ]),
    (&["gemini-3.1-pro-preview", "gemini-3.1-pro-preview-customtools", "gemini-pro-latest"], &[
        (Standard, 0, ["2", "0.2", "12", ""]),
        (Standard, 200_000, ["4", "0.4", "18", ""]),
        (Flex, 0, ["1", "0.2", "6", ""]),
        (Flex, 200_000, ["2", "0.4", "9", ""]),
        (Priority, 0, ["3.6", "0.36", "21.6", ""]),
        (Priority, 200_000, ["7.2", "0.72", "32.4", ""]),
    ]),
    (&["gemini-3-flash-preview"], &[
        (Standard, 0, ["0.5", "0.05", "3", ""]),
        (Flex, 0, ["0.25", "0.05", "1.5", ""]),
        (Priority, 0, ["0.9", "0.09", "5.4", ""]),
    ]),
    (&["gemini-2.5-flash-lite"], &[
        (Standard, 0, ["0.1", "0.01", "0.4", ""]),
        (Flex, 0, ["0.05", "0.01", "0.2", ""]),
        (Priority, 0, ["0.18", "0.018", "0.72", ""]),
    ]),
    (&["gemini-robotics-er-2-preview"], &[(Standard, 0, ["2", "0.2", "10", ""])]),
    // Free of charge, and without a paid tier.
    (&["gemma-4-31b-it", "gemma-4-26b-a4b-it"], &[(Standard, 0, ["0", "0", "0", ""])]),
    (&["gemini-nano-banana-3", "gemini-nano-banana-2.1"], &[(Standard, 0, ["1.5", "", "7.5", "30"])]),
    (&["gemini-3.1-flash-image", "gemini-3.1-flash-image-preview"], &[(Standard, 0, ["0.5", "", "3", "60"])]),
    (&["gemini-3.1-flash-lite-image"], &[(Standard, 0, ["0.25", "", "1.5", "30"])]),
    (&["gemini-3-pro-image", "gemini-3-pro-image-preview", "nano-banana-pro-preview"], &[
        (Standard, 0, ["2", "", "12", "120"]),
    ]),
    (&["gemini-2.5-flash-image"], &[(Standard, 0, ["0.3", "", "2.5", "30"])]),
    (&["gemini-transcribe-1"], &[(Standard, 0, ["1.25", "", "7.5", ""])]),
    (&["gemini-3.5-transcribe"], &[(Standard, 0, ["2", "", "12", ""])]),
    // Text; what Floway embeds is nothing else.
    (&["gemini-embedding-2", "gemini-embedding-2-preview"], &[(Standard, 0, ["0.2", "", "", ""])]),
    (&["gemini-embedding-001"], &[(Standard, 0, ["0.15", "", "", ""])]),
    (&["gemini-decision-1", "gemini-decision-2"], &[(Standard, 0, ["0.1", "", "", ""])]),
];

pub fn pricing(id: &str) -> Option<ModelPricing> {
    let (_, lanes) = PRICING.iter().find(|(ids, _)| ids.contains(&id))?;
    let entry = |(tier, over, rates): &Lane| {
        let metrics = [
            BillingMetric::InputTokens,
            BillingMetric::InputCacheReadTokens,
            BillingMetric::OutputTokens,
            BillingMetric::OutputImageTokens,
        ];
        let rates: Vec<_> = metrics
            .into_iter()
            .zip(*rates)
            .filter(|(_, rate)| !rate.is_empty())
            .collect();
        let mut selector = Map::new();
        // As `usageMetadata.serviceTier` calls them.
        // https://ai.google.dev/gemini-api/docs/openai#inference
        match tier {
            Standard => {}
            Flex => drop(selector.insert("serviceTier".to_owned(), "flex".into())),
            Priority => drop(selector.insert("serviceTier".to_owned(), "priority".into())),
        }
        if *over > 0 {
            selector.insert("inputTokens".to_owned(), json!({ "operator": "gt", "value": over }));
        }
        let selector = (!selector.is_empty()).then_some(Value::Object(selector));
        token_pricing_entry(&rates, selector).expect("published rates are well formed")
    };
    Some(ModelPricing {
        entries: lanes.iter().map(entry).collect(),
    })
}

/// The levels of thinking, the one that counts unless another is asked for
/// first. Any other is refused with HTTP 400.
const LEVELS: &[(&[&str], &str, &[&str])] = &[
    (
        &["gemini-4-carbon", "gemini-4-argon"],
        "medium",
        &["low", "medium", "high"],
    ),
    (
        &["gemini-4-neon", "gemini-4-hydrogen"],
        "high",
        &["low", "medium", "high", "xhigh"],
    ),
    (
        &["gemini-helium", "gemini-4-helium"],
        "high",
        &["minimal", "low", "medium", "high", "xhigh"],
    ),
    (
        &[
            "gemini-3.8-flash",
            "gemini-3.7-flash",
            "gemini-2.5-pro",
            "gemini-flash-latest",
        ],
        "medium",
        &["low", "medium", "high"],
    ),
    (
        &["gemini-3.6-flash", "gemini-3.5-flash"],
        "medium",
        &["minimal", "low", "medium", "high"],
    ),
    (
        &[
            "gemini-3.5-flash-lite",
            "gemini-2.5-flash",
            "gemini-flash-lite-latest",
            "gemini-3.1-flash-lite",
            "gemini-3.1-flash-lite-preview",
        ],
        "minimal",
        &["minimal", "low", "medium", "high"],
    ),
    (
        &[
            "gemini-3.1-pro-preview",
            "gemini-3.1-pro-preview-customtools",
            "gemini-pro-latest",
        ],
        "high",
        &["low", "medium", "high"],
    ),
    (
        &["gemini-3-flash-preview", "gemini-robotics-er-2-preview"],
        "high",
        &["minimal", "low", "medium", "high"],
    ),
    (
        &["gemini-nano-banana-3", "gemini-nano-banana-2.1"],
        "medium",
        &["minimal", "medium", "high"],
    ),
    (&["gemini-3.1-flash-lite-image"], "minimal", &["minimal", "high"]),
    // As they answered on 2026-12-31: `low` is refused, and without a level
    // they think as with `high`.
    (&["gemma-4-31b-it", "gemma-4-26b-a4b-it"], "high", &["minimal", "high"]),
];

/// How a model that thinks does so. Of those not known here, no more than that
/// is told.
pub fn reasoning(id: &str) -> Reasoning {
    // The last one with a budget, which is what 2.5 has instead of levels.
    // https://ai.google.dev/gemini-api/docs/generate-content/thinking#set-budget
    if id == "gemini-2.5-flash-lite" {
        return Reasoning {
            budget_tokens: Some(BudgetTokens {
                min: Some(512.0),
                max: Some(24_576.0),
            }),
            can_disable: Some(true),
            ..Reasoning::default()
        };
    }
    let levels = LEVELS.iter().find(|(ids, ..)| ids.contains(&id));
    Reasoning {
        effort: levels.map(|(_, default, supported)| ReasoningEffort {
            supported: supported.iter().map(|level| (*level).to_owned()).collect(),
            default: (*default).to_owned(),
        }),
        // "Reasoning cannot be turned off for Gemini 3 or Gemini 4 models."
        // https://ai.google.dev/gemini-api/docs/openai#thinking
        can_disable: levels.map(|_| false),
        ..Reasoning::default()
    }
}

/// Whether a model draws, by its name: the listing does not tell.
/// <https://ai.google.dev/gemini-api/docs/image-generation>
pub fn draws(id: &str) -> bool {
    id.contains("-image") || id.contains("nano-banana")
}

/// What is listed for GenerateContent, but answers with sound or film, which
/// Floway has no model for, or refuses every request that does not come
/// through the Interactions API or with a tool of its own.
/// <https://ai.google.dev/gemini-api/docs/interactions-overview>
pub fn is_out_of_reach(id: &str) -> bool {
    let starts = ["lyria-", "gemini-omni-", "antigravity-", "deep-research-"];
    starts.iter().any(|start| id.starts_with(start)) || id.contains("-tts") || id.contains("-computer-use-")
}

/// Whether a model writes down what it hears, and takes nothing else.
/// <https://ai.google.dev/gemini-api/docs/models/gemini-transcribe-1>
pub fn transcribes(id: &str) -> bool {
    id.contains("transcribe")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tables_are_well_formed() {
        for (ids, _) in PRICING {
            for id in *ids {
                pricing(id).unwrap().compile().unwrap();
            }
        }
        for (ids, default, supported) in LEVELS {
            assert!(supported.contains(default), "{ids:?}");
            for id in *ids {
                assert!(pricing(id).is_some(), "{id} has levels but no rates");
            }
        }
        assert!(pricing("gemini-9").is_none());
        assert_eq!(reasoning("gemini-9"), Reasoning::default());
    }
}
