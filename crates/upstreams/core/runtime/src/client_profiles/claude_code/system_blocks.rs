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
        "cache_control": default_cache_control(false),
    })
}

/// The default Claude Code breakpoint on the static system prefix: `ephemeral`
/// with `scope: "global"`, the shape of the prefix blocks in the 2.1.346
/// capture. `ttl_1h` upgrades it to the 1h pool. Anthropic only accepts a
/// global scope when every earlier breakpoint is global too, so the identity
/// block carries it as well and [`normalize_cache_control_scope`] falls back
/// to the organization scope when a caller breakpoint precedes it.
/// <https://github.com/Wei-Shaw/sub2api/pull/9489>
pub fn default_cache_control(ttl_1h: bool) -> Json {
    if ttl_1h {
        json!({ "type": "ephemeral", "ttl": "1h", "scope": "global" })
    } else {
        json!({ "type": "ephemeral", "scope": "global" })
    }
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
        "cache_control": default_cache_control(false),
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
        "cache_control": default_cache_control(false),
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

/// UTF-16 code unit indices into the first user-role text; see
/// `FINGERPRINT_SALT_ASCII`. Official Claude Code runs in JS/Node and indexes
/// UTF-16 code units (`str[idx]` / `charCodeAt`), not UTF-8 bytes.
const FINGERPRINT_INDICES: [usize; 3] = [4, 7, 20];
const MAX_FINGERPRINT_INDEX: usize = 20;

/// xxHash64 seed used by Claude Code's `cch=` billing header signature.
/// Matches CLIProxyAPI's signed billing path.
pub const BILLING_CCH_XXH64_SEED: u64 = 0x4D65_9218_E32A_3268;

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

/// Prefixes of the context blocks Claude Code injects into the first user turn
/// itself. The build fingerprint is taken from the first text that is none of
/// these, not from `content[0]`. `<command-name>` slash-command echoes and
/// `<tools-used-before-summary>` blocks are NOT internal here: the 2.1.346
/// captures only reproduce (`/login` -> `ead`, title helper -> `7ea`) when they
/// count as the user input.
/// <https://github.com/Wei-Shaw/sub2api/pull/9489> (2.1.346 capture vectors)
const INTERNAL_USER_BLOCK_PREFIXES: &[&str] = &[
    "<system-reminder>",
    "<local-command-caveat>",
    "<local-command-stdout>",
    "<local-command-stderr>",
];

fn text_head(text: &Text) -> Option<&str> {
    match text {
        Text::Inline(s) => Some(s),
        Text::Lazy(lazy) => match lazy.chunks().first() {
            Some(LazyTextChunk::Inline(prefix)) => Some(prefix),
            _ => None,
        },
    }
}

/// Whether `text` is a Claude Code internal block rather than user input.
pub fn is_internal_user_text(text: &str) -> bool {
    let head = text.trim_start();
    INTERNAL_USER_BLOCK_PREFIXES
        .iter()
        .any(|prefix| head.starts_with(prefix))
}

fn is_internal_user_text_lazy(text: &Text) -> bool {
    text_head(text).is_some_and(is_internal_user_text)
}

/// The text the version fingerprint is taken from: in the first user message,
/// the first text block that is not an internal context block, falling back to
/// the first text block when every block is internal. A plain string content is
/// used as is. Same rule as sub2api's `extractFirstUserText`.
/// <https://github.com/Wei-Shaw/sub2api/pull/9489>
pub fn extract_fingerprint_user_text(body: &Json) -> Option<&Text> {
    let messages = body.get("messages")?.as_array()?;
    let message = messages
        .iter()
        .find(|msg| msg.get("role").and_then(Json::as_str) == Some("user"))?;
    let content = message.get("content")?;
    if let Some(text) = content.as_text() {
        return Some(text);
    }
    let mut first = None;
    for block in content.as_array()? {
        if block.get("type").and_then(Json::as_str) != Some("text") {
            continue;
        }
        let Some(text) = block.get("text").and_then(Json::as_text) else {
            continue;
        };
        if !is_internal_user_text_lazy(text) {
            return Some(text);
        }
        first.get_or_insert(text);
    }
    first
}

fn inline_fingerprint_str(text: Option<&Text>) -> Option<&str> {
    let Some(text) = text else {
        return Some("");
    };
    match text {
        Text::Inline(s) => Some(s),
        Text::Lazy(lazy) => match lazy.chunks().first() {
            Some(LazyTextChunk::Inline(prefix)) if prefix.encode_utf16().count() > MAX_FINGERPRINT_INDEX => {
                Some(prefix)
            }
            _ => None,
        },
    }
}

/// `firstUserFingerprintNeedsUnspill`.
pub fn first_user_fingerprint_needs_unspill(text: Option<&Text>) -> bool {
    matches!(text, Some(Text::Lazy(_))) && inline_fingerprint_str(text).is_none()
}

/// `computeCcVersionFingerprint`: `SHA-256(salt + body-derived 3 UTF-16 chars + version)`,
/// first 3 lowercase hex chars.
pub fn compute_cc_version_fingerprint(
    version: &str,
    body: &Json,
    first_user_text_override: Option<&str>,
) -> Result<String> {
    let source = match inline_fingerprint_str(extract_fingerprint_user_text(body)) {
        Some(text) => text,
        None => match first_user_text_override {
            Some(override_text) => override_text,
            None => {
                bail!("Cannot compute Claude Code version fingerprint from spilled LazyText; unspill before calling")
            }
        },
    };
    let utf16: Vec<u16> = source.encode_utf16().take(MAX_FINGERPRINT_INDEX + 1).collect();
    let mut sampled = String::with_capacity(12);
    for &idx in &FINGERPRINT_INDICES {
        let unit = utf16.get(idx).copied().unwrap_or(u16::from(b'0'));
        sampled.push(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}'));
    }
    let mut hasher = Sha256::new();
    hasher.update(FINGERPRINT_SALT_ASCII);
    hasher.update(sampled.as_bytes());
    hasher.update(version.as_bytes());
    let digest = hasher.finalize();
    Ok(encode_hex(&digest)[..3].to_owned())
}

/// Pure safe-Rust standard XXH64 implementation for Claude Code `cch=` signing.
pub fn xxhash64(input: &[u8], seed: u64) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    const P3: u64 = 0x1656_67B1_9E37_79F9;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    const P5: u64 = 0x27D4_EB2F_1656_67C5;

    let read_u64 = |slice: &[u8]| u64::from_le_bytes(slice.try_into().expect("8 bytes"));
    let read_u32 = |slice: &[u8]| u32::from_le_bytes(slice.try_into().expect("4 bytes"));
    let round = |acc: u64, lane: u64| acc.wrapping_add(lane.wrapping_mul(P2)).rotate_left(31).wrapping_mul(P1);
    let merge_round = |mut acc: u64, val: u64| {
        let val = round(0, val);
        acc ^= val;
        acc.wrapping_mul(P1).wrapping_add(P4)
    };

    let len = input.len();
    let mut i = 0usize;
    let mut h64 = if len >= 32 {
        let mut v1 = seed.wrapping_add(P1).wrapping_add(P2);
        let mut v2 = seed.wrapping_add(P2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(P1);

        while i + 32 <= len {
            v1 = round(v1, read_u64(&input[i..i + 8]));
            v2 = round(v2, read_u64(&input[i + 8..i + 16]));
            v3 = round(v3, read_u64(&input[i + 16..i + 24]));
            v4 = round(v4, read_u64(&input[i + 24..i + 32]));
            i += 32;
        }

        let mut h = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
        h = merge_round(h, v1);
        h = merge_round(h, v2);
        h = merge_round(h, v3);
        merge_round(h, v4)
    } else {
        seed.wrapping_add(P5)
    };

    h64 = h64.wrapping_add(len as u64);

    while i + 8 <= len {
        let k1 = round(0, read_u64(&input[i..i + 8]));
        h64 ^= k1;
        h64 = h64.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        i += 8;
    }

    if i + 4 <= len {
        h64 ^= u64::from(read_u32(&input[i..i + 4])).wrapping_mul(P1);
        h64 = h64.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        i += 4;
    }

    while i < len {
        h64 ^= u64::from(input[i]).wrapping_mul(P5);
        h64 = h64.rotate_left(11).wrapping_mul(P1);
        i += 1;
    }

    h64 ^= h64 >> 33;
    h64 = h64.wrapping_mul(P2);
    h64 ^= h64 >> 29;
    h64 = h64.wrapping_mul(P3);
    h64 ^ (h64 >> 32)
}

fn normalize_cch_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.shift_remove("max_tokens");
            map.shift_remove("fallbacks");
            map.shift_remove("fallback_credit_token");
            if let Some(model) = map.get_mut("model")
                && model.is_string()
            {
                *model = serde_json::Value::String(String::new());
            }
            for child in map.values_mut() {
                normalize_cch_value(child);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                normalize_cch_value(item);
            }
        }
        _ => {}
    }
}

/// Byte range of the five `cch=` digits of the billing block. The search starts
/// at the billing header itself so a user message that happens to contain
/// `cch=` earlier in the body is never mistaken for it.
fn cch_digits_range(body: &str) -> Option<std::ops::Range<usize>> {
    const HEADER: &str = "x-anthropic-billing-header:";
    const MARKER: &str = "cch=";
    let header = body.find(HEADER)?;
    let digits_start = header + body[header..].find(MARKER)? + MARKER.len();
    let digits_end = digits_start + 5;
    (digits_end <= body.len()
        && body.as_bytes()[digits_start..digits_end]
            .iter()
            .all(u8::is_ascii_hexdigit))
    .then_some(digits_start..digits_end)
}

/// Byte range of the five `cch=` digits inside the text of the billing
/// attribution block itself (`payload.system[0].text`), not a whole body.
pub fn billing_text_cch_range(text: &str) -> Option<std::ops::Range<usize>> {
    const MARKER: &str = "cch=";
    if !text.starts_with("x-anthropic-billing-header:") {
        return None;
    }
    let digits_start = text.find(MARKER)? + MARKER.len();
    let digits_end = digits_start + 5;
    (digits_end <= text.len()
        && text.as_bytes()[digits_start..digits_end]
            .iter()
            .all(u8::is_ascii_hexdigit))
    .then_some(digits_start..digits_end)
}

/// The CCH digest of a serialized body whose real `system[0]` billing block
/// already carries `cch=00000`: normalize the parsed JSON and hash it. Nothing
/// is searched for or rewritten in the raw string, so a pasted billing header in
/// a user message or tool result neither moves the digits nor changes the hash.
pub fn compute_billing_cch_hex_from_zeroed_json(body: &str) -> Option<String> {
    let mut parsed = serde_json::from_str::<serde_json::Value>(body).ok()?;
    normalize_cch_value(&mut parsed);
    let hash_input = serde_json::to_vec(&parsed).ok()?;
    let digest = xxhash64(&hash_input, BILLING_CCH_XXH64_SEED) & 0xF_FFFF;
    Some(format!("{digest:05x}"))
}

/// The five `cch=` digits of the billing block inside a serialized body.
pub fn billing_cch_digits(body: &str) -> Option<&str> {
    cch_digits_range(body).map(|range| &body[range])
}

/// Computes the 5-hex CCH digest over the normalized Claude Code JSON body
/// view (matching CLIProxyAPI's `normalizeClaudeCCHInput` / Claude Code
/// 2.1.220+):
/// - zeros the 5 `cch=` hex digits to `00000`,
/// - replaces every string `"model"` member with `""`,
/// - omits `"max_tokens"`, `"fallbacks"`, and `"fallback_credit_token"`,
/// - hashes the normalized JSON bytes with XXH64 (`BILLING_CCH_XXH64_SEED`),
///   returning the low 20 bits formatted as 5 lowercase hex digits.
pub fn compute_billing_cch_hex(body: &str) -> Option<String> {
    let digits = cch_digits_range(body)?;
    let mut zeroed = body.as_bytes().to_vec();
    zeroed[digits].copy_from_slice(b"00000");
    let zeroed_str = std::str::from_utf8(&zeroed).ok()?;

    let hash_input: Vec<u8> = if let Ok(mut parsed) = serde_json::from_str::<serde_json::Value>(zeroed_str) {
        normalize_cch_value(&mut parsed);
        serde_json::to_vec(&parsed).ok()?
    } else {
        zeroed
    };
    let digest = xxhash64(&hash_input, BILLING_CCH_XXH64_SEED) & 0xF_FFFF;
    Some(format!("{digest:05x}"))
}

/// Signs the `cch=<5-hex>` token inside a serialized Anthropic Messages JSON
/// body while keeping the outgoing JSON byte-for-byte intact apart from the 5
/// hex digits. Returns `None` if no billing `cch=<5-hex>` marker is present.
pub fn sign_billing_cch_in_json(body: &str) -> Option<String> {
    let digits = cch_digits_range(body)?;
    let hex = compute_billing_cch_hex(body)?;
    let mut out = body.as_bytes().to_vec();
    out[digits].copy_from_slice(hex.as_bytes());
    String::from_utf8(out).ok()
}

/// `buildBillingBlock`.
/// Emits the `cch=00000;` placeholder which first-party OAuth paths sign on
/// the final serialized JSON body via [`sign_billing_cch_in_json`].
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

/// Anthropic accepts `cache_control.scope = "global"` only when every earlier
/// breakpoint (tools, then system, then messages) is global too. Once a
/// non-global breakpoint is seen, later global scopes fall back to the default
/// organization scope instead of failing the request with a 400.
pub fn normalize_cache_control_scope(payload: Json) -> Json {
    fn is_global(cc: &Json) -> bool {
        cc.get("scope").and_then(Json::as_str) == Some("global")
    }
    fn visit(item: &mut Json, seen_narrower: &mut bool) {
        let Some(obj) = item.as_object_mut() else { return };
        let Some(cc) = obj.get_mut("cache_control").filter(|cc| cc.is_truthy()) else {
            return;
        };
        if !is_global(cc) {
            *seen_narrower = true;
        } else if *seen_narrower && let Some(cc_obj) = cc.as_object_mut() {
            cc_obj.shift_remove("scope");
        }
    }
    let needs_visit = payload.as_object().is_some_and(|obj| {
        ["tools", "system", "messages"]
            .iter()
            .any(|key| obj.get(*key).and_then(Json::as_array).is_some())
    });
    if !needs_visit {
        return payload;
    }
    let mut payload = payload;
    let Some(obj) = payload.as_object_mut() else {
        return payload;
    };
    let mut seen_narrower = false;
    for key in ["tools", "system"] {
        if let Some(items) = obj.get_mut(key).and_then(Json::as_array_mut) {
            for item in items {
                visit(item, &mut seen_narrower);
            }
        }
    }
    if let Some(messages) = obj.get_mut("messages").and_then(Json::as_array_mut) {
        for message in messages {
            let Some(blocks) = message
                .as_object_mut()
                .and_then(|m| m.get_mut("content"))
                .and_then(Json::as_array_mut)
            else {
                continue;
            };
            for block in blocks {
                visit(block, &mut seen_narrower);
                if let Some(inner) = block
                    .as_object_mut()
                    .filter(|b| b.get("type").and_then(Json::as_str) == Some("tool_result"))
                    .and_then(|b| b.get_mut("content"))
                    .and_then(Json::as_array_mut)
                {
                    for item in inner {
                        visit(item, &mut seen_narrower);
                    }
                }
            }
        }
    }
    payload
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
    fn computes_deterministic_version_fingerprint_with_utf16_indexing() {
        let body = json!({
            "messages": json!([json!({ "role": "user", "content": "Hello, world! This is a test message." })])
        });
        let fp = compute_cc_version_fingerprint("2.1.333", &body, None).unwrap();
        assert_eq!(fp.len(), 3);
        assert!(fp.chars().all(|c| c.is_ascii_hexdigit()));

        // CJK text: UTF-16 code unit indexing samples characters at [4, 7, 20],
        // NOT raw UTF-8 continuation bytes.
        let cjk = "你好世界测试一下这是一个较长的中文提示词用来验证索引位置";
        let cjk_body = json!({
            "messages": json!([json!({ "role": "user", "content": cjk })])
        });
        let fp_cjk = compute_cc_version_fingerprint("2.1.333", &cjk_body, None).unwrap();
        let mut expected_hasher = Sha256::new();
        expected_hasher.update(FINGERPRINT_SALT_ASCII);
        let chars: Vec<char> = cjk.chars().collect();
        let expected_sample: String = [chars[4], chars[7], chars[20]].into_iter().collect();
        expected_hasher.update(expected_sample.as_bytes());
        expected_hasher.update(b"2.1.333");
        assert_eq!(fp_cjk, encode_hex(&expected_hasher.finalize())[..3]);
    }

    #[test]
    fn xxhash64_matches_reference_vectors_and_signs_cch_idempotently() {
        assert_eq!(xxhash64(b"", 0), 0xef46_db37_51d8_e999);
        assert_eq!(xxhash64(b"abc", 0), 0x44bc_2cf5_ad77_0999);
        assert_eq!(
            xxhash64(b"The quick brown fox jumps over the lazy dog", 0),
            0x0b24_2d36_1fda_71bc
        );

        let raw = r#"{"model":"claude-sonnet-4-6","max_tokens":4096,"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.333.abc; cc_entrypoint=cli; cch=00000;"}],"messages":[{"role":"user","content":"hi"}]}"#;
        let signed = sign_billing_cch_in_json(raw).unwrap();
        assert!(!signed.contains("cch=00000;"));
        // Re-signing an already signed body yields the exact same digest.
        assert_eq!(sign_billing_cch_in_json(&signed).unwrap(), signed);

        // Changing model or max_tokens must produce the exact same CCH digest,
        // whereas changing messages must produce a different digest.
        let diff_dispatch = r#"{"model":"claude-opus-4-6","max_tokens":128000,"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.333.abc; cc_entrypoint=cli; cch=00000;"}],"messages":[{"role":"user","content":"hi"}]}"#;
        let diff_msg = r#"{"model":"claude-sonnet-4-6","max_tokens":4096,"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.333.abc; cc_entrypoint=cli; cch=00000;"}],"messages":[{"role":"user","content":"bye"}]}"#;
        assert_eq!(compute_billing_cch_hex(raw), compute_billing_cch_hex(diff_dispatch));
        assert_ne!(compute_billing_cch_hex(raw), compute_billing_cch_hex(diff_msg));
    }

    fn user_texts(texts: &[&str]) -> Json {
        let blocks: Vec<Json> = texts
            .iter()
            .map(|text| json!({ "type": "text", "text": *text }))
            .collect();
        json!({ "messages": json!([json!({ "role": "user", "content": Json::array(blocks) })]) })
    }

    const ATTRIBUTION: &str =
        "<system-reminder>\nAttribution for git commits and pull requests you create from here on.\n</system-reminder>";

    /// Capture vectors of Claude Code 2.1.346 and 2.1.341 from sub2api PR 9489
    /// (`TestClaudeCodeFingerprint_21346CaptureVectors`,
    /// `TestClaudeCodeFingerprint_21341Vector`).
    #[test]
    fn fingerprint_matches_the_2_1_346_and_2_1_341_capture_vectors() {
        let vectors: &[(&str, &[&str], &str)] = &[
            ("2.1.346", &[ATTRIBUTION, "say ok"], "5fd"),
            ("2.1.346", &[ATTRIBUTION, "Reply with pong. Do not use tools."], "7a4"),
            (
                "2.1.346",
                &[ATTRIBUTION, "run the Bash tool with the command `echo capture-test`"],
                "e2b",
            ),
            (
                "2.1.346",
                &[
                    "<system-reminder>\nAs you answer the user's questions, you can use the following context.\n</system-reminder>",
                    ATTRIBUTION,
                    "<local-command-caveat>The command below was run directly in Claude Code.</local-command-caveat>",
                    "<command-name>/login</command-name>\n            <command-message>login</command-message>",
                    "<local-command-stdout>Login successful</local-command-stdout>",
                    "Run the Bash tool with the command: echo capture-test",
                ],
                "ead",
            ),
            (
                "2.1.346",
                &[
                    "<tools-used-before-summary>unreadable-tools-used</tools-used-before-summary>",
                    "Generate a title",
                ],
                "7ea",
            ),
            ("2.1.341", &[ATTRIBUTION, "say ok"], "8a5"),
        ];
        for (version, texts, expected) in vectors {
            let body = user_texts(texts);
            assert_eq!(
                compute_cc_version_fingerprint(version, &body, None).unwrap(),
                *expected,
                "{version} {texts:?}"
            );
        }
    }

    #[test]
    fn fingerprint_text_skips_internal_blocks_of_the_first_user_message() {
        let body = user_texts(&[
            ATTRIBUTION,
            "<local-command-stdout>ok</local-command-stdout>",
            "the real prompt",
        ]);
        let text = extract_fingerprint_user_text(&body).and_then(|text| inline_fingerprint_str(Some(text)));
        assert_eq!(text, Some("the real prompt"));

        // Only internal blocks: fall back to the first text block.
        let only_internal = user_texts(&[ATTRIBUTION, "<local-command-stdout>ok</local-command-stdout>"]);
        let text = extract_fingerprint_user_text(&only_internal).and_then(|text| inline_fingerprint_str(Some(text)));
        assert_eq!(text, Some(ATTRIBUTION));

        assert!(is_internal_user_text(
            "  <local-command-caveat>x</local-command-caveat>"
        ));
        assert!(!is_internal_user_text("<command-name>/x</command-name>"));
        assert!(!is_internal_user_text("<b>bold</b> prompt"));
    }

    fn scope_of(block: &Json) -> Option<&str> {
        block
            .get("cache_control")
            .and_then(|cc| cc.get("scope"))
            .and_then(Json::as_str)
    }

    #[test]
    fn default_prefix_blocks_carry_global_scope_and_downgrade_behind_narrower_breakpoints() {
        for block in [identity_block(), default_template_block(), lean_template_block()] {
            assert_eq!(scope_of(&block), Some("global"));
            assert_eq!(
                block
                    .get("cache_control")
                    .and_then(|cc| cc.get("type"))
                    .and_then(Json::as_str),
                Some("ephemeral")
            );
        }
        let payload = json!({
            "tools": json!([json!({ "name": "t", "cache_control": json!({ "type": "ephemeral" }) })]),
            "system": json!([identity_block(), default_template_block()]),
        });
        let out = normalize_cache_control_scope(payload);
        let system = out.get("system").and_then(Json::as_array).unwrap();
        assert_eq!(scope_of(&system[0]), None);
        assert_eq!(scope_of(&system[1]), None);
        assert!(system[0].get("cache_control").is_some());

        let clean = json!({ "system": json!([identity_block(), default_template_block()]) });
        let kept = normalize_cache_control_scope(clean.clone());
        assert_eq!(kept, clean);
    }
}
