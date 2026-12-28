//! Session continuity for Claude Code requests: the previous upstream message
//! and request IDs, the prompt ID that stays stable across tool round trips,
//! and the prompt/turn counters that billing attribution and the
//! `x-claude-code-*` headers carry.
//!
//! Semantics follow CLIProxyAPI `main` (`BeginClaudeContinuityWithCounters` /
//! `CommitClaudeContinuity`): a request *begins* from the last committed state
//! without changing it, and only a completed response *commits*. A retried
//! request therefore recomputes the same values and never advances a counter
//! twice.
//! <https://raw.githubusercontent.com/router-for-me/CLIProxyAPI/main/internal/runtime/executor/helps/claude_diagnostics.go>
//! <https://raw.githubusercontent.com/router-for-me/CLIProxyAPI/main/internal/runtime/executor/claude_executor_cloaking.go>

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use floway_http::HttpHeaders;
use floway_json::{Json, ObjectExt as _};
use sha2::{Digest as _, Sha256};

use super::capabilities::RequestSummary;
use super::detection::parse_metadata_user_id;
use super::headers::{extract_cli_version, supports_1p_request_class};
use super::system_blocks::is_internal_user_text;
use crate::uuid;

/// A conversation's continuity entry lives this long after its last commit.
pub const CONTINUITY_TTL_MS: i64 = 3_600_000;
/// Upper bound on live entries; the least recently used one is evicted first.
pub const CONTINUITY_MAX_ENTRIES: usize = 4096;
const CLEANUP_PERIOD_MS: i64 = 60_000;
const MAX_SANDY_PLOVER_NAMES: usize = 64;
const MAX_ID_LEN: usize = 256;

/// A deterministic RFC 4122 UUIDv4 derived from `seed`.
pub fn deterministic_uuid_v4(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::text(uuid::versioned(bytes, 4))
}

/// `IsValidClaudePromptID`: strict UUIDv4 text.
pub fn is_valid_prompt_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(i, b)| match i {
        8 | 13 | 18 | 23 => *b == b'-',
        14 => *b == b'4',
        19 => matches!(b, b'8' | b'9' | b'a' | b'b' | b'A' | b'B'),
        _ => b.is_ascii_hexdigit(),
    })
}

/// A real upstream request ID (`req_...`), the only shape worth echoing back
/// as `cc_prev_req`.
pub fn is_valid_request_id(id: &str) -> bool {
    id.len() <= MAX_ID_LEN
        && id.strip_prefix("req_").is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
}

fn is_plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_LEN && !id.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
}

/// `IsClaudeNewPromptTurn`: whether the request starts a new user prompt
/// (a fresh `cc_prompt_id`) rather than continuing one after tool results.
pub fn is_new_prompt_turn(payload: &Json) -> bool {
    let Some(messages) = payload.get("messages").and_then(Json::as_array) else {
        return true;
    };
    let Some(last) = messages.last() else {
        return true;
    };
    if last.get("role").and_then(Json::as_str) != Some("user") {
        return false;
    }
    !last.get("content").and_then(Json::as_array).is_some_and(|blocks| {
        blocks
            .iter()
            .any(|b| b.get("type").and_then(Json::as_str) == Some("tool_result"))
    })
}

/// The text of the latest real user prompt, the seed that keeps a prompt ID
/// stable for retries and tool round trips of that prompt.
pub fn prompt_seed_text(payload: &Json) -> String {
    let Some(messages) = payload.get("messages").and_then(Json::as_array) else {
        return String::new();
    };
    for message in messages.iter().rev() {
        if message.get("role").and_then(Json::as_str) != Some("user") {
            continue;
        }
        match message.get("content") {
            Some(content) if content.as_str().is_some() => {
                let text = content.as_str().unwrap_or("");
                if !is_internal_user_text(text) {
                    return text.to_owned();
                }
            }
            Some(content) => {
                for block in content.as_array().unwrap_or(&[]) {
                    if block.get("type").and_then(Json::as_str) != Some("text") {
                        continue;
                    }
                    if let Some(text) = block.get("text").and_then(Json::as_str)
                        && !is_internal_user_text(text)
                    {
                        return text.to_owned();
                    }
                }
            }
            None => {}
        }
    }
    String::new()
}

/// `x-claude-code-sandy-plover`: the distinct tool names the assistant has
/// called so far, in order of first use, as a JSON array.
pub fn sandy_plover_value(payload: &Json) -> String {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut names: Vec<&str> = Vec::new();
    for message in payload.get("messages").and_then(Json::as_array).unwrap_or(&[]) {
        if message.get("role").and_then(Json::as_str) != Some("assistant") {
            continue;
        }
        for block in message.get("content").and_then(Json::as_array).unwrap_or(&[]) {
            if block.get("type").and_then(Json::as_str) != Some("tool_use") {
                continue;
            }
            if let Some(name) = block.get("name").and_then(Json::as_str)
                && names.len() < MAX_SANDY_PLOVER_NAMES
                && seen.insert(name)
            {
                names.push(name);
            }
        }
    }
    serde_json::to_string(&names).unwrap_or_else(|_| "[]".to_owned())
}

/// One request's view of its conversation, computed from committed state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuityTurn {
    pub prompt_id: String,
    /// 0-based per user prompt (`cc_prompt_index`).
    pub prompt_index: u32,
    /// 1-based within a prompt (`cc_turn_index`).
    pub turn_index: u32,
    pub previous_message_id: Option<String>,
    pub previous_request_id: Option<String>,
    pub new_prompt: bool,
}

#[derive(Debug, Clone)]
struct Entry {
    prompt_id: Option<String>,
    prompt_index: u32,
    turn_index: u32,
    has_prompt: bool,
    previous_message_id: Option<String>,
    previous_request_id: Option<String>,
    committed_sequence: u64,
    last_access: u64,
    expires_at_ms: i64,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
    next_sequence: u64,
    next_access: u64,
    last_cleanup_ms: i64,
}

/// Bounded, TTL'd store of conversation continuity, cheap to clone and share.
#[derive(Clone, Default)]
pub struct ContinuityStore {
    inner: Arc<Mutex<Inner>>,
}

impl std::fmt::Debug for ContinuityStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContinuityStore").field("len", &self.len()).finish()
    }
}

/// What to commit once a response completes.
#[derive(Clone, Debug)]
pub struct ContinuityTicket {
    store: ContinuityStore,
    key: String,
    sequence: u64,
    /// When the request began, and whether the conversation was live then. A
    /// commit that arrives after the conversation expired in flight is
    /// discarded instead of resurrecting its stale prompt and turn counters.
    began_ms: i64,
    had_live_entry: bool,
    pub turn: ContinuityTurn,
}

impl ContinuityStore {
    /// The map holds plain counters, so a panic mid-update cannot leave it in a
    /// state worth refusing to read.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Computes this request's turn from the last committed state. Nothing is
    /// stored: a request that never completes leaves no trace, and replaying
    /// it yields the same turn.
    pub fn begin(
        &self,
        key: &str,
        is_new_prompt: bool,
        explicit_prompt_id: Option<&str>,
        prompt_seed: &str,
        now_ms: i64,
    ) -> ContinuityTicket {
        let mut inner = self.lock();
        inner.next_sequence += 1;
        let sequence = inner.next_sequence;
        let entry = inner.entries.get(key).filter(|entry| entry.expires_at_ms > now_ms);

        let has_prompt = entry.is_some_and(|e| e.has_prompt);
        let stored_prompt = entry.and_then(|e| e.prompt_id.as_deref());
        let next_prompt_index = entry.map_or(0, |e| if e.has_prompt { e.prompt_index + 1 } else { 0 });

        let explicit = explicit_prompt_id
            .filter(|id| is_valid_prompt_id(id))
            .map(str::to_ascii_lowercase);
        let (prompt_id, started_new_prompt) = match (explicit, stored_prompt) {
            (Some(explicit), stored) => {
                let started = has_prompt && stored.is_none_or(|stored| stored != explicit);
                (explicit, started)
            }
            (None, Some(stored)) if !is_new_prompt => (stored.to_owned(), false),
            (None, _) => (
                deterministic_uuid_v4(&format!("floway:prompt\0{key}\0{next_prompt_index}\0{prompt_seed}")),
                has_prompt,
            ),
        };

        let (prompt_index, turn_index) = match entry {
            Some(e) if e.has_prompt && started_new_prompt => (e.prompt_index + 1, 1),
            Some(e) if e.has_prompt => (e.prompt_index, (e.turn_index + 1).max(2)),
            _ => (0, 1),
        };
        let turn = ContinuityTurn {
            prompt_id,
            prompt_index,
            turn_index,
            previous_message_id: entry.and_then(|e| e.previous_message_id.clone()),
            previous_request_id: entry.and_then(|e| e.previous_request_id.clone()),
            new_prompt: started_new_prompt || !has_prompt,
        };
        ContinuityTicket {
            store: self.clone(),
            key: key.to_owned(),
            sequence,
            began_ms: now_ms,
            had_live_entry: entry.is_some(),
            turn,
        }
    }

    fn evict_locked(inner: &mut Inner, now_ms: i64) {
        let periodic = now_ms - inner.last_cleanup_ms >= CLEANUP_PERIOD_MS;
        if periodic || inner.entries.len() >= CONTINUITY_MAX_ENTRIES {
            inner.last_cleanup_ms = now_ms;
            inner.entries.retain(|_, entry| entry.expires_at_ms > now_ms);
        }
        while inner.entries.len() >= CONTINUITY_MAX_ENTRIES {
            let Some(oldest) = inner
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_access)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            inner.entries.remove(&oldest);
        }
    }
}

impl ContinuityTicket {
    /// Advances the conversation after a completed response. A missing message
    /// ID (a truncated stream) commits nothing; a response older than one that
    /// already committed is ignored, and so is one whose conversation expired
    /// (or was evicted) while it streamed: CLIProxyAPI's
    /// `commitClaudeContinuityInternal` returns early for a missing or expired
    /// entry and for `sequence < committedSequence`.
    /// <https://github.com/router-for-me/CLIProxyAPI/blob/main/internal/runtime/executor/helps/claude_diagnostics.go>
    pub fn commit(&self, message_id: &str, request_id: Option<&str>, now_ms: i64) {
        let message_id = message_id.trim();
        if !is_plain_id(message_id) {
            return;
        }
        // Begin refreshes the conversation's TTL there, so a stream that ran
        // longer than the TTL finds it gone.
        if now_ms - self.began_ms > CONTINUITY_TTL_MS {
            return;
        }
        let request_id = request_id.map(str::trim).filter(|id| is_valid_request_id(id));
        let mut inner = self.store.lock();
        let live = inner
            .entries
            .get(&self.key)
            .is_some_and(|entry| entry.expires_at_ms > now_ms);
        if live {
            if inner
                .entries
                .get(&self.key)
                .is_some_and(|entry| self.sequence < entry.committed_sequence)
            {
                return;
            }
        } else {
            if self.had_live_entry {
                inner.entries.remove(&self.key);
                return;
            }
            inner.entries.remove(&self.key);
            ContinuityStore::evict_locked(&mut inner, now_ms);
        }
        inner.next_access += 1;
        let access = inner.next_access;
        let entry = inner.entries.entry(self.key.clone()).or_insert_with(|| Entry {
            prompt_id: None,
            prompt_index: 0,
            turn_index: 1,
            has_prompt: false,
            previous_message_id: None,
            previous_request_id: None,
            committed_sequence: 0,
            last_access: access,
            expires_at_ms: now_ms,
        });
        entry.previous_message_id = Some(message_id.to_owned());
        entry.previous_request_id = request_id.map(str::to_owned);
        entry.prompt_id = Some(self.turn.prompt_id.clone());
        entry.prompt_index = self.turn.prompt_index;
        entry.turn_index = self.turn.turn_index;
        entry.has_prompt = true;
        entry.committed_sequence = self.sequence;
        entry.last_access = access;
        entry.expires_at_ms = now_ms + CONTINUITY_TTL_MS;
    }
}

/// `cc_*` billing tag value, if `text` carries it.
pub fn billing_tag<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!(" {key}=");
    let start = text.find(&needle)? + needle.len();
    let rest = &text[start..];
    let end = rest.find(';').unwrap_or(rest.len());
    Some(rest[..end].trim())
}

fn push_billing_tag(text: &mut String, key: &str, value: &str) {
    if !text.trim_end().ends_with(';') {
        text.push(';');
    }
    text.push(' ');
    text.push_str(key);
    text.push('=');
    text.push_str(value);
    text.push(';');
}

fn billing_text_slot(payload: &mut Json) -> Option<&mut Json> {
    payload
        .as_object_mut()?
        .get_mut("system")?
        .as_array_mut()?
        .first_mut()?
        .as_object_mut()?
        .get_mut("text")
}

fn turn_origin_for(entrypoint: &str) -> &'static str {
    match entrypoint.trim().to_ascii_lowercase().as_str() {
        "sdk-cli" | "sdk-ts" | "sdk-py" => "sdk",
        _ => "human",
    }
}

/// What the pipeline knows about the request when it applies continuity.
pub struct TurnInput<'a> {
    pub store: &'a ContinuityStore,
    pub upstream_id: &'a str,
    pub now_ms: i64,
    /// A genuine Claude Code request (its own fields win over ours).
    pub genuine_client: bool,
}

fn has_header(headers: &HttpHeaders, name: &str) -> bool {
    headers.get(name).is_some_and(|value| !value.trim().is_empty())
}

/// Binds a shaped request to its conversation: fills the billing turn tags
/// genuine Claude Code omits behind a gateway, keeps the HTTP prompt ID in
/// step with `cc_prompt_id`, completes the gateway hint headers, and chains
/// `diagnostics.previous_message_id` (genuine Claude Code only: a mimicked
/// request is not chained, see below). Fields a genuine client already sent are
/// never overwritten. Returns the ticket to commit once the response completes,
/// or `None` for probes, helpers, subagents and requests without a session.
pub fn apply_turn_continuity(
    payload: &mut Json,
    headers: &mut HttpHeaders,
    input: &TurnInput<'_>,
) -> Option<ContinuityTicket> {
    let session_id = payload
        .get("metadata")
        .and_then(|metadata| metadata.get("user_id"))
        .and_then(Json::as_str)
        .and_then(parse_metadata_user_id)?
        .session_id;
    let (subagent, probe_or_helper) = {
        let summary = RequestSummary::scan(Some(payload));
        (
            summary.subagent_body
                || has_header(headers, "x-claude-code-agent-id")
                || has_header(headers, "x-claude-code-parent-agent-id"),
            summary.is_probe_or_helper(),
        )
    };
    if probe_or_helper || subagent {
        return None;
    }

    let billing = payload
        .get("system")
        .and_then(Json::as_array)
        .and_then(|system| system.first())
        .and_then(|block| block.get("text"))
        .and_then(Json::as_str)
        .filter(|text| text.starts_with("x-anthropic-billing-header:"))
        .map(str::to_owned);
    let existing_prompt_id = billing
        .as_deref()
        .and_then(|text| billing_tag(text, "cc_prompt_id"))
        .map(str::to_owned)
        .or_else(|| headers.get("x-claude-code-prompt-id").map(str::to_owned))
        .filter(|id| input.genuine_client && is_valid_prompt_id(id));

    let key = format!("{}\0{session_id}", input.upstream_id);
    let seed = prompt_seed_text(payload);
    let mut ticket = input.store.begin(
        &key,
        is_new_prompt_turn(payload),
        existing_prompt_id.as_deref(),
        &seed,
        input.now_ms,
    );
    if !input.genuine_client {
        // A mimicked (non-Claude-Code) request has no native session of its
        // own, so, as in CLIProxyAPI `resolveClaudeContinuityTagsDoc`
        // (`hasContinuitySession` false): the previous message and request
        // IDs are not chained, and the counters restart at prompt 0 / turn 1
        // on a new prompt turn or before anything was committed, while tool
        // round trips keep counting turns.
        // <https://github.com/router-for-me/CLIProxyAPI/blob/main/internal/runtime/executor/claude_executor_cloaking.go>
        ticket.turn.previous_message_id = None;
        ticket.turn.previous_request_id = None;
        if ticket.turn.new_prompt {
            ticket.turn.prompt_index = 0;
            ticket.turn.turn_index = 1;
        }
    }
    let turn = &ticket.turn;

    if let Some(mut text) = billing {
        let entrypoint = billing_tag(&text, "cc_entrypoint").unwrap_or("cli").to_owned();
        let mut changed = false;
        // For a genuine client, `cc_prev_req` chains to the last completed
        // response even when this request starts a new prompt: CLIProxyAPI's
        // `BeginClaudeContinuityWithCounters` returns the stored
        // `previousRequestID` for a new prompt turn too, and
        // `resolveClaudeContinuityTagsDoc` copies it into the billing tag.
        // <https://github.com/router-for-me/CLIProxyAPI/blob/main/internal/runtime/executor/helps/claude_diagnostics.go>
        if let Some(prev) = turn.previous_request_id.as_deref()
            && billing_tag(&text, "cc_prev_req").is_none()
        {
            push_billing_tag(&mut text, "cc_prev_req", prev);
            changed = true;
        }
        if billing_tag(&text, "cc_prompt_id").is_none() {
            push_billing_tag(&mut text, "cc_prompt_id", &turn.prompt_id);
            changed = true;
        }
        let origin = match billing_tag(&text, "cc_turn_origin") {
            Some(origin) => origin.to_owned(),
            None => {
                let origin = turn_origin_for(&entrypoint);
                push_billing_tag(&mut text, "cc_turn_origin", origin);
                changed = true;
                origin.to_owned()
            }
        };
        if matches!(origin.as_str(), "human" | "sdk") {
            if billing_tag(&text, "cc_prompt_index").is_none() {
                push_billing_tag(&mut text, "cc_prompt_index", &turn.prompt_index.to_string());
                changed = true;
            }
            if billing_tag(&text, "cc_turn_index").is_none() {
                push_billing_tag(&mut text, "cc_turn_index", &turn.turn_index.to_string());
                changed = true;
            }
        }
        if changed && let Some(slot) = billing_text_slot(payload) {
            *slot = Json::text(text);
        }
    }

    // The HTTP prompt ID and `cc_prompt_id` share one source. A genuine
    // client's own header stays; mimicry replaces its placeholder in place.
    if !(input.genuine_client && has_header(headers, "x-claude-code-prompt-id")) {
        headers.set("x-claude-code-prompt-id", turn.prompt_id.clone());
    }
    if input.genuine_client {
        if !has_header(headers, "x-claude-code-request-class") {
            headers.set("x-claude-code-request-class", "main");
        }
        // The header exists from 2.1.345 on; an older (or unidentified) client
        // never sends it, so it is not invented for one.
        let supports_1p = headers
            .get("user-agent")
            .and_then(extract_cli_version)
            .is_some_and(supports_1p_request_class);
        if supports_1p && !has_header(headers, "x-claude-1p-request-class") {
            headers.set("x-claude-1p-request-class", "main");
        }
        if !has_header(headers, "x-claude-code-sandy-plover") {
            headers.set("x-claude-code-sandy-plover", sandy_plover_value(payload));
        }
    }

    // Mimicry plants `diagnostics: {previous_message_id: null}` for models that
    // accept it; chain the real previous message ID into it.
    if !input.genuine_client
        && let Some(diagnostics) = payload
            .as_object_mut()
            .and_then(|obj| obj.get_mut("diagnostics"))
            .and_then(Json::as_object_mut)
    {
        match &turn.previous_message_id {
            Some(id) => diagnostics.set("previous_message_id", id.as_str()),
            None => diagnostics.set("previous_message_id", Json::Null),
        }
    }
    Some(ticket)
}

#[cfg(test)]
mod tests {
    use floway_json::json;

    use super::*;

    const NOW: i64 = 1_700_000_000_000;

    fn begin(store: &ContinuityStore, new_prompt: bool, seed: &str, now: i64) -> ContinuityTicket {
        store.begin("up\0sess", new_prompt, None, seed, now)
    }

    #[test]
    fn first_request_starts_at_prompt_0_turn_1_without_previous_ids() {
        let store = ContinuityStore::default();
        let ticket = begin(&store, true, "hello", NOW);
        assert_eq!((ticket.turn.prompt_index, ticket.turn.turn_index), (0, 1));
        assert_eq!(ticket.turn.previous_message_id, None);
        assert_eq!(ticket.turn.previous_request_id, None);
        assert!(is_valid_prompt_id(&ticket.turn.prompt_id));
        assert!(store.is_empty(), "begin never stores anything");
    }

    #[test]
    fn tool_round_trips_keep_the_prompt_and_new_human_prompts_advance_it() {
        let store = ContinuityStore::default();
        let first = begin(&store, true, "hello", NOW);
        first.commit("msg_1", Some("req_011CAAA"), NOW);

        let tool = begin(&store, false, "hello", NOW + 1);
        assert_eq!(tool.turn.prompt_id, first.turn.prompt_id);
        assert_eq!((tool.turn.prompt_index, tool.turn.turn_index), (0, 2));
        assert_eq!(tool.turn.previous_message_id.as_deref(), Some("msg_1"));
        assert_eq!(tool.turn.previous_request_id.as_deref(), Some("req_011CAAA"));
        tool.commit("msg_2", Some("req_011CBBB"), NOW + 2);

        let tool2 = begin(&store, false, "hello", NOW + 3);
        assert_eq!((tool2.turn.prompt_index, tool2.turn.turn_index), (0, 3));
        assert_eq!(tool2.turn.prompt_id, first.turn.prompt_id);
        tool2.commit("msg_3", Some("req_011CCCC"), NOW + 4);

        let human = begin(&store, true, "second question", NOW + 5);
        assert_ne!(human.turn.prompt_id, first.turn.prompt_id);
        assert_eq!((human.turn.prompt_index, human.turn.turn_index), (1, 1));
        assert!(human.turn.new_prompt);
        assert_eq!(human.turn.previous_message_id.as_deref(), Some("msg_3"));
    }

    #[test]
    fn replaying_an_uncommitted_request_does_not_advance_counters() {
        let store = ContinuityStore::default();
        let first = begin(&store, true, "hello", NOW);
        first.commit("msg_1", Some("req_011CAAA"), NOW);
        let attempt = begin(&store, false, "hello", NOW + 1);
        let retry = begin(&store, false, "hello", NOW + 2);
        assert_eq!(attempt.turn, retry.turn);
        let new_prompt_attempt = begin(&store, true, "next", NOW + 3);
        let new_prompt_retry = begin(&store, true, "next", NOW + 4);
        assert_eq!(new_prompt_attempt.turn, new_prompt_retry.turn);
        assert_eq!(new_prompt_retry.turn.prompt_index, 1);
    }

    #[test]
    fn an_incomplete_or_stale_response_commits_nothing() {
        let store = ContinuityStore::default();
        let older = begin(&store, true, "hello", NOW);
        let newer = begin(&store, false, "hello", NOW);
        newer.commit("msg_new", None, NOW + 1);
        older.commit("msg_old", None, NOW + 2);
        let next = begin(&store, false, "hello", NOW + 3);
        assert_eq!(next.turn.previous_message_id.as_deref(), Some("msg_new"));
        next.commit("", Some("req_1"), NOW + 4);
        let again = begin(&store, false, "hello", NOW + 5);
        assert_eq!(again.turn.previous_message_id.as_deref(), Some("msg_new"));
        // An invalid request id is dropped but the message id still advances.
        again.commit("msg_x", Some("not-a-request-id"), NOW + 6);
        let last = begin(&store, false, "hello", NOW + 7);
        assert_eq!(last.turn.previous_message_id.as_deref(), Some("msg_x"));
        assert_eq!(last.turn.previous_request_id, None);
    }

    #[test]
    fn entries_expire_after_an_hour_and_the_store_stays_bounded() {
        let store = ContinuityStore::default();
        let ticket = begin(&store, true, "hello", NOW);
        ticket.commit("msg_1", None, NOW);
        let within = begin(&store, false, "hello", NOW + CONTINUITY_TTL_MS - 1);
        assert_eq!(within.turn.previous_message_id.as_deref(), Some("msg_1"));
        let expired = begin(&store, false, "hello", NOW + CONTINUITY_TTL_MS + 1);
        assert_eq!(expired.turn.previous_message_id, None);
        assert_eq!((expired.turn.prompt_index, expired.turn.turn_index), (0, 1));

        for i in 0..(CONTINUITY_MAX_ENTRIES + 50) {
            let key = format!("up\0s{i}");
            let ticket = store.begin(&key, true, None, "p", NOW + i as i64);
            ticket.commit("msg", None, NOW + i as i64);
        }
        assert!(store.len() <= CONTINUITY_MAX_ENTRIES);
        // The oldest conversation was evicted, the newest survives.
        let newest = store.begin(
            &format!("up\0s{}", CONTINUITY_MAX_ENTRIES + 49),
            false,
            None,
            "p",
            NOW + 5000,
        );
        assert!(newest.turn.previous_message_id.is_some());
    }

    #[test]
    fn explicit_prompt_ids_are_adopted_and_detect_prompt_changes() {
        let store = ContinuityStore::default();
        let id_a = "0dd82d1c-16a3-48f7-bc07-f1c3534179c3";
        let id_b = "1dd82d1c-16a3-48f7-bc07-f1c3534179c3";
        let first = store.begin("k", true, Some(id_a), "x", NOW);
        assert_eq!(first.turn.prompt_id, id_a);
        first.commit("msg_1", None, NOW);
        let same = store.begin("k", false, Some(id_a), "x", NOW + 1);
        assert_eq!((same.turn.prompt_index, same.turn.turn_index), (0, 2));
        let changed = store.begin("k", false, Some(id_b), "x", NOW + 1);
        assert_eq!((changed.turn.prompt_index, changed.turn.turn_index), (1, 1));
        // An invalid explicit id is ignored.
        let bogus = store.begin("k", false, Some("not-a-uuid"), "x", NOW + 1);
        assert_eq!(bogus.turn.prompt_id, id_a);
    }

    fn billing_text(payload: &Json) -> String {
        payload
            .get("system")
            .and_then(Json::as_array)
            .and_then(|system| system[0].get("text"))
            .and_then(Json::as_str)
            .unwrap()
            .to_owned()
    }

    fn previous_message_id(payload: &Json) -> Option<&str> {
        payload
            .get("diagnostics")
            .and_then(|diagnostics| diagnostics.get("previous_message_id"))
            .and_then(Json::as_str)
    }

    fn mimic_payload(last: Json) -> Json {
        json!({
            "model": "claude-opus-5-6",
            "metadata": json!({ "user_id": "{\"device_id\":\"d\",\"account_uuid\":\"a\",\"session_id\":\"s-1\"}" }),
            "diagnostics": json!({ "previous_message_id": Json::Null }),
            "system": json!([json!({ "type": "text", "text": "x-anthropic-billing-header: cc_version=2.1.358.abc; cc_entrypoint=cli; cch=00000;" })]),
            "messages": json!([json!({ "role": "user", "content": "run it" }), last]),
        })
    }

    #[test]
    fn mimic_turn_fills_billing_tags_headers_and_diagnostics_from_one_source() {
        let store = ContinuityStore::default();
        let input = TurnInput {
            store: &store,
            upstream_id: "up",
            now_ms: NOW,
            genuine_client: false,
        };
        let mut payload = mimic_payload(json!({ "role": "user", "content": "hello" }));
        let mut headers = HttpHeaders::new();
        headers.append("x-claude-code-prompt-id", "placeholder");
        let ticket = apply_turn_continuity(&mut payload, &mut headers, &input).unwrap();
        let billing = billing_text(&payload);
        let prompt_id = &ticket.turn.prompt_id;
        assert!(billing.contains(&format!(" cc_prompt_id={prompt_id};")), "{billing}");
        assert!(billing.contains(" cc_turn_origin=human;"), "{billing}");
        assert!(billing.ends_with(" cc_prompt_index=0; cc_turn_index=1;"), "{billing}");
        assert!(!billing.contains("cc_prev_req"));
        assert_eq!(headers.get("x-claude-code-prompt-id"), Some(prompt_id.as_str()));
        assert!(
            payload
                .get("diagnostics")
                .and_then(|diagnostics| diagnostics.get("previous_message_id"))
                .is_some_and(Json::is_null)
        );

        ticket.commit("msg_01", Some("req_011CAAA"), NOW);
        let mut next = mimic_payload(json!({ "role": "user", "content": json!([json!({
            "type": "tool_result", "tool_use_id": "t1", "content": "ok"
        })]) }));
        let mut next_headers = HttpHeaders::new();
        next_headers.append("x-claude-code-prompt-id", "placeholder");
        let ticket2 = apply_turn_continuity(&mut next, &mut next_headers, &input).unwrap();
        let billing2 = billing_text(&next);
        assert_eq!(&ticket2.turn.prompt_id, prompt_id);
        // A mimicked request is not chained to the previous response
        // (CLIProxyAPI gates that on a native Claude Code session).
        assert!(!billing2.contains("cc_prev_req"), "{billing2}");
        assert!(billing2.ends_with(" cc_prompt_index=0; cc_turn_index=2;"), "{billing2}");
        assert_eq!(previous_message_id(&next), None);
        assert_eq!(next_headers.get("x-claude-code-prompt-id"), Some(prompt_id.as_str()));

        // A new human prompt restarts at prompt 0 / turn 1 for a mimic.
        ticket2.commit("msg_02", Some("req_011CAAB"), NOW);
        let mut human = mimic_payload(json!({ "role": "user", "content": "another question" }));
        let mut human_headers = HttpHeaders::new();
        human_headers.append("x-claude-code-prompt-id", "placeholder");
        let ticket3 = apply_turn_continuity(&mut human, &mut human_headers, &input).unwrap();
        assert_ne!(&ticket3.turn.prompt_id, prompt_id);
        assert!(billing_text(&human).ends_with(" cc_prompt_index=0; cc_turn_index=1;"));
        assert!(!billing_text(&human).contains("cc_prev_req"));
    }

    #[test]
    fn a_genuine_client_is_chained_to_the_previous_response_across_prompts() {
        let store = ContinuityStore::default();
        let input = TurnInput {
            store: &store,
            upstream_id: "up",
            now_ms: NOW,
            genuine_client: true,
        };
        let mut headers = HttpHeaders::new();
        let mut first = mimic_payload(json!({ "role": "user", "content": "hello" }));
        let ticket = apply_turn_continuity(&mut first, &mut headers, &input).unwrap();
        assert!(!billing_text(&first).contains("cc_prev_req"));
        ticket.commit("msg_g1", Some("req_011CGEN1"), NOW);

        let mut tool = mimic_payload(json!({ "role": "user", "content": json!([json!({
            "type": "tool_result", "tool_use_id": "t1", "content": "ok"
        })]) }));
        let ticket2 = apply_turn_continuity(&mut tool, &mut HttpHeaders::new(), &input).unwrap();
        assert!(billing_text(&tool).contains(" cc_prev_req=req_011CGEN1;"));
        assert!(billing_text(&tool).ends_with(" cc_prompt_index=0; cc_turn_index=2;"));
        ticket2.commit("msg_g2", Some("req_011CGEN2"), NOW);

        // A new prompt still carries the last completed request, with the next
        // prompt index.
        let mut human = mimic_payload(json!({ "role": "user", "content": "next topic" }));
        apply_turn_continuity(&mut human, &mut HttpHeaders::new(), &input).unwrap();
        assert!(billing_text(&human).contains(" cc_prev_req=req_011CGEN2;"));
        assert!(billing_text(&human).ends_with(" cc_prompt_index=1; cc_turn_index=1;"));
    }

    #[test]
    fn genuine_fields_are_never_overwritten_and_missing_ones_are_completed() {
        let store = ContinuityStore::default();
        let input = TurnInput {
            store: &store,
            upstream_id: "up",
            now_ms: NOW,
            genuine_client: true,
        };
        let real_prompt = "0dd82d1c-16a3-48f7-bc07-f1c3534179c3";
        let mut payload = mimic_payload(json!({ "role": "user", "content": "hello" }));
        payload.as_object_mut().unwrap().shift_remove("diagnostics");
        let billing = format!(
            "x-anthropic-billing-header: cc_version=2.1.346.5fd; cc_entrypoint=cli; cch=abcde; cc_prompt_id={real_prompt}; cc_turn_origin=human; cc_prompt_index=7;"
        );
        payload
            .as_object_mut()
            .unwrap()
            .set("system", json!([json!({ "type": "text", "text": billing.as_str() })]));
        let mut headers = HttpHeaders::new();
        headers.append("x-claude-code-prompt-id", real_prompt);
        headers.append("x-claude-code-request-class", "main");
        headers.append("user-agent", "claude-cli/2.1.358 (external, cli)");
        let ticket = apply_turn_continuity(&mut payload, &mut headers, &input).unwrap();
        assert_eq!(ticket.turn.prompt_id, real_prompt);
        let out = billing_text(&payload);
        assert!(out.starts_with(&billing), "genuine tags stay byte-identical: {out}");
        assert!(out.contains("cc_prompt_index=7;"));
        assert!(out.ends_with(" cc_turn_index=1;"), "{out}");
        assert_eq!(out.matches("cc_prompt_id=").count(), 1);
        assert!(out.contains("cc_version=2.1.346.5fd;"), "version/fingerprint untouched");
        assert_eq!(headers.get("x-claude-code-prompt-id"), Some(real_prompt));
        assert_eq!(headers.get("x-claude-code-request-class"), Some("main"));
        assert_eq!(headers.get("x-claude-1p-request-class"), Some("main"));
        assert_eq!(headers.get("x-claude-code-sandy-plover"), Some("[]"));
        assert!(
            payload.get("diagnostics").is_none(),
            "genuine requests get no diagnostics"
        );
    }

    #[test]
    fn older_genuine_clients_are_not_given_the_1p_request_class_header() {
        for (user_agent, expect_1p) in [
            (Some("claude-cli/2.1.344 (external, cli)"), false),
            (Some("claude-cli/2.1.345 (external, cli)"), true),
            (None, false),
        ] {
            let store = ContinuityStore::default();
            let input = TurnInput {
                store: &store,
                upstream_id: "up",
                now_ms: NOW,
                genuine_client: true,
            };
            let mut payload = mimic_payload(json!({ "role": "user", "content": "hello" }));
            let mut headers = HttpHeaders::new();
            if let Some(user_agent) = user_agent {
                headers.append("user-agent", user_agent);
            }
            apply_turn_continuity(&mut payload, &mut headers, &input).unwrap();
            assert_eq!(headers.has("x-claude-1p-request-class"), expect_1p, "{user_agent:?}");
            assert_eq!(headers.get("x-claude-code-request-class"), Some("main"));
        }
    }

    #[test]
    fn a_commit_after_the_conversation_expired_in_flight_is_discarded() {
        let store = ContinuityStore::default();
        let first = begin(&store, true, "hello", NOW);
        first.commit("msg_1", Some("req_011CAAA"), NOW);

        // Begun with a live conversation, but the response only completes after
        // the entry expired: it must not resurrect the old counters.
        let slow = begin(&store, false, "hello", NOW + 10);
        slow.commit("msg_late", Some("req_011CLATE"), NOW + CONTINUITY_TTL_MS + 20);
        let next = begin(&store, true, "fresh start", NOW + CONTINUITY_TTL_MS + 30);
        assert_eq!(next.turn.previous_message_id, None);
        assert_eq!((next.turn.prompt_index, next.turn.turn_index), (0, 1));

        // A stream longer than the TTL is dropped even for a first request.
        let store = ContinuityStore::default();
        let long_first = begin(&store, true, "hello", NOW);
        long_first.commit("msg_1", None, NOW + CONTINUITY_TTL_MS + 1);
        assert!(store.is_empty());

        // A first request that finishes in time creates the conversation.
        let quick_first = begin(&store, true, "hello", NOW);
        quick_first.commit("msg_1", None, NOW + 5);
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn subagents_and_probes_are_left_alone() {
        let store = ContinuityStore::default();
        let input = TurnInput {
            store: &store,
            upstream_id: "up",
            now_ms: NOW,
            genuine_client: true,
        };
        let mut payload = mimic_payload(json!({ "role": "user", "content": "hello" }));
        let mut headers = HttpHeaders::new();
        headers.append("x-claude-code-agent-id", "agent-1");
        let before = payload.clone();
        assert!(apply_turn_continuity(&mut payload, &mut headers, &input).is_none());
        assert_eq!(payload, before);
        assert!(!headers.has("x-claude-code-prompt-id"));

        let mut probe = json!({
            "model": "claude-haiku-4-5",
            "max_tokens": 1.0,
            "metadata": json!({ "user_id": "{\"device_id\":\"d\",\"account_uuid\":\"a\",\"session_id\":\"s-1\"}" }),
            "messages": json!([json!({ "role": "user", "content": "quota" })]),
        });
        assert!(apply_turn_continuity(&mut probe, &mut HttpHeaders::new(), &input).is_none());
    }

    #[test]
    fn sandy_plover_dedupes_tool_use_names_in_first_use_order() {
        let payload = json!({ "messages": json!([
            json!({ "role": "assistant", "content": json!([
                json!({ "type": "tool_use", "id": "1", "name": "Read", "input": json!({}) }),
                json!({ "type": "text", "text": "x" }),
                json!({ "type": "tool_use", "id": "2", "name": "Bash", "input": json!({}) }),
            ]) }),
            json!({ "role": "assistant", "content": json!([
                json!({ "type": "tool_use", "id": "3", "name": "Read", "input": json!({}) }),
            ]) }),
        ]) });
        assert_eq!(sandy_plover_value(&payload), r#"["Read","Bash"]"#);
        assert_eq!(sandy_plover_value(&json!({})), "[]");
    }

    #[test]
    fn prompt_seed_skips_tool_results_and_internal_blocks() {
        let payload = json!({ "messages": json!([
            json!({ "role": "user", "content": json!([
                json!({ "type": "text", "text": "<system-reminder>\nx\n</system-reminder>" }),
                json!({ "type": "text", "text": "real question" }),
            ]) }),
            json!({ "role": "assistant", "content": "ok" }),
            json!({ "role": "user", "content": json!([
                json!({ "type": "tool_result", "tool_use_id": "t", "content": "done" }),
            ]) }),
        ]) });
        assert_eq!(prompt_seed_text(&payload), "real question");
        assert!(!is_new_prompt_turn(&payload));
        assert!(is_new_prompt_turn(
            &json!({ "messages": json!([json!({ "role": "user", "content": "a" })]) })
        ));
    }
}
