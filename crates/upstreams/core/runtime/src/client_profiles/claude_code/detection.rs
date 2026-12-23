//! Decide whether an inbound `/v1/messages` request is already shaped like a
//! real Claude Code session. Port of
//! `upstreams/core/runtime/src/client-profiles/claude-code/detection.ts`.
//!
//! Predicate strength mirrors sub2api's
//! `backend/internal/service/claude_code_validator.go`:
//! <https://github.com/Wei-Shaw/sub2api/blob/4a5665da5b2c6b83c4597844ea6e573746c821b1/backend/internal/service/claude_code_validator.go>

use std::collections::HashMap;
use std::sync::OnceLock;

use floway_http::HttpHeaders;
use floway_json::Json;
use floway_json::string::trim;

const DICE_THRESHOLD: f64 = 0.5;

/// Pre- and post-v2.1.181 CC shapes — that release renamed
/// "interactive CLI tool" -> "interactive agent".
const IDENTITY_TEMPLATES: &[&str] = &[
    "You are Claude Code, Anthropic's official CLI for Claude.",
    "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
    "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.",
    "You are a file search specialist for Claude Code, Anthropic's official CLI for Claude.",
    "You are a helpful AI assistant tasked with summarizing conversations.",
    "You are an interactive CLI tool that helps users",
    "You are an interactive agent that helps users",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUserId {
    pub device_id: String,
    pub account_uuid: String,
    pub session_id: String,
    pub is_new_format: bool,
}

/// `UA_PATTERN`: `/^claude-cli\/\d+\.\d+\.\d+/i`.
fn matches_claude_cli_ua(ua: &str) -> bool {
    let Some(rest) = ua.get(..11).filter(|prefix| prefix.eq_ignore_ascii_case("claude-cli/")) else {
        return false;
    };
    let _ = rest;
    let bytes = &ua.as_bytes()[11..];
    let mut pos = 0;
    for part in 0..3 {
        let start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == start {
            return false;
        }
        if part < 2 {
            if pos >= bytes.len() || bytes[pos] != b'.' {
                return false;
            }
            pos += 1;
        }
    }
    true
}

/// `LEGACY_USER_ID_PATTERN`:
/// `/^user_([a-fA-F0-9]{64})_account_([a-fA-F0-9-]*)_session_([a-fA-F0-9-]{36})$/`.
fn parse_legacy_user_id(s: &str) -> Option<ParsedUserId> {
    let rest = s.strip_prefix("user_")?;
    let (device_id, rest) = rest.split_once("_account_")?;
    let (account_uuid, session_id) = rest.split_once("_session_")?;
    if device_id.len() != 64 || !device_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if !account_uuid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return None;
    }
    if session_id.len() != 36 || !session_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return None;
    }
    Some(ParsedUserId {
        device_id: device_id.to_owned(),
        account_uuid: account_uuid.to_owned(),
        session_id: session_id.to_owned(),
        is_new_format: false,
    })
}

/// `parseMetadataUserID`.
///
/// `metadata.user_id` arrives in one of two shapes:
/// - legacy (CLI < 2.1.78): `user_<sha256>_account_<uuid?>_session_<uuid>`
/// - new (CLI >= 2.1.78): JSON `{"device_id":"...","account_uuid":"...","session_id":"..."}`
pub fn parse_metadata_user_id(raw: &str) -> Option<ParsedUserId> {
    let s = trim(raw);
    if s.is_empty() {
        return None;
    }
    if s.starts_with('{') {
        let parsed: serde_json::Value = serde_json::from_str(s).ok()?;
        let obj = parsed.as_object()?;
        let device_id = obj.get("device_id")?.as_str().filter(|v| !v.is_empty())?;
        let session_id = obj.get("session_id")?.as_str().filter(|v| !v.is_empty())?;
        let account_uuid = obj
            .get("account_uuid")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        return Some(ParsedUserId {
            device_id: device_id.to_owned(),
            account_uuid: account_uuid.to_owned(),
            session_id: session_id.to_owned(),
            is_new_format: true,
        });
    }
    parse_legacy_user_id(s)
}

fn normalize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn bigrams(s: &str) -> HashMap<(char, char), usize> {
    let mut out = HashMap::new();
    let lower = s.to_lowercase();
    let mut chars = lower.chars();
    let Some(mut prev) = chars.next() else {
        return out;
    };
    for next in chars {
        *out.entry((prev, next)).or_insert(0) += 1;
        prev = next;
    }
    out
}

fn template_bigrams() -> &'static [HashMap<(char, char), usize>] {
    static CACHE: OnceLock<Vec<HashMap<(char, char), usize>>> = OnceLock::new();
    CACHE.get_or_init(|| IDENTITY_TEMPLATES.iter().map(|tpl| bigrams(&normalize(tpl))).collect())
}

fn dice_from_bigrams(a: &HashMap<(char, char), usize>, b: &HashMap<(char, char), usize>) -> f64 {
    let mut inter = 0usize;
    let mut total = 0usize;
    for (g, &ca) in a {
        total += ca;
        if let Some(&cb) = b.get(g) {
            inter += ca.min(cb);
        }
    }
    for &cb in b.values() {
        total += cb;
    }
    if total == 0 {
        0.0
    } else {
        (2 * inter) as f64 / total as f64
    }
}

fn matches_any_identity_template(text: &str) -> bool {
    let normalized = normalize(text);
    if normalized.chars().count() < 2 {
        return false;
    }
    let text_bigrams = bigrams(&normalized);
    template_bigrams()
        .iter()
        .any(|tpl| dice_from_bigrams(&text_bigrams, tpl) >= DICE_THRESHOLD)
}

fn looks_like_billing_block(text: &str) -> bool {
    text.starts_with("x-anthropic-billing-header") && text.contains("cc_entrypoint=cli")
}

/// Real Claude Code's periodic connectivity probe carries `max_tokens=1`
/// against a Haiku wire model id and omits `system` and `metadata.user_id`.
fn detect_haiku_probe(upstream_model_id: &str, body: &Json) -> bool {
    upstream_model_id.contains("haiku") && body.get("max_tokens").and_then(Json::as_f64) == Some(1.0)
}

fn extract_system_texts(body: &Json) -> Vec<&str> {
    let Some(system) = body.get("system") else {
        return Vec::new();
    };
    if let Some(text) = system.as_str() {
        return if text.is_empty() { Vec::new() } else { vec![text] };
    }
    let Some(blocks) = system.as_array() else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter_map(|block| block.get("text").and_then(Json::as_str).filter(|text| !text.is_empty()))
        .collect()
}

fn has_non_empty_header(headers: &HttpHeaders, name: &str) -> bool {
    headers.get(name).is_some_and(|value| !value.is_empty())
}

/// `isClaudeCodeShapedRequest`.
pub fn is_claude_code_shaped_request(headers: &HttpHeaders, body: &Json, upstream_model_id: &str) -> bool {
    let Some(ua) = headers.get("user-agent") else {
        return false;
    };
    if !matches_claude_cli_ua(ua) {
        return false;
    }
    if !has_non_empty_header(headers, "x-app") {
        return false;
    }
    if !has_non_empty_header(headers, "anthropic-beta") {
        return false;
    }
    if !has_non_empty_header(headers, "anthropic-version") {
        return false;
    }

    if detect_haiku_probe(upstream_model_id, body) {
        return true;
    }

    let system_texts = extract_system_texts(body);
    if system_texts.is_empty() {
        return false;
    }
    let system_matches = system_texts
        .iter()
        .any(|text| looks_like_billing_block(text) || matches_any_identity_template(text));
    if !system_matches {
        return false;
    }

    let Some(user_id) = body
        .get("metadata")
        .and_then(|metadata| metadata.get("user_id"))
        .and_then(Json::as_str)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    parse_metadata_user_id(user_id).is_some()
}

#[cfg(test)]
mod tests {
    use floway_json::json;

    use super::*;

    fn cc_headers() -> HttpHeaders {
        let mut h = HttpHeaders::new();
        h.set("user-agent", "claude-cli/2.1.333 (external, cli)");
        h.set("x-app", "cli");
        h.set("anthropic-beta", "claude-code-20250219");
        h.set("anthropic-version", "2023-06-01");
        h
    }

    #[test]
    fn parses_legacy_and_json_user_ids() {
        let device = "a".repeat(64);
        let session = "12345678-1234-4234-8234-123456789abc";
        let legacy = format!("user_{device}_account__session_{session}");
        let parsed = parse_metadata_user_id(&legacy).unwrap();
        assert_eq!(parsed.device_id, device);
        assert_eq!(parsed.account_uuid, "");
        assert_eq!(parsed.session_id, session);
        assert!(!parsed.is_new_format);

        let modern = serde_json::json!({
            "device_id": device,
            "account_uuid": "",
            "session_id": session,
        })
        .to_string();
        let parsed = parse_metadata_user_id(&modern).unwrap();
        assert!(parsed.is_new_format);
        assert_eq!(parsed.session_id, session);
    }

    #[test]
    fn detects_haiku_probe_and_real_cc_requests() {
        let headers = cc_headers();
        let probe = json!({ "max_tokens": 1.0, "messages": json!([]) });
        assert!(is_claude_code_shaped_request(&headers, &probe, "claude-haiku-4-5"));
        assert!(!is_claude_code_shaped_request(&headers, &probe, "claude-sonnet-4-6"));

        let session = "12345678-1234-4234-8234-123456789abc";
        let user_id = serde_json::json!({ "device_id": "d", "account_uuid": "", "session_id": session }).to_string();
        let real = json!({
            "system": json!([json!({ "type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude." })]),
            "metadata": json!({ "user_id": user_id }),
            "messages": json!([])
        });
        assert!(is_claude_code_shaped_request(&headers, &real, "claude-sonnet-4-6"));
    }
}
