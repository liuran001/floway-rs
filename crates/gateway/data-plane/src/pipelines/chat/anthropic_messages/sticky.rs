//! Short-lived in-memory sticky session affinity for Anthropic Messages &
//! Count-Tokens requests so multi-turn conversations (including non-thinking
//! sessions) stay pinned to the same subscription account while its prompt
//! cache is warm (mirroring sub2api / magpie).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use floway_gateway_catalog::GatewayModelCandidate;
use floway_http::HttpHeaders;
use floway_json::{Json, encode_hex};
use floway_upstream_runtime::client_profiles::claude_code::parse_metadata_user_id;
use sha2::{Digest as _, Sha256};

const STICKY_TTL_MS: i64 = 15 * 60 * 1000;
const MAX_STICKY_ENTRIES: usize = 8_192;

#[derive(Debug, Clone)]
struct StickyEntry {
    upstream_id: String,
    expires_at: i64,
}

/// Thread-safe TTL cache binding Anthropic conversation session keys to the
/// last successful upstream ID.
#[derive(Clone, Default)]
pub struct StickySessionStore {
    entries: Arc<Mutex<HashMap<String, StickyEntry>>>,
}

impl StickySessionStore {
    pub fn lookup(&self, key: &str, now_ms: i64) -> Option<String> {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = map.get(key)?;
        if entry.expires_at > now_ms {
            Some(entry.upstream_id.clone())
        } else {
            map.remove(key);
            None
        }
    }

    pub fn bind(&self, key: String, upstream_id: String, now_ms: i64) {
        let mut map = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= MAX_STICKY_ENTRIES {
            map.retain(|_, v| v.expires_at > now_ms);
            if map.len() >= MAX_STICKY_ENTRIES
                && let Some(oldest_key) = map.iter().min_by_key(|(_, v)| v.expires_at).map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        map.insert(
            key,
            StickyEntry {
                upstream_id,
                expires_at: now_ms + STICKY_TTL_MS,
            },
        );
    }
}

fn hash_key(api_key_id: &str, model: &str, kind: &str, material: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(api_key_id.as_bytes());
    hasher.update(b"\x00");
    hasher.update(model.as_bytes());
    hasher.update(b"\x00");
    hasher.update(kind.as_bytes());
    hasher.update(b"\x00");
    hasher.update(material.as_bytes());
    encode_hex(&hasher.finalize())
}

fn collect_cacheable_material(payload: &Json) -> Option<String> {
    let obj = payload.as_object()?;
    let mut parts = Vec::<String>::new();

    if let Some(system) = obj.get("system").and_then(Json::as_array) {
        for block in system {
            if block.get("cache_control").is_some_and(Json::is_truthy)
                && let Some(text) = block.get("text").and_then(Json::as_str)
            {
                parts.push(text.chars().take(512).collect());
            }
        }
    }
    if let Some(tools) = obj.get("tools").and_then(Json::as_array) {
        for tool in tools {
            if tool.get("cache_control").is_some_and(Json::is_truthy)
                && let Some(name) = tool.get("name").and_then(Json::as_str)
            {
                parts.push(format!("tool:{name}"));
            }
        }
    }
    if let Some(messages) = obj.get("messages").and_then(Json::as_array) {
        for msg in messages {
            let Some(blocks) = msg.get("content").and_then(Json::as_array) else {
                continue;
            };
            for block in blocks {
                if block.get("cache_control").is_some_and(Json::is_truthy)
                    && let Some(text) = block.get("text").and_then(Json::as_str)
                {
                    parts.push(text.chars().take(512).collect());
                }
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n---\n"))
}

fn collect_conversation_anchor(payload: &Json) -> Option<String> {
    let obj = payload.as_object()?;
    let mut parts = Vec::<String>::new();
    if let Some(sys) = obj.get("system") {
        if let Some(s) = sys.as_str()
            && !s.is_empty()
        {
            parts.push(s.chars().take(512).collect());
        } else if let Some(arr) = sys.as_array() {
            for block in arr.iter().take(4) {
                if let Some(text) = block.get("text").and_then(Json::as_str)
                    && !text.starts_with("x-anthropic-billing-header")
                    && !text.is_empty()
                {
                    parts.push(text.chars().take(256).collect());
                }
            }
        }
    }
    if let Some(messages) = obj.get("messages").and_then(Json::as_array)
        && let Some(first_user) = messages
            .iter()
            .find(|m| m.get("role").and_then(Json::as_str) == Some("user"))
    {
        if let Some(s) = first_user.get("content").and_then(Json::as_str)
            && !s.is_empty()
        {
            parts.push(s.chars().take(512).collect());
        } else if let Some(blocks) = first_user.get("content").and_then(Json::as_array) {
            for block in blocks.iter().take(2) {
                if let Some(text) = block.get("text").and_then(Json::as_str)
                    && !text.is_empty()
                {
                    parts.push(text.chars().take(256).collect());
                }
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n===\n"))
}

/// Derives a prompt-cache sticky session key scoped to `(api_key_id, model)`.
///
/// Priority:
/// 1. `x-claude-code-session-id` header
/// 2. `metadata.user_id` parsed `session_id` (or raw non-empty string)
/// 3. Content marked with `cache_control`
/// 4. System + first user turn anchor when any candidate is a `claude-code`
///    subscription upstream
pub fn derive_session_key(
    api_key_id: &str,
    model: &str,
    headers: &HttpHeaders,
    payload: &Json,
    any_claude_code_candidate: bool,
) -> Option<String> {
    if let Some(sid) = headers
        .get("x-claude-code-session-id")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(hash_key(api_key_id, model, "hdr", sid));
    }
    if let Some(raw_uid) = payload
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(Json::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let sid = parse_metadata_user_id(raw_uid)
            .map(|p| p.session_id)
            .unwrap_or_else(|| raw_uid.to_owned());
        return Some(hash_key(api_key_id, model, "uid", &sid));
    }
    if let Some(cacheable) = collect_cacheable_material(payload) {
        return Some(hash_key(api_key_id, model, "cc", &cacheable));
    }
    if any_claude_code_candidate && let Some(anchor) = collect_conversation_anchor(payload) {
        return Some(hash_key(api_key_id, model, "conv", &anchor));
    }
    None
}

/// Promotes candidates belonging to `preferred_upstream` to the front of
/// `candidates` (preserving relative order of the rest) when no explicit
/// thinking-signature carrier affinity is active.
pub fn prioritize_sticky(candidates: &mut Vec<GatewayModelCandidate>, preferred_upstream: &str) {
    if candidates.len() <= 1 {
        return;
    }
    let mut preferred = Vec::new();
    let mut others = Vec::with_capacity(candidates.len());
    for candidate in candidates.drain(..) {
        if candidate.upstream.id == preferred_upstream {
            preferred.push(candidate);
        } else {
            others.push(candidate);
        }
    }
    candidates.extend(preferred);
    candidates.extend(others);
}

#[cfg(test)]
mod tests {
    use floway_json::json;

    use super::*;

    #[test]
    fn derives_session_key_by_priority_and_respects_ttl() {
        let store = StickySessionStore::default();
        let mut headers = HttpHeaders::new();
        headers.set("x-claude-code-session-id", "sess-abc");
        let payload = json!({
            "messages": json!([json!({ "role": "user", "content": "hello" })])
        });
        let key = derive_session_key("k1", "claude-sonnet-4-6", &headers, &payload, false).unwrap();
        assert_eq!(store.lookup(&key, 1_000), None);
        store.bind(key.clone(), "up-2".to_owned(), 1_000);
        assert_eq!(store.lookup(&key, 2_000).as_deref(), Some("up-2"));
        assert_eq!(store.lookup(&key, 1_000 + STICKY_TTL_MS + 1), None);
    }

    #[test]
    fn skips_sticky_for_bare_non_claude_code_requests() {
        let headers = HttpHeaders::new();
        let payload = json!({
            "messages": json!([json!({ "role": "user", "content": "hi" })])
        });
        assert!(derive_session_key("k1", "m", &headers, &payload, false).is_none());
        assert!(derive_session_key("k1", "m", &headers, &payload, true).is_some());
    }
}
