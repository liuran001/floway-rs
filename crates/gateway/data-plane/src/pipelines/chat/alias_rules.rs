//! Lays an alias's rules over a request in the target's protocol. Port of
//! `pipelines/chat/common/lib/alias-rules.ts`.

use floway_gateway_contracts::aliases::AliasRules;
use floway_json::{Json, JsonObject, ObjectExt, json_object};
use floway_protocols::common::{FAST_SERVICE_TIER, is_fast_service_tier};

/// `{ ...value }`.
fn spread(value: Option<&Json>) -> JsonObject {
    value.and_then(Json::as_object).cloned().unwrap_or_default()
}

fn effort(rules: &AliasRules) -> Option<&str> {
    rules.reasoning.as_ref()?.effort.as_deref()
}

fn summary(rules: &AliasRules) -> Option<&str> {
    rules.reasoning.as_ref()?.summary.as_deref()
}

fn budget(rules: &AliasRules) -> Option<f64> {
    rules.reasoning.as_ref()?.budget_tokens
}

fn is_none(effort: &str) -> bool {
    effort.eq_ignore_ascii_case("none")
}

/// `applyRulesToOpenAIChatCompletions`.
pub fn apply_to_openai_chat_completions(payload: &mut JsonObject, rules: &AliasRules) {
    let fields = [
        ("reasoning_effort", effort(rules)),
        ("verbosity", rules.verbosity.as_deref()),
        ("service_tier", rules.service_tier.as_deref()),
    ];
    for (name, value) in fields {
        if let Some(value) = value {
            payload.set(name, value);
        }
    }
}

/// `applyRulesToOpenAIResponses`.
pub fn apply_to_openai_responses(payload: &mut JsonObject, rules: &AliasRules) {
    let (effort, summary) = (effort(rules), summary(rules));
    if effort.is_some() || summary.is_some() {
        let stated = spread(payload.get("reasoning"));
        payload.set(
            "reasoning",
            json_object!(..&stated, "effort"?: effort, "summary"?: summary),
        );
    }
    if let Some(verbosity) = rules.verbosity.as_deref() {
        let stated = spread(payload.get("text"));
        payload.set("text", json_object!(..&stated, "verbosity": verbosity));
    }
    if let Some(tier) = rules.service_tier.as_deref() {
        payload.set("service_tier", tier);
    }
}

/// `mapSummaryToAnthropicMessagesDisplay`: Anthropic knows no lengths of a
/// summary. `auto` leaves its default.
fn thinking_display(summary: &str) -> Option<&str> {
    match summary {
        "concise" | "detailed" => Some("summarized"),
        "auto" => None,
        display => Some(display),
    }
}

/// `applyRulesToAnthropicMessages`.
pub fn apply_to_anthropic_messages(payload: &mut JsonObject, rules: &AliasRules) {
    if let Some(effort) = effort(rules) {
        let mut output = spread(payload.get("output_config"));
        if is_none(effort) {
            output.shift_remove("effort");
            payload.shift_remove("output_config");
            payload.set("thinking", json_object!("type": "disabled"));
            if !output.is_empty() {
                payload.set("output_config", output);
            }
        } else {
            output.set("effort", effort);
            payload.set("output_config", output);
        }
    }
    let display = summary(rules).and_then(thinking_display);
    let mut thinking = spread(payload.get("thinking"));
    let kind = thinking.get("type").and_then(Json::as_str).unwrap_or_default();
    let is_adaptive = rules.reasoning.as_ref().and_then(|reasoning| reasoning.adaptive) == Some(true);
    let changed = if is_adaptive {
        if kind == "enabled" {
            // The model decides on its budget by itself.
            thinking = json_object!("display"?: thinking.get("display"));
        }
        Some(json_object!(..&thinking, "type": "adaptive", "display"?: display))
    } else if let Some(budget) = budget(rules) {
        Some(json_object!(..&thinking, "type": "enabled", "budget_tokens": budget, "display"?: display))
    } else if matches!(kind, "enabled" | "adaptive") && display.is_some() {
        Some(json_object!(..&thinking, "display"?: display))
    } else {
        None
    };
    if let Some(thinking) = changed {
        payload.set("thinking", thinking);
    }
    // Both names of the accelerated lane mean Anthropic's Fast Mode. The
    // sibling field goes, so that the two cannot conflict.
    match rules.service_tier.as_deref() {
        Some(tier) if is_fast_service_tier(Some(tier)) => {
            payload.shift_remove("service_tier");
            payload.set("speed", "fast");
        }
        Some(tier) => {
            payload.shift_remove("speed");
            payload.set("service_tier", tier);
        }
        None => {}
    }
}

/// `applyRulesToGeminiGenerateContent`.
pub fn apply_to_gemini_generate_content(payload: &mut JsonObject, rules: &AliasRules) {
    if rules.reasoning.is_some() {
        let mut config = spread(payload.get("generationConfig"));
        let mut thinking = spread(config.get("thinkingConfig"));
        // A level and a budget cannot be stated together, so each replaces the
        // other.
        if let Some(effort) = effort(rules) {
            thinking.shift_remove("thinkingBudget");
            // Gemini spells its levels in upper case, and a budget of zero is
            // no thinking.
            // https://ai.google.dev/api/generate-content#ThinkingConfig
            match effort.to_ascii_lowercase().as_str() {
                "none" => {
                    thinking.shift_remove("thinkingLevel");
                    thinking.set("thinkingBudget", 0.0);
                }
                known @ ("minimal" | "low" | "medium" | "high" | "xhigh") => {
                    thinking.set("thinkingLevel", known.to_ascii_uppercase());
                }
                _ => thinking.set("thinkingLevel", effort),
            }
        }
        if let Some(budget) = budget(rules) {
            thinking.shift_remove("thinkingLevel");
            thinking.set("thinkingBudget", budget);
        }
        config.set("thinkingConfig", thinking);
        payload.set("generationConfig", config);
    }
    if let Some(tier) = rules.service_tier.as_deref() {
        // Gemini's enumeration has `priority` but not our `fast`.
        // https://ai.google.dev/api/generate-content#ServiceTier
        let is_fast = is_fast_service_tier(Some(tier));
        payload.set("serviceTier", if is_fast { FAST_SERVICE_TIER } else { tier });
    }
}
