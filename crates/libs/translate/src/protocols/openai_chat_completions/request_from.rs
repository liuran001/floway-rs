//! Port of `as-source/{input-to,conversation-turns}.ts`.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use floway_json::{Json, SpilledTextError, Text};

use super::turn::{call_body, call_ids, legacy_call};
use crate::compose::{Reading, TurnSlot};
use crate::error::TranslateError;
use crate::ir::input::{
    AssistantItem, AssistantPart, Call, CallInput, ClientItem, CustomToolFormat, InputTurn, Media, OutputFormat,
    OutputFormatKind, Part, RequestHeader, Settings, Tool, ToolChoice, ToolKind, ToolOutput, ToolResult, ToolSelector,
};
use crate::shared::{array, kind, present, string};

fn text(value: &Json, key: &str) -> Text {
    value
        .get(key)
        .and_then(Json::as_text)
        .cloned()
        .unwrap_or_else(|| "".into())
}

fn role(message: &Json) -> &str {
    message.get("role").and_then(Json::as_str).unwrap_or("undefined")
}

/// What a request's messages have to know of each other.
struct Conversation {
    /// A `tool` message does not state the kind of call it answers.
    call_kinds: HashMap<String, ToolKind>,
    /// By message, of `function_call`s and what answers them: those correlate
    /// by name and order.
    legacy_ids: Vec<Option<String>>,
}

impl Conversation {
    fn new(messages: &[Json]) -> Self {
        let calls = || {
            let assistants = messages.iter().filter(|message| role(message) == "assistant");
            assistants.flat_map(|message| array(message, "tool_calls"))
        };
        let call_kinds = calls().filter_map(|call| {
            let is_custom = kind(call) == "custom";
            let kind = if is_custom {
                ToolKind::Custom
            } else {
                ToolKind::Function
            };
            Some((string(call, "id")?, kind))
        });
        // Ids that come later too, so that none made up here meets one.
        let mut claimed: HashSet<String> = calls().filter_map(|call| string(call, "id")).collect();
        let mut names = HashMap::<String, Occurrences>::new();
        let legacy_ids = messages.iter().map(|message| {
            let is_call = role(message) == "assistant";
            let name = match is_call {
                true => string(legacy_call(message)?, "name")?,
                false if role(message) == "function" => string(message, "name")?,
                false => return None,
            };
            let base = format!("legacy__{name}__");
            let known = names.entry(name).or_default();
            let count = if is_call { &mut known.calls } else { &mut known.results };
            let occurrence = *count;
            *count += 1;
            if let Some(id) = known.ids.get(occurrence) {
                return Some(id.clone());
            }
            let base = format!("{base}{occurrence}");
            let suffixed = (1..).map(|suffix| format!("{base}_{suffix}"));
            let id = std::iter::once(base.clone())
                .chain(suffixed)
                .find(|id| !claimed.contains(id))?;
            claimed.insert(id.clone());
            known.ids.push(id.clone());
            Some(id)
        });
        Self {
            legacy_ids: legacy_ids.collect(),
            call_kinds: call_kinds.collect(),
        }
    }
}

/// The legacy calls and results of one name.
#[derive(Default)]
struct Occurrences {
    ids: Vec<String>,
    calls: usize,
    results: usize,
}

fn user_part(part: &Json) -> Result<Part, TranslateError> {
    let body = part.get(kind(part)).unwrap_or(&Json::Null);
    match kind(part) {
        "text" => Ok(Part::Text(text(part, "text"))),
        "image_url" => Ok(Part::Image {
            image: Media::Url {
                url: text(body, "url"),
                media_type: None,
            },
            detail: body.get("detail").cloned(),
        }),
        "input_audio" => {
            let format = string(body, "format");
            Ok(Part::Audio {
                media_type: format!("audio/{}", format.as_deref().unwrap_or("undefined")),
                data: text(body, "data"),
            })
        }
        "file" => {
            let file = match (body.get("file_id"), body.get("file_data")) {
                (Some(id), _) => Media::File(id.clone()),
                (None, Some(_)) => Media::Data(text(body, "file_data")),
                (None, None) => {
                    return Err(TranslateError::input(
                        "A Chat Completions file part requires 'file_id' or 'file_data'.",
                    ));
                }
            };
            Ok(Part::File {
                file,
                filename: body.get("filename").cloned(),
            })
        }
        other => Err(TranslateError::input(format!(
            "Invalid '{other}' content part. Only 'text', 'image_url', 'input_audio', and 'file' are supported."
        ))),
    }
}

fn assistant_items(message: &Json, legacy_id: Option<String>) -> Result<Vec<AssistantItem>, TranslateError> {
    let content = present(message.get("content"));
    let refusal = present(message.get("refusal"));
    let legacy = legacy_call(message);
    let calls = array(message, "tool_calls");

    let mut parts: Vec<AssistantPart> = match content.and_then(Json::as_text) {
        Some(text) => vec![AssistantPart::Text(text.clone())],
        None => array(message, "content")
            .iter()
            .map(|part| match kind(part) {
                "text" => AssistantPart::Text(text(part, "text")),
                _ => AssistantPart::Refusal(text(part, "refusal")),
            })
            .collect(),
    };
    // Null says that a message is empty, unless there is something else in it.
    let is_empty = match content {
        Some(content) => content.as_array().is_some_and(<[Json]>::is_empty),
        None => refusal.is_none() && calls.is_empty() && legacy.is_none(),
    };
    if is_empty {
        parts = vec![AssistantPart::Text("".into())];
    } else if refusal.is_some() {
        parts.push(AssistantPart::Refusal(text(message, "refusal")));
    }
    let mut items = Vec::new();
    if !parts.is_empty() {
        items.push(AssistantItem::Message(parts));
    }

    let arguments = |body: &Json| match body.get("arguments").and_then(Json::as_text) {
        None => Ok(None),
        Some(Text::Inline(arguments)) => Ok(Some(arguments.to_string())),
        Some(Text::Lazy(_)) => Err(SpilledTextError),
    };
    if let Some(call) = legacy {
        items.push(AssistantItem::Call(Call {
            call_id: legacy_id,
            name: string(call, "name").unwrap_or_default(),
            namespace: None,
            input: CallInput::Function(arguments(call)?),
        }));
    }
    for call in calls {
        let body = call_body(call);
        items.push(AssistantItem::Call(Call {
            call_id: string(call, "id"),
            name: string(body, "name").unwrap_or_default(),
            namespace: None,
            input: match kind(call) {
                "custom" => CallInput::Custom(text(body, "input")),
                _ => CallInput::Function(arguments(body)?),
            },
        }));
    }
    Ok(items)
}

fn system_texts(message: &Json) -> Result<Vec<Text>, TranslateError> {
    if let Some(text) = message.get("content").and_then(Json::as_text) {
        return Ok((!text.is_empty()).then(|| text.clone()).into_iter().collect());
    }
    let parts = array(message, "content").iter();
    parts
        .map(|part| match kind(part) {
            "text" => Ok(text(part, "text")),
            other => Err(TranslateError::input(format!(
                "Invalid '{other}' content part in system or developer message. Only 'text' content parts are \
                 supported in system messages on this model."
            ))),
        })
        .collect()
}

fn tool_output(message: &Json) -> ToolOutput {
    match message.get("content") {
        Some(Json::Text(text)) => ToolOutput::Text(text.clone()),
        Some(Json::Array(parts)) => {
            ToolOutput::Parts(parts.iter().map(|part| Part::Text(text(part, "text"))).collect())
        }
        _ => ToolOutput::Text("".into()),
    }
}

fn client_item(message: &Json, index: usize, conversation: &Conversation) -> Result<ClientItem, TranslateError> {
    let result = |call_id: Option<String>, tool_kind| {
        ClientItem::ToolResult(ToolResult {
            call_id,
            name: None,
            output: tool_output(message),
            tool_kind,
            is_error: None,
            answered: None,
        })
    };
    match role(message) {
        role @ ("system" | "developer") => Ok(ClientItem::System {
            developer: role == "developer",
            content: system_texts(message)?,
        }),
        "user" => Ok(ClientItem::User(match present(message.get("content")) {
            None => vec![Part::Text("".into())],
            Some(Json::Text(text)) => vec![Part::Text(text.clone())],
            Some(content) => {
                let parts = content.as_array().unwrap_or_default();
                parts.iter().map(user_part).collect::<Result<_, _>>()?
            }
        })),
        "tool" => {
            let id = string(message, "tool_call_id").filter(|id| !id.is_empty());
            let id = id.ok_or_else(|| {
                TranslateError::input("Missing required field 'tool_call_id' on a 'tool' role message.")
            })?;
            let kind = conversation.call_kinds.get(&id).copied();
            Ok(result(Some(id), kind))
        }
        "function" => Ok(result(conversation.legacy_ids[index].clone(), None)),
        other => Err(TranslateError::input(format!("Invalid role '{other}'."))),
    }
}

fn selector(kind: ToolKind, body: &Json) -> ToolSelector {
    ToolSelector {
        kind,
        name: string(body, "name").unwrap_or_default(),
        namespace: None,
    }
}

fn function_tool(function: &Json) -> Tool {
    Tool {
        selector: selector(ToolKind::Function, function),
        description: function.get("description").cloned(),
        parameters: function.get("parameters").cloned(),
        strict: present(function.get("strict")).cloned(),
        format: None,
    }
}

fn tool(tool: &Json) -> Tool {
    let body = call_body(tool);
    if kind(tool) != "custom" {
        return function_tool(body);
    }
    let format = body.get("format").map(|format| match kind(format) {
        "text" => CustomToolFormat::Text,
        "grammar" => {
            let grammar = format.get("grammar").unwrap_or(&Json::Null);
            CustomToolFormat::Grammar {
                definition: string(grammar, "definition").unwrap_or_default(),
                syntax: string(grammar, "syntax").unwrap_or_default(),
            }
        }
        _ => CustomToolFormat::Unrecognized(format.clone()),
    });
    Tool {
        selector: selector(ToolKind::Custom, body),
        description: body.get("description").cloned(),
        parameters: None,
        strict: None,
        format,
    }
}

fn allowed_tool(selection: &Json) -> Result<ToolSelector, TranslateError> {
    let kind = match kind(selection) {
        "function" => Some(ToolKind::Function),
        "custom" => Some(ToolKind::Custom),
        _ => None,
    };
    let body = call_body(selection);
    kind.filter(|_| string(body, "name").is_some())
        .map(|kind| selector(kind, body))
        .ok_or_else(|| {
            TranslateError::input("Cannot translate an allowed_tools selector that is not a function or custom tool.")
        })
}

fn tool_choice(choice: &Json) -> Result<ToolChoice, TranslateError> {
    if let Some(choice) = choice.as_str() {
        return match choice {
            "auto" => Ok(ToolChoice::Auto),
            "none" => Ok(ToolChoice::None),
            "required" => Ok(ToolChoice::Required),
            _ => Err(TranslateError::input(format!(
                "Cannot translate OpenAI Chat Completions tool choice '{choice}'."
            ))),
        };
    }
    match kind(choice) {
        "allowed_tools" => {
            let allowed = choice.get("allowed_tools").unwrap_or(&Json::Null);
            let mode = allowed.get("mode").and_then(Json::as_str).unwrap_or("undefined");
            if !matches!(mode, "auto" | "required") {
                return Err(TranslateError::input(format!(
                    "Cannot translate allowed_tools mode '{mode}'."
                )));
            }
            Ok(ToolChoice::Allowed {
                required: mode == "required",
                tools: array(allowed, "tools")
                    .iter()
                    .map(allowed_tool)
                    .collect::<Result<_, _>>()?,
            })
        }
        "custom" => Ok(ToolChoice::Tool(selector(ToolKind::Custom, call_body(choice)))),
        _ => Ok(ToolChoice::Tool(selector(ToolKind::Function, call_body(choice)))),
    }
}

fn tools(payload: &Json) -> Result<(Vec<Tool>, Option<ToolChoice>), TranslateError> {
    let tools = match present(payload.get("tools")) {
        Some(_) => array(payload, "tools").iter().map(tool).collect(),
        None => array(payload, "functions").iter().map(function_tool).collect(),
    };
    let choice = match (present(payload.get("tool_choice")), legacy_call(payload)) {
        (Some(choice), _) => Some(tool_choice(choice)?),
        (None, Some(name)) if name.as_object().is_some() => Some(ToolChoice::Tool(selector(ToolKind::Function, name))),
        (None, legacy) => legacy.map(tool_choice).transpose()?,
    };
    Ok((tools, choice))
}

fn output_format(payload: &Json) -> Option<OutputFormat> {
    let format = present(payload.get("response_format"))?;
    let name = string(format, "type")?;
    if name != "json_schema" {
        return Some(OutputFormat::new(OutputFormatKind::Named(name)));
    }
    let schema = format.get("json_schema").unwrap_or(&Json::Null);
    let field = |key| schema.get(key).cloned();
    Some(OutputFormat {
        kind: OutputFormatKind::JsonSchema,
        name: field("name"),
        description: field("description"),
        schema: field("schema"),
        strict: field("strict"),
    })
}

fn settings(payload: &Json) -> Result<Settings, TranslateError> {
    let stated = |key| payload.get(key).cloned();
    let field = |key| present(payload.get(key)).cloned();
    for (key, expected) in [("prompt_cache_options", "an object"), ("user", "a string")] {
        if payload.get(key).is_some_and(Json::is_null) {
            return Err(TranslateError::input(format!(
                "Invalid '{key}': expected {expected} when present."
            )));
        }
    }
    Ok(Settings {
        stream: payload.get("stream") == Some(&Json::Bool(true)),
        temperature: stated("temperature"),
        top_p: stated("top_p"),
        stop: field("stop").map(|stop| match stop {
            Json::Array(stop) => stop.to_vec(),
            stop => vec![stop],
        }),
        seed: field("seed"),
        max_visible_output_tokens: stated("max_tokens"),
        max_output_tokens: stated("max_completion_tokens"),
        output_format: output_format(payload),
        metadata: field("metadata"),
        store: stated("store"),
        service_tier: field("service_tier"),
        parallel_tool_calls: stated("parallel_tool_calls"),
        reasoning_effort: field("reasoning_effort"),
        verbosity: field("verbosity"),
        prompt_cache_key: stated("prompt_cache_key"),
        prompt_cache_retention: stated("prompt_cache_retention"),
        prompt_cache_options: stated("prompt_cache_options"),
        safety_identifier: stated("safety_identifier"),
        user: stated("user"),
        logprobs: stated("logprobs"),
        top_logprobs: stated("top_logprobs"),
        choice_count: field("n"),
        presence_penalty: stated("presence_penalty"),
        frequency_penalty: stated("frequency_penalty"),
        ..Settings::default()
    })
}

pub(super) fn read(payload: &Json) -> Result<Reading<'_>, TranslateError> {
    let messages = array(payload, "messages");
    let conversation = Rc::new(Conversation::new(messages));
    let settings = settings(payload)?;
    let (tools, tool_choice) = tools(payload)?;

    let mut slots = Vec::new();
    let mut start = 0;
    // Every assistant message is a turn of its own.
    let is_client = |message: &Json| role(message) != "assistant";
    for run in messages.chunk_by(|left, right| is_client(left) && is_client(right)) {
        let first = start;
        start += run.len();
        let conversation = conversation.clone();
        slots.push(if is_client(&run[0]) {
            TurnSlot::Client(Box::new(move || {
                let messages = run.iter().enumerate();
                let items = messages.map(|(index, message)| client_item(message, first + index, &conversation));
                Ok(vec![InputTurn::Client(items.collect::<Result<_, _>>()?)])
            }))
        } else {
            TurnSlot::Assistant {
                turn: run[0].clone(),
                call_ids: call_ids(&run[0]),
                turns: Box::new(move || {
                    let items = assistant_items(&run[0], conversation.legacy_ids[first].clone())?;
                    Ok(vec![InputTurn::Assistant(items)])
                }),
            }
        });
    }
    Ok(Reading {
        request: RequestHeader {
            settings,
            tools,
            tool_choice,
        },
        turns: slots,
    })
}
