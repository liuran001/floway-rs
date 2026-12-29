//! Complete re-mimicry pipeline for non-CC-shaped inbound traffic. Port of
//! `upstreams/core/runtime/src/client-profiles/claude-code/mimicry.ts`, with the
//! system-prompt placement and default fields of CLIProxyAPI `main`
//! (`claude_executor_cloaking.go`): caller system text becomes `role=system`
//! messages on models that accept them, with no synthetic acknowledgement turn.

use std::collections::HashSet;

use anyhow::{Context as _, Result, bail};
use floway_json::{Json, JsonObject, ObjectExt as _, Text, Unspiller, encode_hex, json};
use floway_platform::FileStore;
use floway_protocols::anthropic_messages::FALLBACK_MAX_TOKENS;
use floway_upstream_shared::model::UpstreamModel;
use sha2::{Digest as _, Sha256};

use crate::uuid;

use super::capabilities::{ModelClass, RequestSummary};
use super::detection::parse_metadata_user_id;
use super::headers::CLAUDE_CLI_VERSION;
use super::system_blocks::{
    IDENTITY_BLOCK_TEXT, build_billing_block, compute_cc_version_fingerprint, default_cache_control,
    extract_fingerprint_user_text, first_user_fingerprint_needs_unspill, identity_block, normalize_cache_control_scope,
    pick_default_template_block, trim_caller_cache_breakpoints,
};

/// `backfillRequiredFields`.
pub fn backfill_required_fields(payload: Json, model: &UpstreamModel) -> Result<Json> {
    backfill_required_fields_with_mode(payload, model, false)
}

/// Whether a forced tool choice rules out extended thinking.
fn forces_tool_use(obj: &JsonObject) -> bool {
    matches!(
        obj.get("tool_choice")
            .and_then(|choice| choice.get("type"))
            .and_then(Json::as_str),
        Some("any" | "tool")
    )
}

/// Defaults Claude Code itself sends on the 5.x models: adaptive thinking with
/// the progress display, `output_config.effort = "medium"` and an empty
/// `diagnostics` chain. Models outside that generation, a thinking-disabled
/// request, a forced tool choice and a non-default temperature are left alone,
/// because the fields would be rejected or change what the caller asked for.
fn backfill_modern_defaults(next: &mut JsonObject, model: ModelClass) {
    if !model.accepts_modern_defaults() {
        return;
    }
    let temperature_ok = next
        .get("temperature")
        .is_none_or(|t| t.is_null() || t.as_f64() == Some(1.0));
    let thinking_absent = next.get("thinking").is_none_or(Json::is_null);
    if thinking_absent && model.uses_progress_display() && temperature_ok && !forces_tool_use(next) {
        next.set("thinking", json!({ "type": "adaptive" }));
    }
    let thinking_type = next
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_owned();
    if matches!(thinking_type.as_str(), "adaptive" | "enabled")
        && model.uses_progress_display()
        && let Some(thinking) = next.get_mut("thinking").and_then(Json::as_object_mut)
        && thinking.get("display").is_none_or(Json::is_null)
    {
        thinking.set("display", "updates");
    }
    if model.has_per_turn_effort() && thinking_type != "disabled" {
        let output_config_absent = next.get("output_config").is_none_or(Json::is_null);
        if output_config_absent {
            next.set("output_config", json!({ "effort": "medium" }));
        } else if let Some(config) = next.get_mut("output_config").and_then(Json::as_object_mut)
            && config.get("effort").is_none_or(Json::is_null)
        {
            config.set("effort", "medium");
        }
    }
    if next.get("diagnostics").is_none_or(Json::is_null) {
        next.set("diagnostics", json!({ "previous_message_id": Json::Null }));
    }
}

/// Drops the API-default `tool_choice: {"type": "auto"}` on cloaked main turns,
/// matching native Claude Code which omits it. Every other shape — including
/// `auto` with `disable_parallel_tool_use`, `any`, `tool`, `none`, or any extra
/// key — is preserved so request semantics never change.
fn drop_default_auto_tool_choice(obj: &mut JsonObject) {
    let is_default_auto = obj
        .get("tool_choice")
        .and_then(Json::as_object)
        .is_some_and(|choice| choice.len() == 1 && choice.get("type").and_then(Json::as_str) == Some("auto"));
    if is_default_auto {
        obj.shift_remove("tool_choice");
    }
}

/// Backfills missing required Claude Code fields. When `first_party_oauth` is
/// true, also backfills an empty `tools: []` array, the 5.x default fields
/// ([`backfill_modern_defaults`]) and default Claude Code `context_management`
/// when thinking is enabled/adaptive (matching sub2api).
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
        backfill_modern_defaults(&mut next, ModelClass::of(&model.upstream_model_id));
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

/// Rebinds the three identity members of an existing JSON `metadata.user_id`
/// and keeps every other member (`cc_entrypoint`, fields newer clients add) in
/// its place, so the real client's shape survives the rebinding.
fn rebind_json_user_id(raw: &str, device_id: &str, account_uuid: &str, session_id: &str) -> Option<String> {
    let mut parsed: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    let members = parsed.as_object_mut()?;
    members.insert("device_id".to_owned(), device_id.into());
    members.insert("account_uuid".to_owned(), account_uuid.into());
    members.insert("session_id".to_owned(), session_id.into());
    serde_json::to_string(&parsed).ok()
}

/// Rewrites `metadata.user_id` to bind an upstream subscription account's
/// `device_id`, `account_uuid`, and isolated `session_id` (or optional rolling
/// `session_mask_id`), returning the updated payload and effective session ID.
/// An existing JSON `user_id` keeps all of its other members; the legacy
/// `user_<device>_account_<uuid>_session_<uuid>` form stays legacy when
/// `preserve_legacy_format` is set.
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
    let user_id = match (existing_raw, &parsed_existing) {
        (Some(raw), Some(parsed)) if parsed.is_new_format => {
            rebind_json_user_id(raw, &effective_device, effective_account, &effective_session)
        }
        _ => None,
    }
    .unwrap_or_else(|| format_user_id(&effective_device, effective_account, &effective_session, use_legacy));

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
/// Runs BEFORE `relocate_user_system` so `session_id` derives from the
/// caller's real first user message, not from relocated system text.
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

/// One caller `system` block carried out of the top-level slot.
struct SystemBlock {
    text: Text,
    cache_control: Option<Json>,
}

fn is_mimicry_owned_system_text(text: &Text) -> bool {
    match text {
        Text::Inline(text) => text.starts_with("x-anthropic-billing-header") || text.trim() == IDENTITY_BLOCK_TEXT,
        Text::Lazy(_) => false,
    }
}

/// Caller `system` blocks worth forwarding. The billing attribution and the
/// Claude Code identity banner are mimicry-owned and dropped, so a caller that
/// already sent them does not duplicate them.
fn collect_system_blocks(system: Option<&Json>) -> Vec<SystemBlock> {
    let Some(system) = system else {
        return Vec::new();
    };
    if let Some(text) = system.as_text() {
        return if text.is_empty() || is_mimicry_owned_system_text(text) {
            Vec::new()
        } else {
            vec![SystemBlock {
                text: text.clone(),
                cache_control: None,
            }]
        };
    }
    system
        .as_array()
        .unwrap_or(&[])
        .iter()
        .filter_map(|block| {
            let text = block.get("text").and_then(Json::as_text)?;
            if text.is_empty() || is_mimicry_owned_system_text(text) {
                return None;
            }
            Some(SystemBlock {
                text: text.clone(),
                cache_control: block.get("cache_control").filter(|cc| cc.is_truthy()).cloned(),
            })
        })
        .collect()
}

fn text_block(text: Text, cache_control: Option<Json>) -> Json {
    let mut block = JsonObject::new();
    block.set("type", "text");
    block.set("text", text);
    if let Some(cache_control) = cache_control {
        block.set("cache_control", cache_control);
    }
    block.into()
}

/// Whether the request already involves an advisor tool. Anthropic binds an
/// advisor result to the conversation layout, so inserting turns into the
/// history would invalidate it; the caller's system text then stays top-level.
fn involves_advisor(obj: &JsonObject) -> bool {
    let advisor_tool = obj.get("tools").and_then(Json::as_array).is_some_and(|tools| {
        tools.iter().any(|tool| {
            tool.get("type")
                .and_then(Json::as_str)
                .is_some_and(|kind| kind.trim().to_ascii_lowercase().starts_with("advisor_"))
        })
    });
    advisor_tool
        || obj.get("messages").and_then(Json::as_array).is_some_and(|messages| {
            messages.iter().any(|message| {
                message.get("content").and_then(Json::as_array).is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        matches!(
                            block.get("type").and_then(Json::as_str),
                            Some("advisor_tool_result" | "advisor_redacted_result")
                        ) || (block.get("type").and_then(Json::as_str) == Some("server_tool_use")
                            && block.get("name").and_then(Json::as_str) == Some("advisor"))
                    })
                })
            })
        })
}

fn first_user_message_index(messages: &[Json]) -> Option<usize> {
    messages
        .iter()
        .position(|message| message.get("role").and_then(Json::as_str) == Some("user"))
}

/// Inserts `blocks` after the leading run of user turns as `role=system`
/// messages (one per block, original `cache_control` kept). Returns `false`
/// when the request has no user turn to anchor them to.
fn insert_system_messages(next: &mut JsonObject, blocks: &mut Vec<SystemBlock>) -> bool {
    let Some(messages) = next.get("messages").and_then(Json::as_array) else {
        return false;
    };
    let Some(first_user) = first_user_message_index(messages) else {
        return false;
    };
    let insert_at = messages[first_user..]
        .iter()
        .take_while(|message| message.get("role").and_then(Json::as_str) == Some("user"))
        .count()
        + first_user;
    let mut out: Vec<Json> = Vec::with_capacity(messages.len() + blocks.len());
    out.extend(messages[..insert_at].iter().cloned());
    for block in blocks.drain(..) {
        out.push(json!({
            "role": "system",
            "content": json!([text_block(block.text, block.cache_control)]),
        }));
    }
    out.extend(messages[insert_at..].iter().cloned());
    next.set("messages", Json::array(out));
    true
}

/// Prepends `blocks` to the first user turn as `<system-reminder>` text, for
/// models that reject a `role=system` message. Leading `tool_result` blocks
/// stay first, as the Messages API requires.
fn prepend_system_reminders(next: &mut JsonObject, blocks: &mut Vec<SystemBlock>) -> bool {
    let Some(messages) = next.get("messages").and_then(Json::as_array) else {
        return false;
    };
    let Some(first_user) = first_user_message_index(messages) else {
        return false;
    };
    let mut content: Vec<Json> = match messages[first_user].get("content") {
        Some(content) if content.as_text().is_some() => {
            vec![text_block(
                content.as_text().cloned().unwrap_or_else(|| Text::from("")),
                None,
            )]
        }
        Some(content) => content.as_array().map(<[Json]>::to_vec).unwrap_or_default(),
        None => Vec::new(),
    };
    let insert_at = content
        .iter()
        .take_while(|block| block.get("type").and_then(Json::as_str) == Some("tool_result"))
        .count();
    let reminders: Vec<Json> = blocks
        .drain(..)
        .map(|block| {
            let open = Text::from("<system-reminder>\n");
            let close = Text::from(if block.text_ends_with_newline() {
                "</system-reminder>"
            } else {
                "\n</system-reminder>"
            });
            text_block(Text::concat([&open, &block.text, &close]), block.cache_control)
        })
        .collect();
    content.splice(insert_at..insert_at, reminders);
    let mut message = messages[first_user].as_object().cloned().unwrap_or_default();
    message.set("content", Json::array(content));
    let mut out = messages.to_vec();
    out[first_user] = message.into();
    next.set("messages", Json::array(out));
    true
}

impl SystemBlock {
    fn text_ends_with_newline(&self) -> bool {
        match &self.text {
            Text::Inline(text) => text.ends_with('\n'),
            Text::Lazy(_) => false,
        }
    }
}

/// Where the caller's system text goes after the mimicry blocks take
/// `payload.system`.
pub struct RelocatedSystem {
    pub payload: Json,
    /// Blocks that must stay in the top-level `system` array behind the
    /// mimicry blocks (advisor requests, or no user turn to attach to).
    pub carried: Vec<Json>,
}

/// Moves caller-supplied `system` content out of `payload.system`, which is
/// reserved for the mimicry blocks.
///
/// - Models that accept a mid-conversation `role=system` turn get one such
///   message per caller block behind the leading user turn, with no synthetic
///   acknowledgement and the caller's `cache_control` intact.
/// - Claude 3/4 models, which reject that turn, get `<system-reminder>` blocks
///   at the start of the first user turn instead.
/// - Advisor requests keep the text top-level (see [`involves_advisor`]).
///
/// <https://raw.githubusercontent.com/router-for-me/CLIProxyAPI/main/internal/runtime/executor/claude_executor_cloaking.go>
pub fn relocate_user_system(payload: Json, model_id: &str) -> Result<RelocatedSystem> {
    let obj = payload.as_object().context("Expected a JSON object")?;
    let mut blocks = collect_system_blocks(obj.get("system"));
    let mut next = obj.clone();
    next.shift_remove("system");
    if blocks.is_empty() {
        return Ok(RelocatedSystem {
            payload: next.into(),
            carried: Vec::new(),
        });
    }
    let placed = if involves_advisor(obj) {
        false
    } else if ModelClass::of(model_id).legacy_system_reminder {
        prepend_system_reminders(&mut next, &mut blocks)
    } else {
        insert_system_messages(&mut next, &mut blocks)
    };
    let carried = if placed {
        Vec::new()
    } else {
        blocks
            .into_iter()
            .map(|block| text_block(block.text, block.cache_control))
            .collect()
    };
    Ok(RelocatedSystem {
        payload: next.into(),
        carried,
    })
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
    inject_default_template_with_carried(payload, model_id, Vec::new())
}

/// [`inject_default_template`] that also keeps `carried` caller system blocks
/// behind the template (see [`RelocatedSystem::carried`]).
pub fn inject_default_template_with_carried(payload: Json, model_id: &str, carried: Vec<Json>) -> Result<Json> {
    let obj = payload.as_object().context("Expected a JSON object")?;
    let Some(system) = obj.get("system").and_then(Json::as_array) else {
        bail!("inject-default-template: expected system to be an array (inject-billing-block must run first)");
    };
    let mut template_block = pick_default_template_block(model_id);
    let upgrade_ttl = has_1h_after_system(obj);
    if upgrade_ttl && let Some(block_obj) = template_block.as_object_mut() {
        block_obj.set("cache_control", default_cache_control(true));
    }
    let mut next_system = system.to_vec();
    if upgrade_ttl {
        // The identity breakpoint sits before the template, so it needs the
        // longer TTL too.
        for block in &mut next_system {
            if block.get("text").and_then(Json::as_str) == Some(IDENTITY_BLOCK_TEXT)
                && let Some(block_obj) = block.as_object_mut()
            {
                block_obj.set("cache_control", default_cache_control(true));
            }
        }
    }
    next_system.push(template_block);
    let template_index = next_system.len() - 1;
    next_system.extend(carried);

    let mut protected = HashSet::new();
    protected.insert(template_index);
    if let Some(identity_index) = next_system.iter().position(|block| {
        block.get("text").and_then(Json::as_str) == Some(IDENTITY_BLOCK_TEXT)
            && block.get("cache_control").is_some_and(Json::is_truthy)
    }) {
        protected.insert(identity_index);
    }

    let mut next = obj.clone();
    next.set("system", Json::array(next_system));
    Ok(normalize_cache_control_scope(trim_caller_cache_breakpoints(
        next.into(),
        &protected,
    )))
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
/// Order is load-bearing: backfill -> synthesize `user_id` -> relocate system ->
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

    // The fingerprint reads the first real user text (internal reminder blocks
    // are skipped), which relocating the caller's system text never changes.
    let first_text = extract_fingerprint_user_text(&payload);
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

    let is_probe_or_helper = RequestSummary::scan(Some(&payload)).is_probe_or_helper();
    let mut step1 = backfill_required_fields_with_mode(payload, model, ctx.first_party_oauth)?;
    if !is_probe_or_helper && let Some(obj) = step1.as_object_mut() {
        drop_default_auto_tool_choice(obj);
    }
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
    let RelocatedSystem {
        payload: step3,
        carried,
    } = relocate_user_system(step2, &model.upstream_model_id)?;
    let cli_version = ctx.cli_version.unwrap_or(CLAUDE_CLI_VERSION);
    let step4 = if model.options.anthropic_messages_strip_billing_attribution {
        let mut next = step3.as_object().context("Expected a JSON object")?.clone();
        next.set("system", Json::array(Vec::new()));
        next.into()
    } else {
        inject_billing_block_with_version(step3, cli_version, first_user_fingerprint_text.as_deref())?
    };
    let step5 = inject_identity_block(step4)?;
    inject_default_template_with_carried(step5, &model.upstream_model_id, carried)
}

#[cfg(test)]
mod tests {
    use floway_upstream_shared::model::UpstreamModel;

    use super::*;

    #[test]
    fn mimicry_relocates_system_as_role_system_and_trims_cache_breakpoints() {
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
                .starts_with("x-anthropic-billing-header: cc_version=2.1.358.")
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
        // The caller's system text becomes one `role=system` turn behind the
        // user turn, with no synthetic acknowledgement.
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].get("role").and_then(Json::as_str), Some("user"));
        assert_eq!(messages[1].get("role").and_then(Json::as_str), Some("system"));
        assert_eq!(
            messages[1]
                .get("content")
                .and_then(Json::as_array)
                .and_then(|blocks| blocks[0].get("text"))
                .and_then(Json::as_str),
            Some("Be helpful.")
        );
        // 2 protected system breakpoints leave 2 for caller -> last 2 content blocks keep theirs; first & tool lose theirs.
        let user_blocks = messages[0].get("content").and_then(Json::as_array).unwrap();
        assert!(user_blocks[0].get("cache_control").is_none());
        assert!(user_blocks[1].get("cache_control").is_some());
        assert!(user_blocks[2].get("cache_control").is_some());
        assert!(
            out.get("tools").unwrap().as_array().unwrap()[0]
                .get("cache_control")
                .is_none()
        );
        // Outside first-party OAuth the 5.x defaults stay off.
        assert!(out.get("diagnostics").is_none());
        // The template blocks are cached globally.
        assert_eq!(
            system[2]
                .get("cache_control")
                .and_then(|cc| cc.get("scope"))
                .and_then(Json::as_str),
            Some("global")
        );
    }

    fn first_party(model_id: &str) -> Json {
        let mut model = UpstreamModel::listed(model_id);
        model.limits.max_output_tokens = Some(16384.0);
        let payload = json!({ "messages": json!([json!({ "role": "user", "content": "hi" })]) });
        apply_claude_code_mimicry_with_context(
            payload,
            &model,
            "up-1",
            None,
            MimicryAccountContext {
                first_party_oauth: true,
                ..MimicryAccountContext::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn modern_models_get_effort_diagnostics_and_thinking_defaults_on_first_party() {
        let out = first_party("claude-opus-5-6");
        assert_eq!(
            out.get("diagnostics")
                .and_then(|d| d.get("previous_message_id"))
                .map(Json::is_null),
            Some(true)
        );
        assert_eq!(
            out.get("output_config")
                .and_then(|config| config.get("effort"))
                .and_then(Json::as_str),
            Some("medium")
        );
        let thinking = out.get("thinking").unwrap();
        assert_eq!(thinking.get("type").and_then(Json::as_str), Some("adaptive"));
        assert_eq!(thinking.get("display").and_then(Json::as_str), Some("updates"));
    }

    #[test]
    fn old_models_are_not_blindly_patched_on_first_party() {
        let out = first_party("claude-sonnet-4-5-20250929");
        assert!(out.get("diagnostics").is_none());
        assert!(out.get("output_config").is_none());
        assert!(out.get("thinking").is_none());
    }

    #[test]
    fn legacy_models_get_system_reminders_and_no_modern_defaults() {
        let mut model = UpstreamModel::listed("claude-sonnet-4-5-20250929");
        model.limits.max_output_tokens = Some(8192.0);
        let payload = json!({
            "system": json!([json!({ "type": "text", "text": "Speak French.", "cache_control": json!({ "type": "ephemeral" }) })]),
            "messages": json!([json!({ "role": "user", "content": "hi" })])
        });

        let out = apply_claude_code_mimicry(payload, &model, "up-1", None).unwrap();
        let messages = out.get("messages").and_then(Json::as_array).unwrap();
        assert_eq!(messages.len(), 1);
        let blocks = messages[0].get("content").and_then(Json::as_array).unwrap();
        assert_eq!(
            blocks[0].get("text").and_then(Json::as_str),
            Some("<system-reminder>\nSpeak French.\n</system-reminder>")
        );
        assert!(blocks[0].get("cache_control").is_some());
        assert_eq!(blocks[1].get("text").and_then(Json::as_str), Some("hi"));
        // Old models are not blindly patched with fields they may reject.
        assert!(out.get("diagnostics").is_none());
        assert!(out.get("output_config").is_none());
        assert!(out.get("thinking").is_none());
    }

    #[test]
    fn advisor_requests_keep_caller_system_after_the_template() {
        let model = UpstreamModel::listed("claude-opus-5-5");
        let payload = json!({
            "system": "Be helpful.",
            "tools": json!([json!({ "type": "advisor_20260301", "name": "advisor" })]),
            "messages": json!([json!({ "role": "user", "content": "hi" })])
        });

        let out = apply_claude_code_mimicry(payload, &model, "up-1", None).unwrap();
        let system = out.get("system").and_then(Json::as_array).unwrap();
        assert_eq!(system.len(), 4);
        assert_eq!(system[3].get("text").and_then(Json::as_str), Some("Be helpful."));
        assert_eq!(out.get("messages").and_then(Json::as_array).unwrap().len(), 1);
    }

    #[test]
    fn caller_billing_and_identity_blocks_are_not_duplicated() {
        let model = UpstreamModel::listed("claude-opus-5-5");
        let payload = json!({
            "system": json!([
                json!({ "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.1.abc; cc_entrypoint=cli; cch=00000;" }),
                json!({ "type": "text", "text": IDENTITY_BLOCK_TEXT }),
            ]),
            "messages": json!([json!({ "role": "user", "content": "hi" })])
        });

        let out = apply_claude_code_mimicry(payload, &model, "up-1", None).unwrap();
        assert_eq!(out.get("system").and_then(Json::as_array).unwrap().len(), 3);
        assert_eq!(out.get("messages").and_then(Json::as_array).unwrap().len(), 1);
    }

    #[test]
    fn mimicry_drops_exact_default_auto_tool_choice_and_keeps_all_other_shapes() {
        let model = UpstreamModel::listed("claude-opus-5-5");
        let cases = [
            ("exact auto dropped", json!({ "type": "auto" }), false),
            (
                "auto with disable_parallel_tool_use true kept",
                json!({ "type": "auto", "disable_parallel_tool_use": true }),
                true,
            ),
            (
                "auto with disable_parallel_tool_use false kept",
                json!({ "type": "auto", "disable_parallel_tool_use": false }),
                true,
            ),
            ("any kept", json!({ "type": "any" }), true),
            ("tool kept", json!({ "type": "tool", "name": "lookup" }), true),
            ("none kept", json!({ "type": "none" }), true),
            (
                "auto with extra key kept",
                json!({ "type": "auto", "name": "lookup" }),
                true,
            ),
        ];

        for (label, choice, want_exists) in cases {
            let payload = json!({
                "max_tokens": 1024.0,
                "tools": json!([json!({ "name": "lookup", "input_schema": json!({ "type": "object" }) })]),
                "tool_choice": choice.clone(),
                "messages": json!([json!({ "role": "user", "content": "hello" })]),
            });
            let out = apply_claude_code_mimicry_with_context(
                payload,
                &model,
                "up-1",
                None,
                MimicryAccountContext {
                    first_party_oauth: true,
                    ..MimicryAccountContext::default()
                },
            )
            .unwrap();
            assert_eq!(out.get("tool_choice").is_some(), want_exists, "case `{label}` mismatch");
            if want_exists {
                assert_eq!(out.get("tool_choice"), Some(&choice), "case `{label}` mutated");
            }
        }
    }

    #[test]
    fn mimicry_keeps_default_auto_tool_choice_on_probe_and_title_helper() {
        let model = UpstreamModel::listed("claude-opus-5-5");
        let probe = json!({
            "max_tokens": 1.0,
            "tool_choice": json!({ "type": "auto" }),
            "messages": json!([json!({ "role": "user", "content": "quota" })]),
        });
        let probe_out = apply_claude_code_mimicry_with_context(
            probe,
            &model,
            "up-1",
            None,
            MimicryAccountContext {
                first_party_oauth: true,
                ..MimicryAccountContext::default()
            },
        )
        .unwrap();
        assert_eq!(probe_out.get("tool_choice"), Some(&json!({ "type": "auto" })));

        let helper = json!({
            "max_tokens": 64.0,
            "tool_choice": json!({ "type": "auto" }),
            "output_config": json!({
                "format": json!({
                    "type": "json_schema",
                    "schema": json!({ "properties": json!({ "title": json!({ "type": "string" }) }) }),
                })
            }),
            "messages": json!([json!({ "role": "user", "content": "summarize" })]),
        });
        let helper_out = apply_claude_code_mimicry_with_context(
            helper,
            &model,
            "up-1",
            None,
            MimicryAccountContext {
                first_party_oauth: true,
                ..MimicryAccountContext::default()
            },
        )
        .unwrap();
        assert_eq!(helper_out.get("tool_choice"), Some(&json!({ "type": "auto" })));
    }
}
