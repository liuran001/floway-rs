//! Port of `upstreams/core/control-plane/src/schemas.ts`: the shapes of an
//! upstream's fields as the dashboard sends them.

use floway_pricing::parse_non_negative_decimal_string;
use floway_schema::{
    Schema, Shape, array, boolean, literal_true, loose_object, never, number, object, one_of, record, strict_object,
    string, unknown, without_repeats,
};
use floway_upstream_shared::disabled_public_models::normalize_disabled_public_model_ids_json;
use floway_upstream_shared::endpoints::{MODEL_KINDS, ModelEndpoints, ModelKind};
use floway_upstream_shared::hue::UPSTREAM_HUE_DEGREES;
use floway_upstream_shared::model::{Modality, OutputModalityViolation, validate_output_modalities};
use floway_upstream_shared::model_prefix::{MODEL_PREFIX_MAX_LENGTH, is_model_prefix};
use floway_upstream_shared::options::parse_option_overrides_wire;
use serde_json::Value;

fn to_value(value: impl serde::Serialize) -> Result<Option<Value>, String> {
    serde_json::to_value(value).map(Some).map_err(|error| error.to_string())
}

/// `RERANK_PROTOCOLS`.
const RERANK_PROTOCOLS: [&str; 6] = [
    "cohere-v1",
    "cohere-v2",
    "jina-v1",
    "voyage-v1",
    "dashscope-compatible",
    "dashscope-native",
];

/// `DECISION_PROTOCOLS`.
const DECISION_PROTOCOLS: [&str; 3] = ["typesafe-systemone", "openai-decisions", "gemini-decisions"];

/// `optionOverridesSchema`: the runtime's own parser words the errors.
pub fn option_overrides() -> Schema {
    unknown().transform(|value| match value {
        // An absent field is refused before the transform.
        None => Err("Invalid input".to_owned()),
        Some(value) => to_value(parse_option_overrides_wire(&value).map_err(|error| error.0)?),
    })
}

/// `disabledPublicModelIdsSchema`: normalized here, so that a create or update
/// answers with exactly what is stored.
pub fn disabled_public_model_ids() -> Schema {
    array(string()).transform(|value| {
        let ids = value.as_ref().and_then(Value::as_array).map(Vec::as_slice);
        to_value(normalize_disabled_public_model_ids_json(ids.unwrap_or_default()).map_err(|error| error.0)?)
    })
}

/// `modelEndpointsSchema`: a present key says that the endpoint is served.
pub fn model_endpoints() -> Schema {
    object(
        [
            "openaiCompletions",
            "openaiChatCompletions",
            "openaiResponses",
            "anthropicMessages",
            "geminiGenerateContent",
            "openaiEmbeddings",
            "openaiImagesGenerations",
            "openaiImagesEdits",
            "openaiAudioTranscriptions",
            "rerank",
            "decision",
        ]
        .into_iter()
        .map(|key| (key, object(vec![]).optional()))
        .collect(),
    )
}

fn price() -> Schema {
    string().transform(|value| {
        let text = value.as_ref().and_then(Value::as_str).unwrap_or_default();
        to_value(parse_non_negative_decimal_string(text, "price").map_err(|error| error.to_string())?)
    })
}

fn price_rates() -> Schema {
    strict_object(
        [
            "input_tokens",
            "output_tokens",
            "input_cache_read_tokens",
            "input_cache_write_tokens",
            "input_cache_write_1h_tokens",
            "input_image_tokens",
            "output_image_tokens",
            "input_audio_tokens",
            "input_audio_seconds",
            "rerank_searches",
        ]
        .into_iter()
        .map(|key| (key, price().optional()))
        .collect(),
    )
}

fn distinct(item: Schema) -> Schema {
    array(item).min_length(1).transform(|value| Ok(without_repeats(value)))
}

fn effort() -> Schema {
    let supported = |value: &Value| -> Vec<String> {
        let supported = value["supported"].as_array().map(Vec::as_slice).unwrap_or_default();
        supported.iter().filter_map(Value::as_str).map(str::to_owned).collect()
    };
    object(vec![
        ("supported", distinct(string().min_length(1))),
        ("default", string().min_length(1)),
    ])
    .refine(
        move |value| !supported(value).iter().any(|effort| effort.to_lowercase() == "none"),
        "effort.supported must not include \"none\"; declare reasoning.can_disable",
    )
    .refine(
        move |value| {
            supported(value)
                .iter()
                .any(|effort| Some(effort.as_str()) == value["default"].as_str())
        },
        "effort.default must appear in effort.supported",
    )
}

fn budget_tokens() -> Schema {
    object(vec![
        ("min", number().int().non_negative().optional()),
        ("max", number().int().non_negative().optional()),
    ])
    .refine(
        |value| match (value["min"].as_u64(), value["max"].as_u64()) {
            (Some(min), Some(max)) => max >= min,
            _ => true,
        },
        "budget_tokens.max must be >= budget_tokens.min",
    )
}

fn reasoning() -> Schema {
    object(vec![
        ("effort", effort().optional()),
        ("budget_tokens", budget_tokens().optional()),
        ("adaptive", literal_true().optional()),
        ("can_disable", literal_true().optional()),
    ])
    .refine(
        |value| {
            ["effort", "budget_tokens", "adaptive"]
                .iter()
                .any(|key| value.get(key).is_some())
        },
        "reasoning must have at least one of effort, budget_tokens, adaptive",
    )
}

/// `generationSchema`.
pub fn generation() -> Schema {
    object(vec![
        (
            "modalities",
            object(vec![
                ("input", distinct(one_of(&["text", "image", "audio"]))),
                ("output", distinct(one_of(&["text", "image"]))),
            ])
            .optional(),
        ),
        // A real boolean, unlike reasoning.adaptive and reasoning.can_disable:
        // false is the upstream stating that it rejects detail 'original'.
        ("image_detail_original", boolean().optional()),
        ("reasoning", reasoning().optional()),
    ])
}

/// `limitsSchema`, of an upstream's model and of an alias's announcement.
pub fn limits() -> Schema {
    object(vec![
        ("max_context_window_tokens", number().optional()),
        ("max_prompt_tokens", number().optional()),
        ("max_output_tokens", number().optional()),
    ])
}

fn opaque_blob_compatibility_scope() -> Schema {
    strict_object(vec![
        ("bindToUpstream", boolean()),
        ("key", string().min_length(1).optional()),
    ])
}

/// `z.enum(MODEL_KINDS)`.
pub fn model_kind() -> Schema {
    one_of(&MODEL_KINDS.map(ModelKind::as_str))
}

fn endpoints_of(model: &Value) -> ModelEndpoints {
    serde_json::from_value(model["endpoints"].clone()).unwrap_or_default()
}

fn modality_violation(model: &Value) -> Option<String> {
    let output = model.get("generation")?.get("modalities")?.get("output")?.clone();
    let output: Vec<Modality> = serde_json::from_value(output).ok()?;
    let violation = validate_output_modalities(endpoints_of(model), &output).err()?;
    Some(
        match violation {
            OutputModalityViolation::MissingImageOutput => "OpenAI image endpoints require 'image' output modality",
            OutputModalityViolation::UnexpectedTextOutput => {
                "OpenAI image-only endpoints cannot declare 'text' output modality"
            }
        }
        .to_owned(),
    )
}

/// `upstreamModelSchema`: one model configured by hand. The endpoint checks of
/// a vendor live in that vendor's validator.
pub fn upstream_model() -> Schema {
    let serves_rerank = |model: &Value| endpoints_of(model).kind() == ModelKind::Rerank;
    let serves_decision = |model: &Value| endpoints_of(model).kind() == ModelKind::Decision;
    object(vec![
        ("upstreamModelId", string().min_length(1)),
        ("publicModelId", string().optional()),
        ("kind", model_kind().optional()),
        ("endpoints", model_endpoints()),
        (
            "rerankTarget",
            strict_object(vec![
                ("protocol", one_of(&RERANK_PROTOCOLS)),
                ("path", string().optional()),
            ])
            .optional(),
        ),
        (
            "decisionTarget",
            strict_object(vec![
                ("protocol", one_of(&DECISION_PROTOCOLS)),
                ("path", string().optional()),
            ])
            .optional(),
        ),
        ("display_name", string().optional()),
        (
            "pricing",
            strict_object(vec![(
                "entries",
                array(strict_object(vec![
                    ("selector", record(unknown()).optional()),
                    ("rates", price_rates()),
                ]))
                .min_length(1),
            )])
            .optional(),
        ),
        ("optionOverrides", option_overrides().optional()),
        ("limits", limits().optional()),
        ("generation", generation().optional()),
        (
            "opaqueBlobCompatibilityScope",
            opaque_blob_compatibility_scope().optional(),
        ),
    ])
    .refine(
        |model| {
            model.get("generation").is_none()
                || matches!(model.get("kind").and_then(Value::as_str), None | Some("generation"))
        },
        "generation metadata only allowed when kind === 'generation'",
    )
    .check(modality_violation)
    .refine(
        move |model| !serves_rerank(model) || model.get("rerankTarget").is_some(),
        "rerankTarget is required when endpoints select rerank",
    )
    .refine(
        move |model| model.get("rerankTarget").is_none() || serves_rerank(model),
        "rerankTarget is only allowed when endpoints select rerank",
    )
    .refine(
        move |model| model.get("decisionTarget").is_none() || serves_decision(model),
        "decisionTarget is only allowed when endpoints select decision",
    )
}

/// `proxyFallbackListSchema`: proxies to try in order, each optionally only at
/// some runtime locations.
pub fn proxy_fallback_list() -> Schema {
    array(object(vec![
        ("id", string().min_length(1)),
        ("colos", array(string().min_length(1)).min_length(1).optional()),
    ]))
}

/// `modelPrefixSchema`.
pub fn model_prefix() -> Schema {
    let form = || one_of(&["unprefixed", "prefixed"]);
    object(vec![
        (
            "prefix",
            string().max_length(MODEL_PREFIX_MAX_LENGTH).refine(
                |value| value.as_str().is_some_and(is_model_prefix),
                "must end with / and use letters, digits, dot, dash, underscore, or slash",
            ),
        ),
        ("addressable", array(form()).min_length(1)),
        ("listed", array(form())),
    ])
    .nullable()
}

/// `upstreamHueSchema`: an OKLCH hue angle; 360° is 0° and not accepted.
pub fn upstream_hue() -> Schema {
    number().int().at_least(0.0).at_most((UPSTREAM_HUE_DEGREES - 1) as f64)
}

/// `upstreamBaseFields`.
pub fn upstream_base_fields() -> Shape {
    vec![
        ("name", string().min_length(1)),
        ("enabled", boolean().optional()),
        (
            "usage_refresh_interval_minutes",
            number().int().non_negative().optional(),
        ),
        (
            "sort_order",
            never()
                .error("New upstreams always append after the current order.")
                .optional(),
        ),
        ("option_overrides", option_overrides().optional()),
        ("disabled_public_model_ids", disabled_public_model_ids().optional()),
        ("proxy_fallback_list", proxy_fallback_list().optional()),
        ("model_prefix", model_prefix().optional()),
        ("hue", upstream_hue()),
    ]
}

/// `upstreamRecordEnvelope`: the draft record every vendor action receives.
/// The handler checks its kind and id.
pub fn upstream_record_envelope() -> Schema {
    loose_object(vec![
        ("id", string()),
        ("kind", string()),
        ("config", unknown()),
        ("state", unknown()),
        ("proxy_fallback_list", proxy_fallback_list().optional()),
    ])
}

/// `recordOnlyBody`.
pub fn record_only_body() -> Schema {
    object(vec![("record", upstream_record_envelope())])
}

/// `oauthAuthorizeUrlBody`: the draft record and the PKCE pair the dashboard
/// holds.
pub fn oauth_authorize_url_body() -> Schema {
    object(vec![
        ("record", upstream_record_envelope()),
        ("challenge", string().min_length(1)),
        ("state", string().min_length(1)),
    ])
}
