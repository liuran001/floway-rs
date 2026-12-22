//! Port of `anthropic-messages/usage.ts`.

use floway_json::{Json, JsonObject, ObjectExt as _, json_object};

use crate::common::{TokenCountError, token_count};

/// `createAnthropicMessagesUsage`. The members both SDK variants require are
/// all there.
/// <https://github.com/anthropics/anthropic-sdk-typescript/blob/d49bdab458000bcdffe77bd84b03293f31824fb3/src/resources/messages/messages.ts#L3905-L3955>
pub fn create_usage(input_tokens: impl Into<Json>, output_tokens: impl Into<Json>) -> JsonObject {
    json_object! {
        "input_tokens": input_tokens.into(),
        "output_tokens": output_tokens.into(),
        "cache_creation": Json::Null,
        "cache_creation_input_tokens": Json::Null,
        "cache_read_input_tokens": Json::Null,
        "inference_geo": Json::Null,
        "output_tokens_details": Json::Null,
        "server_tool_use": Json::Null,
        "service_tier": Json::Null,
    }
}

/// The counts a `message_delta` updates.
pub(super) const DELTA_KEYS: [&str; 8] = [
    "input_tokens",
    "output_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    "output_tokens_details",
    "server_tool_use",
    "iterations",
    "fallback_credit",
];

pub fn to_usage_delta(usage: &JsonObject) -> JsonObject {
    json_object! {
        "input_tokens"?: usage.get("input_tokens"),
        "output_tokens"?: usage.get("output_tokens"),
        "cache_creation_input_tokens"?: usage.get("cache_creation_input_tokens"),
        "cache_read_input_tokens"?: usage.get("cache_read_input_tokens"),
        "output_tokens_details"?: usage.get("output_tokens_details"),
        "server_tool_use"?: usage.get("server_tool_use"),
        "iterations"?: usage.get("iterations"),
        "fallback_credit"?: usage.get("fallback_credit"),
    }
}

/// A delta with the rest of the usage, which New API sends too: cache
/// creation by lifetime, and metadata known only at the end.
/// <https://github.com/QuantumNous/new-api/blob/6370b29424168039e94d40d610191e7d2e65dbf4/relaykit/relayconvert/internal/oai_chat/to_claude_messages_resp.go#L215-L235>
pub fn to_usage_delta_ex(usage: &JsonObject) -> JsonObject {
    json_object! {
        ..&to_usage_delta(usage),
        "cache_creation"?: present(usage, "cache_creation"),
        "service_tier"?: present(usage, "service_tier"),
        "speed"?: present(usage, "speed"),
        "inference_geo"?: present(usage, "inference_geo"),
    }
}

fn present<'u>(usage: &'u JsonObject, key: &str) -> Option<&'u Json> {
    usage.get(key).filter(|value| !value.is_null())
}

/// `anthropicMessagesUsageSnapshot`: usage as Floway accounts for it, where
/// null is absence. `iterations` keeps its null, which states that a turn ran
/// none.
pub fn usage_snapshot(usage: Option<&JsonObject>) -> JsonObject {
    let Some(usage) = usage else {
        return json_object! { "output_tokens": 0_u64 };
    };
    json_object! {
        "output_tokens"?: usage.get("output_tokens"),
        "input_tokens"?: present(usage, "input_tokens"),
        "cache_read_input_tokens"?: present(usage, "cache_read_input_tokens"),
        "cache_creation_input_tokens"?: present(usage, "cache_creation_input_tokens"),
        "cache_creation"?: present(usage, "cache_creation"),
        "output_tokens_details"?: present(usage, "output_tokens_details"),
        "service_tier"?: present(usage, "service_tier"),
        "speed"?: present(usage, "speed"),
        "iterations"?: usage.get("iterations"),
    }
}

/// `mergeAnthropicMessagesUsageSnapshot`.
pub fn merge_usage_snapshot(current: &JsonObject, delta: &JsonObject) -> JsonObject {
    let mut merged = current.clone();
    if let (None, Some(output_tokens)) = (merged.get("output_tokens"), delta.get("output_tokens")) {
        // Where a snapshot lists them.
        merged.shift_insert(0, "output_tokens".into(), output_tokens.clone());
    }
    if let Some(cache_creation) = delta.get("cache_creation").or(current.get("cache_creation")) {
        merged.shift_remove("cache_creation");
        if !cache_creation.is_null() {
            merged.set("cache_creation", cache_creation);
        }
    }
    for key in [
        "service_tier",
        "speed",
        "output_tokens",
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "output_tokens_details",
        "iterations",
    ] {
        if let Some(value) = present(delta, key) {
            merged.set(key, value);
        }
    }
    merged
}

/// Tokens written to the cache, by lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheCreationTokens {
    pub five_minutes: u64,
    pub one_hour: u64,
}

/// `splitAnthropicMessagesCacheCreationTokens`. Without a split, all tokens
/// have the default lifetime.
pub fn split_cache_creation_tokens(
    total: Option<f64>,
    five_minutes: Option<f64>,
    one_hour: Option<f64>,
) -> Result<CacheCreationTokens, TokenCountError> {
    let count = |name: &str, value: Option<f64>| value.map(|value| token_count(name, value)).transpose();
    let total = count("cache_creation_input_tokens", total)?;
    let five_minutes = count("ephemeral_5m_input_tokens", five_minutes)?;
    let one_hour = count("ephemeral_1h_input_tokens", one_hour)?;

    let Some(total) = total else {
        return Ok(CacheCreationTokens {
            five_minutes: five_minutes.unwrap_or(0),
            one_hour: one_hour.unwrap_or(0),
        });
    };
    let rest = |part: u64| {
        total.checked_sub(part).ok_or_else(|| {
            TokenCountError::new("cache creation TTL counts exceed cache_creation_input_tokens".to_owned())
        })
    };
    let (five_minutes, one_hour) = match (five_minutes, one_hour) {
        (Some(five_minutes), Some(one_hour)) if five_minutes + one_hour != total => {
            return Err(TokenCountError::new(
                "cache creation TTL counts must sum to cache_creation_input_tokens".to_owned(),
            ));
        }
        (Some(five_minutes), Some(one_hour)) => (five_minutes, one_hour),
        (Some(five_minutes), None) => (five_minutes, rest(five_minutes)?),
        (None, Some(one_hour)) => (rest(one_hour)?, one_hour),
        (None, None) => (total, 0),
    };
    Ok(CacheCreationTokens { five_minutes, one_hour })
}
