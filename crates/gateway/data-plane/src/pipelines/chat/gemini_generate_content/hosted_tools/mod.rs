//! Google's own tools for upstreams that have none: the model calls functions,
//! Floway does what they say and asks the model again, and the client sees one
//! answer. Port of the `run-hosted-tools` stage.

mod google_search;
mod grounding;
mod history;
mod url_context;

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Error, Result, anyhow};
use floway_gateway_contracts::web_search::WebSearchBackendName;
use floway_json::{Json, JsonObject, ObjectExt, encode_hex, json};
use floway_protocols::common::ProtocolStreamError;
use floway_protocols::gemini_generate_content::{
    MISSING_TERMINAL_MESSAGE, Parts, has_part_data, is_error_event, is_prompt_block_reason, is_terminal_finish_reason,
    wants_image_output,
};
use floway_translate::SidecarCodec;
use floway_upstream_runtime::ops::{EventStream, OperationOk};
use floway_upstream_runtime::{OperationError, StreamFailure};
use floway_upstream_shared::options::Support;
use futures_util::StreamExt;
use tokio_util::task::AbortOnDropHandle;

use self::google_search::Searches;
use self::grounding::Grounding;
use super::{TARGETS, ask_target, errors, usage};
use crate::pipelines::chat::sidecar::{self, SidecarDomain};
use crate::pipelines::chat::{Attempt, Protocol, pick_target};
use crate::pipelines::common::Attempted;

/// How often a request may go upstream before tools only say that it is too
/// often: `HOSTED_TOOL_ITERATION_CAP`.
const ITERATION_CAP: usize = 30;
const REPLAY_VERSION: f64 = 1.0;

/// <https://github.com/googleapis/js-genai/blob/904d7ab12c42df6fd841e3b44f8ad0c63e828449/src/types.ts#L56-L62>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    WebSearch,
    ImageSearch,
    UrlContext,
}

impl Tool {
    fn wire_type(self) -> &'static str {
        match self {
            Self::WebSearch => "GOOGLE_SEARCH_WEB",
            Self::ImageSearch => "GOOGLE_SEARCH_IMAGE",
            Self::UrlContext => "URL_CONTEXT",
        }
    }

    /// What the model calls, unless the client has a function of this name.
    /// Google's models know `google:search`, `google:image_search` and
    /// `google:browse`, but OpenAI and Anthropic allow no colon.
    ///
    /// - <https://github.com/asgeirtj/system_prompts_leaks/blob/a0abff29b629311822fc2b2cfd47cb3434ed2096/Google/gemini-3.1-pro-api.md#L13-L61>
    /// - <https://github.com/asgeirtj/system_prompts_leaks/blob/a0abff29b629311822fc2b2cfd47cb3434ed2096/Google/gemini-4-hydrogen-neon-carbon.md#L573-L596>
    fn function(self) -> &'static str {
        match self {
            Self::WebSearch => "google_search",
            Self::ImageSearch => "google_image_search",
            Self::UrlContext => "google_browse",
        }
    }

    fn id_prefix(self) -> &'static str {
        match self {
            Self::WebSearch => "gs",
            Self::ImageSearch => "gi",
            Self::UrlContext => "uc",
        }
    }

    /// The keys of a tool group that declare it.
    fn keys(self) -> &'static [&'static str] {
        match self {
            Self::WebSearch | Self::ImageSearch => &["googleSearch", "googleSearchRetrieval"],
            Self::UrlContext => &["urlContext"],
        }
    }

    fn invalid_replay(self) -> &'static str {
        match self {
            Self::WebSearch => "Invalid Google Search replay data",
            Self::ImageSearch => "Invalid Google Image Search replay data",
            Self::UrlContext => "Invalid URL Context replay data",
        }
    }

    fn missing_history_notice(self) -> String {
        let what = match self {
            Self::WebSearch => "Google Search results",
            Self::ImageSearch => "Google Image Search results",
            Self::UrlContext => "URL context contents",
        };
        let function = self.function();
        format!("Prior {what} were not preserved in conversation history. Call {function} again if you need them.")
    }

    fn declaration(self, name: &str) -> Json {
        match self {
            Self::UrlContext => url_context::declaration(name),
            tool => google_search::declaration(tool, name),
        }
    }
}

/// `ActiveHostedTool`.
struct Active {
    tool: Tool,
    name: String,
    /// Whether the request declares it. Otherwise it is only in the history.
    is_hosted: bool,
}

/// `HostedToolExecutionResult`.
struct Execution {
    tool: Tool,
    args: Json,
    /// What the model reads.
    response: Json,
    response_parts: Vec<Json>,
    /// What the client reads.
    tool_response: Json,
    /// What the answer is grounded in.
    queries: Vec<Json>,
    chunks: Vec<Json>,
    url_metadata: Vec<Json>,
}

impl Execution {
    fn failed(tool: Tool, args: Json, message: String) -> Self {
        let error = json!({ "error": message });
        Self {
            tool,
            args,
            response: error.clone(),
            response_parts: Vec::new(),
            tool_response: error,
            queries: Vec::new(),
            chunks: Vec::new(),
            url_metadata: Vec::new(),
        }
    }
}

fn missing_credential(backend: WebSearchBackendName) -> String {
    let backend = backend.as_str();
    format!("Configured web search backend '{backend}' is missing its API credential.")
}

fn items<'j>(value: &'j Json, name: &str) -> &'j [Json] {
    value.get(name).and_then(Json::as_array).unwrap_or_default()
}

fn text<'j>(value: &'j Json, name: &str) -> Option<&'j str> {
    value.get(name)?.as_str()
}

/// `buildFunctionResponsePart`.
fn function_response(call: &Json, response: Json, parts: &[Json]) -> Json {
    json!({
        "functionResponse": json!({
            "name"?: call.get("name"),
            "id"?: call.get("id"),
            "response": response,
            "parts"?: (!parts.is_empty()).then(|| parts.to_vec()),
        }),
    })
}

fn parts_of(payload: &Json) -> impl Iterator<Item = &Json> {
    items(payload, "contents")
        .iter()
        .flat_map(|content| items(content, "parts"))
}

/// `hasServerToolInvocationHistory`.
fn is_in_history(payload: &Json, tool: Tool) -> bool {
    let contents = items(payload, "contents").iter();
    let of_model = contents.filter(|content| text(content, "role") == Some("model"));
    let is_of_tool = |part: &Json| {
        let invocations = ["toolCall", "toolResponse"].iter().filter_map(|name| part.get(name));
        invocations
            .into_iter()
            .any(|it| text(it, "toolType") == Some(tool.wire_type()))
    };
    of_model.flat_map(|content| items(content, "parts")).any(is_of_tool)
}

fn declares(payload: &Json, tool: Tool) -> bool {
    let is_declared = |group: &Json| tool.keys().iter().any(|key| group.get(key).is_some());
    items(payload, "tools").iter().any(is_declared)
}

/// `prepareHostedToolsRequest`.
struct Plan {
    active: Vec<Active>,
    search: google_search::Config,
    /// `includeServerSideToolInvocations`.
    shows_invocations: bool,
}

impl Plan {
    /// `None` if the upstream can do all of `payload` itself. The error is the
    /// client's.
    fn prepare(attempt: Attempt<'_>, target: Protocol, payload: &Json) -> Result<Option<Self>, String> {
        let options = &attempt.candidate.model.options;
        let is_native = target == Protocol::GeminiGenerateContent;
        let mut tools = Vec::new();
        let mut search = google_search::Config::default();
        if !is_native || options.gemini_generate_content_web_search == Support::Shim {
            if declares(payload, Tool::WebSearch) {
                let retrieval = payload
                    .get("toolConfig")
                    .and_then(|config| config.get("retrievalConfig"));
                search = google_search::Config::read(items(payload, "tools"), retrieval)?;
            }
            tools.push((Tool::WebSearch, search.searches_web));
            tools.push((Tool::ImageSearch, search.searches_images));
        }
        if !is_native || options.gemini_generate_content_url_context == Support::Shim {
            url_context::validate(items(payload, "tools"))?;
            tools.push((Tool::UrlContext, declares(payload, Tool::UrlContext)));
        }
        tools.retain(|(tool, is_hosted)| *is_hosted || is_in_history(payload, *tool));
        if tools.is_empty() {
            return Ok(None);
        }

        let mut taken = names(payload);
        let active = tools.into_iter().map(|(tool, is_hosted)| {
            let base = tool.function();
            let others = (2..).map(|number| format!("{base}_{number}"));
            let mut free = std::iter::once(base.to_owned())
                .chain(others)
                .filter(|name| !taken.contains(name));
            let name = free.next().expect("there are more names than a request can have");
            taken.insert(name.clone());
            Active { tool, name, is_hosted }
        });
        let active = active.collect();
        let shown = payload
            .get("toolConfig")
            .and_then(|config| config.get("includeServerSideToolInvocations"));
        Ok(Some(Self {
            active,
            search,
            shows_invocations: shown.and_then(Json::as_bool) == Some(true),
        }))
    }

    fn hosted(&self) -> impl Iterator<Item = &Active> {
        self.active.iter().filter(|entry| entry.is_hosted)
    }

    /// The payload for an upstream that knows nothing of Google's tools.
    fn rewrite(&self, attempt: Attempt<'_>, payload: &mut Json) -> Result<()> {
        if let Some(payload) = payload.as_object_mut() {
            self.rewrite_tools(payload);
        }
        history::expand_history(payload, &self.active, codec(attempt).as_ref())
    }

    /// `rewriteToolsAndConfig`.
    fn rewrite_tools(&self, payload: &mut JsonObject) {
        let stripped: Vec<_> = self.hosted().flat_map(|entry| entry.tool.keys()).collect();
        let helpers: Vec<_> = self.hosted().map(|entry| Json::from(entry.name.as_str())).collect();

        let mut has_functions = false;
        let mut place = None;
        let mut groups = Vec::new();
        for group in payload.get("tools").and_then(Json::as_array).unwrap_or_default() {
            has_functions |= !items(group, "functionDeclarations").is_empty();
            let mut group = group.as_object().cloned().unwrap_or_default();
            let before = group.len();
            group.retain(|key, _| !stripped.iter().any(|name| *name == key));
            if group.len() < before && place.is_none() {
                place = Some(groups.len());
            }
            if !group.is_empty() {
                groups.push(Json::from(group));
            }
        }
        if let Some(place) = place {
            let declarations = self.hosted().map(|entry| entry.tool.declaration(&entry.name));
            let declarations: Vec<_> = declarations.collect();
            groups.insert(place, json!({ "functionDeclarations": declarations }));
        }

        payload.shift_remove("tools");
        let config = payload.shift_remove("toolConfig");
        if !groups.is_empty() {
            payload.set("tools", groups);
        }
        let Some(mut config) = config.and_then(|config| config.as_object().cloned()) else {
            return;
        };
        config.shift_remove("includeServerSideToolInvocations");
        if self.hosted().any(|entry| entry.tool != Tool::UrlContext) {
            config.shift_remove("retrievalConfig");
        }
        if let Some(calling) = config.shift_remove("functionCallingConfig")
            && let Some(calling) = function_calling(calling, &helpers, has_functions)
        {
            config.set("functionCallingConfig", calling);
        }
        if !config.is_empty() {
            payload.set("toolConfig", config);
        }
    }
}

/// `functionCallingConfig` for the client's functions together with Floway's.
fn function_calling(mut config: Json, helpers: &[Json], has_functions: bool) -> Option<Json> {
    if helpers.is_empty() {
        return Some(config);
    }
    let mode = text(&config, "mode").unwrap_or_default().to_owned();
    let allowed = items(&config, "allowedFunctionNames").to_vec();
    let object = config.as_object_mut()?;
    match mode.as_str() {
        // `NONE` keeps the model from the client's functions, but not from
        // Google's tools. The declarations stay, so that a cached prefix does.
        // https://github.com/googleapis/googleapis/blob/bc7e3baa28fbb223fa93782e130260fab8205bfc/google/ai/generativelanguage/v1beta/content.proto#L481-L483
        "NONE" if has_functions => {
            object.set("mode", "VALIDATED");
            object.set("allowedFunctionNames", helpers.to_vec());
        }
        "NONE" => return None,
        "ANY" if !has_functions => return None,
        _ if !allowed.is_empty() => {
            let mut unique: Vec<Json> = Vec::new();
            for name in allowed.into_iter().chain(helpers.iter().cloned()) {
                if !unique.contains(&name) {
                    unique.push(name);
                }
            }
            object.set("allowedFunctionNames", unique);
        }
        _ => {}
    }
    Some(config)
}

/// The names of functions that `payload` uses.
fn names(payload: &Json) -> HashSet<String> {
    let groups = items(payload, "tools").iter();
    let declared = groups.flat_map(|group| items(group, "functionDeclarations"));
    let declared = declared.filter_map(|function| text(function, "name"));
    let used = parts_of(payload).flat_map(|part| {
        let used = ["functionCall", "functionResponse"].iter();
        used.filter_map(|kind| text(part.get(kind)?, "name"))
    });
    let calling = payload
        .get("toolConfig")
        .and_then(|config| config.get("functionCallingConfig"));
    let allowed = calling
        .map(|calling| items(calling, "allowedFunctionNames"))
        .unwrap_or_default();
    let allowed = allowed.iter().filter_map(Json::as_str);
    declared.chain(used).chain(allowed).map(str::to_owned).collect()
}

fn codec(attempt: Attempt<'_>) -> Arc<dyn SidecarCodec> {
    let sidecars = &attempt.services.chat().sidecars;
    sidecars.codec(SidecarDomain::GeminiGenerateContentHostedToolCall)
}

fn invalid_request(message: &str) -> OperationError {
    errors::gateway_error(400, message, None)
}

/// `rewriteGeminiGenerateContentHostedToolsPayload`: a request whose tokens are
/// only counted.
pub fn rewrite(attempt: Attempt<'_>, target: Protocol, mut payload: Json) -> Result<Json, OperationError> {
    let plan = Plan::prepare(attempt, target, &payload).map_err(|message| invalid_request(&message))?;
    if let Some(plan) = plan {
        plan.rewrite(attempt, &mut payload).map_err(OperationError::Internal)?;
    }
    Ok(payload)
}

/// `demoteForcedToolConfig`: once a tool was called the model may answer.
fn demote_forced(payload: &mut JsonObject) {
    let config = payload.get_mut("toolConfig").and_then(Json::as_object_mut);
    let calling = config.and_then(|config| config.get_mut("functionCallingConfig")?.as_object_mut());
    let Some(calling) = calling else { return };
    if calling.get("mode").and_then(Json::as_str) == Some("ANY") {
        let allowed = calling
            .get("allowedFunctionNames")
            .and_then(Json::as_array)
            .unwrap_or_default();
        let mode = if allowed.is_empty() { "AUTO" } else { "VALIDATED" };
        calling.set("mode", mode);
    }
}

/// A call of one of Floway's functions, which runs as soon as it is known.
struct Slot {
    id: Json,
    call: Json,
    signature: Option<Json>,
    execution: Running,
}

enum Running {
    Done(Box<Execution>),
    Started(AbortOnDropHandle<Result<Execution>>),
}

impl Running {
    async fn finish(self) -> Result<Execution> {
        match self {
            Self::Done(execution) => Ok(*execution),
            Self::Started(task) => task.await?,
        }
    }
}

/// What the stream of one turn has besides what the client sees at once.
#[derive(Default)]
struct Turn {
    parts: Parts,
    slots: Vec<Slot>,
    client_calls: Vec<Json>,
    signatures: Vec<Json>,
    usage: Option<Json>,
    candidate: Option<JsonObject>,
    blocked: Option<Json>,
    has_failed: bool,
}

/// `runGeminiGenerateContentHostedToolsStage` once the first turn has begun.
struct Loop {
    services: crate::pipelines::common::Services,
    active: Vec<Active>,
    searches: Arc<Searches>,
    /// The pages that `google_browse` read for this request.
    pages: usize,
    turn: usize,
    response_id: Option<Json>,
    model_version: Option<Json>,
    usage: Option<Json>,
    web: Grounding,
    images: Grounding,
    urls: Grounding,
    url_metadata: Vec<Json>,
}

impl Loop {
    fn new(attempt: Attempt<'_>, plan: Plan) -> Self {
        let grounding = |query_field| Grounding {
            query_field,
            ..Grounding::default()
        };
        Self {
            services: attempt.services.clone(),
            active: plan.active,
            searches: Arc::new(Searches::new(attempt.services.clone(), plan.search)),
            pages: 0,
            turn: 1,
            response_id: None,
            model_version: None,
            usage: None,
            web: grounding("webSearchQueries"),
            images: grounding("imageSearchQueries"),
            urls: grounding(""),
            url_metadata: Vec::new(),
        }
    }

    fn start(&mut self, tool: Tool, call: &Json, signature: Option<&Json>) -> Slot {
        let args = call.get("args").and_then(Json::as_object);
        let turn = self.turn;
        let runtime = self.services.runtime();
        let execution = match tool {
            Tool::UrlContext => url_context::plan(args, turn, &mut self.pages).map(|batch| {
                let services = self.services.clone();
                runtime.spawn(async move { url_context::run(&services, batch, turn).await })
            }),
            tool => google_search::plan(tool, args, turn)
                .map(|queries| runtime.spawn(self.searches.clone().run(tool, queries, turn))),
        };
        let id = call.get("id").cloned().unwrap_or_else(|| {
            let random = encode_hex(&rand::random::<[u8; 8]>());
            format!("{}_{random}", tool.id_prefix()).into()
        });
        let is_signed = signature
            .and_then(Json::as_str)
            .is_some_and(|signature| !signature.is_empty());
        Slot {
            id,
            call: call.clone(),
            signature: signature.filter(|_| is_signed).cloned(),
            execution: match execution {
                Ok(task) => Running::Started(AbortOnDropHandle::new(task)),
                Err(execution) => Running::Done(execution),
            },
        }
    }

    /// Takes an event of `turn` and returns what the client sees of it. After
    /// a blocked prompt there is nothing more.
    fn accept(&mut self, turn: &mut Turn, event: &Json) -> Option<Json> {
        if is_error_event(event) {
            turn.has_failed = true;
            return Some(event.clone());
        }
        for (name, last) in [
            ("responseId", &mut self.response_id),
            ("modelVersion", &mut self.model_version),
            ("usageMetadata", &mut turn.usage),
        ] {
            if let Some(value) = event.get(name) {
                *last = Some(value.clone());
            }
        }
        if let Some(feedback) = event.get("promptFeedback")
            && is_prompt_block_reason(feedback.get("blockReason"))
        {
            turn.blocked = Some(feedback.clone());
            return None;
        }

        let mut shown = Vec::new();
        for candidate in items(event, "candidates") {
            if candidate.get("index").and_then(Json::as_f64).unwrap_or(0.0) != 0.0 {
                continue;
            }
            for part in candidate
                .get("content")
                .map(|content| items(content, "parts"))
                .unwrap_or_default()
            {
                turn.parts.append(part);
                self.sort_part(turn, part, &mut shown);
            }
            let mut rest = candidate.as_object().cloned().unwrap_or_default();
            rest.shift_remove("content");
            if !rest.is_empty() {
                let known = turn.candidate.get_or_insert_default();
                known.spread(&rest);
                known.set("index", 0_u64);
            }
        }
        (!shown.is_empty()).then(|| self.frame(shown))
    }

    fn sort_part(&mut self, turn: &mut Turn, part: &Json, shown: &mut Vec<Json>) {
        if let Some(call) = part.get("functionCall") {
            let name = text(call, "name");
            let helper = self
                .active
                .iter()
                .find(|entry| entry.is_hosted && Some(entry.name.as_str()) == name);
            match helper.map(|entry| entry.tool) {
                Some(tool) => {
                    let slot = self.start(tool, call, part.get("thoughtSignature"));
                    turn.slots.push(slot);
                }
                None => turn.client_calls.push(part.clone()),
            }
            return;
        }
        let Some(fields) = part.as_object() else { return };
        if !has_part_data(fields) && fields.contains_key("thoughtSignature") {
            turn.signatures.push(part.clone());
            return;
        }
        // Gemini sends an empty text along with a call, which would come
        // before the `toolCall` that the client sees.
        let is_empty_text = fields.get("text").and_then(Json::as_str) == Some("")
            && fields.keys().all(|key| key == "text" || key == "thought")
            && fields.get("thought").and_then(Json::as_bool) != Some(true);
        if !is_empty_text {
            shown.push(part.clone());
        }
    }

    /// `buildModelPartsFrame`.
    fn frame(&self, parts: Vec<Json>) -> Json {
        let content = json!({ "role": "model", "parts": parts });
        json!({
            "responseId"?: self.response_id.as_ref(),
            "modelVersion"?: self.model_version.as_ref(),
            "candidates": vec![json!({ "index": 0_u64, "content": content })],
        })
    }

    /// `buildTerminalFrame`.
    fn terminal_frame(&self, candidate: Option<JsonObject>, feedback: Option<Json>) -> Json {
        let candidate = candidate.map(|candidate| {
            let mut candidate = Json::from(candidate);
            for entry in self.active.iter().filter(|entry| entry.is_hosted) {
                match entry.tool {
                    Tool::WebSearch => self.web.merge_into(&mut candidate),
                    Tool::ImageSearch => self.images.merge_into(&mut candidate),
                    Tool::UrlContext => self.merge_urls_into(&mut candidate),
                }
            }
            vec![candidate]
        });
        json!({
            "responseId"?: self.response_id.as_ref(),
            "modelVersion"?: self.model_version.as_ref(),
            "candidates"?: candidate,
            "promptFeedback"?: feedback,
            "usageMetadata"?: self.usage.as_ref(),
        })
    }

    fn merge_urls_into(&self, candidate: &mut Json) {
        self.urls.merge_into(candidate);
        if !self.url_metadata.is_empty()
            && let Some(candidate) = candidate.as_object_mut()
        {
            let known = candidate.get("urlContextMetadata");
            let known = known
                .map(|known| items(known, "urlMetadata").to_vec())
                .unwrap_or_default();
            let all: Vec<_> = known.into_iter().chain(self.url_metadata.iter().cloned()).collect();
            candidate.set("urlContextMetadata", json!({ "urlMetadata": all }));
        }
    }

    /// Notes what the answer is grounded in.
    fn commit(&mut self, execution: &mut Execution) {
        let grounding = match execution.tool {
            Tool::WebSearch => &mut self.web,
            Tool::ImageSearch => &mut self.images,
            Tool::UrlContext => &mut self.urls,
        };
        grounding.queries.append(&mut execution.queries);
        grounding.chunks.append(&mut execution.chunks);
        self.url_metadata.append(&mut execution.url_metadata);
    }
}

/// The parts of an invocation that the client sees, and can carry back.
///
/// - <https://github.com/googleapis/js-genai/blob/904d7ab12c42df6fd841e3b44f8ad0c63e828449/src/types.ts#L2111-L2131>
/// - <https://github.com/googleapis/js-genai/blob/904d7ab12c42df6fd841e3b44f8ad0c63e828449/src/types.ts#L3315-L3322>
fn invocation(
    codec: &dyn SidecarCodec,
    id: Json,
    call: &Json,
    signature: Option<Json>,
    done: Execution,
) -> Result<[Json; 2]> {
    let tool_type = done.tool.wire_type();
    let replay = json!({
        "v": REPLAY_VERSION,
        "toolType": tool_type,
        "functionCall": call.clone(),
        "upstreamThoughtSignature"?: signature,
        "data": json!({
            "toolCallArgs": done.args.clone(),
            "response": done.response,
            "responseParts"?: (!done.response_parts.is_empty()).then_some(done.response_parts),
        }),
    });
    let replay = codec
        .encode(sidecar::from_json(&replay)?)
        .map_err(|error| anyhow!(error))?;
    let tool_call = json!({ "toolType": tool_type, "id": id.clone(), "args": done.args });
    let tool_response = json!({ "toolType": tool_type, "id": id, "response": done.tool_response });
    Ok([
        json!({ "toolCall": tool_call }),
        json!({ "toolResponse": tool_response, "thoughtSignature": replay }),
    ])
}

/// Has the upstream answer, with the tools that it lacks.
pub async fn ask(attempt: Attempt<'_>, mut payload: Json) -> Attempted<EventStream> {
    let own = Protocol::GeminiGenerateContent;
    let endpoints = attempt.candidate.model.endpoints;
    if wants_image_output(&payload) && pick_target(&[own], endpoints).is_none() {
        let error = anyhow!("The image endpoints are not served yet");
        return Attempted::from(Err(OperationError::Internal(error)));
    }
    let target = pick_target(&TARGETS, endpoints).unwrap_or(own);
    let plan = match Plan::prepare(attempt, target, &payload) {
        Ok(Some(plan)) => plan,
        Ok(None) => return ask_target(attempt, target, payload).await,
        Err(message) => return Attempted::from(Err(invalid_request(&message))),
    };
    if let Err(error) = plan.rewrite(attempt, &mut payload) {
        return Attempted::from(Err(OperationError::Internal(error)));
    }
    let is_hosted = plan.hosted().next().is_some();
    let mut first = ask_target(attempt, target, payload.clone()).await;
    if is_hosted {
        let shows_invocations = plan.shows_invocations;
        let turns = Loop::new(attempt, plan);
        first.outcome = first.outcome.map(|ok| OperationOk {
            head: ok.head,
            body: run(attempt, target, payload, ok.body, turns, shows_invocations),
        });
    }
    first
}

fn run(
    attempt: Attempt<'_>,
    target: Protocol,
    mut payload: Json,
    events: EventStream,
    mut turns: Loop,
    shows_invocations: bool,
) -> EventStream {
    let codec = codec(attempt);
    let services = attempt.services.clone();
    let candidate = attempt.candidate.clone();
    let headers = attempt.headers.clone();
    let internal = |error: Error| Err(StreamFailure::Internal(error));
    Box::pin(async_stream::stream! {
        let mut events = events;
        loop {
            let mut turn = Turn::default();
            while turn.blocked.is_none() && let Some(event) = events.next().await {
                let event = match event {
                    Ok(event) => event,
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                };
                if let Some(shown) = turns.accept(&mut turn, &event) {
                    yield Ok(shown);
                }
            }
            turns.usage = usage::sum(turns.usage.take(), turn.usage.as_ref());
            if turn.has_failed {
                return;
            }
            if let Some(feedback) = turn.blocked {
                yield Ok(turns.terminal_frame(None, Some(feedback)));
                // So that the turn is recorded as one that ended.
                while let Some(Ok(_)) = events.next().await {}
                return;
            }
            drop(events);
            let reason = turn.candidate.as_ref().and_then(|candidate| candidate.get("finishReason"));
            if !is_terminal_finish_reason(reason) {
                yield Err(ProtocolStreamError::Incomplete(MISSING_TERMINAL_MESSAGE).into());
                return;
            }

            let is_over = turn.slots.is_empty() || !turn.client_calls.is_empty();
            let mut responses = Vec::new();
            let mut shown = [Vec::new(), Vec::new()];
            for slot in turn.slots {
                let mut done = match slot.execution.finish().await {
                    Ok(done) => done,
                    Err(error) => {
                        yield internal(error);
                        return;
                    }
                };
                turns.commit(&mut done);
                responses.push(function_response(&slot.call, done.response.clone(), &done.response_parts));
                if !shows_invocations {
                    continue;
                }
                match invocation(codec.as_ref(), slot.id, &slot.call, slot.signature, done) {
                    Ok([call, response]) => {
                        shown[0].push(call);
                        shown[1].push(response);
                    }
                    Err(error) => {
                        yield internal(error);
                        return;
                    }
                }
            }
            // As Gemini does, all calls first.
            for parts in shown {
                if !parts.is_empty() {
                    yield Ok(turns.frame(parts));
                }
            }
            if is_over {
                let mut parts = turn.client_calls;
                parts.append(&mut turn.signatures);
                if !parts.is_empty() {
                    yield Ok(turns.frame(parts));
                }
                yield Ok(turns.terminal_frame(turn.candidate, None));
                return;
            }

            if let Some(payload) = payload.as_object_mut() {
                demote_forced(payload);
                let contents = payload.get("contents").and_then(Json::as_array).unwrap_or_default();
                let mut contents = contents.to_vec();
                contents.push(json!({ "role": "model", "parts": turn.parts.to_json() }));
                contents.push(json!({ "role": "user", "parts": responses }));
                payload.set("contents", contents);
            }
            turns.turn += 1;
            let attempt = Attempt {
                services: &services,
                candidate: &candidate,
                headers: &headers,
            };
            match ask_target(attempt, target, payload.clone()).await.outcome {
                Ok(ok) => events = ok.body,
                // The client has read a part of the answer already.
                Err(OperationError::Transport { error, .. }) => {
                    yield internal(error);
                    return;
                }
                Err(error) => {
                    yield errors::error_event(error);
                    return;
                }
            }
        }
    })
}
