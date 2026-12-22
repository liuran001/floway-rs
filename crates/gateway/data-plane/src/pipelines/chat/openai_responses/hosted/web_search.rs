//! OpenAI's web search. Port of `stages/run-hosted-tools/web-search.ts`.
//!
//! The model gets a function with the commands of Codex' own search. They run
//! on the configured backend, or on an upstream that has Codex' search.

use std::sync::LazyLock;

use anyhow::{Result, anyhow, bail};
use floway_gateway_web_search::{
    Operation, ResponseLength, SearchFilters, SearchSession, UnsupportedLocalWebSearchFeature, UserLocation,
    WebSearchCall, action_search_queries, assert_local_web_search_support, max_results_for_context_size,
    normalize_domain_entry, schema_error_call, truncate_preserving_code_points, unsupported_feature_call,
};
use floway_http::HttpHeaders;
use floway_json::string::is_js_whitespace;
use floway_json::{Json, JsonObject, ObjectExt, encode_hex, json, json_object};
use floway_protocols::common::BufferedHttpBody;
use floway_protocols::openai_alpha_search::CONTEXT_SIZES;
use floway_protocols::openai_responses::{GeneratedItem, ToolPath, WEB_SEARCH_HOSTED_TYPE_NAMES, tool_entries};
use floway_upstream_runtime::OperationError;
use floway_upstream_runtime::body::body_snippet;
use floway_upstream_shared::options::Support;
use futures_util::{FutureExt, StreamExt, stream};
use tokio_util::task::AbortOnDropHandle;

use super::super::{TARGETS, input, kind, text};
use super::history::{Expansion, Source};
use super::turns::random_id;
use super::{Call, HostedTool, Outcome, Progress, Refusal, Slot};
use crate::pipelines::alpha_search::pass_through;
use crate::pipelines::chat::{Attempt, Protocol, pick_target};
use crate::pipelines::common::Services;
use crate::pipelines::common::stamp::uuid;

const TOOL_NAME: &str = "web_search";
const ITEM: &str = "web_search_call";
const DEFAULT_CONTEXT_SIZE: &str = "medium";
const ITERATION_CAP: usize = 30;
const MAX_MALFORMED_WIRE_DUMP_CHARS: usize = 1024;
/// <https://developers.openai.com/api/docs/guides/tools-web-search.md>
const MAX_DOMAIN_LIST_ENTRIES: usize = 100;

/// <https://github.com/openai/codex/blob/2f19a57704fb7b1db032bc38cf995034254eaebb/codex-rs/codex-api/src/search.rs#L31-L213>
static PARAMETERS: LazyLock<Json> =
    LazyLock::new(|| floway_json::parse(include_str!("web_search_parameters.json")).expect("the parameters are JSON"));

/// The fields of a declaration that Codex' search has settings for.
const SETTINGS: [&str; 6] = [
    "user_location",
    "search_context_size",
    "filters",
    "image_settings",
    "allowed_callers",
    "external_web_access",
];

/// - <https://github.com/openai/openai-python/blob/e75766769547601a25ed83b666c4d0fd046881f0/src/openai/types/responses/web_search_tool.py>
/// - <https://github.com/openai/openai-python/blob/e75766769547601a25ed83b666c4d0fd046881f0/src/openai/types/responses/web_search_preview_tool.py>
fn is_declaration(tool: &Json) -> bool {
    WEB_SEARCH_HOSTED_TYPE_NAMES.contains(&kind(tool))
}

fn js_typeof(value: &Json) -> &'static str {
    match value {
        Json::Bool(_) => "boolean",
        Json::Number(_) => "number",
        Json::Text(_) => "string",
        Json::Null | Json::Array(_) | Json::Object(_) => "object",
    }
}

fn stated<'j>(value: &'j Json, name: &str) -> Option<&'j Json> {
    value.get(name).filter(|value| !value.is_null())
}

/// `validateDomainListEntry`.
fn check_domain(entry: &Json) -> Result<(), String> {
    let Some(domain) = entry.as_str() else {
        let actual = if entry.is_null() { "null" } else { js_typeof(entry) };
        return Err(format!("Expected string, got {actual}."));
    };
    let scheme = domain.split_once("://").map(|(scheme, _)| scheme.to_ascii_lowercase());
    let is_invalid = domain.trim_matches(is_js_whitespace).is_empty()
        || matches!(scheme.as_deref(), Some("http" | "https"))
        || domain.contains(|char| is_js_whitespace(char) || "/?#@:".contains(char))
        || normalize_domain_entry(domain).is_none();
    if is_invalid {
        return Err(format!("Invalid domain '{domain}'"));
    }
    Ok(())
}

/// `validateHostedEntry`: what is wrong with a declaration, and in which field.
fn check(tool: &Json) -> Result<(), (String, Option<&'static str>)> {
    let refuse = |message: String| Err((message, None));
    let is_size = |size: &Json| size.as_str().is_some_and(|size| CONTEXT_SIZES.contains(&size));
    if let Some(size) = stated(tool, "search_context_size").filter(|size| !is_size(size)) {
        let sizes = CONTEXT_SIZES.map(|size| format!("'{size}'")).join(" | ");
        let actual = size.stringify().unwrap_or_default();
        let message = format!("web_search tool search_context_size must be one of {sizes}; got {actual}.");
        return Err((message, Some("search_context_size")));
    }
    let Some(filters) = stated(tool, "filters") else {
        return Ok(());
    };
    if filters.as_object().is_none() {
        let actual = if filters.as_array().is_some() {
            "array"
        } else {
            js_typeof(filters)
        };
        return refuse(format!("web_search tool filters must be an object; got {actual}."));
    }
    for name in ["allowed_domains", "blocked_domains"] {
        let Some(domains) = stated(filters, name) else { continue };
        let Some(domains) = domains.as_array() else {
            let actual = js_typeof(domains);
            return refuse(format!(
                "web_search tool filters.{name} must be an array of strings; got {actual}."
            ));
        };
        if domains.len() > MAX_DOMAIN_LIST_ENTRIES {
            let count = domains.len();
            return refuse(format!(
                "web_search tool filters.{name} accepts at most {MAX_DOMAIN_LIST_ENTRIES} entries; got {count}."
            ));
        }
        for domain in domains {
            check_domain(domain).map_err(|message| (message, None))?;
        }
    }
    Ok(())
}

fn refusal(path: ToolPath, message: String, field: Option<&str>) -> Refusal {
    let param = match (&path, field) {
        (ToolPath::Payload { .. }, None) => "tools".to_owned(),
        (ToolPath::Payload { .. }, Some(field)) => format!("tools[].{field}"),
        (ToolPath::Input { .. }, None) => path.to_string(),
        (ToolPath::Input { .. }, Some(field)) => format!("{path}.{field}"),
    };
    Refusal {
        message,
        param: Some(param),
        kind: "invalid_request_error",
        code: Some("invalid_request_error"),
    }
}

/// `extractFilters`.
fn filters(tool: Option<&Json>) -> SearchFilters {
    let field = |of: &str, name: &str| stated(tool?.get(of)?, name);
    let domains = |name| {
        let domains = field("filters", name)?.as_array()?.iter();
        Some(domains.filter_map(Json::as_str).map(str::to_owned).collect())
    };
    let country = field("user_location", "country").and_then(Json::as_str);
    SearchFilters {
        allowed_domains: domains("allowed_domains"),
        blocked_domains: domains("blocked_domains"),
        user_location: UserLocation {
            country: country.map(str::to_owned),
            ..UserLocation::default()
        },
        max_results: max_results_for_context_size(tool.and_then(|tool| text(tool, "search_context_size"))),
    }
}

/// `formatUserLocation`, if there is one.
fn describe_location(location: &Json) -> Option<String> {
    let field = |name| text(location, name).filter(|text| !text.is_empty());
    let (city, region) = (field("city"), field("region"));
    let region = region.filter(|_| region != city);
    let places: Vec<_> = [city, region, field("country")].into_iter().flatten().collect();
    let places = places.join(", ");
    match (places.is_empty(), field("timezone")) {
        (true, None) => None,
        (false, None) => Some(places),
        (true, Some(timezone)) => Some(format!("(timezone: {timezone})")),
        (false, Some(timezone)) => Some(format!("{places} (timezone: {timezone})")),
    }
}

fn to_json(call: &WebSearchCall) -> Json {
    json!({
        "action": call.action.clone(),
        "results": call.results.clone(),
        "outputText"?: call.output_text.as_deref(),
    })
}

/// `isWebSearchReplayIr`.
fn from_json(value: &Json) -> Option<WebSearchCall> {
    Some(WebSearchCall {
        action: value.get("action")?.clone(),
        results: value.get("results")?.as_array()?.to_vec(),
        output_text: text(value, "outputText").map(str::to_owned),
    })
}

/// `actionToShimCallArgsJson`: a call that would do `action`.
fn arguments_for(action: &Json) -> Result<String> {
    let arguments = match kind(action) {
        "open_page" => {
            let url = stated(action, "url").cloned().unwrap_or_else(|| "".into());
            json!({ "open": vec![json!({ "ref_id": url })] })
        }
        "find_in_page" => {
            let find = json!({ "ref_id"?: action.get("url"), "pattern"?: action.get("pattern") });
            json!({ "find": vec![find] })
        }
        _ => {
            let queries = action_search_queries(action)
                .into_iter()
                .map(|query| json!({ "q": query }));
            json!({ "search_query": queries.collect::<Vec<_>>() })
        }
    };
    Ok(arguments.stringify()?)
}

/// `expandWebSearchCall`.
fn expand(item: &Json, replay: Option<&Json>) -> Result<Expansion> {
    let expansion = |call, output: String| Expansion {
        call,
        output: output.into(),
        feedback: Vec::new(),
    };
    let action = item.get("action");
    if let Some(replay) = replay {
        let Some(replay) = from_json(replay) else {
            bail!("Invalid web search replay data");
        };
        if Some(&replay.action) == action {
            return Ok(expansion(Source::Replay, replay.output()));
        }
    }
    let id = format!("cc_replay_{}", encode_hex(&rand::random::<[u8; 12]>()));
    let Some(action) = action.filter(|action| !action.is_null()) else {
        let wire = item.stringify().unwrap_or_default();
        let wire = truncate_preserving_code_points(&wire, MAX_MALFORMED_WIRE_DUMP_CHARS);
        let output = format!(
            "A prior web_search_call item in the conversation history was malformed (no `action` field). Original wire item: {wire}"
        );
        let arguments = "{}".to_owned();
        return Ok(expansion(Source::Synthesized { id, arguments }, output));
    };
    let arguments = arguments_for(action)?;
    let output =
        "Prior search results were not preserved in the conversation history. Call web_search again if you need them.";
    Ok(expansion(Source::Synthesized { id, arguments }, output.to_owned()))
}

/// `derivePlannedWebSearchAction`: what the client reads that a call does, if
/// it cannot be told better.
fn planned_action(operations: &[Operation], commands: &JsonObject) -> Json {
    match &operations[0] {
        Operation::Search { .. } => {
            let queries = operations.iter().filter_map(|operation| match operation {
                Operation::Search { query, .. } => Some(query.as_str()),
                _ => None,
            });
            let queries: Vec<_> = queries.collect();
            json!({
                "type": "search",
                "query": queries.join(" | "),
                "queries": queries.into_iter().map(Json::from).collect::<Vec<_>>(),
            })
        }
        Operation::Open { url, .. } => json!({
            "type": "open_page",
            "url"?: (!url.is_empty()).then_some(url.as_str()),
        }),
        Operation::Find { url, pattern, .. } => {
            json!({ "type": "find_in_page", "url": url.as_str(), "pattern": pattern.as_str() })
        }
        Operation::Unsupported { .. } | Operation::WrongType { .. } => unknown_action(commands),
    }
}

fn unknown_action(commands: &JsonObject) -> Json {
    let names: Vec<_> = commands.keys().map(String::as_str).collect();
    json!({ "type": "search", "query": names.join(", ") })
}

/// How a call ended, for the item that the client gets.
struct Settled {
    call: WebSearchCall,
    has_failed: bool,
}

impl Settled {
    fn done(call: WebSearchCall) -> Self {
        Self {
            call,
            has_failed: false,
        }
    }

    /// `executionErrorIr`.
    fn failed(action: Json, message: &str) -> Self {
        Self {
            call: WebSearchCall {
                action,
                results: Vec::new(),
                output_text: Some(format!("Error: web_search failed: {message}")),
            },
            has_failed: true,
        }
    }

    /// Of a call that Floway did not finish.
    fn broken(action: Json, error: &anyhow::Error) -> Self {
        match error.downcast_ref::<UnsupportedLocalWebSearchFeature>() {
            Some(unsupported) => Self::done(unsupported_feature_call(action, &unsupported.to_string())),
            None => Self::failed(action, &error.to_string()),
        }
    }
}

/// `executeAlphaSearchViaSubRequest`: has the upstream search that has Codex'
/// search.
async fn search_upstream(services: Services, request: JsonObject, action: Json) -> Settled {
    let body = match pass_through(&services.sub_request(), &HttpHeaders::new(), request).await {
        Ok(ok) => ok.body,
        Err(OperationError::Transport { error, .. } | OperationError::Internal(error)) => {
            return Settled::broken(action, &error);
        }
        Err(OperationError::Protocol { head, error }) => {
            return refused(action, head.status, BufferedHttpBody::Json(error));
        }
        Err(OperationError::Raw { head, body }) => return refused(action, head.status, body),
    };
    let BufferedHttpBody::Json(body) = body else {
        return Settled::failed(action, "OpenAI search upstream returned a non-JSON success body");
    };
    let Some(output) = text(&body, "output") else {
        return Settled::failed(action, "OpenAI search upstream response must include an output string");
    };
    let result = json!({ "type": "text_result", "url": "", "title": "OpenAI search output", "snippet": output });
    Settled::done(WebSearchCall {
        action,
        results: if output.is_empty() { Vec::new() } else { vec![result] },
        output_text: Some(output.to_owned()),
    })
}

/// The upstream that searches answered with an error.
fn refused(action: Json, status: u16, body: BufferedHttpBody) -> Settled {
    let error = match &body {
        BufferedHttpBody::Json(body) => body.get("error").filter(|error| error.as_object().is_some()),
        _ => None,
    };
    if let Some(message) = error.and_then(|error| text(error, "message")) {
        // It may be another Floway.
        if error.and_then(|error| text(error, "name")) == Some("UnsupportedLocalWebSearchFeatureError") {
            return Settled::done(unsupported_feature_call(action, message));
        }
        return Settled::failed(action, message);
    }
    let raw = match &body {
        BufferedHttpBody::Json(body) => body.stringify().unwrap_or_default(),
        BufferedHttpBody::Text(text) => text.clone(),
        BufferedHttpBody::Bytes(bytes) if !bytes.is_empty() => body_snippet(&body),
        BufferedHttpBody::Bytes(_) | BufferedHttpBody::None => String::new(),
    };
    Settled::failed(action, &format!("OpenAI search upstream returned HTTP {status}: {raw}"))
}

/// Runs `operations`, which are searches or a single one of another kind.
async fn search_locally(session: SearchSession, operations: Vec<Operation>) -> Result<WebSearchCall> {
    if operations.len() > 1 {
        return session.search_all(&operations).await;
    }
    let pages = session.fetch(&operations).await?;
    session.execute(&operations[0], &pages).await
}

pub struct WebSearch {
    services: Services,
    is_declared: bool,
    session: SearchSession,
    /// Whether an upstream searches.
    passes_through: bool,
    session_id: String,
    settings: JsonObject,
    includes_results: bool,
}

impl WebSearch {
    /// `None` if the upstream searches itself, or nothing has to do with it.
    pub async fn prepare(attempt: Attempt<'_>, payload: &JsonObject) -> Result<Option<Self>, OperationError> {
        let model = &attempt.candidate.model;
        let is_native = pick_target(&TARGETS, model.endpoints) == Some(Protocol::OpenAiResponses);
        if is_native && model.options.openai_responses_web_search != Support::Shim {
            return Ok(None);
        }
        let mut declared = None;
        for (path, tool) in tool_entries(payload).filter(|(_, tool)| is_declaration(tool)) {
            check(tool).map_err(|(message, field)| refusal(path, message, field))?;
            declared = Some(tool);
        }
        if declared.is_none() && !input(payload).iter().any(|item| kind(item) == ITEM) {
            return Ok(None);
        }

        let services = attempt.services.clone();
        let config = services.web_search.config().await.map_err(OperationError::Internal)?;
        let passes_through = config.passthrough_open_ai_search.enabled;
        let includes = |name: &str| {
            let include = payload.get("include").and_then(Json::as_array).unwrap_or_default();
            include.iter().any(|entry| entry.as_str() == Some(name))
        };
        let mut settings = JsonObject::new();
        for name in SETTINGS {
            if let Some(value) = declared.and_then(|declared| declared.get(name)) {
                settings.set(name, value.clone());
            }
        }
        let session = SearchSession::new(
            services.web_search.clone(),
            &services.caller.api_key.id,
            filters(declared),
            includes("web_search_call.action.sources"),
            None,
        );
        Ok(Some(Self {
            services,
            is_declared: declared.is_some(),
            session,
            passes_through,
            session_id: uuid(),
            settings,
            includes_results: includes("web_search_call.results"),
        }))
    }

    /// `planShimSlot`: what to say of `call` at once, or else the work it is.
    fn plan(&self, call: &Call<'_>) -> Result<Settled, impl Future<Output = Settled> + Send + use<>> {
        let done = |call| Ok(Settled::done(call));
        if call.iteration > ITERATION_CAP {
            return done(schema_error_call(
                "tool budget exhausted",
                "Tool call budget exhausted",
                &format!(
                    "Web search iteration limit ({ITERATION_CAP}) reached. Further web_search calls in this response will return this same error. Summarize what you have already learned, and continue the task using other available tools (shell, file inspection, prior knowledge) or directly answer based on what you've gathered."
                ),
            ));
        }
        let commands = call.arguments.clone().unwrap_or_default();
        let operations = Operation::parse(call.arguments.as_ref()).unwrap_or_default();
        if operations.is_empty() {
            return done(schema_error_call(
                "malformed shim call arguments",
                "Malformed arguments",
                "Error: arguments must be a JSON object with sub-property arrays (search_query[], open[], find[]).",
            ));
        }
        let action = planned_action(&operations, &commands);
        if !self.passes_through {
            if let Err(unsupported) = assert_local_web_search_support(&commands) {
                let action = unknown_action(&commands);
                return done(unsupported_feature_call(action, &unsupported.to_string()));
            }
            let is_search = |operation: &Operation| matches!(operation, Operation::Search { error: None, .. });
            if operations.len() > 1 && !operations.iter().all(is_search) {
                let name = call.name;
                return done(schema_error_call(
                    "ambiguous shim call",
                    "Ambiguous tool call",
                    &format!(
                        "Error: ambiguous `{name}` tool call — each function_call maps to one web_search_call. \
                         Multiple `search_query` entries are fine (they collapse into one search). \
                         For `open`/`find`, or any mix of kinds, split into one call per `open[]` entry, `find[]` entry, or `search_query[]` batch."
                    ),
                ));
            }
        }

        let mut session = self.session.clone();
        session.response_length = ResponseLength::read(commands.get("response_length"));
        let request = self.passes_through.then(|| {
            json_object! {
                "id": self.session_id.as_str(),
                "input": call.input.clone(),
                "commands": commands,
                "settings": self.settings.clone(),
            }
        });
        let services = self.services.clone();
        Err(async move {
            if let Some(request) = request {
                return search_upstream(services, request, action).await;
            }
            match search_locally(session, operations).await {
                Ok(call) => Settled::done(call),
                Err(error) => Settled::broken(action, &error),
            }
        })
    }
}

impl HostedTool for WebSearch {
    fn base_name(&self) -> &'static str {
        TOOL_NAME
    }

    fn declared_as(&self) -> &'static [&'static str] {
        if self.is_declared {
            &WEB_SEARCH_HOSTED_TYPE_NAMES
        } else {
            &[]
        }
    }

    /// <https://github.com/openai/openai-python/blob/main/src/openai/types/responses/web_search_tool.py>
    fn canonical(&self, declaration: &Json) -> Json {
        let mut canonical = declaration.as_object().cloned().unwrap_or_default();
        for (name, default) in [
            ("search_context_size", Json::from(DEFAULT_CONTEXT_SIZE)),
            ("search_content_types", vec![Json::from("text")].into()),
            ("return_token_budget", "default".into()),
        ] {
            if canonical.get(name).is_none_or(Json::is_null) {
                canonical.set(name, default);
            }
        }
        canonical.into()
    }

    fn function(&self, canonical: &Json, name: &str) -> Json {
        let mut description = "Accesses OpenAI web search through text and image search, page navigation, screenshots, finance, weather, sports, and time operations. Multiple sub-property arrays may be populated in one call to dispatch several operations in parallel.".to_owned();
        if let Some(location) = canonical.get("user_location").and_then(describe_location) {
            description += &format!(
                " Default user location: {location}. Use this as the default when the user asks about local information without specifying a location."
            );
        }
        json!({
            "type": "function",
            "name": name,
            "description": description,
            "parameters": PARAMETERS.clone(),
            "strict": false,
        })
    }

    fn expand(&self, item: &Json, replay: Option<&Json>) -> Result<Option<Expansion>> {
        (kind(item) == ITEM).then(|| expand(item, replay)).transpose()
    }

    fn start(&self, call: Call<'_>) -> Result<Slot> {
        // The search starts at once, while the model goes on.
        let settled = match self.plan(&call) {
            Ok(settled) => async move { Ok(settled) }.boxed(),
            Err(work) => {
                let task = AbortOnDropHandle::new(self.services.runtime().spawn(work));
                async move { task.await.map_err(|error| anyhow!(error)) }.boxed()
            }
        };
        let includes_results = self.includes_results;
        let run = async move {
            let Settled { call, has_failed } = settled.await?;
            let status = if has_failed { "failed" } else { "completed" };
            Ok(Progress::Done(Outcome {
                item: json_object! {
                    "type": ITEM,
                    "status": status,
                    "action": call.action.clone(),
                    "results"?: includes_results.then(|| call.results.clone()),
                },
                end_events: &["response.web_search_call.completed"],
                replay: to_json(&call),
            }))
        };
        Ok(Slot {
            id: random_id(GeneratedItem::WebSearchCall),
            kind: ITEM,
            start_events: [
                "response.web_search_call.in_progress",
                "response.web_search_call.searching",
            ],
            run: stream::once(run).boxed(),
        })
    }
}
