//! Port of `as-source/{input-to,conversation-turns}.ts`.

use std::collections::HashSet;

use floway_json::{Json, Text};
use floway_protocols::common::interpolate;
use floway_protocols::gemini_generate_content::{PartError, PartKind, part_kind, wants_image_output};

use super::schema;
use super::turn::{is_thought, read_service_tier};
use crate::compose::{Reading, TurnSlot};
use crate::error::TranslateError;
use crate::ir::input::{
    AssistantItem, AssistantPart, Call, CallInput, ClientItem, InputTurn, Media, OutputFormat, OutputFormatKind, Part,
    RequestHeader, Settings, Tool, ToolChoice, ToolKind, ToolOutput, ToolResult, ToolSelector,
};
use crate::shared::{array, present, require_object, string};

impl From<PartError> for TranslateError {
    fn from(error: PartError) -> Self {
        Self::stream(error.to_string())
    }
}

/// What a part carries, or `None` if that is only a signature.
fn kind_of(part: &Json) -> Result<Option<PartKind>, TranslateError> {
    let part = require_object(part)?.as_object();
    Ok(part.map(part_kind).transpose()?.flatten())
}

pub(crate) fn kind_name(kind: PartKind) -> &'static str {
    match kind {
        PartKind::Text => "text",
        PartKind::InlineData => "inline_data",
        PartKind::FunctionCall => "function_call",
        PartKind::FunctionResponse => "function_response",
        PartKind::FileData => "file_data",
        PartKind::ExecutableCode => "executable_code",
        PartKind::CodeExecutionResult => "code_execution_result",
        PartKind::ToolCall => "tool_call",
        PartKind::ToolResponse => "tool_response",
    }
}

fn field<'j>(value: &'j Json, key: &str) -> &'j Json {
    value.get(key).unwrap_or(&Json::Null)
}

/// `isGeminiFunctionResponseContent`. Google takes function responses from the
/// `user`, older SDKs send them as `function`, and the Antigravity CLI as
/// `model`. Contents with nothing else are the client's, whatever their role,
/// so that they do not become a part of the turn they answer.
fn is_function_response(content: &Json) -> Result<bool, TranslateError> {
    let mut has_response = false;
    for part in array(content, "parts") {
        match kind_of(part)? {
            None => {}
            Some(PartKind::FunctionResponse) => has_response = true,
            Some(_) => return Ok(false),
        }
    }
    Ok(has_response)
}

struct Turn<'p> {
    is_assistant: bool,
    /// Where it starts among the request's contents.
    first: usize,
    contents: &'p [Json],
}

/// `partitionGeminiGenerateContentTurns`: contents that meet and are of the
/// same side make one turn.
fn partition(contents: &[Json]) -> Result<Vec<Turn<'_>>, TranslateError> {
    let mut turns: Vec<Turn<'_>> = Vec::new();
    for (index, content) in contents.iter().enumerate() {
        let is_model = content.get("role").and_then(Json::as_str) == Some("model");
        let is_assistant = is_model && !is_function_response(content)?;
        match turns.last_mut().filter(|turn| turn.is_assistant == is_assistant) {
            Some(turn) => turn.contents = &contents[turn.first..=index],
            None => turns.push(Turn {
                is_assistant,
                first: index,
                contents: &contents[index..=index],
            }),
        }
    }
    Ok(turns)
}

fn base64(inline_data: &Json) -> Media {
    Media::Base64 {
        media_type: string(inline_data, "mimeType"),
        data: data_of(inline_data),
    }
}

fn data_of(inline_data: &Json) -> Text {
    let data = inline_data.get("data").and_then(Json::as_text);
    data.cloned().unwrap_or_else(|| "".into())
}

fn is_image(inline_data: &Json) -> bool {
    matches!(
        inline_data.get("mimeType").and_then(Json::as_str),
        Some("image/jpeg" | "image/png" | "image/gif" | "image/webp")
    )
}

/// Data of a type not known here becomes a file, for the upstream to judge.
fn media_part(inline_data: &Json) -> Part {
    if is_image(inline_data) {
        return Part::Image {
            image: base64(inline_data),
            detail: None,
        };
    }
    Part::File {
        file: base64(inline_data),
        filename: None,
    }
}

fn inline_part(inline_data: &Json) -> Part {
    match inline_data.get("mimeType").and_then(Json::as_str) {
        Some(media_type @ ("audio/wav" | "audio/mp3" | "audio/mpeg")) => Part::Audio {
            media_type: media_type.to_owned(),
            data: data_of(inline_data),
        },
        _ => media_part(inline_data),
    }
}

fn tool_result(response: &Json) -> Result<ToolResult, TranslateError> {
    let value = response.get("response");
    let value = value.ok_or_else(|| TranslateError::input("A Gemini functionResponse requires a response."))?;
    let text = value.stringify()?;
    Ok(ToolResult {
        call_id: string(response, "id"),
        // Correlates results without an id with their calls.
        name: string(response, "name"),
        output: match response.get("parts") {
            None => ToolOutput::Text(text.into()),
            Some(_) => {
                let media = array(response, "parts").iter();
                let media = media.map(|part| media_part(field(part, "inlineData")));
                ToolOutput::Parts(std::iter::once(Part::Text(text.into())).chain(media).collect())
            }
        },
        tool_kind: None,
        is_error: None,
        answered: None,
    })
}

fn client_items(content: &Json) -> Result<Vec<ClientItem>, TranslateError> {
    let is_allowed = match present(content.get("role")).map(Json::as_str) {
        None | Some(Some("user")) => true,
        Some(Some("model" | "function")) => is_function_response(content)?,
        Some(_) => false,
    };
    if !is_allowed {
        return Err(TranslateError::input(format!(
            "\"{}\" is not a supported content role.",
            interpolate(content.get("role"))
        )));
    }
    if array(content, "parts").is_empty() {
        return Ok(vec![ClientItem::User(Vec::new())]);
    }
    let mut items = Vec::new();
    let mut pending = Vec::new();
    for part in array(content, "parts") {
        match kind_of(part)? {
            None => {}
            Some(PartKind::FunctionResponse) => {
                if !pending.is_empty() {
                    items.push(ClientItem::User(std::mem::take(&mut pending)));
                }
                items.push(ClientItem::ToolResult(tool_result(field(part, "functionResponse"))?));
            }
            Some(PartKind::Text) => {
                pending.extend(field(part, "text").as_text().cloned().map(Part::Text));
            }
            Some(PartKind::InlineData) => match field(part, "inlineData") {
                data if data.is_truthy() => pending.push(inline_part(data)),
                _ => return Err(TranslateError::input("Expected inline data.")),
            },
            Some(kind) => {
                return Err(TranslateError::input(format!(
                    "\"{}\" parts are not supported in user content.",
                    kind_name(kind)
                )));
            }
        }
    }
    if !pending.is_empty() {
        items.push(ClientItem::User(pending));
    }
    Ok(items)
}

fn assistant_items(content: &Json, content_index: usize) -> Result<Vec<AssistantItem>, TranslateError> {
    if array(content, "parts").is_empty() {
        return Ok(vec![AssistantItem::Message(vec![AssistantPart::Text("".into())])]);
    }
    let mut parts = Vec::new();
    for part in array(content, "parts") {
        parts.extend(kind_of(part)?.map(|kind| (kind, part)));
    }
    let mut items = Vec::new();
    let mut pending = Vec::new();
    let flush = |pending: &mut Vec<AssistantPart>, items: &mut Vec<AssistantItem>| {
        if !pending.is_empty() {
            items.push(AssistantItem::Message(std::mem::take(pending)));
        }
    };
    for (part_index, (kind, part)) in parts.into_iter().enumerate() {
        match kind {
            PartKind::FunctionCall => {
                let call = field(part, "functionCall");
                flush(&mut pending, &mut items);
                items.push(AssistantItem::Call(Call {
                    call_id: string(call, "id"),
                    name: string(call, "name").unwrap_or_default(),
                    namespace: None,
                    input: CallInput::Function(call.get("args").map(Json::stringify).transpose()?),
                }));
            }
            PartKind::Text => {
                let Some(text) = field(part, "text").as_text() else {
                    continue;
                };
                if !is_thought(part) {
                    pending.push(AssistantPart::Text(text.clone()));
                } else if !text.is_empty() {
                    flush(&mut pending, &mut items);
                    items.push(AssistantItem::Reasoning {
                        // Thoughts have no id, so their place is what tells
                        // them apart.
                        id: Some(format!("gemini_reasoning_{content_index}_{part_index}").into()),
                        summary: Some(vec![text.clone()]),
                        content: None,
                    });
                }
            }
            kind => {
                return Err(TranslateError::input(format!(
                    "\"{}\" parts are not supported in model content.",
                    kind_name(kind)
                )));
            }
        }
    }
    flush(&mut pending, &mut items);
    Ok(items)
}

fn call_ids(contents: &[Json]) -> Vec<Option<String>> {
    let parts = contents.iter().flat_map(|content| array(content, "parts"));
    let calls = parts.filter_map(|part| part.get("functionCall"));
    calls
        .map(|call| string(call, "id").filter(|id| !id.is_empty()))
        .collect()
}

fn instruction(content: &Json) -> Option<ClientItem> {
    let mut texts = array(content, "parts")
        .iter()
        .filter_map(|part| part.get("text")?.as_text())
        .peekable();
    texts.peek()?;
    Some(ClientItem::Instruction(vec![Text::concat(texts)]))
}

/// `toolsToIR`. The names a request allows become a choice, which leaves all
/// declarations visible.
/// <https://github.com/googleapis/googleapis/blob/bc7e3baa28fbb223fa93782e130260fab8205bfc/google/ai/generativelanguage/v1beta/content.proto>
fn tools(payload: &Json) -> Result<(Vec<Tool>, Option<ToolChoice>), TranslateError> {
    let mut declarations = Vec::new();
    for group in array(payload, "tools") {
        let mut keys = group.as_object().into_iter().flat_map(|group| group.keys());
        if let Some(key) = keys.find(|key| *key != "functionDeclarations") {
            return Err(TranslateError::input(format!(
                "Cannot translate Gemini GenerateContent tool '{key}'."
            )));
        }
        declarations.extend(array(group, "functionDeclarations"));
    }
    let selector = |name: Option<String>| ToolSelector {
        kind: ToolKind::Function,
        name: name.unwrap_or_default(),
        namespace: None,
    };
    let tools = declarations.into_iter().map(|declaration| {
        Ok(Tool {
            selector: selector(string(declaration, "name")),
            description: declaration.get("description").cloned(),
            parameters: schema::read(declaration, "parameters", "parametersJsonSchema")?,
            strict: None,
            format: None,
        })
    });
    let tools = tools.collect::<Result<Vec<_>, TranslateError>>()?;

    let config = field(field(payload, "toolConfig"), "functionCallingConfig");
    let mode = config.get("mode").and_then(Json::as_str);
    let choice = match mode {
        Some("NONE") => Some(ToolChoice::None),
        Some("AUTO" | "VALIDATED" | "ANY") => {
            let required = mode == Some("ANY");
            let mut seen = HashSet::new();
            let names = array(config, "allowedFunctionNames").iter().filter_map(Json::as_str);
            let allowed: Vec<_> = names
                .filter(|name| mode != Some("AUTO") && seen.insert(*name))
                .map(|name| selector(Some(name.to_owned())))
                .collect();
            match (allowed.is_empty(), required) {
                (false, _) => Some(ToolChoice::Allowed {
                    required,
                    tools: allowed,
                }),
                (true, false) => Some(ToolChoice::Auto),
                // There is nothing to call.
                (true, true) => (!tools.is_empty()).then_some(ToolChoice::Required),
            }
        }
        _ => None,
    };
    Ok((tools, choice))
}

/// The effort a thinking level names. A level not known here stays as it is, for
/// the target to judge.
/// <https://ai.google.dev/api/generate-content#ThinkingLevel>
fn reasoning_effort(level: &Json) -> Option<Json> {
    Some(match level.as_str() {
        Some("LOW") => "low".into(),
        Some("MEDIUM") => "medium".into(),
        Some("HIGH") => "high".into(),
        Some("XHIGH" | "EXTRA_HIGH") => "xhigh".into(),
        Some("MAX") => "max".into(),
        Some("MINIMAL") => "minimal".into(),
        Some("THINKING_LEVEL_UNSPECIFIED") => return None,
        _ => level.clone(),
    })
}

fn output_format(config: &Json) -> Result<Option<OutputFormat>, TranslateError> {
    if let Some(schema) = schema::read(config, "responseSchema", "responseJsonSchema")? {
        return Ok(Some(OutputFormat {
            name: Some("gemini_response".into()),
            schema: Some(schema),
            ..OutputFormat::new(OutputFormatKind::JsonSchema)
        }));
    }
    let is_json = config.get("responseMimeType").and_then(Json::as_str) == Some("application/json");
    Ok(is_json.then(|| OutputFormat::new(OutputFormatKind::Named("json_object".to_owned()))))
}

fn settings(payload: &Json) -> Result<Settings, TranslateError> {
    if wants_image_output(payload) {
        return Err(TranslateError::input(
            "Cannot translate Gemini GenerateContent responseModalities requiring 'IMAGE' to a chat target.",
        ));
    }
    let config = field(payload, "generationConfig");
    let stated = |key| present(config.get(key)).cloned();
    let thinking = field(config, "thinkingConfig");
    let level = present(thinking.get("thinkingLevel")).and_then(reasoning_effort);
    let budget = present(thinking.get("thinkingBudget"));
    // An empty level conflicts with nothing.
    // https://github.com/cline/cline/issues/7957
    if budget.is_some() && level.as_ref().is_some_and(|level| level.as_str() != Some("")) {
        return Err(TranslateError::input(
            "Unable to submit request because thinking_budget and thinking_level are not supported together.",
        ));
    }
    let tokens = budget.and_then(Json::as_f64);
    Ok(Settings {
        stream: true,
        temperature: stated("temperature"),
        top_p: stated("topP"),
        top_k: stated("topK"),
        stop: stated("stopSequences").map(|stop| stop.as_array().unwrap_or_default().to_vec()),
        seed: stated("seed"),
        max_output_tokens: stated("maxOutputTokens"),
        output_format: output_format(config)?,
        service_tier: payload.get("serviceTier").map(read_service_tier),
        choice_count: stated("candidateCount"),
        presence_penalty: stated("presencePenalty"),
        frequency_penalty: stated("frequencyPenalty"),
        reasoning_effort: level.or_else(|| (tokens == Some(0.0)).then(|| "none".into())),
        reasoning_budget: budget.filter(|_| tokens > Some(0.0)).cloned(),
        // The model is to choose one of its own.
        reasoning_budget_dynamic: tokens.is_some_and(|tokens| tokens < 0.0),
        ..Settings::default()
    })
}

pub(super) fn read(payload: &Json) -> Result<Reading<'_>, TranslateError> {
    let settings = settings(payload)?;
    let (tools, tool_choice) = tools(payload)?;

    let mut slots = Vec::new();
    if let Some(item) = instruction(field(payload, "systemInstruction")) {
        slots.push(TurnSlot::Client(Box::new(move || {
            Ok(vec![InputTurn::Client(vec![item])])
        })));
    }
    for turn in partition(array(payload, "contents"))? {
        let Turn { first, contents, .. } = turn;
        slots.push(if turn.is_assistant {
            TurnSlot::Assistant {
                turn: contents.to_vec().into(),
                call_ids: call_ids(contents),
                turns: Box::new(move || {
                    let mut items = Vec::new();
                    for (index, content) in contents.iter().enumerate() {
                        items.extend(assistant_items(content, first + index)?);
                    }
                    Ok(vec![InputTurn::Assistant(items)])
                }),
            }
        } else {
            TurnSlot::Client(Box::new(move || {
                let mut items = Vec::new();
                for content in contents {
                    items.extend(client_items(content)?);
                }
                Ok(vec![InputTurn::Client(items)])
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
