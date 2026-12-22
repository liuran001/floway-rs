//! Port of `as-source/{input-to,conversation-turns,allowed-tools,programmatic-tooling}.ts`.

use floway_json::{Json, SpilledTextError, Text};
use floway_protocols::common::interpolate;
use floway_protocols::openai_responses::is_assistant_input_item;
use indexmap::IndexMap;

use super::turn::is_call;
use crate::compose::{Reading, TurnSlot};
use crate::error::TranslateError;
use crate::ir::input::{
    AssistantItem, AssistantPart, Call, CallInput, ClientItem, CustomToolFormat, InputTurn, Media, OutputFormat,
    OutputFormatKind, Part, RequestHeader, Settings, Tool, ToolChoice, ToolKind, ToolOutput, ToolResult, ToolSelector,
};
use crate::lowering::{agent_message, standalone_tool_output};
use crate::shared::{array, kind, present, string};

fn role(message: &Json) -> &str {
    message.get("role").and_then(Json::as_str).unwrap_or("undefined")
}

fn field_text(value: &Json, key: &str) -> Text {
    let text = value.get(key).and_then(Json::as_text);
    text.cloned().unwrap_or_else(|| "".into())
}

/// The field if it is text, which may be spilled.
fn stated_text<'j>(value: &'j Json, key: &str) -> Option<&'j Text> {
    value.get(key).and_then(Json::as_text)
}

fn file_id(part: &Json) -> Option<Media> {
    let id = part.get("file_id").filter(|id| id.as_str().is_some());
    id.cloned().map(Media::File)
}

fn url(part: &Json, key: &str) -> Option<Media> {
    stated_text(part, key).map(|url| Media::Url {
        url: url.clone(),
        media_type: None,
    })
}

/// An image or a file, which messages and tool results have alike.
fn attachment(part: &Json) -> Result<Option<Part>, TranslateError> {
    Ok(match kind(part) {
        "input_image" => {
            let image = url(part, "image_url").or_else(|| file_id(part));
            let image = image.ok_or_else(|| {
                TranslateError::input("An OpenAI Responses input_image requires image_url or file_id.")
            })?;
            let detail = present(part.get("detail")).cloned();
            Some(Part::Image { image, detail })
        }
        "input_file" => {
            let data = || stated_text(part, "file_data").cloned().map(Media::Data);
            let file = file_id(part).or_else(|| url(part, "file_url")).or_else(data);
            let file = file.ok_or_else(|| {
                TranslateError::input("An OpenAI Responses input_file requires file_id, file_url, or file_data.")
            })?;
            let filename = part.get("filename").filter(|name| name.as_str().is_some()).cloned();
            Some(Part::File { file, filename })
        }
        _ => None,
    })
}

fn invalid_part(part: &Json) -> TranslateError {
    let kind = kind(part);
    TranslateError::input(format!(
        "Invalid '{kind}' content part. Only 'input_text', 'input_image', and 'input_file' are supported."
    ))
}

fn user_part(part: &Json) -> Result<Part, TranslateError> {
    match kind(part) {
        "input_text" | "output_text" => Ok(Part::Text(field_text(part, "text"))),
        "input_audio" => Err(TranslateError::input(
            "Codex input_audio references require a native OpenAI Responses upstream.",
        )),
        _ => attachment(part)?.ok_or_else(|| invalid_part(part)),
    }
}

/// Any other part of a tool's output that has a text is one.
fn output_part(part: &Json) -> Result<Part, TranslateError> {
    if kind(part) == "input_audio" {
        return Err(TranslateError::input(
            "Codex input_audio tool outputs require a native OpenAI Responses upstream.",
        ));
    }
    if let Some(attachment) = attachment(part)? {
        return Ok(attachment);
    }
    let text = stated_text(part, "text").cloned();
    text.map(Part::Text).ok_or_else(|| invalid_part(part))
}

fn user_parts(content: &[Json]) -> Result<Vec<Part>, TranslateError> {
    content.iter().map(user_part).collect()
}

fn user_content(message: &Json) -> Result<Vec<Part>, TranslateError> {
    match stated_text(message, "content") {
        Some(text) if text.is_empty() => Ok(Vec::new()),
        Some(text) => Ok(vec![Part::Text(text.clone())]),
        None => user_parts(array(message, "content")),
    }
}

fn system_content(message: &Json) -> Result<Vec<Text>, TranslateError> {
    if let Some(text) = stated_text(message, "content") {
        return Ok((!text.is_empty()).then(|| text.clone()).into_iter().collect());
    }
    let parts = array(message, "content").iter();
    parts
        .map(|part| match kind(part) {
            "input_text" | "output_text" => Ok(field_text(part, "text")),
            other => {
                let role = role(message);
                Err(TranslateError::input(format!(
                    "Invalid '{other}' content part in {role} message. Only 'input_text' content parts are supported in \
                     {role} messages on this model."
                )))
            }
        })
        .collect()
}

/// An assistant's message keeps its turn even when it says nothing, so that
/// what the client says before and after it stays apart.
fn assistant_content(message: &Json) -> Result<Vec<AssistantPart>, TranslateError> {
    if let Some(text) = stated_text(message, "content") {
        return Ok(vec![AssistantPart::Text(text.clone())]);
    }
    let parts = array(message, "content").iter();
    parts
        .map(|part| match kind(part) {
            "input_text" | "output_text" => Ok(AssistantPart::Text(field_text(part, "text"))),
            "refusal" => Ok(AssistantPart::Refusal(field_text(part, "refusal"))),
            other => Err(TranslateError::input(format!(
                "Cannot translate {other} assistant content."
            ))),
        })
        .collect()
}

fn tool_output(item: &Json) -> Result<ToolOutput, TranslateError> {
    match stated_text(item, "output") {
        Some(text) => Ok(ToolOutput::Text(text.clone())),
        None => {
            let parts = array(item, "output").iter().map(output_part);
            Ok(ToolOutput::Parts(parts.collect::<Result<_, _>>()?))
        }
    }
}

fn unsupported(item: &Json) -> TranslateError {
    fn without_spilled(value: &Json) -> Json {
        match value {
            Json::Text(Text::Lazy(_)) => "<lazy-text>".into(),
            Json::Array(items) => items.iter().map(without_spilled).collect::<Vec<_>>().into(),
            Json::Object(entries) => {
                Json::object(entries.iter().map(|(key, value)| (key.clone(), without_spilled(value))))
            }
            value => value.clone(),
        }
    }
    match without_spilled(item).stringify() {
        Ok(item) => TranslateError::input(format!("Invalid input item: {item}")),
        Err(error) => error.into(),
    }
}

fn reject_program_caller(item: &Json) -> Result<(), TranslateError> {
    match item.get("caller") {
        Some(caller) if kind(caller) == "program" => Err(TranslateError::input(format!(
            "Cannot translate {} '{}' with a program caller.",
            kind(item),
            interpolate(item.get("call_id")),
        ))),
        _ => Ok(()),
    }
}

fn assistant_item(item: &Json) -> Result<Option<AssistantItem>, TranslateError> {
    reject_program_caller(item)?;
    let call = |input| {
        AssistantItem::Call(Call {
            call_id: string(item, "call_id"),
            name: string(item, "name").unwrap_or_default(),
            namespace: string(item, "namespace"),
            input,
        })
    };
    Ok(match kind(item) {
        "message" => Some(AssistantItem::Message(assistant_content(item)?)),
        "reasoning" => {
            let texts = |key| {
                let texts = array(item, key).iter().map(|part| field_text(part, "text"));
                let texts: Vec<Text> = texts.filter(|text| !text.is_empty()).collect();
                (!texts.is_empty()).then_some(texts)
            };
            let (summary, content) = (texts("summary"), texts("content"));
            // Without a text there is nothing any target could be told.
            (summary.is_some() || content.is_some()).then_some(AssistantItem::Reasoning {
                id: None,
                summary,
                content,
            })
        }
        "function_call" => Some(call(CallInput::Function(match stated_text(item, "arguments") {
            None => None,
            Some(Text::Inline(arguments)) => Some(arguments.to_string()),
            Some(Text::Lazy(_)) => return Err(SpilledTextError.into()),
        }))),
        "custom_tool_call" => Some(call(CallInput::Custom(field_text(item, "input")))),
        _ => return Err(unsupported(item)),
    })
}

/// `index` is the item's in the input.
fn client_item(item: &Json, index: usize) -> Result<Option<ClientItem>, TranslateError> {
    reject_program_caller(item)?;
    let result = |tool_kind| -> Result<_, TranslateError> {
        let is_incomplete = item.get("status").and_then(Json::as_str) == Some("incomplete");
        Ok(Some(ClientItem::ToolResult(ToolResult {
            call_id: string(item, "call_id"),
            name: None,
            output: tool_output(item)?,
            tool_kind: Some(tool_kind),
            is_error: is_incomplete.then_some(true),
            answered: None,
        })))
    };
    match kind(item) {
        "message" => match role(item) {
            "user" => Ok(Some(ClientItem::User(user_content(item)?))),
            role @ ("system" | "developer") => Ok(Some(ClientItem::System {
                developer: role == "developer",
                content: system_content(item)?,
            })),
            role => Err(TranslateError::input(format!(
                "Invalid role '{role}' in input message."
            ))),
        },
        "agent_message" => Ok(Some(ClientItem::User(user_parts(&agent_message::content(item)?)?))),
        "function_call_output" if present(item.get("call_id")).is_none() => {
            let content = standalone_tool_output::content(item, index)?;
            Ok(Some(ClientItem::User(user_parts(&content)?)))
        }
        "function_call_output" => result(ToolKind::Function),
        "custom_tool_call_output" => result(ToolKind::Custom),
        // Tools declared late are part of the request, not of what is said.
        "additional_tools" | "tool_search_output" => Ok(None),
        _ => Err(unsupported(item)),
    }
}

/// `toolInventories`: what a request declares, first and in its input.
fn inventories(payload: &Json) -> impl Iterator<Item = &Json> + Clone {
    let late = array(payload, "input").iter();
    let late = late.filter(|item| matches!(kind(item), "additional_tools" | "tool_search_output"));
    array(payload, "tools")
        .iter()
        .chain(late.flat_map(|item| array(item, "tools")))
}

fn reject_programmatic(payload: &Json) -> Result<(), TranslateError> {
    fn any(tool: &Json, is: fn(&Json) -> bool) -> bool {
        is(tool) || array(tool, "tools").iter().any(|tool| any(tool, is))
    }
    let has_program = |tool: &Json| {
        any(tool, |tool| {
            kind(tool) == "programmatic_tool_calling"
                || array(tool, "allowed_callers")
                    .iter()
                    .any(|caller| caller.as_str() == Some("programmatic"))
        })
    };
    let is_deferred = |tool: &Json| any(tool, |tool| tool.get("defer_loading") == Some(&Json::Bool(true)));
    let choice = payload.get("tool_choice").unwrap_or(&Json::Null);
    if inventories(payload).any(has_program) || kind(choice) == "programmatic_tool_calling" {
        return Err(TranslateError::input(
            "Programmatic OpenAI Responses tooling cannot be translated.",
        ));
    }
    if inventories(payload).any(is_deferred) {
        return Err(TranslateError::input(
            "Deferred OpenAI Responses tooling cannot be translated.",
        ));
    }
    Ok(())
}

fn tool_kind(value: &Json) -> Option<ToolKind> {
    match kind(value) {
        "function" => Some(ToolKind::Function),
        "custom" => Some(ToolKind::Custom),
        _ => None,
    }
}

fn callable(tool: &Json, tool_kind: ToolKind, group: Option<&Json>) -> Tool {
    let name = string(tool, "name").unwrap_or_default();
    let is_function = tool_kind == ToolKind::Function;
    let description = present(tool.get("description")).cloned();
    let grammar = |format: &Json| {
        Some(CustomToolFormat::Grammar {
            definition: string(format, "definition")?,
            syntax: string(format, "syntax")?,
        })
    };
    let format = present(tool.get("format")).filter(|_| !is_function);
    Tool {
        selector: ToolSelector {
            kind: tool_kind,
            name,
            namespace: string(
                group.unwrap_or(tool),
                if group.is_some() { "name" } else { "namespace" },
            ),
        },
        description: match group.and_then(|group| group.get("description")).and_then(Json::as_str) {
            // What a group says of itself holds for each of its tools.
            Some(shared) if !shared.is_empty() => {
                let own = description.as_ref().and_then(Json::as_str);
                Some(match own.filter(|own| !own.is_empty()) {
                    Some(own) => format!("{shared}\n\n{own}").into(),
                    None => shared.into(),
                })
            }
            _ => description,
        },
        parameters: present(tool.get("parameters")).filter(|_| is_function).cloned(),
        strict: present(tool.get("strict")).filter(|_| is_function).cloned(),
        format: format.map(|format| match kind(format) {
            "text" => CustomToolFormat::Text,
            "grammar" => grammar(format).unwrap_or_else(|| CustomToolFormat::Unrecognized(format.clone())),
            _ => CustomToolFormat::Unrecognized(format.clone()),
        }),
    }
}

/// The tools of a request. Codex declares some again and again. The last
/// declaration counts, in the place of the first, so that a prompt cache still
/// finds what precedes it.
fn declarations(payload: &Json) -> Result<Vec<Tool>, TranslateError> {
    let mut tools = IndexMap::new();
    let mut declare = |tool: Tool| tools.insert(tool.selector.clone(), tool);
    for tool in inventories(payload) {
        if let Some(kind) = tool_kind(tool) {
            declare(callable(tool, kind, None));
        } else if kind(tool) == "namespace" {
            for child in array(tool, "tools") {
                let kind = tool_kind(child).ok_or_else(|| {
                    TranslateError::input(format!(
                        "Cannot translate non-callable child in namespace '{}'.",
                        interpolate(tool.get("name"))
                    ))
                })?;
                declare(callable(child, kind, Some(tool)));
            }
        } else {
            return Err(TranslateError::input(format!(
                "Cannot translate OpenAI Responses tool type '{}'.",
                kind(tool)
            )));
        }
    }
    Ok(tools.into_values().collect())
}

/// The tool a name selects, which may be qualified by the tool's group.
fn selection(kind: ToolKind, name: String, tools: &[Tool]) -> Result<ToolSelector, TranslateError> {
    let plain = ToolSelector {
        kind,
        name,
        namespace: None,
    };
    if tools.iter().any(|tool| tool.selector == plain) {
        return Ok(plain);
    }
    let mut qualified = tools.iter().map(|tool| &tool.selector).filter(|tool| {
        let qualifies = |group: &String| {
            [".", "__"]
                .iter()
                .any(|separator| plain.name == format!("{group}{separator}{}", tool.name))
        };
        tool.kind == kind && tool.namespace.as_ref().is_some_and(qualifies)
    });
    match (qualified.next(), qualified.next()) {
        (None, _) => Ok(plain),
        (Some(tool), None) => Ok(tool.clone()),
        _ => Err(TranslateError::input(format!(
            "Cannot translate ambiguous tool selector '{}'.",
            plain.name
        ))),
    }
}

/// What an entry of `allowed_tools` selects: a tool, or all of a group.
fn allowed(payload: &Json, selector: &Json, tools: &[Tool]) -> Result<Vec<ToolSelector>, TranslateError> {
    let name = string(selector, "name");
    let has_more = || {
        let mut keys = selector.as_object().into_iter().flat_map(|selector| selector.keys());
        keys.any(|key| key != "type" && key != "name")
    };
    if kind(selector) != "namespace" {
        return match (tool_kind(selector), name) {
            (Some(kind), Some(name)) if !has_more() => Ok(vec![selection(kind, name, tools)?]),
            _ => Err(TranslateError::input(
                "Cannot translate an allowed_tools selector that is not a function or custom tool.",
            )),
        };
    }
    let Some(name) = name.filter(|_| !has_more()) else {
        return Err(TranslateError::input("Cannot translate namespace selector extensions."));
    };
    if !inventories(payload).any(|tool| kind(tool) == "namespace" && string(tool, "name").as_ref() == Some(&name)) {
        return Err(TranslateError::input(format!(
            "Cannot translate group selector '{name}' without a matching declaration."
        )));
    }
    let selectors = tools.iter().map(|tool| &tool.selector);
    Ok(selectors
        .filter(|tool| tool.namespace.as_ref() == Some(&name))
        .cloned()
        .collect())
}

fn tool_choice(payload: &Json, choice: &Json, tools: &[Tool]) -> Result<ToolChoice, TranslateError> {
    if let Some(choice) = choice.as_str() {
        return match choice {
            "auto" => Ok(ToolChoice::Auto),
            "none" => Ok(ToolChoice::None),
            "required" => Ok(ToolChoice::Required),
            _ => Err(TranslateError::input(format!(
                "Cannot translate OpenAI Responses tool choice '{choice}'."
            ))),
        };
    }
    if let Some(kind) = tool_kind(choice) {
        let name = string(choice, "name").unwrap_or_default();
        return selection(kind, name, tools).map(ToolChoice::Tool);
    }
    if kind(choice) != "allowed_tools" {
        return Err(TranslateError::input(format!(
            "Cannot translate OpenAI Responses tool choice type '{}'.",
            kind(choice)
        )));
    }
    let required = match choice.get("mode").and_then(Json::as_str) {
        Some("auto") => Some(false),
        Some("required") => Some(true),
        _ => None,
    };
    let (Some(required), Some(selectors)) = (required, choice.get("tools").and_then(Json::as_array)) else {
        return Err(TranslateError::input(
            "Cannot translate malformed allowed_tools mode or tools array.",
        ));
    };
    let mut selected = Vec::new();
    for selector in selectors {
        selected.append(&mut allowed(payload, selector, tools)?);
    }
    if let Some(unknown) = selected
        .iter()
        .find(|selector| !tools.iter().any(|tool| tool.selector == **selector))
    {
        return Err(TranslateError::input(format!(
            "Cannot translate allowed_tools selector '{}' without a matching callable declaration.",
            unknown.name
        )));
    }
    if selected.is_empty() && required {
        return Err(TranslateError::input(
            "Cannot translate required allowed_tools with an empty callable subset.",
        ));
    }
    Ok(ToolChoice::Allowed {
        required,
        tools: selected,
    })
}

fn output_format(format: &Json) -> OutputFormat {
    if kind(format) != "json_schema" {
        return OutputFormat::new(OutputFormatKind::Named(kind(format).to_owned()));
    }
    // Some clients nest the details the way Chat Completions does.
    let nested = |key: &str| format.get("json_schema").and_then(|schema| schema.get(key));
    let is_text = |value: &&Json| value.as_str().is_some();
    let is_schema = |value: &&Json| matches!(value, Json::Object(_) | Json::Array(_));
    let own = |key: &str| format.get(key);
    OutputFormat {
        kind: OutputFormatKind::JsonSchema,
        name: own("name").filter(is_text).or_else(|| nested("name")).cloned(),
        description: own("description")
            .filter(is_text)
            .or_else(|| nested("description"))
            .cloned(),
        schema: own("schema").filter(is_schema).or_else(|| nested("schema")).cloned(),
        strict: own("strict").or_else(|| nested("strict")).cloned(),
    }
}

fn settings(payload: &Json) -> Settings {
    let stated = |key: &str| payload.get(key).cloned();
    let within = |object: &str, key: &str| present(payload.get(object)?.get(key)).cloned();
    Settings {
        stream: payload.get("stream") == Some(&Json::Bool(true)),
        temperature: stated("temperature"),
        top_p: stated("top_p"),
        presence_penalty: stated("presence_penalty"),
        frequency_penalty: stated("frequency_penalty"),
        max_output_tokens: stated("max_output_tokens"),
        output_format: within("text", "format").as_ref().map(output_format),
        metadata: stated("metadata"),
        store: stated("store"),
        service_tier: stated("service_tier"),
        parallel_tool_calls: stated("parallel_tool_calls"),
        reasoning_effort: within("reasoning", "effort"),
        reasoning_summary: within("reasoning", "summary"),
        prompt_cache_key: stated("prompt_cache_key"),
        prompt_cache_retention: stated("prompt_cache_retention"),
        prompt_cache_options: present(payload.get("prompt_cache_options")).map(|options| {
            let field = |key: &str| options.get(key);
            floway_json::json!({ "mode"?: field("mode"), "ttl"?: field("ttl") })
        }),
        safety_identifier: stated("safety_identifier"),
        user: stated("user"),
        logprobs: payload.get("include").map(|include| match include.as_array() {
            Some(include) => include
                .iter()
                .any(|output| output.as_str() == Some("message.output_text.logprobs"))
                .into(),
            None => Json::Null,
        }),
        top_logprobs: stated("top_logprobs"),
        verbosity: within("text", "verbosity"),
        ..Settings::default()
    }
}

/// Whether the assistant said the item. What another agent says reaches the
/// model as input.
fn is_assistant(item: &Json) -> bool {
    kind(item) != "agent_message" && is_assistant_input_item(item)
}

pub(super) fn read(payload: &Json) -> Result<Reading<'_>, TranslateError> {
    reject_programmatic(payload)?;
    let settings = settings(payload);
    let tools = declarations(payload)?;
    let choice = present(payload.get("tool_choice"));
    let tool_choice = choice.map(|choice| tool_choice(payload, choice, &tools)).transpose()?;

    let mut slots = Vec::new();
    if let Some(instructions) = stated_text(payload, "instructions").filter(|text| !text.is_empty()) {
        let item = ClientItem::Instruction(vec![instructions.clone()]);
        slots.push(TurnSlot::Client(Box::new(move || {
            Ok(vec![InputTurn::Client(vec![item])])
        })));
    }
    let mut start = 0;
    let input = array(payload, "input");
    for run in input.chunk_by(|left, right| is_assistant(left) == is_assistant(right)) {
        let first = start;
        start += run.len();
        slots.push(if is_assistant(&run[0]) {
            let calls = run.iter().filter(|item| is_call(item));
            TurnSlot::Assistant {
                turn: run.to_vec().into(),
                call_ids: calls.map(|call| string(call, "call_id")).collect(),
                turns: Box::new(move || {
                    let items = run.iter().filter_map(|item| assistant_item(item).transpose());
                    // A turn whose items all go still separates its neighbors.
                    Ok(vec![InputTurn::Assistant(items.collect::<Result<_, _>>()?)])
                }),
            }
        } else {
            TurnSlot::Client(Box::new(move || {
                let items = run.iter().enumerate();
                let items = items.filter_map(|(index, item)| client_item(item, first + index).transpose());
                Ok(vec![InputTurn::Client(items.collect::<Result<_, _>>()?)])
            }))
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
