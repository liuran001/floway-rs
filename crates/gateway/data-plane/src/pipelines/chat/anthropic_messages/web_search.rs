//! Anthropic's web search for upstreams that have none: the model calls a
//! function, Floway searches, and the client sees what Anthropic would answer.
//! Port of `anthropic-messages/lib/web-search-shim.ts` and of the
//! `shim-web-search` stage.
//!
//! The model of the next turn reads results that the client carries back, so
//! they are in the texts that Anthropic encrypts.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_web_search::{
    BackendError, ConfiguredBackend, SearchRequest, SearchResult, UserLocation, WebSearchBackend,
};
use floway_json::{Json, JsonObject, ObjectExt, json, string};
use floway_upstream_runtime::ops::EventStream;
use floway_upstream_runtime::{OperationError, StreamFailure};
use floway_upstream_shared::options::Support;
use futures_util::StreamExt;
use indexmap::IndexMap;

use super::errors::internal_error;
use super::kind;
use crate::pipelines::chat::Protocol;
use crate::pipelines::chat::opaque_json::{decode, encode};
use crate::pipelines::common::Services;
use crate::pipelines::common::errors::protocol_error;
use crate::shared::usage::number;

const MAX_QUERY_LENGTH: usize = 1000;
const TOOL_NAME: &str = "web_search";

/// The tool as Anthropic shows it to its models, which has to have this name.
fn upstream_tool() -> Json {
    json!({
        "name": TOOL_NAME,
        "description": "The web_search tool searches the internet and returns up-to-date information from web sources.",
        "input_schema": json!({
            "type": "object",
            "properties": json!({ "query": json!({ "type": "string", "description": "Search query" }) }),
            "required": vec![Json::from("query")],
        }),
    })
}

/// `EMPTY_MESSAGES_USAGE_DELTA`. vLLM takes the usage of a stream's event for
/// optional.
///
/// - <https://github.com/vllm-project/vllm/blob/v0.29.1rc0/vllm/entrypoints/anthropic/protocol.py#L213-L231>
/// - <https://github.com/vllm-project/vllm/blob/v0.29.1rc0/vllm/entrypoints/anthropic/serving.py#L55-L91>
fn empty_usage() -> Json {
    json!({
        "input_tokens": Json::Null,
        "output_tokens": 0_u64,
        "cache_creation_input_tokens": Json::Null,
        "cache_read_input_tokens": Json::Null,
        "output_tokens_details": Json::Null,
        "server_tool_use": Json::Null,
    })
}

/// `shouldRunWebSearchShim`.
pub fn runs_for(target: Protocol, candidate: &GatewayModelCandidate) -> bool {
    target != Protocol::AnthropicMessages || candidate.model.options.anthropic_messages_web_search == Support::Shim
}

fn text<'j>(value: &'j Json, name: &str) -> Option<&'j str> {
    value.get(name).and_then(Json::as_str)
}

fn items(value: Option<&Json>) -> &[Json] {
    value.and_then(Json::as_array).unwrap_or_default()
}

fn has_exact_keys(value: &Json, names: &[&str]) -> bool {
    let value = value.as_object();
    value.is_some_and(|value| value.len() == names.len() && names.iter().all(|name| value.contains_key(*name)))
}

/// `decodeWebSearchResultPayload`: the texts of a result, if they are Floway's.
fn result_content(result: &Json) -> Option<Json> {
    let decoded = decode(text(result, "encrypted_content")?).filter(|it| has_exact_keys(it, &["content"]))?;
    let content = decoded.get("content")?;
    let is_text = |block: &Json| kind(block) == "text" && text(block, "text").is_some();
    content.as_array()?.iter().all(is_text).then(|| content.clone())
}

const CITED: [&str; 3] = ["search_result_index", "start_block_index", "end_block_index"];

/// `decodeWebSearchCitationPayload`: the places of a citation, if they are
/// Floway's.
fn cited_places(citation: &Json) -> Option<Json> {
    let decoded = decode(text(citation, "encrypted_index")?).filter(|it| has_exact_keys(it, &CITED))?;
    let places = CITED.map(|name| {
        let place = number(decoded.get(name))?;
        (place >= 0.0 && place.fract() == 0.0).then_some(place)
    });
    let [Some(_), Some(start), Some(end)] = places else {
        return None;
    };
    (end >= start).then_some(decoded)
}

fn is_native(tool: &Json) -> bool {
    matches!(kind(tool), "web_search_20250305" | "web_search_20260209")
}

fn upstream_id(id: &str) -> String {
    id.strip_prefix("srvtoolu_")
        .map_or_else(|| id.to_owned(), |rest| format!("toolu_{rest}"))
}

fn native_id(id: &str) -> String {
    id.strip_prefix("toolu_")
        .map_or_else(|| id.to_owned(), |rest| format!("srvtoolu_{rest}"))
}

/// The tool result that a client's native one was made of, and how many
/// search results are in it.
type Replayed = (Json, usize);

/// `decodeOwnedReplayToolResult`.
fn replayed(block: &Json) -> Option<Replayed> {
    let results = block.get("content")?.as_array()?;
    let content = results.iter().map(|result| {
        Some(json!({
            "type": "search_result",
            "source"?: result.get("url"),
            "title"?: result.get("title"),
            "content": result_content(result)?,
            "citations": json!({ "enabled": true }),
        }))
    });
    let content = content.collect::<Option<Vec<_>>>()?;
    let tool_result = json!({
        "type": "tool_result",
        "tool_use_id": upstream_id(text(block, "tool_use_id")?),
        "content": content,
    });
    Some((tool_result, results.len()))
}

fn is_search(block: &Json) -> bool {
    kind(block) == "server_tool_use" && text(block, "name") == Some(TOOL_NAME)
}

/// `collectOwnedReplayResultsByServerToolUseId`.
fn replayed_by_id(content: &[Json]) -> IndexMap<&str, Replayed> {
    let asked: HashSet<_> = content
        .iter()
        .filter(|block| is_search(block))
        .filter_map(|block| text(block, "id"))
        .collect();
    let results = content.iter().filter(|block| kind(block) == "web_search_tool_result");
    let results = results.filter_map(|block| {
        let id = text(block, "tool_use_id").filter(|id| asked.contains(id))?;
        Some((id, replayed(block)?))
    });
    results.collect()
}

fn is_cited_result(citation: &Json) -> bool {
    kind(citation) == "web_search_result_location"
}

/// `messageHasOwnedReplayMarkers`.
fn is_replay(message: &Json) -> bool {
    let content = items(message.get("content"));
    let cites = |block: &Json| {
        let citations = items(block.get("citations")).iter().filter(|it| is_cited_result(it));
        kind(block) == "text" && citations.into_iter().any(|citation| cited_places(citation).is_some())
    };
    text(message, "role") == Some("assistant") && (!replayed_by_id(content).is_empty() || content.iter().any(cites))
}

/// `decodeOwnedReplayCitation`.
fn replayed_citation(citation: &Json) -> Json {
    let Some(places) = Some(citation).filter(|it| is_cited_result(it)).and_then(cited_places) else {
        return citation.clone();
    };
    let cited_text = citation.get("cited_text").filter(|cited| cited.is_truthy());
    json!({
        "cited_text": cited_text.cloned().unwrap_or_else(|| "".into()),
        "type": "search_result_location",
        "source"?: citation.get("url"),
        "title"?: citation.get("title"),
        "search_result_index"?: places.get("search_result_index"),
        "start_block_index"?: places.get("start_block_index"),
        "end_block_index"?: places.get("end_block_index"),
    })
}

/// `prepareAnthropicMessagesWebSearchReplay`: the conversation as the model has
/// seen it.
#[derive(Default)]
struct Replay {
    messages: Vec<Json>,
    pending: Vec<Replayed>,
    /// The calls since the user last said something.
    searches: usize,
    /// Whether each search result of the request is Floway's.
    is_owned: Vec<bool>,
}

impl Replay {
    /// Puts the pending tool results into a message, before `content`.
    fn flush(&mut self, content: &[Json]) {
        if self.pending.is_empty() {
            return;
        }
        let mut results = Vec::with_capacity(self.pending.len() + content.len());
        for (result, count) in self.pending.drain(..) {
            results.push(result);
            self.is_owned.extend(std::iter::repeat_n(true, count));
        }
        results.extend_from_slice(content);
        self.messages.push(json!({ "role": "user", "content": results }));
    }

    fn add_user(&mut self, message: &Json) {
        let content = items(message.get("content"));
        let is_result = |block: &&Json| kind(block) == "tool_result";
        let has_results = content.iter().any(|block| is_result(&block));
        // What the user says beside results starts a turn, too.
        // https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool
        if !has_results || !content.iter().all(|block| is_result(&block)) {
            self.searches = 0;
        }
        let results = content.iter().filter(is_result);
        let searched = results.flat_map(|block| items(block.get("content")));
        let foreign = searched.filter(|block| kind(block) == "search_result").count();
        if !self.pending.is_empty() && has_results {
            self.flush(content);
        } else {
            self.flush(&[]);
            self.messages.push(message.clone());
        }
        self.is_owned.extend(std::iter::repeat_n(false, foreign));
    }

    fn add_assistant(&mut self, content: &[Json]) {
        // Failed calls count, those of code that filters results do not.
        // https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool#max-uses
        let is_direct = |block: &&Json| {
            let caller = block.get("caller").and_then(|caller| caller.get("type"));
            let caller = caller.filter(|caller| !caller.is_null());
            is_search(block) && caller.is_none_or(|caller| caller.as_str() == Some("direct"))
        };
        self.searches += content.iter().filter(is_direct).count();
        let mut results = replayed_by_id(content);
        let rewritten = content.iter().filter_map(|block| {
            let is_owned = |name| text(block, name).is_some_and(|id| results.contains_key(id));
            match kind(block) {
                "server_tool_use" if is_owned("id") => Some(json!({
                    "type": "tool_use",
                    "id": upstream_id(text(block, "id").unwrap_or_default()),
                    "name"?: block.get("name"),
                    "input"?: block.get("input"),
                })),
                "web_search_tool_result" if is_owned("tool_use_id") => None,
                "text" if block.get("citations").is_some_and(Json::is_truthy) => Some(json!({
                    "type": "text",
                    "text"?: block.get("text"),
                    "citations": items(block.get("citations")).iter().map(replayed_citation).collect::<Vec<_>>(),
                })),
                _ => Some(block.clone()),
            }
        });
        let message = json!({ "role": "assistant", "content": rewritten.collect::<Vec<_>>() });
        self.messages.push(message);
        self.pending.extend(results.drain(..).map(|(_, result)| result));
    }

    fn of(messages: &[Json]) -> Self {
        let mut replay = Self::default();
        for message in messages {
            let role = text(message, "role");
            if role == Some("user") {
                replay.add_user(message);
                continue;
            }
            replay.flush(&[]);
            match message.get("content").and_then(Json::as_array) {
                Some(content) if role != Some("system") => replay.add_assistant(content),
                _ => replay.messages.push(message.clone()),
            }
        }
        replay.flush(&[]);
        replay
    }
}

/// `validateNativeWebSearchToolDefinitions`: the tool, and how often it may be
/// used.
fn native_tool(tools: &[Json]) -> Result<Option<(&Json, Option<f64>)>, String> {
    let mut native = tools.iter().enumerate().filter(|(_, tool)| is_native(tool));
    let Some((at, tool)) = native.next() else {
        return Ok(None);
    };
    if native.next().is_some() {
        return Err("Only one native web search tool definition is supported per request.".to_owned());
    }
    if tool.get("name").is_some_and(|name| name.as_str() != Some(TOOL_NAME)) {
        let version = kind(tool);
        return Err(format!("tools.{at}.{version}.name: Input should be '{TOOL_NAME}'"));
    }
    if tools
        .iter()
        .any(|tool| !is_native(tool) && text(tool, "name") == Some(TOOL_NAME))
    {
        return Err(format!(
            "Native web search tool name collides with another client tool: {TOOL_NAME}."
        ));
    }
    let Some(max_uses) = tool.get("max_uses").filter(|max_uses| !max_uses.is_null()) else {
        return Ok(Some((tool, None)));
    };
    match max_uses.as_safe_integer().filter(|max_uses| *max_uses >= 0.0) {
        Some(max_uses) => Ok(Some((tool, Some(max_uses)))),
        None => {
            let version = kind(tool);
            Err(format!(
                "tools.{at}.{version}.max_uses: Expected a non-negative safe integer."
            ))
        }
    }
}

/// `normalizeNonEmptyDomainList`.
fn domains(tool: &Json, name: &str) -> Option<Vec<String>> {
    let mut domains: Vec<String> = Vec::new();
    for domain in items(tool.get(name)).iter().filter_map(Json::as_str).map(string::trim) {
        if !domain.is_empty() && !domains.iter().any(|known| known == domain) {
            domains.push(domain.to_owned());
        }
    }
    (!domains.is_empty()).then_some(domains)
}

struct Searches {
    backend: Arc<WebSearchBackend>,
    /// How many the turn of the user still allows. Below zero if it had more.
    remaining_uses: Option<f64>,
    /// What each search shares; its query is still empty.
    request: SearchRequest,
}

/// `AnthropicMessagesWebSearchShimState`, except that it is inactive.
pub struct Shim {
    services: Services,
    is_owned: Vec<bool>,
    /// The client declares the tool, but does not let the model choose it.
    is_excluded: bool,
    /// Absent also if the request only carries former results.
    active: Option<Searches>,
}

/// `prepareAnthropicMessagesWebSearchShimRequest`: rewrites `payload` for the
/// upstream. The client's tool is `Err` if it is invalid, and there is nothing
/// to do without one or former results.
#[allow(clippy::type_complexity)]
fn prepare(payload: &mut JsonObject) -> Result<Option<(Option<(Json, Option<f64>)>, Replay)>, String> {
    let tools = items(payload.get("tools"));
    let tool = native_tool(tools)?.map(|(tool, max_uses)| (tool.clone(), max_uses));
    let messages = items(payload.get("messages"));
    if tool.is_none() && !messages.iter().any(is_replay) {
        return Ok(None);
    }
    let mut replay = Replay::of(messages);
    payload.set("messages", std::mem::take(&mut replay.messages));
    if tool.is_some()
        && let Some(tools) = payload.get_mut("tools").and_then(Json::as_array_mut)
    {
        for tool in tools.iter_mut().filter(|tool| is_native(tool)) {
            *tool = upstream_tool();
        }
    }
    Ok(Some((tool, replay)))
}

/// `buildWebSearchInvalidRequestError`.
fn invalid_request(message: &str) -> OperationError {
    let error = json!({ "type": "invalid_request_error", "message": message });
    protocol_error(400, json!({ "type": "error", "error": error }))
}

/// Rewrites a request whose tokens are only counted.
pub fn prepare_count(payload: &mut JsonObject) -> Result<(), OperationError> {
    prepare(payload)
        .map(|_| ())
        .map_err(|message| invalid_request(&message))
}

impl Shim {
    /// Rewrites `payload` for an upstream without web search, if it has to be.
    pub async fn prepare(services: &Services, payload: &mut JsonObject) -> Result<Option<Self>, OperationError> {
        let Some((tool, replay)) = prepare(payload).map_err(|message| invalid_request(&message))? else {
            return Ok(None);
        };
        let mut shim = Self {
            services: services.clone(),
            is_owned: replay.is_owned,
            is_excluded: false,
            active: None,
        };
        let Some((tool, max_uses)) = tool else {
            return Ok(Some(shim));
        };
        // https://platform.claude.com/docs/en/agents-and-tools/tool-use/define-tools#tool-choice-options
        shim.is_excluded = payload.get("tool_choice").is_some_and(|choice| match kind(choice) {
            "none" => true,
            "tool" => text(choice, "name") != Some(TOOL_NAME),
            _ => false,
        });
        if shim.is_excluded {
            return Ok(Some(shim));
        }
        let unavailable = |message: String| protocol_error(500, internal_error(&anyhow!(message)));
        let backend = services.web_search.backend().await.map_err(OperationError::Internal)?;
        let backend = match backend {
            ConfiguredBackend::Enabled(backend) => Arc::new(backend.clone()),
            ConfiguredBackend::Disabled => {
                let message = "Native Anthropic Messages web search requires an enabled search backend.";
                return Err(unavailable(message.to_owned()));
            }
            ConfiguredBackend::MissingCredential(name) => {
                return Err(unavailable(format!(
                    "Native Anthropic Messages web search is missing the configured {} credential.",
                    name.as_str()
                )));
            }
        };
        let location = tool.get("user_location");
        shim.active = Some(Searches {
            backend,
            remaining_uses: max_uses.map(|max_uses| max_uses - replay.searches as f64),
            request: SearchRequest {
                allowed_domains: domains(&tool, "allowed_domains"),
                blocked_domains: domains(&tool, "blocked_domains"),
                user_location: UserLocation {
                    country: location.and_then(|it| text(it, "country")).map(str::to_owned),
                    ..UserLocation::default()
                },
                ..SearchRequest::default()
            },
        });
        Ok(Some(shim))
    }

    /// `rewriteAnthropicMessagesWebSearchStreamToNative`.
    pub fn restore(self, mut events: EventStream) -> EventStream {
        let mut rewrite = Rewrite {
            shim: self,
            open: HashMap::new(),
            searching: None,
            deferred: Vec::new(),
            offset: 0,
            executed: 0,
            intercepted: 0,
            has_excluded: false,
            has_answer: false,
            has_client_tool: false,
            is_over: false,
        };
        Box::pin(async_stream::stream! {
            while let Some(event) = events.next().await {
                let mut queue = match event {
                    Ok(event) => VecDeque::from([event]),
                    Err(_) if rewrite.is_over => return,
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                };
                while !rewrite.is_over && let Some(event) = queue.pop_front() {
                    let mut out = Vec::new();
                    let search = rewrite.event(event, &mut out);
                    for event in out {
                        yield Ok(event);
                    }
                    let search = match search {
                        Ok(Some(search)) => search,
                        Ok(None) => continue,
                        Err(error) => {
                            yield Err(StreamFailure::Internal(error));
                            return;
                        }
                    };
                    let (call, query) = rewrite.call(&search);
                    for event in block_events(search.index, call) {
                        yield Ok(event);
                    }
                    let result = match rewrite.result(&search.id, query.as_deref()).await {
                        Ok(result) => result,
                        Err(error) => {
                            yield Err(StreamFailure::Internal(error));
                            return;
                        }
                    };
                    for event in block_events(search.index + 1, result) {
                        yield Ok(event);
                    }
                    for event in rewrite.resume().into_iter().rev() {
                        queue.push_front(event);
                    }
                }
            }
            if !rewrite.is_over && rewrite.searching.is_some() {
                let message = "intercepted web search ended before its content block closed.";
                yield Err(StreamFailure::Internal(anyhow!(message)));
            }
        })
    }
}

/// A call of the function, which the client does not see as such.
struct Search {
    /// The upstream's.
    id: String,
    /// The first of the two blocks that the client sees instead.
    index: u64,
    input: String,
}

enum Open {
    Text(u64),
    Other(u64),
    Search(Search),
    /// A call of the function that the model may not use.
    Excluded,
}

struct Rewrite {
    shim: Shim,
    open: HashMap<u64, Open>,
    /// The block of a search, which everything else waits for.
    searching: Option<u64>,
    deferred: Vec<Json>,
    offset: i64,
    /// The searches that reached the backend.
    executed: u64,
    /// All calls.
    intercepted: usize,
    has_excluded: bool,
    /// A block of any kind but thinking.
    has_answer: bool,
    has_client_tool: bool,
    /// After an error there is nothing more.
    is_over: bool,
}

/// A block that comes at once.
fn block_events(index: u64, block: Json) -> [Json; 2] {
    [
        json!({ "type": "content_block_start", "index": index, "content_block": block }),
        json!({ "type": "content_block_stop", "index": index }),
    ]
}

fn at(mut event: Json, index: u64) -> Json {
    if let Some(event) = event.as_object_mut() {
        event.set("index", index);
    }
    event
}

impl Rewrite {
    /// `rewriteResponseCitationToNative`.
    fn citation(&self, citation: &Json) -> Result<Json> {
        let place = citation.get("search_result_index").and_then(Json::as_index);
        let is_owned = place.and_then(|place| self.shim.is_owned.get(place as usize).copied());
        if kind(citation) != "search_result_location" || is_owned != Some(true) {
            return Ok(citation.clone());
        }
        let places = json!({
            "search_result_index"?: citation.get("search_result_index"),
            "start_block_index"?: citation.get("start_block_index"),
            "end_block_index"?: citation.get("end_block_index"),
        });
        let cited_text = citation.get("cited_text").filter(|cited| cited.is_truthy());
        Ok(json!({
            "cited_text": cited_text.cloned().unwrap_or_else(|| "".into()),
            "type": "web_search_result_location",
            "url"?: citation.get("source"),
            "title"?: citation.get("title"),
            "encrypted_index": encode(&places)?,
        }))
    }

    /// `processEvent`. A search whose block ended is for the caller to run.
    fn event(&mut self, event: Json, out: &mut Vec<Json>) -> Result<Option<Search>> {
        let index = event.get("index").and_then(Json::as_index).unwrap_or_default();
        if let Some(searching) = self.searching {
            let is_of_block = matches!(kind(&event), "content_block_delta" | "content_block_stop");
            if !(is_of_block && index == searching) && !matches!(kind(&event), "error" | "ping") {
                self.deferred.push(event);
                return Ok(None);
            }
        }
        match kind(&event) {
            "content_block_start" => self.start(event, index, out)?,
            "content_block_delta" => match self.open.get_mut(&index) {
                None => {
                    bail!("upstream Anthropic Messages SSE emitted content_block_delta for unopened block {index}.")
                }
                Some(Open::Search(search)) => {
                    let delta = event.get("delta").filter(|delta| kind(delta) == "input_json_delta");
                    search.input += delta.and_then(|delta| text(delta, "partial_json")).unwrap_or_default();
                }
                Some(Open::Text(client)) => {
                    let client = *client;
                    out.push(at(self.text_delta(event)?, client));
                }
                Some(Open::Other(client)) => out.push(at(event, *client)),
                Some(Open::Excluded) => {}
            },
            "content_block_stop" => match self.open.remove(&index) {
                None => bail!("upstream Anthropic Messages SSE emitted content_block_stop for unopened block {index}."),
                Some(Open::Search(search)) => {
                    self.intercepted += 1;
                    return Ok(Some(search));
                }
                Some(Open::Text(client) | Open::Other(client)) => {
                    out.push(json!({ "type": "content_block_stop", "index": client }));
                }
                Some(Open::Excluded) => {}
            },
            "message_delta" if self.has_excluded && !self.has_answer => {
                self.is_over = true;
                let message = "Upstream model only invoked disallowed web_search tool calls and produced no answer.";
                let error = json!({ "type": "api_error", "message": message });
                out.push(json!({ "type": "error", "error": error }));
            }
            "message_delta" => out.push(self.message_delta(&event)),
            "error" => {
                self.deferred.clear();
                self.is_over = true;
                out.push(event);
            }
            _ => out.push(event),
        }
        Ok(None)
    }

    fn start(&mut self, mut event: Json, index: u64, out: &mut Vec<Json>) -> Result<()> {
        if self.open.contains_key(&index) {
            bail!("upstream Anthropic Messages SSE opened content block {index} twice.");
        }
        let client = index.saturating_add_signed(self.offset);
        let block = event.get("content_block").cloned().unwrap_or_default();
        let is_call = kind(&block) == "tool_use" && text(&block, "name") == Some(TOOL_NAME);
        if is_call && self.shim.is_excluded {
            self.has_excluded = true;
            self.offset -= 1;
            self.open.insert(index, Open::Excluded);
            return Ok(());
        }
        let open = match kind(&block) {
            "tool_use" if is_call && self.shim.active.is_some() => {
                self.searching = Some(index);
                Open::Search(Search {
                    id: text(&block, "id").unwrap_or_default().to_owned(),
                    index: client,
                    input: String::new(),
                })
            }
            "text" => {
                let citations = items(block.get("citations")).iter();
                let citations = citations
                    .map(|citation| self.citation(citation))
                    .collect::<Result<Vec<_>>>()?;
                let block = event
                    .as_object_mut()
                    .and_then(|event| event.get_mut("content_block")?.as_object_mut());
                if let Some(block) = block.filter(|_| !citations.is_empty()) {
                    block.set("citations", citations);
                }
                Open::Text(client)
            }
            kind => {
                self.has_client_tool |= kind == "tool_use";
                Open::Other(client)
            }
        };
        if !matches!(open, Open::Search(_)) {
            self.has_answer |= !matches!(kind(&block), "thinking" | "redacted_thinking");
            out.push(at(event, client));
        }
        self.open.insert(index, open);
        Ok(())
    }

    fn text_delta(&self, mut event: Json) -> Result<Json> {
        let delta = event.get("delta").filter(|delta| kind(delta) == "citations_delta");
        if let Some(citation) = delta.and_then(|delta| delta.get("citation")) {
            let delta = json!({ "type": "citations_delta", "citation": self.citation(citation)? });
            if let Some(event) = event.as_object_mut() {
                event.set("delta", delta);
            }
        }
        Ok(event)
    }

    fn message_delta(&self, event: &Json) -> Json {
        let mut usage = event.get("usage").filter(|usage| !usage.is_null()).cloned();
        let usage = usage.get_or_insert_with(empty_usage);
        if self.executed > 0
            && let Some(usage) = usage.as_object_mut()
        {
            let fetches = usage
                .get("server_tool_use")
                .and_then(|used| used.get("web_fetch_requests"));
            let fetches = fetches.filter(|count| !count.is_null()).cloned();
            let used = json!({
                "web_search_requests": self.executed,
                "web_fetch_requests": fetches.unwrap_or_else(|| 0_u64.into()),
            });
            usage.set("server_tool_use", used);
        }
        let mut delta = event.get("delta").cloned();
        if self.intercepted > 0 {
            let mut fields = delta.as_ref().and_then(Json::as_object).cloned().unwrap_or_default();
            let reason = if self.has_client_tool { "tool_use" } else { "pause_turn" };
            fields.set("stop_reason", reason);
            delta = Some(fields.into());
        } else if self.shim.is_excluded
            && !self.has_client_tool
            && let Some(fields) = delta.as_mut().and_then(Json::as_object_mut)
            && fields.get("stop_reason").and_then(Json::as_str) == Some("tool_use")
        {
            fields.set("stop_reason", "end_turn");
        }
        json!({ "type": "message_delta", "delta"?: delta, "usage": usage.clone() })
    }

    /// The block of the call, and what it asks for.
    fn call(&self, search: &Search) -> (Json, Option<String>) {
        let input = floway_json::parse(&search.input).ok();
        let query = input.and_then(|input| Some(string::trim(text(&input, "query")?).to_owned()));
        let call = json!({
            "caller": json!({ "type": "direct" }),
            "type": "server_tool_use",
            "id": native_id(&search.id),
            "name": TOOL_NAME,
            "input": json!({ "query": query.as_deref().unwrap_or_default() }),
        });
        (call, query)
    }

    /// Runs the search and makes the block of its result.
    async fn result(&mut self, id: &str, query: Option<&str>) -> Result<Json> {
        let content = match self.search(query).await {
            Err(code) => json!({ "type": "web_search_tool_result_error", "error_code": code }),
            Ok(results) => {
                let results = results.into_iter().map(|result| {
                    let content = result.content.map(|text| json!({ "type": "text", "text": text }));
                    let content: Vec<_> = content.into_iter().collect();
                    Ok(json!({
                        "type": "web_search_result",
                        "url": result.source,
                        "title": result.title,
                        "encrypted_content": encode(&json!({ "content": content }))?,
                        "page_age": result.page_age.map_or(Json::Null, Json::from),
                    }))
                });
                results.collect::<Result<Vec<_>>>()?.into()
            }
        };
        Ok(json!({ "type": "web_search_tool_result", "tool_use_id": native_id(id), "content": content }))
    }

    async fn search(&mut self, query: Option<&str>) -> Result<Vec<SearchResult>, &'static str> {
        let Some(active) = &self.shim.active else {
            unreachable!("a search without a backend")
        };
        if active
            .remaining_uses
            .is_some_and(|remaining| self.intercepted as f64 > remaining)
        {
            return Err("max_uses_exceeded");
        }
        let query = query.filter(|query| !query.is_empty()).ok_or("invalid_tool_input")?;
        if string::length(query) > MAX_QUERY_LENGTH {
            return Err("query_too_long");
        }
        self.executed += 1;
        let request = SearchRequest {
            query: query.to_owned(),
            ..active.request.clone()
        };
        let services = &self.shim.services;
        let found = services
            .web_search
            .search(&active.backend, &services.caller.api_key.id, &request);
        found.await.map_err(|error: BackendError| error.code.as_str())
    }

    /// Ends the search. What waited for it goes on.
    fn resume(&mut self) -> Vec<Json> {
        self.offset += 1;
        self.searching = None;
        std::mem::take(&mut self.deferred)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_are_whole_and_not_negative() {
        let max_uses = |max_uses: &str| {
            let tool = format!(r#"[{{"type":"web_search_20250305","name":"web_search","max_uses":{max_uses}}}]"#);
            let tools = floway_json::parse(&tool).unwrap();
            native_tool(items(Some(&tools))).map(|tool| tool.unwrap().1)
        };
        assert_eq!(max_uses("null"), Ok(None));
        assert_eq!(max_uses("0"), Ok(Some(0.0)));
        assert_eq!(max_uses("2"), Ok(Some(2.0)));
        let refusal = "tools.0.web_search_20250305.max_uses: Expected a non-negative safe integer.";
        for invalid in ["-1", "1.5", "1e99", r#""2""#] {
            assert_eq!(max_uses(invalid), Err(refusal.to_owned()), "{invalid}");
        }
    }

    /// How many calls count towards `max_uses` of the next one.
    fn counted(messages: &str) -> usize {
        Replay::of(items(Some(&floway_json::parse(messages).unwrap()))).searches
    }

    #[test]
    fn only_calls_of_the_same_turn_count() {
        let call = |id: &str, caller: &str| {
            format!(r#"{{"type":"server_tool_use","id":"{id}","name":"web_search","input":{{}}{caller}}}"#)
        };
        let calls = [
            call("a", ""),
            call("b", r#","caller":{"type":"direct"}"#),
            call("c", r#","caller":{"type":"code_execution_20260120","tool_id":"t"}"#),
        ];
        let answer = format!(r#"{{"role":"assistant","content":[{}]}}"#, calls.join(","));
        let result = r#"{"type":"tool_result","tool_use_id":"x","content":"ok"}"#;
        let asks = r#"{"role":"user","content":"more"}"#;
        let returns = format!(r#"{{"role":"user","content":[{result}]}}"#);
        let both = format!(r#"{{"role":"user","content":[{result},{{"type":"text","text":"more"}}]}}"#);
        assert_eq!(counted(&format!("[{asks},{answer}]")), 2);
        assert_eq!(counted(&format!("[{asks},{answer},{returns},{answer}]")), 4);
        assert_eq!(counted(&format!("[{asks},{answer},{asks}]")), 0);
        assert_eq!(counted(&format!("[{asks},{answer},{both},{answer}]")), 2);
    }
}
