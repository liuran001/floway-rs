//! Port of `as-target/input-from.ts`.

use std::collections::HashSet;

use floway_json::{Json, JsonObject, ObjectExt, Text, json, json_object, parse, string::trim};

use super::turn::{calls_of, write_service_tier};
use crate::compose::Piece;
use crate::error::TranslateError;
use crate::ir::input::{
    AssistantItem, AssistantPart, CallInput, ClientItem, Document, DocumentPartContent, DocumentSource, Media,
    OutputFormat, OutputFormatKind, Part, RequestHeader, Settings, Tool, ToolChoice, ToolKind, ToolOutput, ToolResult,
};
use crate::shared::{array, custom_tool, data_url, document, present};

/// Google's signature for calls that no Gemini model made, which only the first
/// call of a turn has to have.
/// <https://ai.google.dev/gemini-api/docs/thought-signatures>
const SKIP_THOUGHT_SIGNATURE_VALIDATOR: &str = "skip_thought_signature_validator";

fn text_part(text: impl Into<Json>) -> Json {
    json!({ "text": text.into() })
}

fn inline_data(media_type: Option<&str>, data: Text) -> Json {
    let media_type = media_type.unwrap_or("application/octet-stream");
    json!({ "inlineData": json!({ "mimeType": media_type, "data": data }) })
}

fn media_part(media: &Media) -> Result<Json, TranslateError> {
    Ok(match media {
        Media::Url { url: data, .. } | Media::Data(data) if data_url::is_data_url(data) => {
            let parsed = data_url::parse(data)?;
            inline_data(parsed.media_type.as_deref(), parsed.data)
        }
        Media::Url { url, media_type } => {
            let file = json!({ "mimeType"?: media_type.as_deref(), "fileUri": url.clone() });
            json!({ "fileData": file })
        }
        Media::Data(data) => inline_data(None, data.clone()),
        Media::Base64 { media_type, data } => inline_data(media_type.as_deref(), data.clone()),
        // `fileUri` cannot name what another vendor stores.
        Media::File(_) => {
            return Err(TranslateError::input(
                "Cannot translate a file id reference to Gemini GenerateContent; send the content inline or by URL.",
            ));
        }
    })
}

/// A document as text around its content.
fn document_parts(document: &Document, out: &mut Vec<Json>) -> Result<(), TranslateError> {
    let mut content = Vec::new();
    match &document.source {
        DocumentSource::Media(media) => content.push(media_part(media)?),
        DocumentSource::Text { text, .. } => content.push(text_part(text.clone())),
        DocumentSource::Content(parts) => {
            for part in parts {
                content.push(match &part.content {
                    DocumentPartContent::Text { text, .. } => text_part(text.clone()),
                    DocumentPartContent::Image { image, transformations } => {
                        media_part(document::image(image, transformations.as_ref())?)?
                    }
                });
            }
        }
    }
    out.push(text_part(document::opening(document)));
    out.append(&mut content);
    out.push(text_part(document::CLOSE_TAG));
    Ok(())
}

/// `parseFunctionCallArguments`. `args` is an object whatever the model wrote,
/// and is never left out.
/// <https://github.com/googleapis/googleapis/blob/bc7e3baa28fbb223fa93782e130260fab8205bfc/google/ai/generativelanguage/v1beta/content.proto>
fn call_arguments(arguments: Option<&str>) -> Json {
    let arguments = arguments.unwrap_or_default();
    if trim(arguments).is_empty() {
        return json!({});
    }
    match parse(arguments) {
        Ok(object @ Json::Object(_)) => object,
        Ok(Json::Null) => json!({}),
        _ => json!({ "raw_arguments": arguments }),
    }
}

/// `wrapFunctionResponseText`. A response is an object; whatever is not one goes
/// under the names Google documents.
/// <https://ai.google.dev/api/caching#FunctionResponse>
fn function_response(text: &Text, is_error: bool) -> Result<Json, TranslateError> {
    let Text::Inline(inline) = text else {
        return Err(floway_json::SpilledTextError.into());
    };
    Ok(match (parse(inline), is_error) {
        (Ok(Json::Object(object)), true) if !object.contains_key("error") => {
            json!({ "error": Json::Object(object) })
        }
        (Ok(object @ Json::Object(_)), _) => object,
        (_, true) => json!({ "error": text.clone() }),
        (_, false) => json!({ "output": text.clone() }),
    })
}

struct BuiltResult {
    order: usize,
    response: Json,
    /// What cannot be within a response: documents, which are text around
    /// their content, and what is at a URL.
    lifted: Vec<Json>,
}

/// `names` are the calls' in this request, by their order.
fn tool_result(result: &ToolResult, names: &[String]) -> Result<BuiltResult, TranslateError> {
    let answered = result.answered.as_deref();
    let answered = answered.ok_or_else(|| TranslateError::stream("A tool result has to answer a call"))?;
    let (name, id) = if answered.restored {
        (answered.name.as_str(), answered.wire_id.as_deref())
    } else {
        let name = names.get(answered.order).unwrap_or(&answered.name);
        (name.as_str(), Some(answered.call_id.as_str()))
    };
    let is_error = result.is_error == Some(true);
    let mut inline = Vec::new();
    let mut lifted = Vec::new();
    let response = match &result.output {
        ToolOutput::Text(text) => function_response(text, is_error)?,
        ToolOutput::Parts(parts) => {
            let mut texts = Vec::new();
            let mut nouns = Vec::new();
            for part in parts {
                let (media, noun) = match part {
                    Part::Text(text) => {
                        texts.push(text);
                        continue;
                    }
                    Part::Image { image, .. } => (image, "Image output"),
                    Part::File { file, .. } => (file, "File output"),
                    Part::Document(document) => {
                        nouns.push("Document output");
                        document_parts(document, &mut lifted)?;
                        continue;
                    }
                    Part::Audio { .. } => continue,
                };
                let part = media_part(media)?;
                if part.get("inlineData").is_some() {
                    inline.push(part);
                } else {
                    nouns.push(noun);
                    lifted.push(part);
                }
            }
            nouns.sort_unstable();
            nouns.dedup();
            let (noun, verb) = match &nouns[..] {
                [noun] => (*noun, "is"),
                _ => ("Attachments", "are"),
            };
            let mut placeholder = String::new();
            if !lifted.is_empty() {
                placeholder = format!("{noun} {verb} attached in the following user content.");
                lifted.insert(0, text_part(format!("{noun} from tool call {}:", id.unwrap_or(name))));
            }
            let text = Text::concat(texts);
            if !text.is_empty() {
                function_response(&text, is_error)?
            } else if is_error {
                json!({ "error": placeholder })
            } else {
                json!({ "output": placeholder })
            }
        }
    };
    let response = json!({
        "id"?: id,
        "name": name,
        "response": response,
        "parts"?: (!inline.is_empty()).then_some(inline),
    });
    Ok(BuiltResult {
        order: answered.order,
        response: json!({ "functionResponse": response }),
        lifted,
    })
}

fn user_parts(parts: &[Part], out: &mut Vec<Json>) -> Result<(), TranslateError> {
    if parts.is_empty() {
        out.push(text_part(""));
    }
    for part in parts {
        match part {
            Part::Text(text) => out.push(text_part(text.clone())),
            Part::Image { image: media, .. } | Part::File { file: media, .. } => out.push(media_part(media)?),
            Part::Document(document) => document_parts(document, out)?,
            Part::Audio { media_type, data } => out.push(inline_data(Some(media_type), data.clone())),
        }
    }
    Ok(())
}

fn assistant_parts(items: &[AssistantItem], mut has_call: bool) -> Vec<Json> {
    let mut out = Vec::new();
    for item in items {
        match item {
            AssistantItem::Message(parts) => {
                if parts.is_empty() {
                    out.push(text_part(""));
                }
                out.extend(parts.iter().map(|part| match part {
                    AssistantPart::Text(text) | AssistantPart::Refusal(text) => text_part(text.clone()),
                }));
            }
            // The protocol has no place for thoughts without a signature.
            AssistantItem::Reasoning { .. } => {}
            AssistantItem::Call(call) => {
                let args = match &call.input {
                    CallInput::Function(arguments) => call_arguments(arguments.as_deref()),
                    CallInput::Custom(input) => json!({ "input": input.clone() }),
                };
                let function = json!({ "id"?: call.call_id.as_deref(), "name": call.name.as_str(), "args": args });
                out.push(json!({
                    "functionCall": function,
                    "thoughtSignature"?: (!has_call).then_some(SKIP_THOUGHT_SIGNATURE_VALIDATOR),
                }));
                has_call = true;
            }
        }
    }
    out
}

/// The names of all calls in the order they come.
fn call_names(pieces: &[Piece]) -> Vec<String> {
    let mut names = Vec::new();
    for piece in pieces {
        match piece {
            Piece::Restored(restored) => names.extend(calls_of(&restored.turn).map(|_| String::new())),
            Piece::Assistant(items) => names.extend(items.iter().filter_map(|item| match item {
                AssistantItem::Call(call) => Some(call.name.clone()),
                _ => None,
            })),
            Piece::Client(_) => {}
        }
    }
    names
}

#[derive(Default)]
struct Conversation {
    system: Vec<Json>,
    /// Whether each is the model's, and its parts.
    contents: Vec<(bool, Vec<Json>)>,
    /// A turn of the model has nothing to say it with, and matters only if the
    /// user's turns around it would meet.
    empty_model_turn: bool,
}

impl Conversation {
    fn push_model(&mut self, parts: Vec<Json>) {
        match self.contents.last_mut() {
            Some((true, known)) => known.extend(parts),
            _ if parts.is_empty() => self.empty_model_turn = true,
            _ => {
                self.empty_model_turn = false;
                self.contents.push((true, parts));
            }
        }
    }

    fn push_client(
        &mut self,
        items: &[ClientItem],
        names: &[String],
        hoisting: &mut bool,
    ) -> Result<(), TranslateError> {
        let mut results = Vec::new();
        let mut parts = Vec::new();
        for item in items {
            match item {
                ClientItem::ToolResult(result) => {
                    *hoisting = false;
                    results.push(tool_result(result, names)?);
                }
                ClientItem::User(user) => {
                    *hoisting = false;
                    user_parts(user, &mut parts)?;
                }
                ClientItem::Instruction(texts) | ClientItem::System { content: texts, .. } => {
                    let target = if *hoisting { &mut self.system } else { &mut parts };
                    let texts = texts.iter().filter(|text| !text.is_empty());
                    target.extend(texts.cloned().map(text_part));
                    if matches!(item, ClientItem::Instruction(_)) {
                        *hoisting = false;
                    }
                }
            }
        }
        if results.is_empty() && parts.is_empty() {
            return Ok(());
        }
        if std::mem::take(&mut self.empty_model_turn) {
            self.contents.push((true, vec![text_part("")]));
        }
        results.sort_by_key(|result| result.order);
        let mut responses = Vec::new();
        let mut trailing = Vec::new();
        for result in results {
            responses.push(result.response);
            trailing.extend(result.lifted);
        }
        trailing.append(&mut parts);
        // Gemini 3.5 and later reject responses with anything beside them.
        // https://github.com/farion1231/cc-switch/issues/8988
        let contents = [responses, trailing].into_iter().filter(|parts| !parts.is_empty());
        self.contents.extend(contents.map(|parts| (false, parts)));
        Ok(())
    }
}

fn conversation(pieces: &[Piece]) -> Result<Conversation, TranslateError> {
    let names = call_names(pieces);
    let mut out = Conversation::default();
    // What a request opens with becomes its instructions.
    let mut hoisting = true;
    for piece in pieces {
        match piece {
            Piece::Restored(restored) => {
                hoisting = false;
                let contents = restored.turn.as_array().unwrap_or_default();
                let parts = contents.iter().flat_map(|content| array(content, "parts"));
                out.push_model(parts.cloned().collect());
            }
            Piece::Assistant(items) => {
                hoisting = false;
                let last = out.contents.last().filter(|(is_model, _)| *is_model);
                let has_call =
                    last.is_some_and(|(_, parts)| parts.iter().any(|part| part.get("functionCall").is_some()));
                out.push_model(assistant_parts(items, has_call));
            }
            Piece::Client(items) => out.push_client(items, &names, &mut hoisting)?,
        }
    }
    Ok(out)
}

fn tool(tool: &Tool) -> Result<Json, TranslateError> {
    let schema = match tool.selector.kind {
        ToolKind::Function => tool.parameters.clone(),
        ToolKind::Custom => Some(custom_tool::input_schema(tool.format.as_ref())?),
    };
    Ok(json!({
        "name": tool.selector.name.as_str(),
        "description"?: tool.description.as_ref(),
        "parametersJsonSchema"?: schema,
    }))
}

/// `toolConfigFromIR`. Names go with `ANY`, or with `VALIDATED` where a call is
/// optional.
/// <https://github.com/googleapis/googleapis/blob/bc7e3baa28fbb223fa93782e130260fab8205bfc/google/ai/generativelanguage/v1beta/content.proto>
fn tool_config(choice: &ToolChoice, tools: &[Tool]) -> Result<Option<Json>, TranslateError> {
    let config = |mode: &str, names: Option<Vec<Json>>| {
        let config = json!({ "mode": mode, "allowedFunctionNames"?: names });
        Some(json!({ "functionCallingConfig": config }))
    };
    Ok(match choice {
        ToolChoice::Required => config("ANY", None),
        ToolChoice::Tool(selector) => config("ANY", Some(vec![selector.name.as_str().into()])),
        ToolChoice::Allowed { required: true, tools } if tools.is_empty() => {
            return Err(TranslateError::input(
                "Gemini GenerateContent cannot require a tool call from an empty allowed_tools list.",
            ));
        }
        _ if tools.is_empty() && !matches!(choice, ToolChoice::Allowed { required: true, .. }) => None,
        ToolChoice::Auto => config("AUTO", None),
        ToolChoice::None => config("NONE", None),
        ToolChoice::Allowed { tools: allowed, .. } if allowed.is_empty() => config("NONE", None),
        ToolChoice::Allowed {
            required,
            tools: allowed,
        } => {
            let permitted: HashSet<_> = allowed.iter().map(|tool| (tool.kind, &tool.name)).collect();
            let is_permitted = |tool: &Tool| permitted.contains(&(tool.selector.kind, &tool.selector.name));
            if permitted.len() == tools.len() && tools.iter().all(is_permitted) {
                return Ok(config(if *required { "ANY" } else { "AUTO" }, None));
            }
            let mut seen = HashSet::new();
            let names = allowed.iter().map(|tool| tool.name.as_str());
            let names = names.filter(|name| seen.insert(*name)).map(Json::from).collect();
            config(if *required { "ANY" } else { "VALIDATED" }, Some(names))
        }
    })
}

/// `thinkingConfigFromSettings`. GenerateContent rejects a budget and a level
/// together, so the budget wins.
/// <https://ai.google.dev/api/generate-content#ThinkingConfig>
fn thinking_config(settings: &Settings) -> Option<Json> {
    let summary = settings.reasoning_summary.as_ref();
    let include = summary.map(|summary| summary.as_str() != Some("omitted"));
    let shown = include.unwrap_or(true);
    let off = || Some(json!({ "thinkingBudget": 0.0 }));
    if let Some(budget) = &settings.reasoning_budget {
        return match budget.as_f64() {
            Some(0.0) => off(),
            _ => Some(json!({ "thinkingBudget": budget, "includeThoughts": shown })),
        };
    }
    if let Some(effort) = &settings.reasoning_effort {
        // https://ai.google.dev/api/generate-content#ThinkingLevel
        let level = match effort.as_str() {
            Some("none") => return off(),
            Some("minimal") => "MINIMAL".into(),
            Some("low") => "LOW".into(),
            Some("medium") => "MEDIUM".into(),
            Some("high") => "HIGH".into(),
            Some("xhigh") => "XHIGH".into(),
            Some("max") => "MAX".into(),
            _ => effort.clone(),
        };
        return Some(json!({ "thinkingLevel": level, "includeThoughts": shown }));
    }
    if settings.reasoning_budget_dynamic {
        return Some(json!({ "thinkingBudget": -1.0, "includeThoughts": shown }));
    }
    include.map(|include| json!({ "includeThoughts": include }))
}

fn output_format(format: &OutputFormat, config: &mut JsonObject) -> Result<(), TranslateError> {
    match &format.kind {
        OutputFormatKind::JsonSchema => {
            let schema = format.schema.as_ref().ok_or_else(|| {
                TranslateError::input("Cannot translate json_schema response format without a schema.")
            })?;
            config.set("responseMimeType", "application/json");
            config.set("responseJsonSchema", schema);
        }
        OutputFormatKind::Named(name) if name == "json_object" => config.set("responseMimeType", "application/json"),
        OutputFormatKind::Named(_) => {}
    }
    Ok(())
}

fn generation_config(settings: &Settings) -> Result<JsonObject, TranslateError> {
    // `logprobs` is only accepted with `responseLogprobs`.
    // https://ai.google.dev/api/generate-content#GenerationConfig
    let logprobs = settings.logprobs == Some(Json::Bool(true));
    let ceiling = present(settings.max_output_tokens.as_ref());
    let mut config = json_object! {
        "maxOutputTokens"?: ceiling.or(present(settings.max_visible_output_tokens.as_ref())),
        "temperature"?: present(settings.temperature.as_ref()),
        "topP"?: present(settings.top_p.as_ref()),
        "topK"?: settings.top_k.as_ref(),
        "stopSequences"?: settings.stop.clone(),
        "seed"?: settings.seed.as_ref(),
        "candidateCount"?: settings.choice_count.as_ref(),
        "presencePenalty"?: present(settings.presence_penalty.as_ref()),
        "frequencyPenalty"?: present(settings.frequency_penalty.as_ref()),
        "responseLogprobs"?: logprobs.then_some(true),
        "logprobs"?: present(settings.top_logprobs.as_ref()).filter(|_| logprobs),
    };
    if let Some(format) = &settings.output_format {
        output_format(format, &mut config)?;
    }
    if let Some(thinking) = thinking_config(settings) {
        config.set("thinkingConfig", thinking);
    }
    Ok(config)
}

/// `geminiGenerateContentPayloadFromIR`.
pub(super) fn write(request: &RequestHeader, pieces: &[Piece]) -> Result<Json, TranslateError> {
    request.settings.require_streaming()?;
    let tools = request.tools.iter().map(tool).collect::<Result<Vec<_>, _>>()?;
    let choice = request.tool_choice.as_ref();
    let tool_config = choice.map(|choice| tool_config(choice, &request.tools)).transpose()?;
    let generation_config = generation_config(&request.settings)?;
    // The protocol has no tier like `auto`.
    let tier = present(request.settings.service_tier.as_ref()).filter(|tier| tier.as_str() != Some("auto"));
    let tier = tier.map(|tier| match tier.as_str() {
        Some(tier) => write_service_tier(tier).into(),
        None => tier.clone(),
    });
    let Conversation { system, contents, .. } = conversation(pieces)?;
    let contents = contents.into_iter().map(|(is_model, parts)| {
        let role = if is_model { "model" } else { "user" };
        json!({ "role": role, "parts": parts })
    });
    Ok(json!({
        "systemInstruction"?: (!system.is_empty()).then(|| json!({ "parts": system })),
        "contents": contents.collect::<Vec<_>>(),
        "tools"?: (!tools.is_empty()).then(|| json!([json!({ "functionDeclarations": tools })])),
        "toolConfig"?: tool_config.flatten(),
        "generationConfig"?: (!generation_config.is_empty()).then_some(generation_config),
        "serviceTier"?: tier,
    }))
}
