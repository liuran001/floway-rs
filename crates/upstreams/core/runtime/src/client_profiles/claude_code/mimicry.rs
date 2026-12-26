//! Complete re-mimicry pipeline for non-CC-shaped inbound traffic. Port of
//! `upstreams/core/runtime/src/client-profiles/claude-code/mimicry.ts`.

use std::collections::HashSet;

use anyhow::{Context as _, Result, bail};
use floway_json::{Json, JsonObject, ObjectExt as _, Text, Unspiller, encode_hex, json};
use floway_platform::FileStore;
use floway_protocols::anthropic_messages::FALLBACK_MAX_TOKENS;
use floway_upstream_shared::model::UpstreamModel;
use sha2::{Digest as _, Sha256};

use crate::uuid;

use super::detection::parse_metadata_user_id;
use super::headers::CLAUDE_CLI_VERSION;
use super::system_blocks::{
    IDENTITY_BLOCK_TEXT, build_billing_block, compute_cc_version_fingerprint, extract_first_user_text,
    first_user_fingerprint_needs_unspill, identity_block, pick_default_template_block, trim_caller_cache_breakpoints,
};

/// Synthetic assistant turn closing the hoisted user/assistant pair so
/// Anthropic's role-alternation guard stays satisfied. Matches sub2api:
/// <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/gateway_service.go#L4480-L4486>
const SYNTHETIC_ACK: &str = "Understood. I will follow these instructions.";

/// `backfillRequiredFields`.
pub fn backfill_required_fields(payload: Json, model: &UpstreamModel) -> Result<Json> {
    backfill_required_fields_with_mode(payload, model, false)
}

/// Backfills missing required Claude Code fields. When `first_party_oauth` is
/// true, also backfills an empty `tools: []` array and default Claude Code
/// `context_management` when thinking is enabled/adaptive (matching sub2api).
pub fn backfill_required_fields_with_mode(
    payload: Json,
    model: &UpstreamModel,
    first_party_oauth: bool,
) -> Result<Json> {
    let mut next = payload.as_object().context("Expected a JSON object")?.clone();
    if next.get("max_tokens").is_none_or(Json::is_null) {
        let cap = model.limits.max_output_tokens.unwrap_or(FALLBACK_MAX_TOKENS as f64);
        next.set("max_tokens", cap);
    }
    if next.get("temperature").is_none_or(Json::is_null) {
        next.set("temperature", 1.0);
    }
    if first_party_oauth {
        if next.get("tools").is_none_or(Json::is_null) {
            next.set("tools", Json::array(Vec::new()));
        }
        let thinking_active = matches!(
            next.get("thinking").and_then(|t| t.get("type")).and_then(Json::as_str),
            Some("enabled" | "adaptive")
        );
        if thinking_active && next.get("context_management").is_none_or(Json::is_null) {
            next.set(
                "context_management",
                json!({
                    "edits": json!([
                        json!({
                            "type": "clear_thinking_20251015",
                            "keep": "all",
                        })
                    ])
                }),
            );
        }
    }
    Ok(next.into())
}

/// 64-hex (32-byte) `device_id`, matching the format real CC emits:
/// <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/gateway_prompt_test.go#L17>
fn device_id_for_upstream(upstream_id: &str) -> String {
    let digest = Sha256::digest(format!("claude-code-device:{upstream_id}").as_bytes());
    encode_hex(&digest)
}

fn first_user_message_text_parts(messages: &[Json]) -> Vec<&Text> {
    for msg in messages {
        if msg.get("role").and_then(Json::as_str) != Some("user") {
            continue;
        }
        let Some(content) = msg.get("content") else {
            return Vec::new();
        };
        if let Some(text) = content.as_text() {
            return vec![text];
        }
        let mut parts = Vec::new();
        if let Some(blocks) = content.as_array() {
            for part in blocks {
                if part.get("type").and_then(Json::as_str) == Some("text")
                    && let Some(text) = part.get("text").and_then(Json::as_text)
                    && !text.is_empty()
                {
                    parts.push(text);
                }
            }
        }
        return parts;
    }
    Vec::new()
}

fn first_user_message_text(messages: &[Json], override_text: Option<&str>) -> Result<String> {
    if let Some(override_text) = override_text {
        return Ok(override_text.to_owned());
    }
    let parts = first_user_message_text_parts(messages);
    let mut joined = String::new();
    for (index, part) in parts.into_iter().enumerate() {
        let Text::Inline(text) = part else {
            bail!("Cannot derive Claude Code session_id from spilled LazyText; unspill before calling");
        };
        if index > 0 {
            joined.push('\n');
        }
        joined.push_str(text);
    }
    Ok(joined)
}

fn has_non_empty_system_prompt(system: Option<&Json>) -> bool {
    let Some(system) = system else {
        return false;
    };
    if let Some(text) = system.as_text() {
        return !text.is_empty();
    }
    system.as_array().is_some_and(|blocks| {
        blocks.iter().any(|block| {
            block
                .get("text")
                .and_then(Json::as_text)
                .is_some_and(|text| !text.is_empty())
        })
    })
}

fn session_id_for_payload(
    upstream_id: &str,
    messages: &[Json],
    first_user_session_text: Option<&str>,
) -> Result<String> {
    let first_user = first_user_message_text(messages, first_user_session_text)?;
    let digest = Sha256::digest(format!("claude-code-session:{upstream_id}{first_user}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    Ok(uuid::text(uuid::versioned(bytes, 4)))
}

fn derive_account_session_uuid(upstream_id: &str, orig_session_id: &str) -> String {
    let digest = Sha256::digest(format!("{upstream_id}::{orig_session_id}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::text(uuid::versioned(bytes, 4))
}

fn format_user_id(device_id: &str, account_uuid: &str, session_id: &str, legacy_format: bool) -> String {
    if legacy_format {
        format!("user_{device_id}_account_{account_uuid}_session_{session_id}")
    } else {
        serde_json::json!({
            "device_id": device_id,
            "account_uuid": account_uuid,
            "session_id": session_id,
        })
        .to_string()
    }
}

/// Rewrites `metadata.user_id` to bind an upstream subscription account's
/// `device_id`, `account_uuid`, and isolated `session_id` (or optional rolling
/// `session_mask_id`), returning the updated payload and effective session ID.
///
/// Used on both genuine Claude Code passthrough and non-CC mimicry for
/// first-party OAuth subscriptions so shared upstream accounts do not leak
/// unrelated caller device/account UUIDs.
pub fn bind_account_metadata_user_id(
    payload: Json,
    upstream_id: &str,
    account_uuid: Option<&str>,
    device_id: Option<&str>,
    session_mask_id: Option<&str>,
    preserve_legacy_format: bool,
    first_user_session_text: Option<&str>,
) -> Result<(Json, String)> {
    let obj = payload.as_object().context("Expected a JSON object")?;
    let existing_raw = obj
        .get("metadata")
        .and_then(|metadata| metadata.get("user_id"))
        .and_then(Json::as_str);
    let parsed_existing = existing_raw.and_then(parse_metadata_user_id);

    let effective_device = device_id
        .filter(|d| !d.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| device_id_for_upstream(upstream_id));
    let effective_account = account_uuid.unwrap_or("");
    let effective_session = if let Some(mask) = session_mask_id.filter(|s| !s.is_empty()) {
        mask.to_owned()
    } else if let Some(parsed) = &parsed_existing {
        derive_account_session_uuid(upstream_id, &parsed.session_id)
    } else {
        let messages = obj.get("messages").and_then(Json::as_array).unwrap_or(&[]);
        session_id_for_payload(upstream_id, messages, first_user_session_text)?
    };
    let use_legacy = preserve_legacy_format && parsed_existing.as_ref().is_some_and(|p| !p.is_new_format);
    let user_id = format_user_id(&effective_device, effective_account, &effective_session, use_legacy);

    let mut next = obj.clone();
    let mut metadata = obj
        .get("metadata")
        .and_then(Json::as_object)
        .cloned()
        .unwrap_or_default();
    metadata.set("user_id", user_id);
    next.set("metadata", metadata);
    Ok((next.into(), effective_session))
}

/// `synthesizeMetadataUserId`.
///
/// Runs BEFORE `hoist_user_system_to_messages` so `session_id` derives from the
/// caller's real first user message rather than the synthetic
/// `[System Instructions]` turn.
/// <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/metadata_userid.go#L15>
pub fn synthesize_metadata_user_id(
    payload: Json,
    upstream_id: &str,
    first_user_session_text: Option<&str>,
) -> Result<Json> {
    let obj = payload.as_object().context("Expected a JSON object")?;
    let existing = obj
        .get("metadata")
        .and_then(|metadata| metadata.get("user_id"))
        .and_then(Json::as_str);
    // Preserve an existing value only if it is already valid Claude Code format.
    if existing.is_some_and(|value| parse_metadata_user_id(value).is_some()) {
        return Ok(payload);
    }
    let (next, _) =
        bind_account_metadata_user_id(payload, upstream_id, None, None, None, false, first_user_session_text)?;
    Ok(next)
}

/// `hoistUserSystemToMessages`.
///
/// Moves caller-supplied `system` content into a synthetic leading
/// user/assistant turn so `payload.system` is reserved for the three mimicry
/// blocks.
/// <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/gateway_service.go#L4480-L4486>
pub fn hoist_user_system_to_messages(payload: Json) -> Result<Json> {
    let obj = payload.as_object().context("Expected a JSON object")?;
    let captured = match obj.get("system") {
        None => Text::from(""),
        Some(system) => {
            if let Some(text) = system.as_text() {
                text.clone()
            } else if let Some(blocks) = system.as_array() {
                let sep = Text::from("\n\n");
                let mut pieces: Vec<&Text> = Vec::new();
                for block in blocks {
                    if let Some(text) = block.get("text").and_then(Json::as_text)
                        && !text.is_empty()
                    {
                        if !pieces.is_empty() {
                            pieces.push(&sep);
                        }
                        pieces.push(text);
                    }
                }
                Text::concat(pieces)
            } else {
                Text::from("")
            }
        }
    };

    let mut next = obj.clone();
    next.shift_remove("system");

    if !captured.is_empty() {
        let prefix = Text::from("[System Instructions]\n");
        let hoisted_text = Text::concat([&prefix, &captured]);
        let mut messages = vec![
            json!({
                "role": "user",
                "content": json!([json!({ "type": "text", "text": hoisted_text })]),
            }),
            json!({
                "role": "assistant",
                "content": json!([json!({ "type": "text", "text": SYNTHETIC_ACK })]),
            }),
        ];
        if let Some(existing) = next.get("messages").and_then(Json::as_array) {
            messages.extend(existing.iter().cloned());
        }
        next.set("messages", Json::array(messages));
    }
    Ok(next.into())
}

/// `injectBillingBlock`.
pub fn inject_billing_block(payload: Json, first_user_fingerprint_text: Option<&str>) -> Result<Json> {
    inject_billing_block_with_version(payload, CLAUDE_CLI_VERSION, first_user_fingerprint_text)
}

/// Injects `system[0]` billing attribution with a specific CLI version.
pub fn inject_billing_block_with_version(
    payload: Json,
    cli_version: &str,
    first_user_fingerprint_text: Option<&str>,
) -> Result<Json> {
    let fingerprint = compute_cc_version_fingerprint(cli_version, &payload, first_user_fingerprint_text)?;
    let block = build_billing_block(cli_version, &fingerprint);
    let mut next = payload.as_object().context("Expected a JSON object")?.clone();
    next.set("system", Json::array(vec![block]));
    Ok(next.into())
}

/// `injectIdentityBlock`.
pub fn inject_identity_block(payload: Json) -> Result<Json> {
    let obj = payload.as_object().context("Expected a JSON object")?;
    let Some(system) = obj.get("system").and_then(Json::as_array) else {
        bail!("inject-identity-block: expected system to be an array (inject-billing-block must run first)");
    };
    let mut next_system = system.to_vec();
    next_system.push(identity_block());
    let mut next = obj.clone();
    next.set("system", Json::array(next_system));
    Ok(next.into())
}

fn has_1h_after_system(payload: &JsonObject) -> bool {
    let is_1h = |marker: Option<&Json>| {
        marker
            .and_then(Json::as_object)
            .and_then(|m| m.get("ttl"))
            .and_then(Json::as_str)
            == Some("1h")
    };
    if is_1h(payload.get("cache_control")) {
        return true;
    }
    if let Some(messages) = payload.get("messages").and_then(Json::as_array) {
        for message in messages {
            let Some(blocks) = message.get("content").and_then(Json::as_array) else {
                continue;
            };
            for block in blocks {
                if is_1h(block.get("cache_control")) {
                    return true;
                }
                if block.get("type").and_then(Json::as_str) == Some("tool_result")
                    && let Some(inner) = block.get("content").and_then(Json::as_array)
                    && inner.iter().any(|item| is_1h(item.get("cache_control")))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// `injectDefaultTemplate`.
///
/// Appends the cached default-template block at `system[2]`, upgrading its TTL
/// to `1h` when any downstream breakpoint uses `1h` so Anthropic's
/// longer-before-shorter TTL ordering holds.
/// <https://platform.claude.com/docs/en/build-with-claude/prompt-caching#mixing-different-ttls>
pub fn inject_default_template(payload: Json, model_id: &str) -> Result<Json> {
    let obj = payload.as_object().context("Expected a JSON object")?;
    let Some(system) = obj.get("system").and_then(Json::as_array) else {
        bail!("inject-default-template: expected system to be an array (inject-billing-block must run first)");
    };
    let mut template_block = pick_default_template_block(model_id);
    if has_1h_after_system(obj)
        && let Some(block_obj) = template_block.as_object_mut()
    {
        block_obj.set("cache_control", json!({ "type": "ephemeral", "ttl": "1h" }));
    }
    let mut next_system = system.to_vec();
    next_system.push(template_block);

    let mut protected = HashSet::new();
    protected.insert(next_system.len() - 1);
    if let Some(identity_index) = next_system.iter().position(|block| {
        block.get("text").and_then(Json::as_str) == Some(IDENTITY_BLOCK_TEXT)
            && block.get("cache_control").is_some_and(Json::is_truthy)
    }) {
        protected.insert(identity_index);
    }

    let mut next = obj.clone();
    next.set("system", Json::array(next_system));
    Ok(trim_caller_cache_breakpoints(next.into(), &protected))
}

/// Additional account context for first-party OAuth mimicry.
#[derive(Debug, Clone, Copy, Default)]
pub struct MimicryAccountContext<'a> {
    pub account_uuid: Option<&'a str>,
    pub device_id: Option<&'a str>,
    pub cli_version: Option<&'a str>,
    pub session_mask_id: Option<&'a str>,
    pub first_party_oauth: bool,
}

/// `applyClaudeCodeMimicry`.
///
/// Order is load-bearing: backfill -> synthesize `user_id` -> hoist system ->
/// billing block -> identity block -> default template.
pub fn apply_claude_code_mimicry(
    payload: Json,
    model: &UpstreamModel,
    upstream_id: &str,
    files: Option<&FileStore>,
) -> Result<Json> {
    apply_claude_code_mimicry_with_context(payload, model, upstream_id, files, MimicryAccountContext::default())
}

/// Full mimicry pipeline with optional account-bound identity and first-party
/// OAuth field normalization.
pub fn apply_claude_code_mimicry_with_context(
    payload: Json,
    model: &UpstreamModel,
    upstream_id: &str,
    files: Option<&FileStore>,
    ctx: MimicryAccountContext<'_>,
) -> Result<Json> {
    let obj = payload.as_object().context("Expected a JSON object")?;
    let existing_user_id = obj
        .get("metadata")
        .and_then(|metadata| metadata.get("user_id"))
        .and_then(Json::as_str);
    let has_valid_user_id = existing_user_id.is_some_and(|v| parse_metadata_user_id(v).is_some());
    let needs_session_id = ctx.session_mask_id.is_none() && !has_valid_user_id;
    let messages = obj.get("messages").and_then(Json::as_array).unwrap_or(&[]);
    let session_parts = if needs_session_id {
        first_user_message_text_parts(messages)
    } else {
        Vec::new()
    };
    let has_lazy_session = session_parts.iter().any(|part| matches!(part, Text::Lazy(_)));

    // When `payload.system` is non-empty, `hoist_user_system_to_messages`
    // prepends the 22-byte inline `[System Instructions]\n` banner as the first
    // user turn, covering all fingerprint indices (`[4, 7, 20]`) without
    // reading blobs.
    let first_text = if !has_non_empty_system_prompt(obj.get("system")) {
        extract_first_user_text(&payload)
    } else {
        None
    };
    let has_lazy_fingerprint = first_user_fingerprint_needs_unspill(first_text);

    let mut first_user_session_text: Option<String> = None;
    let mut first_user_fingerprint_text: Option<String> = None;
    if has_lazy_session || has_lazy_fingerprint {
        let files = files.context("LazyText blob store required to unspill first user message")?;
        let mut unspiller = Unspiller::new(files);
        if has_lazy_session {
            let mut resolved = Vec::new();
            for part in session_parts {
                let text = unspiller.text(part)?;
                if !text.is_empty() {
                    resolved.push(text);
                }
            }
            first_user_session_text = Some(resolved.join("\n"));
        }
        if has_lazy_fingerprint && let Some(first_text) = first_text {
            first_user_fingerprint_text = Some(unspiller.text(first_text)?.to_string());
        }
    }

    let step1 = backfill_required_fields_with_mode(payload, model, ctx.first_party_oauth)?;
    let step2 = if ctx.first_party_oauth {
        let (bound, _) = bind_account_metadata_user_id(
            step1,
            upstream_id,
            ctx.account_uuid,
            ctx.device_id,
            ctx.session_mask_id,
            false,
            first_user_session_text.as_deref(),
        )?;
        bound
    } else {
        synthesize_metadata_user_id(step1, upstream_id, first_user_session_text.as_deref())?
    };
    let step3 = hoist_user_system_to_messages(step2)?;
    let cli_version = ctx.cli_version.unwrap_or(CLAUDE_CLI_VERSION);
    let step4 = if model.options.anthropic_messages_strip_billing_attribution {
        let mut next = step3.as_object().context("Expected a JSON object")?.clone();
        next.set("system", Json::array(Vec::new()));
        next.into()
    } else {
        inject_billing_block_with_version(step3, cli_version, first_user_fingerprint_text.as_deref())?
    };
    let step5 = inject_identity_block(step4)?;
    inject_default_template(step5, &model.upstream_model_id)
}

#[cfg(test)]
mod tests {
    use floway_upstream_shared::model::UpstreamModel;

    use super::*;

    #[test]
    fn mimicry_hoists_system_and_trims_cache_breakpoints() {
        let mut model = UpstreamModel::listed("claude-opus-5-5");
        model.limits.max_output_tokens = Some(16384.0);

        let payload = json!({
            "system": "Be helpful.",
            "tools": json!([
                json!({ "name": "t1", "cache_control": json!({ "type": "ephemeral" }) }),
            ]),
            "messages": json!([
                json!({
                    "role": "user",
                    "content": json!([
                        json!({ "type": "text", "text": "one", "cache_control": json!({ "type": "ephemeral" }) }),
                        json!({ "type": "text", "text": "two", "cache_control": json!({ "type": "ephemeral" }) }),
                        json!({ "type": "text", "text": "three", "cache_control": json!({ "type": "ephemeral", "ttl": "1h" }) }),
                    ])
                })
            ])
        });

        let out = apply_claude_code_mimicry(payload, &model, "up-1", None).unwrap();
        assert_eq!(out.get("max_tokens").and_then(Json::as_f64), Some(16384.0));
        assert_eq!(out.get("temperature").and_then(Json::as_f64), Some(1.0));
        assert!(
            out.get("metadata")
                .and_then(|m| m.get("user_id"))
                .and_then(Json::as_str)
                .is_some()
        );

        let system = out.get("system").and_then(Json::as_array).unwrap();
        assert_eq!(system.len(), 3);
        assert!(
            system[0]
                .get("text")
                .and_then(Json::as_str)
                .unwrap()
                .starts_with("x-anthropic-billing-header: cc_version=2.1.333.")
        );
        assert_eq!(system[1].get("text").and_then(Json::as_str), Some(IDENTITY_BLOCK_TEXT));
        assert_eq!(
            system[2]
                .get("cache_control")
                .and_then(|cc| cc.get("ttl"))
                .and_then(Json::as_str),
            Some("1h")
        );

        let messages = out.get("messages").and_then(Json::as_array).unwrap();
        assert_eq!(messages.len(), 3);
        // Synthetic user + assistant turns hoisted before original user turn.
        assert_eq!(messages[0].get("role").and_then(Json::as_str), Some("user"));
        assert_eq!(messages[1].get("role").and_then(Json::as_str), Some("assistant"));
        // 2 protected system breakpoints leave 2 for caller -> last 2 content blocks keep theirs; first & tool lose theirs.
        let user_blocks = messages[2].get("content").and_then(Json::as_array).unwrap();
        assert!(user_blocks[0].get("cache_control").is_none());
        assert!(user_blocks[1].get("cache_control").is_some());
        assert!(user_blocks[2].get("cache_control").is_some());
        assert!(
            out.get("tools").unwrap().as_array().unwrap()[0]
                .get("cache_control")
                .is_none()
        );
    }
}
