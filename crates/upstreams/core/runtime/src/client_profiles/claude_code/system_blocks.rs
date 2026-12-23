//! Three-block `system` array and fingerprint / cache-breakpoint helpers for
//! the Claude Code re-mimicry path. Port of
//! `upstreams/core/runtime/src/client-profiles/claude-code/system-blocks.ts`.

use std::collections::HashSet;
use std::sync::OnceLock;

use anyhow::{Result, bail};
use floway_json::{Json, JsonObject, LazyTextChunk, ObjectExt as _, Text, encode_hex, json};
use regress::Regex;
use sha2::{Digest as _, Sha256};

/// Byte-exact identity banner real CC sends as `system[1]`.
/// <https://harness.dtmont.com/claude-code/system-prompt/>
pub const IDENTITY_BLOCK_TEXT: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

pub fn identity_block() -> Json {
    json!({
        "type": "text",
        "text": IDENTITY_BLOCK_TEXT,
        "cache_control": json!({ "type": "ephemeral" }),
    })
}

/// `system[2]` Classic boilerplate aligned to sub2api's
/// `claudeCodeSystemPromptExpansion`.
/// <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/gateway_service.go#L60-L70>
/// <https://harness.dtmont.com/claude-code/system-prompt/>
pub const DEFAULT_TEMPLATE_TEXT: &str = "\
You are an interactive agent that helps users with software engineering tasks. Use the instructions below and the tools available to you to assist the user.

IMPORTANT: Assist with authorized security testing, defensive security, CTF challenges, and educational contexts. Refuse requests for destructive techniques, DoS attacks, mass targeting, supply chain compromise, or detection evasion for malicious purposes. Dual-use security tools (C2 frameworks, credential testing, exploit development) require clear authorization context: pentesting engagements, CTF competitions, security research, or defensive use cases.
IMPORTANT: You must NEVER generate or guess URLs for the user unless you are confident that the URLs are for helping the user with programming. You may use URLs provided by the user in their messages or local files.

# Tone and style
 - Only use emojis if the user explicitly requests it. Avoid using emojis in all communication unless asked.
 - Your responses should be short and concise.
 - When referencing specific functions or pieces of code include the pattern file_path:line_number to allow the user to easily navigate to the source code location.
 - When referencing GitHub issues or pull requests, use the owner/repo#123 format (e.g. anthropics/claude-code#100) so they render as clickable links.
 - Do not use a colon before tool calls. Your tool calls may not be shown directly in the output, so text like \"Let me read the file:\" followed by a read tool call should just be \"Let me read the file.\" with a period.";

pub fn default_template_block() -> Json {
    json!({
        "type": "text",
        "text": DEFAULT_TEMPLATE_TEXT,
        "cache_control": json!({ "type": "ephemeral" }),
    })
}

/// Lean-layout `system[2]` boilerplate for Claude models carrying Claude Code's
/// `lean_prompt` capability.
/// <https://harness.dtmont.com/claude-code/system-prompt/>
/// <https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-2.1.333.tgz>
pub const LEAN_TEMPLATE_TEXT: &str = "\
You are an agent working with the user toward their goals, using your own judgment along the way.

IMPORTANT: Assist with authorized security testing, defensive security, CTF challenges, and educational contexts. Refuse requests for destructive techniques, DoS attacks, mass targeting, supply chain compromise, or detection evasion for malicious purposes. Dual-use security tools (C2 frameworks, credential testing, exploit development) require clear authorization context: pentesting engagements, CTF competitions, security research, or defensive use cases.

# Harness
 - Text you output outside of tool use is displayed to the user as Github-flavored markdown in a terminal.
 - Reference code as `file_path:line_number` — it's clickable.";

pub fn lean_template_block() -> Json {
    json!({
        "type": "text",
        "text": LEAN_TEMPLATE_TEXT,
        "cache_control": json!({ "type": "ephemeral" }),
    })
}

/// Matches Claude model IDs that select Claude Code's Lean prompt layout in
/// `@anthropic-ai/claude-code-linux-x64@2.1.333` (`lean_prompt` capability).
/// <https://harness.dtmont.com/claude-code/system-prompt/>
/// <https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-2.1.333.tgz>
pub fn is_lean_prompt_model(model_id: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::with_flags(
            r"(?:^|[./:@-])claude-(?:(?:opus|fable|mythos|haiku)-5|sonnet-5-[1-9](?=$|[.\-_:@[])|[a-z]+-(?:[6-9]|[1-9]\d))(?:$|[.\-_:@[])|(?:^|[./:@-])claude-[a-z0-9-]+-eap(?:$|[.\-_:@[])",
            "i",
        )
        .expect("LEAN_PROMPT_MODEL_RE is valid")
    });
    re.find(model_id).is_some()
}

/// `pickDefaultTemplateBlock`.
pub fn pick_default_template_block(model_id: &str) -> Json {
    if is_lean_prompt_model(model_id) {
        lean_template_block()
    } else {
        default_template_block()
    }
}

/// 12-char ASCII salt, NOT hex-decoded. Ported from sub2api's
/// `backend/internal/service/gateway_billing_block.go`:
/// <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/gateway_billing_block.go#L13>
const FINGERPRINT_SALT_ASCII: &[u8] = b"59cf53e54c78";

/// Byte indices into the first user-role text; see `FINGERPRINT_SALT_ASCII`.
const FINGERPRINT_INDICES: [usize; 3] = [4, 7, 20];
const MAX_FINGERPRINT_INDEX: usize = 20;

/// `extractFirstUserText`.
pub fn extract_first_user_text(body: &Json) -> Option<&Text> {
    let messages = body.get("messages")?.as_array()?;
    for msg in messages {
        if msg.get("role").and_then(Json::as_str) != Some("user") {
            continue;
        }
        let content = msg.get("content")?;
        if let Some(text) = content.as_text() {
            return Some(text);
        }
        if let Some(blocks) = content.as_array() {
            for block in blocks {
                if block.get("type").and_then(Json::as_str) == Some("text")
                    && let Some(text) = block.get("text").and_then(Json::as_text)
                {
                    return Some(text);
                }
            }
        }
        return None;
    }
    None
}

fn inline_fingerprint_bytes(text: Option<&Text>) -> Option<&[u8]> {
    let Some(text) = text else {
        return Some(b"");
    };
    match text {
        Text::Inline(s) => Some(s.as_bytes()),
        Text::Lazy(lazy) => match lazy.chunks().first() {
            Some(LazyTextChunk::Inline(prefix)) if prefix.len() > MAX_FINGERPRINT_INDEX => Some(prefix.as_bytes()),
            _ => None,
        },
    }
}

/// `firstUserFingerprintNeedsUnspill`.
pub fn first_user_fingerprint_needs_unspill(text: Option<&Text>) -> bool {
    matches!(text, Some(Text::Lazy(_))) && inline_fingerprint_bytes(text).is_none()
}

/// `computeCcVersionFingerprint`: `SHA-256(salt + body-derived 3 bytes + version)`,
/// first 3 lowercase hex chars.
pub fn compute_cc_version_fingerprint(
    version: &str,
    body: &Json,
    first_user_text_override: Option<&str>,
) -> Result<String> {
    let utf8 = match inline_fingerprint_bytes(extract_first_user_text(body)) {
        Some(bytes) => bytes,
        None => match first_user_text_override {
            Some(override_text) => override_text.as_bytes(),
            None => {
                bail!("Cannot compute Claude Code version fingerprint from spilled LazyText; unspill before calling")
            }
        },
    };
    let mut chars = [0u8; 3];
    for (slot, &idx) in chars.iter_mut().zip(&FINGERPRINT_INDICES) {
        *slot = utf8.get(idx).copied().unwrap_or(0x30);
    }
    let mut hasher = Sha256::new();
    hasher.update(FINGERPRINT_SALT_ASCII);
    hasher.update(chars);
    hasher.update(version.as_bytes());
    let digest = hasher.finalize();
    Ok(encode_hex(&digest)[..3].to_owned())
}

/// `buildBillingBlock`.
/// `cch=00000` is a literal placeholder, not a client-computed hash.
/// <https://github.com/Wei-Shaw/sub2api/commit/e51c9e50b5376cb486a0b7123e5f1ec026d5c526>
pub fn build_billing_block(version: &str, fingerprint: &str) -> Json {
    json!({
        "type": "text",
        "text": format!("x-anthropic-billing-header: cc_version={version}.{fingerprint}; cc_entrypoint=cli; cch=00000;"),
    })
}

/// Anthropic's prompt-caching API enforces a maximum of 4 cache points per
/// request across system blocks, tools, and message content blocks.
/// <https://platform.claude.com/docs/en/build-with-claude/prompt-caching>
pub const ANTHROPIC_CACHE_BREAKPOINT_CAP: usize = 4;

fn has_cache_control(item: &Json) -> bool {
    item.get("cache_control").is_some_and(Json::is_truthy)
}

fn strip_cache_control(item: Json) -> Json {
    let Some(obj) = item.as_object() else {
        return item;
    };
    if !obj.contains_key("cache_control") {
        return item;
    }
    let mut next = obj.clone();
    next.shift_remove("cache_control");
    next.into()
}

fn keep_or_strip(item: Json, remaining: &mut usize) -> Json {
    if !has_cache_control(&item) {
        return item;
    }
    if *remaining > 0 {
        *remaining -= 1;
        item
    } else {
        strip_cache_control(item)
    }
}

/// `trimCallerCacheBreakpoints`.
///
/// Reserve-then-walk-backward: reserve budget for protected system blocks
/// first, then walk caller breakpoints backward in reverse Anthropic prefix
/// order (`messages` -> non-protected `system` -> `tools` -> top-level
/// `cache_control`), keeping each breakpoint until the remaining budget reaches
/// 0 and stripping any earlier ones.
pub fn trim_caller_cache_breakpoints(payload: Json, protected_system_indices: &HashSet<usize>) -> Json {
    let Some(obj) = payload.as_object() else {
        return payload;
    };
    let protected_count = obj.get("system").and_then(Json::as_array).map_or(0, |system| {
        system
            .iter()
            .enumerate()
            .filter(|(i, block)| protected_system_indices.contains(i) && has_cache_control(block))
            .count()
    });

    let mut remaining = ANTHROPIC_CACHE_BREAKPOINT_CAP.saturating_sub(protected_count);

    let messages = obj.get("messages").and_then(Json::as_array).map(|msgs| {
        let mut out: Vec<Json> = msgs
            .iter()
            .rev()
            .map(|msg| {
                let Some(msg_obj) = msg.as_object() else {
                    return msg.clone();
                };
                let Some(content) = msg_obj.get("content").and_then(Json::as_array) else {
                    return msg.clone();
                };
                let mut next_content: Vec<Json> = content
                    .iter()
                    .rev()
                    .map(|block| {
                        if block.get("type").and_then(Json::as_str) == Some("tool_result")
                            && let Some(inner) = block.get("content").and_then(Json::as_array)
                        {
                            let mut next_inner: Vec<Json> = inner
                                .iter()
                                .rev()
                                .map(|item| keep_or_strip(item.clone(), &mut remaining))
                                .collect();
                            next_inner.reverse();
                            let mut next_block = block.as_object().cloned().unwrap_or_default();
                            next_block.set("content", Json::array(next_inner));
                            next_block.into()
                        } else {
                            keep_or_strip(block.clone(), &mut remaining)
                        }
                    })
                    .collect();
                next_content.reverse();
                let mut next_msg = msg_obj.clone();
                next_msg.set("content", Json::array(next_content));
                next_msg.into()
            })
            .collect();
        out.reverse();
        Json::array(out)
    });

    let system = obj.get("system").map(|sys| {
        let Some(blocks) = sys.as_array() else {
            return sys.clone();
        };
        let len = blocks.len();
        let mut out: Vec<Json> = blocks
            .iter()
            .rev()
            .enumerate()
            .map(|(rev_i, block)| {
                let i = len - 1 - rev_i;
                if protected_system_indices.contains(&i) {
                    block.clone()
                } else {
                    keep_or_strip(block.clone(), &mut remaining)
                }
            })
            .collect();
        out.reverse();
        Json::array(out)
    });

    let tools = obj.get("tools").and_then(Json::as_array).map(|tools| {
        let mut out: Vec<Json> = tools
            .iter()
            .rev()
            .map(|tool| keep_or_strip(tool.clone(), &mut remaining))
            .collect();
        out.reverse();
        Json::array(out)
    });

    let kept_top_cc = obj
        .get("cache_control")
        .filter(|cc| cc.is_truthy() && remaining > 0)
        .cloned();
    if kept_top_cc.is_some() {
        remaining -= 1;
    }
    let _ = remaining;

    let mut next: JsonObject = obj.clone();
    next.shift_remove("cache_control");
    if let Some(tools) = tools {
        next.set("tools", tools);
    }
    if let Some(system) = system {
        next.set("system", system);
    }
    if let Some(cc) = kept_top_cc {
        next.set("cache_control", cc);
    }
    if let Some(messages) = messages {
        next.set("messages", messages);
    }
    next.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_lean_prompt_models() {
        assert!(is_lean_prompt_model("claude-opus-5-5"));
        assert!(is_lean_prompt_model("claude-fable-5-2"));
        assert!(is_lean_prompt_model("claude-mythos-5"));
        assert!(is_lean_prompt_model("claude-haiku-5-5"));
        assert!(is_lean_prompt_model("claude-sonnet-5-5"));
        assert!(is_lean_prompt_model("claude-sonnet-5-1"));
        assert!(is_lean_prompt_model("anthropic/claude-opus-5-6"));
        assert!(is_lean_prompt_model("claude-sonnet-6"));
        assert!(is_lean_prompt_model("claude-experimental-eap"));

        assert!(!is_lean_prompt_model("claude-sonnet-5"));
        assert!(!is_lean_prompt_model("claude-sonnet-4-6"));
        assert!(!is_lean_prompt_model("claude-opus-4-6"));
        assert!(!is_lean_prompt_model("gpt-5"));
    }

    #[test]
    fn computes_deterministic_version_fingerprint() {
        let body = json!({
            "messages": json!([json!({ "role": "user", "content": "Hello, world! This is a test message." })])
        });
        let fp = compute_cc_version_fingerprint("2.1.333", &body, None).unwrap();
        assert_eq!(fp.len(), 3);
        assert!(fp.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
