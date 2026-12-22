//! Port of `lib/openai-responses-session.ts`,
//! `stages/manage-openai-responses-session.ts` and `responses-session.ts` in
//! `upstreams/core/runtime/src`: continues the conversation an upstream already
//! holds, by `previous_response_id`, instead of sending all of it again.
//!
//! A conversation is found by the hash of a prefix of its input. The last turn
//! on a WebSocket is remembered with the connection, whether the upstream
//! stored it or not; stored ones are also in the repository. When a
//! continuation or a connection fails, the ways left are tried in order:
//!
//! 1. The connection at hand, without the continuation if that was refused.
//! 2. A new connection, if the old one was dead or used up.
//! 3. HTTP with a stored continuation.
//! 4. HTTP with the whole input.
//!
//! Failures that these cannot help, such as a rate limit, are returned at once
//! so that another upstream gets its turn.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use async_stream::stream;
use floway_http::{BoxFuture, HttpError};
use floway_json::{Json, JsonObject, ObjectExt as _};
use floway_poly_hash::PolyHashDigest;
use floway_protocols::common::is_openai_error_body;
use floway_protocols::openai_responses::canonical_history::{CanonicalHistory, CanonicalHistoryCursor};
use floway_protocols::openai_responses::content_hash::{ContentHashError, OpenAIResponsesHasher};
use floway_protocols::openai_responses::hash_framing::{HashStream as _, StreamHasher as _, write_value};
use floway_protocols::openai_responses::{is_compaction_item, is_output_boundary_item, to_input_item};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::record::UpstreamSnapshot;
use futures_util::StreamExt;

use crate::error::{OperationError, StreamFailure};
use crate::ops::{EventStream, OperationOk};
use crate::send::Exchange;
use crate::services::UpstreamServices;
use crate::web_socket::{WebSocketMessageTooLargeError, WebSocketSlot, WebSocketStaleConnectionError};

const MAX_LOOKUP_CANDIDATES: usize = 4;
const PREFIX_HASH_DOMAIN: &str = "floway:egress-prefix:v3";
const REQUEST_PROPS_HASH_DOMAIN: &str = "floway:egress-request-props:v1";

/// How long HTTP is used after an upstream refused a WebSocket, as Codex does.
/// <https://github.com/openai/codex/blob/bdf9511ddee7a8c9eeaa70f4510b1773ad9f33bd/codex-rs/core/src/client.rs#L194>
const REFUSED_UPGRADE_COOLDOWN: Duration = Duration::from_secs(5 * 60);

/// Properties that may differ between a turn and the one it continues on a
/// connection, as Codex has it.
/// <https://github.com/openai/codex/blob/bdf9511ddee7a8c9eeaa70f4510b1773ad9f33bd/codex-rs/core/src/client.rs#L525-L603>
const IGNORED_REQUEST_PROPS: [&str; 9] = [
    "input",
    "previous_response_id",
    "stream",
    "stream_options",
    "background",
    "generate",
    "client_metadata",
    "access_programs",
    "request_country",
];

/// `UpstreamResponsesSessionMatch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMatch {
    pub prefix_hash: String,
    pub response_id: String,
    pub expires_at: i64,
}

/// `UpstreamResponsesSessionRecord`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    pub upstream_id: String,
    pub prefix_hash: String,
    pub response_id: String,
    pub parent_prefix_hash: Option<String>,
    pub expires_at: i64,
}

/// `UpstreamResponsesSessionStore`: the conversations of one client that
/// upstreams hold.
pub trait ResponsesSessionStore: Send + Sync {
    /// Keyed to the client, so its hashes say nothing to others.
    fn hasher(&self) -> &OpenAIResponsesHasher;

    /// The first of `candidates`, longest prefix first, that has not expired.
    fn lookup_longest_prefix(
        &self,
        upstream_id: &str,
        candidates: Vec<String>,
        now_ms: i64,
    ) -> BoxFuture<'static, Result<Option<SessionMatch>>>;

    fn upsert(&self, record: SessionRecord) -> BoxFuture<'static, Result<()>>;

    /// Deletes a prefix and those it extends.
    fn delete_ancestors(&self, upstream_id: &str, prefix_hash: &str) -> BoxFuture<'static, Result<()>>;
}

/// `computeOpenAIResponsesRequestPropsHash`.
pub fn request_props_hash(hasher: &OpenAIResponsesHasher, payload: &Json) -> Result<String, ContentHashError> {
    let entries = payload.as_object().into_iter().flatten();
    let props = entries.filter(|(key, _)| !IGNORED_REQUEST_PROPS.contains(&key.as_str()));
    let props = Json::object(props.map(|(key, value)| (key.as_str(), value.clone())));
    let mut stream = hasher.stream();
    write_value(&Json::from(REQUEST_PROPS_HASH_DOMAIN), &mut stream)?;
    write_value(&props, &mut stream)?;
    hasher.finalize(&stream.checkpoint())
}

pub type PrefixState = CanonicalHistory<PolyHashDigest>;

/// `computeUpstreamResponsesPrefixSeed`: an empty conversation with the model
/// at `scope_key`, the endpoint and account that hold its responses.
pub fn prefix_seed(
    hasher: &OpenAIResponsesHasher,
    scope_key: &str,
    model_id: &str,
) -> Result<PrefixState, ContentHashError> {
    let scope = [PREFIX_HASH_DOMAIN, scope_key, model_id].map(Json::from);
    let mut stream = hasher.stream();
    write_value(&Json::array(scope.to_vec()), &mut stream)?;
    Ok(PrefixState::new(stream.checkpoint()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixCandidate {
    pub split_index: usize,
    pub prefix_hash: String,
}

/// `UpstreamResponsesPrefixScan`.
#[derive(Debug, Clone)]
pub struct PrefixScan {
    pub seed: PrefixState,
    /// Longest first.
    pub candidates: Vec<PrefixCandidate>,
    pub hashed_through: usize,
    /// The conversation up to there.
    pub state: PrefixState,
}

/// `findOpenAIResponsesBoundaryIndices`: where the model's part of a turn ends.
fn boundary_indices(input: &[Json]) -> Vec<usize> {
    let mut boundaries = Vec::new();
    let mut has_output = false;
    for (index, item) in input.iter().enumerate() {
        if is_output_boundary_item(item) {
            has_output |= !is_reasoning(item);
        } else {
            if index > 0 && has_output {
                boundaries.push(index);
            }
            has_output = false;
        }
    }
    boundaries.split_off(boundaries.len().saturating_sub(MAX_LOOKUP_CANDIDATES))
}

fn is_reasoning(item: &Json) -> bool {
    kind_of(item) == Some("reasoning")
}

fn kind_of(item: &Json) -> Option<&str> {
    item.get("type").and_then(Json::as_str)
}

/// `scanOpenAIResponsesPrefixCandidates`. What follows the last candidate is
/// left for when the turn succeeds.
pub fn scan_prefixes(
    hasher: &OpenAIResponsesHasher,
    seed: PrefixState,
    input: &[Json],
) -> Result<PrefixScan, ContentHashError> {
    let boundaries = boundary_indices(input);
    let Some(&hashed_through) = boundaries.last() else {
        return Ok(PrefixScan {
            state: seed.clone(),
            seed,
            candidates: Vec::new(),
            hashed_through: 0,
        });
    };
    let mut candidates = Vec::with_capacity(boundaries.len());
    let mut cursor = CanonicalHistoryCursor::new(hasher, &seed)?;
    let mut fed = 0;
    for split_index in boundaries {
        for item in &input[fed..split_index] {
            cursor.feed(item)?;
        }
        fed = split_index;
        // The item after it is not the model's, so no message goes on there.
        candidates.push(PrefixCandidate {
            split_index,
            prefix_hash: cursor.flush_and_finalize()?,
        });
    }
    candidates.reverse();
    let state = cursor.state();
    drop(cursor);
    Ok(PrefixScan {
        seed,
        candidates,
        hashed_through,
        state,
    })
}

/// `computeUpstreamResponsesExpiresAt`: a little early, for skewed clocks and
/// requests on their way.
pub fn expires_at(now_ms: i64, retention_seconds: i64) -> i64 {
    let ttl = retention_seconds.saturating_mul(1000);
    now_ms.saturating_add(ttl - (ttl / 10).min(60_000))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationRefusal {
    NotFound,
    /// The upstream does not continue conversations at all.
    Unsupported,
}

/// Where `phrase` stands in `text` as whole words, as with `\b` around it.
fn find_words(text: &str, phrase: &str) -> Option<usize> {
    let is_word = |byte: Option<&u8>| byte.is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_');
    let bytes = text.as_bytes();
    let mut places = text.match_indices(phrase).map(|(start, _)| start);
    places.find(|start| {
        let before = start.checked_sub(1).and_then(|index| bytes.get(index));
        !is_word(before) && !is_word(bytes.get(start + phrase.len()))
    })
}

fn has_any(text: &str, phrases: &[&str]) -> bool {
    phrases.iter().any(|phrase| find_words(text, phrase).is_some())
}

/// `classifyOpenAIResponsesPreviousResponseMismatch`: whether the error is
/// about the `previous_response_id` that was sent.
pub fn continuation_refusal(error: &OperationError) -> Option<ContinuationRefusal> {
    use ContinuationRefusal::{NotFound, Unsupported};
    let OperationError::Protocol { head, error } = error else {
        return None;
    };
    if !matches!(head.status, 400 | 404) {
        return None;
    }
    let error = inner_error(error);
    let text = |key: &str| error.get(key).and_then(Json::as_str);
    let message = text("message").unwrap_or_default().to_ascii_lowercase();
    let is_about_id = text("param") == Some("previous_response_id");
    let is_about_response = is_about_id || has_any(&message, &["previous_response_id", "previous response"]);
    if is_about_response
        && (text("code") == Some("unsupported_parameter") || has_any(&message, &["unsupported", "not supported"]))
    {
        return Some(Unsupported);
    }
    let is_gone = || {
        let words = [
            "not found",
            "does not exist",
            "invalid",
            "expired",
            "unknown",
            "cannot be used",
            "cannot be resolved",
        ];
        has_any(&message, &words)
    };
    let names_one = || {
        let mut lines = message.split(['\n', '\r', '\u{2028}', '\u{2029}']);
        let is_missing = lines.any(|line| {
            find_words(line, "response").is_some_and(|start| has_any(&line[start + "response".len()..], &["not found"]))
        });
        is_missing && (message.contains("previous") || starts_word(&message, "resp_"))
    };
    let is_refused = text("code") == Some("previous_response_not_found")
        || is_about_id
        || is_about_response && is_gone()
        || names_one();
    is_refused.then_some(NotFound)
}

fn starts_word(text: &str, start: &str) -> bool {
    text.match_indices(start).any(|(index, _)| {
        let before = index.checked_sub(1).map(|index| text.as_bytes()[index]);
        !before.is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

fn inner_error(error: &Json) -> &Json {
    match error.get("error") {
        Some(inner) if is_openai_error_body(error) => inner,
        _ => error,
    }
}

/// `OpenAIResponsesWebSocketLocalRecord`: the last turn on a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalRecord {
    pub upstream_model_id: String,
    pub request_props_hash: String,
    pub prefix_hash: String,
    pub prefix_length: usize,
    pub response_id: String,
    /// Whether it is in the repository too.
    pub is_durable: bool,
}

/// Sends a payload over HTTP.
pub type SendHttp<'c> = dyn Fn(Json) -> BoxFuture<'c, Exchange<OperationOk<EventStream>>> + Send + Sync + 'c;

/// Sends a payload over the connection of a key.
pub type SendWebSocket<'c> =
    dyn Fn(Json, String) -> BoxFuture<'c, Exchange<OperationOk<EventStream>>> + Send + Sync + 'c;

/// A Responses generation, whose `payload` is canonical.
pub struct SessionCall<'c> {
    pub services: &'c UpstreamServices,
    pub upstream: &'c UpstreamSnapshot,
    pub model: &'c UpstreamModel,
    pub payload: &'c Json,
    /// How long the upstream keeps responses; 0 if it does not.
    pub retention_seconds: i64,
    /// The endpoint and account that hold the responses.
    pub scope_key: String,
    pub allows_web_socket: bool,
    pub send_http: &'c SendHttp<'c>,
    pub send_web_socket: &'c SendWebSocket<'c>,
}

/// A response the upstream holds and how much of the input it covers.
#[derive(Debug, Clone)]
struct Continuation {
    split_index: usize,
    prefix_hash: String,
    response_id: String,
    is_durable: bool,
}

struct Attempt {
    exchange: Exchange<OperationOk<EventStream>>,
    /// Whether it went over the WebSocket.
    is_socket: bool,
    /// The conversation it continued.
    parent: Option<String>,
}

enum SocketAttempt {
    Done(Attempt),
    /// The connection is gone, but another may do.
    NewSocket,
    Http,
}

/// `WsAttemptFailureClass`.
enum SocketFailure {
    Final,
    Refused(ContinuationRefusal, Continuation),
    DeadConnection(&'static str),
    RefusedUpgrade,
    TooLarge,
    Broken(&'static str),
}

/// `classifyWsAttemptError`.
fn classify_socket_failure(error: &OperationError, continuation: Option<&Continuation>) -> SocketFailure {
    let (head, code) = match error {
        OperationError::Internal(_) => return SocketFailure::Final,
        OperationError::Transport { error, .. } => {
            return if matches!(error.downcast_ref(), Some(HttpError::UpgradeRejected { .. })) {
                SocketFailure::RefusedUpgrade
            } else if error.is::<WebSocketStaleConnectionError>() {
                SocketFailure::DeadConnection("stale_connection")
            } else if error.is::<WebSocketMessageTooLargeError>() {
                SocketFailure::TooLarge
            } else {
                SocketFailure::Broken("ws_transport_fallback")
            };
        }
        OperationError::Protocol { head, error } => (head, inner_error(error).get("code").and_then(Json::as_str)),
        OperationError::Raw { head, .. } => (head, None),
    };
    match (code, head.status) {
        (Some("websocket_connection_limit_reached"), _) => SocketFailure::DeadConnection("connection_limit"),
        (Some("websocket_message_too_large"), _) => SocketFailure::TooLarge,
        (_, 429) => SocketFailure::Final,
        (_, status) => match (continuation, continuation_refusal(error)) {
            (Some(continuation), Some(refusal)) => SocketFailure::Refused(refusal, continuation.clone()),
            _ if status >= 500 => SocketFailure::Broken("server_5xx"),
            _ => SocketFailure::Final,
        },
    }
}

fn is_http_server_error(error: &OperationError) -> bool {
    matches!(error, OperationError::Protocol { head, .. } | OperationError::Raw { head, .. } if head.status >= 500)
}

fn now_ms() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(now.as_millis()).unwrap_or(i64::MAX)
}

/// `createManageOpenAIResponsesSessionBranch`.
pub async fn manage_responses_session(call: SessionCall<'_>) -> Exchange<OperationOk<EventStream>> {
    let socket = call.services.web_sockets.as_ref();
    let is_true = |key: &str| call.payload.get(key) == Some(&Json::Bool(true));
    let socket = socket.filter(|_| call.allows_web_socket && !is_true("background"));
    let has_store = call.services.responses_session.is_some() && call.retention_seconds > 0;
    if socket.is_none() && !has_store {
        return (call.send_http)(call.payload.clone()).await;
    }
    let external = ["previous_response_id", "conversation", "prompt"];
    let has_external_state = external
        .iter()
        .any(|key| call.payload.get(key).is_some_and(|value| !value.is_null()));
    let input = call.payload.get("input").and_then(Json::as_array).unwrap_or_default();
    let connection_key = serde_json::json!([call.upstream.id, call.upstream.version, call.scope_key]);
    let session = Session {
        socket,
        store: call.services.responses_session.as_ref(),
        input,
        connection_key: connection_key.to_string(),
        can_read: !has_external_state && !input.is_empty(),
        scan: None,
        props_hash: None,
        stored: None,
        refused: HashSet::new(),
        writes: !has_external_state
            && !is_true("background")
            && call.payload.get("truncation").and_then(Json::as_str) != Some("auto"),
        call,
    };
    session
        .run()
        .await
        .unwrap_or_else(|error| Exchange::undialed(OperationError::Internal(error)))
}

struct Session<'c> {
    call: SessionCall<'c>,
    /// If the turn may go over one.
    socket: Option<&'c Arc<WebSocketSlot>>,
    store: Option<&'c Arc<dyn ResponsesSessionStore>>,
    input: &'c [Json],
    connection_key: String,
    /// Whether the input is the whole conversation.
    can_read: bool,
    scan: Option<PrefixScan>,
    props_hash: Option<String>,
    /// The stored continuation, once it was looked for.
    stored: Option<Option<Continuation>>,
    /// Response ids the upstream does not know.
    refused: HashSet<String>,
    writes: bool,
}

impl Session<'_> {
    async fn run(mut self) -> Result<Exchange<OperationOk<EventStream>>> {
        let attempt = match self.socket {
            Some(socket) if !socket.is_cooling_down(&self.connection_key) => {
                let continuation = self.first_continuation(socket).await?;
                let mut attempt = self.try_socket(socket, continuation, true).await?;
                if matches!(attempt, SocketAttempt::NewSocket) {
                    let stored = self.usable_stored().await?;
                    attempt = self.try_socket(socket, stored, false).await?;
                }
                match attempt {
                    SocketAttempt::Done(attempt) => attempt,
                    SocketAttempt::NewSocket | SocketAttempt::Http => self.try_http(true).await?,
                }
            }
            socket => self.try_http(socket.is_some()).await?,
        };
        self.remember(attempt)
    }

    fn scan(&mut self, hasher: &OpenAIResponsesHasher) -> Result<&PrefixScan> {
        if self.scan.is_none() {
            let seed = prefix_seed(hasher, &self.call.scope_key, &self.call.model.upstream_model_id)?;
            self.scan = Some(scan_prefixes(hasher, seed, self.input)?);
        }
        Ok(self.scan.as_ref().expect("the scan was just made"))
    }

    fn props_hash(&mut self, hasher: &OpenAIResponsesHasher) -> Result<String> {
        if self.props_hash.is_none() {
            self.props_hash = Some(request_props_hash(hasher, self.call.payload)?);
        }
        Ok(self.props_hash.clone().expect("the hash was just made"))
    }

    /// `resolveL2Continuation`.
    async fn stored(&mut self) -> Result<Option<Continuation>> {
        if self.stored.is_none() {
            self.stored = Some(self.look_up_stored().await?);
        }
        Ok(self.stored.clone().flatten())
    }

    async fn look_up_stored(&mut self) -> Result<Option<Continuation>> {
        let Some(store) = self.store.filter(|_| self.can_read && self.call.retention_seconds > 0) else {
            return Ok(None);
        };
        let candidates = self.scan(store.hasher())?.candidates.clone();
        if candidates.is_empty() {
            return Ok(None);
        }
        let hashes = candidates.iter().map(|candidate| candidate.prefix_hash.clone());
        let found = store
            .lookup_longest_prefix(&self.call.upstream.id, hashes.collect(), now_ms())
            .await?;
        let Some(found) = found else { return Ok(None) };
        let candidate = candidates
            .into_iter()
            .find(|candidate| candidate.prefix_hash == found.prefix_hash);
        let Some(candidate) = candidate else {
            anyhow::bail!(
                "Upstream responses session store returned unmatched prefixHash \"{}\"",
                found.prefix_hash
            );
        };
        Ok(Some(Continuation {
            split_index: candidate.split_index,
            prefix_hash: candidate.prefix_hash,
            response_id: found.response_id,
            is_durable: true,
        }))
    }

    async fn usable_stored(&mut self) -> Result<Option<Continuation>> {
        let stored = self.stored().await?;
        Ok(stored.filter(|stored| !self.refused.contains(&stored.response_id)))
    }

    /// `resolveL1Continuation`.
    fn local(&mut self, socket: &WebSocketSlot) -> Result<Option<Continuation>> {
        let Some(store) = self.store.filter(|_| self.can_read) else {
            return Ok(None);
        };
        let hasher = store.hasher();
        let Some(record) = socket.state(&self.connection_key) else {
            return Ok(None);
        };
        if record.upstream_model_id != self.call.model.upstream_model_id
            || record.request_props_hash != self.props_hash(hasher)?
        {
            return Ok(None);
        }
        let input = self.input;
        let scan = self.scan(hasher)?;
        let known = scan
            .candidates
            .iter()
            .find(|candidate| candidate.prefix_hash == record.prefix_hash);
        let split_index = match known {
            Some(candidate) => candidate.split_index,
            // An interrupted turn may have ended without output, which the
            // scan takes for no turn at all.
            None if (1..input.len()).contains(&record.prefix_length) => {
                let (from, start) = match record.prefix_length >= scan.hashed_through {
                    true => (&scan.state, scan.hashed_through),
                    false => (&scan.seed, 0),
                };
                let prefix = from.advance(hasher, &input[start..record.prefix_length])?;
                if prefix.finalize(hasher)? != record.prefix_hash {
                    return Ok(None);
                }
                record.prefix_length
            }
            None => return Ok(None),
        };
        Ok(Some(Continuation {
            split_index,
            prefix_hash: record.prefix_hash,
            response_id: record.response_id,
            is_durable: record.is_durable,
        }))
    }

    /// `resolveInitialWsContinuation`.
    async fn first_continuation(&mut self, socket: &WebSocketSlot) -> Result<Option<Continuation>> {
        let Some(local) = self.local(socket)? else {
            return self.stored().await;
        };
        let longest = self.scan.as_ref().and_then(|scan| scan.candidates.first());
        let is_longest = longest.is_none_or(|longest| local.split_index >= longest.split_index);
        if self.call.retention_seconds <= 0 || is_longest {
            return Ok(Some(local));
        }
        // Turns over HTTP may have led further.
        let stored = self.stored().await?;
        Ok(Some(
            stored
                .filter(|stored| stored.split_index > local.split_index)
                .unwrap_or(local),
        ))
    }

    /// The payload with only what the continuation does not cover.
    fn payload(&self, continuation: Option<&Continuation>) -> Json {
        let mut payload = self.call.payload.clone();
        if let (Some(continuation), Some(entries)) = (continuation, payload.as_object_mut()) {
            entries.set("previous_response_id", continuation.response_id.as_str());
            let rest = self.input[continuation.split_index..].to_vec();
            entries.set("input", Json::array(rest));
        }
        payload
    }

    /// `invalidateContinuation`.
    async fn forget(&mut self, continuation: &Continuation, refusal: ContinuationRefusal) -> Result<()> {
        self.refused.insert(continuation.response_id.clone());
        if let Some(socket) = &self.call.services.web_sockets {
            socket.clear_state(&self.connection_key);
        }
        if refusal == ContinuationRefusal::Unsupported {
            self.writes = false;
        }
        if continuation.is_durable {
            let Some(store) = self.store else {
                anyhow::bail!("Durable continuation requires UpstreamServices.responsesSession");
            };
            store
                .delete_ancestors(&self.call.upstream.id, &continuation.prefix_hash)
                .await?;
        }
        Ok(())
    }

    /// `runHttpFallbackLadder`.
    async fn try_http(&mut self, retries_server_errors: bool) -> Result<Attempt> {
        if let Some(stored) = self.usable_stored().await? {
            let exchange = (self.call.send_http)(self.payload(Some(&stored))).await;
            let error = match &exchange.outcome {
                Ok(_) => {
                    return Ok(Attempt {
                        exchange,
                        is_socket: false,
                        parent: Some(stored.prefix_hash),
                    });
                }
                Err(error) => error,
            };
            if let Some(refusal) = continuation_refusal(error) {
                self.forget(&stored, refusal).await?;
            } else if !(retries_server_errors && is_http_server_error(error)) {
                return Ok(Attempt::over_http(exchange));
            }
        }
        let exchange = (self.call.send_http)(self.call.payload.clone()).await;
        Ok(Attempt::over_http(exchange))
    }

    /// `runWsAttempt`. The first attempt may be followed by one on a new
    /// connection.
    async fn try_socket(
        &mut self,
        socket: &WebSocketSlot,
        mut continuation: Option<Continuation>,
        is_first: bool,
    ) -> Result<SocketAttempt> {
        loop {
            let payload = self.payload(continuation.as_ref());
            let exchange = (self.call.send_web_socket)(payload, self.connection_key.clone()).await;
            let failure = match &exchange.outcome {
                Ok(_) => {
                    return Ok(SocketAttempt::Done(Attempt {
                        exchange,
                        is_socket: true,
                        parent: continuation.map(|continuation| continuation.prefix_hash),
                    }));
                }
                Err(error) => classify_socket_failure(error, continuation.as_ref()),
            };
            let key = &self.connection_key;
            return Ok(match failure {
                SocketFailure::Final => {
                    if is_first && continuation.is_some() {
                        socket.clear_state(key);
                    }
                    SocketAttempt::Done(Attempt::over_http(exchange))
                }
                SocketFailure::Refused(refusal, refused) => {
                    self.forget(&refused, refusal).await?;
                    continuation = None;
                    continue;
                }
                SocketFailure::DeadConnection(reason) => {
                    socket.discard(key, reason);
                    match is_first {
                        true => SocketAttempt::NewSocket,
                        false => SocketAttempt::Http,
                    }
                }
                SocketFailure::RefusedUpgrade => {
                    socket.discard(key, "handshake_rejected");
                    socket.cool_down(key, REFUSED_UPGRADE_COOLDOWN);
                    SocketAttempt::Http
                }
                SocketFailure::TooLarge => SocketAttempt::Http,
                SocketFailure::Broken(reason) => {
                    socket.discard(key, reason);
                    SocketAttempt::Http
                }
            });
        }
    }

    /// Has the response of a successful turn remembered once it is complete.
    fn remember(mut self, attempt: Attempt) -> Result<Exchange<OperationOk<EventStream>>> {
        let Attempt {
            exchange,
            is_socket,
            parent,
        } = attempt;
        let Exchange {
            outcome,
            dial_started_at,
        } = exchange;
        let (response, store) = match (outcome, self.store.filter(|_| self.writes)) {
            (Ok(response), Some(store)) => (response, store.clone()),
            (outcome, _) => {
                return Ok(Exchange {
                    outcome,
                    dial_started_at,
                });
            }
        };
        let socket = self.socket.filter(|_| is_socket);
        let socket = socket.and_then(|socket| Some((socket.clone(), socket.generation(&self.connection_key)?)));
        let is_stored = self.call.retention_seconds > 0 && self.call.payload.get("store") != Some(&Json::Bool(false));
        if socket.is_none() && !is_stored {
            return Ok(Exchange {
                outcome: Ok(response),
                dial_started_at,
            });
        }

        let hasher = store.hasher();
        let (seed, after_input) = match &self.scan {
            Some(scan) => (
                scan.seed.clone(),
                scan.state.advance(hasher, &self.input[scan.hashed_through..])?,
            ),
            None => {
                let seed = prefix_seed(hasher, &self.call.scope_key, &self.call.model.upstream_model_id)?;
                let after_input = seed.advance(hasher, self.input)?;
                (seed, after_input)
            }
        };
        let local = match socket {
            Some((socket, generation)) => Some(LocalTarget {
                socket,
                generation,
                connection_key: self.connection_key.clone(),
                upstream_model_id: self.call.model.upstream_model_id.clone(),
                request_props_hash: self.props_hash(hasher)?,
            }),
            None => None,
        };
        let memory = Memory {
            store,
            seed,
            after_input,
            input_length: self.input.len(),
            parent,
            has_compaction_trigger: self
                .input
                .iter()
                .any(|item| kind_of(item) == Some("compaction_trigger")),
            local,
            stored: is_stored.then(|| (self.call.upstream.id.clone(), self.call.retention_seconds)),
        };
        Ok(Exchange {
            outcome: Ok(OperationOk {
                head: response.head,
                body: memory.watch(response.body),
            }),
            dial_started_at,
        })
    }
}

impl Attempt {
    /// An attempt that is nothing to continue from on the connection.
    fn over_http(exchange: Exchange<OperationOk<EventStream>>) -> Self {
        Self {
            exchange,
            is_socket: false,
            parent: None,
        }
    }
}

struct LocalTarget {
    socket: Arc<WebSocketSlot>,
    generation: u64,
    connection_key: String,
    upstream_model_id: String,
    request_props_hash: String,
}

/// `CompletedPrefixChain`.
struct Chain {
    prefix_hash: String,
    prefix_length: usize,
    parent: Option<String>,
    response_id: String,
}

/// What a turn leaves for the next one. It holds hashes, and nothing of the
/// request itself.
struct Memory {
    store: Arc<dyn ResponsesSessionStore>,
    seed: PrefixState,
    after_input: PrefixState,
    input_length: usize,
    parent: Option<String>,
    has_compaction_trigger: bool,
    local: Option<LocalTarget>,
    /// The upstream's id and how long it keeps the response.
    stored: Option<(String, i64)>,
}

/// `outputItemsToReplayableInputItems`: nothing if a client cannot send all of
/// it back.
fn replayable_output(response: &Json) -> Option<Vec<Json>> {
    let output = response.get("output")?.as_array()?;
    output.iter().map(to_input_item).collect()
}

fn id_of(response: &Json) -> Option<String> {
    let id = response.get("id")?.as_str()?;
    (!id.is_empty()).then(|| id.to_owned())
}

/// `isRetainedCompactionPrefixItem`: what a compacted history keeps ahead of
/// its compaction.
fn is_retained(item: &Json) -> bool {
    let role = item.get("role").and_then(Json::as_str);
    is_reasoning(item) || kind_of(item) == Some("message") && role == Some("user") || is_compaction_item(item)
}

impl Memory {
    fn hash(&self, from: &PrefixState, items: &[Json]) -> Result<String> {
        let hasher = self.store.hasher();
        Ok(from.advance(hasher, items)?.finalize(hasher)?)
    }

    /// `buildCompletedPrefixChain`. What the response says of its truncation
    /// counts for nothing: LM Studio says `auto` whatever was asked.
    fn completed(&self, response: &Json) -> Result<Option<Chain>> {
        let (Some(response_id), Some(output)) = (id_of(response), replayable_output(response)) else {
            return Ok(None);
        };
        if !output.last().is_some_and(is_output_boundary_item) || output.iter().all(is_reasoning) {
            return Ok(None);
        }
        if let Some(compaction) = output.iter().rposition(is_compaction_item) {
            // The next turn starts from the compacted history.
            if !output[..compaction].iter().all(is_retained) {
                return Ok(None);
            }
            return Ok(Some(Chain {
                prefix_hash: self.hash(&self.seed, &output)?,
                prefix_length: output.len(),
                parent: None,
                response_id,
            }));
        }
        // Clients do not send the trigger back.
        if self.has_compaction_trigger {
            return Ok(None);
        }
        Ok(Some(Chain {
            prefix_hash: self.hash(&self.after_input, &output)?,
            prefix_length: self.input_length + output.len(),
            parent: self.parent.clone(),
            response_id,
        }))
    }

    /// `buildInterruptedLocalPrefixChain`: an interrupted turn goes on from
    /// what it finished, if only on the same connection.
    fn interrupted(&self, response: &Json) -> Result<Option<Chain>> {
        let (Some(response_id), Some(output)) = (id_of(response), replayable_output(response)) else {
            return Ok(None);
        };
        if self.has_compaction_trigger || output.iter().any(is_compaction_item) {
            return Ok(None);
        }
        Ok(Some(Chain {
            prefix_hash: self.hash(&self.after_input, &output)?,
            prefix_length: self.input_length + output.len(),
            parent: None,
            response_id,
        }))
    }

    /// Replaces what the connection remembers, or clears it.
    fn note_local(&self, chain: Option<&Chain>, is_durable: bool) {
        let Some(local) = &self.local else { return };
        let Some(chain) = chain else {
            local.socket.clear_state(&local.connection_key);
            return;
        };
        let record = LocalRecord {
            upstream_model_id: local.upstream_model_id.clone(),
            request_props_hash: local.request_props_hash.clone(),
            prefix_hash: chain.prefix_hash.clone(),
            prefix_length: chain.prefix_length,
            response_id: chain.response_id.clone(),
            is_durable,
        };
        local.socket.set_state(local.generation, record);
    }

    /// Notes the event that ends the turn. `false` for any other.
    async fn note(&self, event: &Json) -> Result<bool> {
        let nothing = Json::Object(JsonObject::default().into());
        let response = event.get("response").unwrap_or(&nothing);
        match kind_of(event) {
            Some("response.completed") => {
                let chain = self.completed(response)?;
                let is_kept = response.get("store") != Some(&Json::Bool(false));
                let stored = self.stored.as_ref().filter(|_| is_kept);
                self.note_local(chain.as_ref(), stored.is_some());
                if let (Some(chain), Some((upstream_id, retention_seconds))) = (chain, stored) {
                    let record = SessionRecord {
                        upstream_id: upstream_id.clone(),
                        prefix_hash: chain.prefix_hash,
                        response_id: chain.response_id,
                        parent_prefix_hash: chain.parent,
                        expires_at: expires_at(now_ms(), *retention_seconds),
                    };
                    self.store.upsert(record).await?;
                }
            }
            Some("response.incomplete") => {
                if self.local.is_some() {
                    let details = response.get("incomplete_details");
                    let reason = details.and_then(|details| details.get("reason"));
                    let chain = match reason.and_then(Json::as_str) {
                        Some("interrupted") => self.interrupted(response)?,
                        _ => None,
                    };
                    self.note_local(chain.as_ref(), false);
                }
            }
            Some("response.failed" | "error") => self.note_local(None, false),
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// `wrapUpstreamSessionStream`.
    fn watch(self, mut events: EventStream) -> EventStream {
        Box::pin(stream! {
            let mut is_over = false;
            while let Some(item) = events.next().await {
                if let Ok(event) = &item
                    && !is_over
                {
                    match self.note(event).await {
                        Ok(over) => is_over = over,
                        Err(error) => {
                            yield Err(StreamFailure::Internal(error));
                            return;
                        }
                    }
                }
                let has_failed = item.is_err();
                yield item;
                if has_failed {
                    return;
                }
            }
        })
    }
}
