//! What Codex states of a request besides its payload: whose it is, and to
//! which session, thread, turn and window it belongs. Port of
//! `pipelines/common/lib/codex-request.ts` and of the stage `derive-context` in
//! `upstreams/chatgpt/runtime/src`.
//!
//! Codex states this three times: by headers, by the fields of
//! `client_metadata`, and by the JSON in its `x-codex-turn-metadata`.
//! <https://github.com/openai/codex/blob/a16863f8704831d13e041ed7dba2c4a57a2a940b/codex-rs/core/src/responses_metadata.rs#L184-L189>

use anyhow::{Context as _, Result};
use floway_http::HttpHeaders;
use floway_json::string::trim;
use floway_json::{Json, JsonObject, ObjectExt as _, json_object, parse_as_js};
use floway_protocols::openai_responses::content_hash::OpenAIResponsesHasher;
use floway_upstream_runtime::ops::{ResponsesAction, ResponsesRequest};
use serde_json::{Map, Value, json};

use crate::constants::{
    CLI_VERSION, ORIGINATOR, RESPONSES_LITE_HEADER, RESPONSES_LITE_METADATA_KEY, RESPONSES_WEBSOCKET_BETA, USER_AGENT,
};
use crate::ids;

/// `trimHeader`.
pub fn header<'h>(headers: &'h HttpHeaders, name: &str) -> Option<&'h str> {
    headers.get(name).map(trim).filter(|text| !text.is_empty())
}

/// `ChatGPTRequestIdentity`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestIdentity {
    pub installation_id: String,
    pub session_id: String,
    pub thread_id: String,
    pub client_request_id: String,
    pub turn_id: String,
    pub window_id: String,
}

pub const TURN_METADATA: &str = "x-codex-turn-metadata";
/// `IDENTITY_MIRRORED_CLIENT_METADATA_KEYS`: a client cannot state them
/// otherwise than the rest of the request.
const OWN_CLIENT_METADATA: [&str; 6] = [
    "x-codex-installation-id",
    "session_id",
    "thread_id",
    "x-codex-window-id",
    "turn_id",
    TURN_METADATA,
];
/// `IDENTITY_MIRRORED_TURN_METADATA_KEYS`.
const OWN_TURN_METADATA: [&str; 5] = ["installation_id", "session_id", "thread_id", "turn_id", "window_id"];

/// `callerTurnMetadata`. The header of a WebSocket is that of its first turn,
/// so the body comes first.
fn turn_metadata(headers: &HttpHeaders, client_metadata: &JsonObject) -> Option<Map<String, Value>> {
    let parsed = |text: &str| match parse_as_js(text) {
        Ok(Value::Object(metadata)) => Some(metadata),
        _ => None,
    };
    let stated = client_metadata.get(TURN_METADATA).and_then(Json::as_str).map(trim);
    let stated = stated.and_then(parsed);
    stated.or_else(|| header(headers, TURN_METADATA).and_then(parsed))
}

/// `deriveSessionIdFromInput`: by the beginning of the conversation, which a
/// client without sessions sends again with every turn. ChatGPT caches prompts
/// by session.
fn session_of_content(hasher: Option<&OpenAIResponsesHasher>, payload: &Json) -> Result<Option<String>> {
    let input = payload.get("input").and_then(Json::as_array).unwrap_or_default();
    let is = |item: &Json, key: &str, text: &str| item.get(key).and_then(Json::as_str) == Some(text);
    let is_user = |item: &Json| is(item, "type", "message") && is(item, "role", "user");
    let Some(first) = input.iter().position(is_user) else {
        return Ok(None);
    };
    let hasher = hasher.context("Deriving a ChatGPT session id requires the caller-scoped responses session hasher")?;
    let instructions = payload.get("instructions");
    let instructions = instructions.filter(|text| text.as_text().is_some_and(|text| !text.is_empty()));
    let seed = Json::array(input[..=first].to_vec());
    let content = Json::array(vec![instructions.cloned().unwrap_or(Json::Null), seed]);
    ids::content_session_id(hasher, &content).map(Some)
}

/// `ChatGPTResponsesRequestContext`.
#[derive(Debug, Clone)]
pub struct ResponsesContext {
    pub identity: RequestIdentity,
    /// That of the client, without what only another request could mean.
    client_metadata: JsonObject,
    /// The JSON in the body, and that of the header.
    turn_metadata: String,
    turn_metadata_header: String,
    pub is_lite: bool,
}

impl ResponsesContext {
    /// `chatgptOpenAIResponsesDeriveContextStage`, of the request as the client
    /// sent it.
    pub fn new(
        request: &ResponsesRequest,
        headers: &HttpHeaders,
        device_id: &str,
        hasher: Option<&OpenAIResponsesHasher>,
        is_lite: bool,
        now: i64,
    ) -> Result<Self> {
        let payload = &request.payload;
        let client_metadata = payload.get("client_metadata").and_then(Json::as_object);
        let mut client_metadata = client_metadata.cloned().unwrap_or_default();
        client_metadata.shift_remove(RESPONSES_LITE_METADATA_KEY);
        let turn = turn_metadata(headers, &client_metadata);

        let stated = |client_key: &str, turn_key: &str| {
            let text = client_metadata.get(client_key).and_then(Json::as_str).map(trim);
            let text = text.filter(|text| !text.is_empty()).or_else(|| {
                let text = turn.as_ref()?.get(turn_key)?.as_str().map(trim);
                text.filter(|text| !text.is_empty())
            });
            text.map(str::to_owned)
        };
        let sent = |name: &str| header(headers, name).map(str::to_owned);
        let session_id = stated("session_id", "session_id")
            .or_else(|| sent("session-id"))
            .or_else(|| sent("session_id"));
        let session_id = match session_id {
            Some(id) => id,
            None => session_of_content(hasher, payload)?.unwrap_or_else(|| ids::v7(now)),
        };
        let thread_id = stated("thread_id", "thread_id").or_else(|| sent("thread-id"));
        let thread_id = thread_id.unwrap_or_else(|| session_id.clone());
        let window_id = stated("x-codex-window-id", "window_id").or_else(|| sent("x-codex-window-id"));
        let identity = RequestIdentity {
            installation_id: stated("x-codex-installation-id", "installation_id")
                .unwrap_or_else(|| device_id.to_owned()),
            session_id,
            // https://github.com/openai/codex/blob/a16863f8704831d13e041ed7dba2c4a57a2a940b/codex-rs/codex-api/src/endpoint/responses.rs#L87-L91
            // https://github.com/openai/codex/blob/a16863f8704831d13e041ed7dba2c4a57a2a940b/codex-rs/core/src/client.rs#L1134-L1136
            client_request_id: sent("x-client-request-id").unwrap_or_else(|| thread_id.clone()),
            turn_id: stated("turn_id", "turn_id").unwrap_or_else(|| ids::v7(now)),
            // Codex begins another window after each compaction.
            // https://github.com/openai/codex/blob/a16863f8704831d13e041ed7dba2c4a57a2a940b/codex-rs/core/src/session/mod.rs#L3684-L3689
            window_id: window_id.unwrap_or_else(|| format!("{thread_id}:0")),
            thread_id,
        };

        let mut metadata = own_turn_metadata(&identity, request);
        let others = turn.into_iter().flatten();
        metadata.extend(others.filter(|(key, _)| !OWN_TURN_METADATA.contains(&key.as_str())));
        let turn_metadata = Value::Object(metadata).to_string();
        Ok(Self {
            identity,
            client_metadata,
            turn_metadata_header: bounded(&turn_metadata)?,
            turn_metadata,
            is_lite,
        })
    }

    /// `mergeChatGPTClientMetadata`.
    pub fn client_metadata(&self) -> JsonObject {
        let identity = &self.identity;
        let mut metadata = json_object! {
            "x-codex-installation-id": identity.installation_id.as_str(),
            "session_id": identity.session_id.as_str(),
            "thread_id": identity.thread_id.as_str(),
            "x-codex-window-id": identity.window_id.as_str(),
            "turn_id": identity.turn_id.as_str(),
            "x-codex-turn-metadata": self.turn_metadata.as_str(),
        };
        for (key, value) in &self.client_metadata {
            if !OWN_CLIENT_METADATA.contains(&key.as_str()) {
                metadata.set(key, value.clone());
            }
        }
        metadata
    }

    /// `buildCodexWireHeaders`.
    pub fn http_headers(&self, headers: &mut HttpHeaders, accept: &str) {
        let own = [("accept", accept), ("content-type", "application/json")];
        let metadata = Some(self.turn_metadata_header.as_str());
        wire_headers(headers, &own, &self.identity, metadata, self.is_lite);
    }

    /// `buildCodexWebSocketWireHeaders`.
    /// <https://github.com/openai/codex/blob/bdf9511ddee7a8c9eeaa70f4510b1773ad9f33bd/codex-rs/core/src/client.rs#L1857-L1892>
    pub fn web_socket_headers(&self, headers: &mut HttpHeaders) {
        let own = [("openai-beta", RESPONSES_WEBSOCKET_BETA)];
        let metadata = Some(self.turn_metadata_header.as_str());
        wire_headers(headers, &own, &self.identity, metadata, self.is_lite);
    }
}

/// `buildChatGPTTurnMetadata`, but for what the client adds.
fn own_turn_metadata(identity: &RequestIdentity, request: &ResponsesRequest) -> Map<String, Value> {
    let input = request
        .payload
        .get("input")
        .and_then(Json::as_array)
        .unwrap_or_default();
    let is_trigger = |item: &Json| item.get("type").and_then(Json::as_str) == Some("compaction_trigger");
    let is_compact = request.action == ResponsesAction::Compact;
    let is_compaction_turn = !is_compact && input.iter().any(is_trigger);
    let mut metadata = Map::new();
    let mut set = |key: &str, value: Value| metadata.insert(key.to_owned(), value);
    set("installation_id", identity.installation_id.as_str().into());
    set("session_id", identity.session_id.as_str().into());
    set("thread_id", identity.thread_id.as_str().into());
    set("turn_id", identity.turn_id.as_str().into());
    set("window_id", identity.window_id.as_str().into());
    let is_compaction = is_compact || is_compaction_turn;
    set("request_kind", if is_compaction { "compaction" } else { "turn" }.into());
    if is_compaction_turn {
        let compaction = json!({
            "trigger": "manual",
            "reason": "user_requested",
            "implementation": "responses_compaction_v2",
            "phase": "standalone_turn",
            "strategy": "memento",
        });
        set("compaction", compaction);
    }
    metadata
}

/// The turn's metadata for the header, without the list of tools, which has no
/// limit.
/// <https://github.com/openai/codex/blob/a16863f8704831d13e041ed7dba2c4a57a2a940b/codex-rs/core/src/responses_metadata.rs#L291-L300>
fn bounded(metadata: &str) -> Result<String> {
    if !metadata.contains("tool_namespaces_info") {
        return Ok(metadata.to_owned());
    }
    let mut metadata: Map<String, Value> = serde_json::from_str(metadata)?;
    metadata.shift_remove("tool_namespaces_info");
    Ok(Value::Object(metadata).to_string())
}

/// `buildCodexTransportWireHeaders`.
pub fn wire_headers(
    headers: &mut HttpHeaders,
    transport: &[(&str, &str)],
    identity: &RequestIdentity,
    turn_metadata: Option<&str>,
    is_lite: bool,
) {
    headers.append("originator", ORIGINATOR);
    headers.append("user-agent", USER_AGENT);
    headers.append("version", CLI_VERSION);
    for (name, value) in transport {
        headers.append(*name, *value);
    }
    headers.append("session-id", identity.session_id.as_str());
    headers.append("thread-id", identity.thread_id.as_str());
    headers.append("x-client-request-id", identity.client_request_id.as_str());
    headers.append("x-codex-window-id", identity.window_id.as_str());
    if let Some(metadata) = turn_metadata {
        headers.append(TURN_METADATA, metadata);
    }
    if is_lite {
        headers.append(RESPONSES_LITE_HEADER, "true");
    }
}
