//! Port of `common/service-tier.ts`.

/// The accelerated lane, in the two spellings OpenAI treats as one: priority
/// processing was renamed Fast mode on 2026-07-30 and `service_tier` accepts
/// `priority` and `fast` interchangeably, while responses report `priority`.
/// Anthropic reaches the same lane through its own `speed: "fast"` field.
/// <https://platform.openai.com/docs/guides/fast-mode>
/// <https://docs.claude.com/en/build-with-claude/fast-mode>
pub fn is_fast_service_tier(tier: Option<&str>) -> bool {
    matches!(tier, Some("priority" | "fast"))
}

/// The spelling that goes on an OpenAI-shaped wire. Responses come back with
/// it, so requests and reported tiers share one vocabulary.
pub const FAST_SERVICE_TIER: &str = "priority";
