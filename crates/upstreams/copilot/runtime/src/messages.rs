//! What Copilot takes of Anthropic Messages. Port of `lib/` and `stages/` in
//! `upstreams/copilot/runtime/src/pipelines/chat/anthropic-messages`.

use floway_http::HttpHeaders;
use floway_images::SizeCaps;
use floway_json::{Json, JsonObject, ObjectExt as _, json, parse};
use floway_protocols::anthropic_messages::prompt_too_long_body;
use floway_protocols::common::BufferedHttpBody;
use floway_upstream_runtime::body::body_snippet;
use floway_upstream_runtime::uuid::{self, versioned};
use floway_upstream_runtime::{OperationError, ResponseHead};
use sha2::{Digest as _, Sha256};

use crate::headers::CLAUDE_AGENT_USER_AGENT;
use crate::images::{Path, Step};
use crate::raw_model::{public_id, without_date};

/// `CONTEXT_1M_BETA`.
pub const LONG_CONTEXT_BETA: &str = "context-1m-2025-08-07";

const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
const CONTEXT_MANAGEMENT_BETA: &str = "context-management-2025-06-27";
/// `ALLOWED_ANTHROPIC_BETAS`: Copilot refuses a request with any other.
const ALLOWED_BETAS: [&str; 3] = [
    INTERLEAVED_THINKING_BETA,
    CONTEXT_MANAGEMENT_BETA,
    "advanced-tool-use-2025-11-20",
];

fn is_type(value: &Json, kind: &str) -> bool {
    value.get("type").and_then(Json::as_str) == Some(kind)
}

fn list<'j>(value: &'j Json, key: &str) -> &'j [Json] {
    value.get(key).and_then(Json::as_array).unwrap_or_default()
}

/// `parseUserIdMetadata`: whose session of Claude Code a request is of, and
/// which. Older versions tell it as `user_<id>_account__session_<id>`, newer
/// ones as JSON.
///
/// - <https://github.com/caozhiyuan/copilot-api/blob/main/src/lib/utils.ts#L151>
/// - <https://github.com/caozhiyuan/copilot-api/blob/main/src/lib/utils.ts#L230>
fn claude_code_session(user_id: &str) -> (Option<String>, Option<String>) {
    let mut users = user_id.match_indices("user_").filter_map(|(at, start)| {
        let rest = &user_id[at + start.len()..];
        let (id, rest) = rest.split_at(rest.find('_')?);
        (!id.is_empty() && rest.starts_with("_account")).then(|| id.to_owned())
    });
    let user = users.next();
    let last_line = user_id.rsplit(['\n', '\r', '\u{2028}', '\u{2029}']).next();
    let session = last_line.and_then(|line| line.split_once("_session_"));
    let session = session.map(|(_, id)| id.to_owned()).filter(|id| !id.is_empty());
    if user.is_some() && session.is_some() {
        return (user, session);
    }
    let stated = parse(user_id).ok();
    let text = |key: &str| {
        let text = stated.as_ref()?.get(key)?.as_str()?;
        (!text.is_empty()).then(|| text.to_owned())
    };
    (
        user.or_else(|| text("device_id")).or_else(|| text("account_uuid")),
        session.or_else(|| text("session_id")),
    )
}

/// `deriveSessionInteractionId`: always the same for a session, without telling
/// which it is.
fn interaction_id(session_id: &str) -> String {
    let hash = Sha256::digest(session_id);
    let bytes = std::array::from_fn(|at| hash[at]);
    uuid::text(versioned(bytes, 4))
}

/// `isClaudeAgentIdentityRejected`: Copilot answers a request for one of these
/// as Claude Code with 403, `x-endpoint-integration-forbidden`.
///
/// - <https://github.com/microsoft/vscode-copilot-chat/blob/5863f5a7088958050792b5dccbe8b46c6e13eccc/src/extension/chatSessions/claude/node/claudeLanguageModelServer.ts#L479-L516>
/// - <https://github.com/caozhiyuan/copilot-api/blob/88840ed80000635902b90a35989b1e795d289fdf/src/services/copilot/create-messages.ts#L110-L116>
fn refuses_claude_agent(model: &str) -> bool {
    let id = public_id(model);
    let rest = id.strip_prefix("claude-opus-4-8");
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

/// `applyAnthropicClaudeCodeIdentityHeaders`: what VS Code sends for a session
/// of Claude Code, which goes without `copilot-integration-id`. Whether it is
/// one that it is sent as.
pub fn identity_headers(payload: &Json, model: &str, headers: &mut Vec<(&'static str, String)>) -> bool {
    let user_id = payload.get("metadata").and_then(|metadata| metadata.get("user_id"));
    let user_id = user_id.and_then(Json::as_str).unwrap_or_default();
    let (user, session) = claude_code_session(user_id);
    let Some(session) = session else { return false };
    headers.push(("x-interaction-id", interaction_id(&session)));
    if user.is_none() || refuses_claude_agent(model) {
        return false;
    }
    headers.push(("user-agent", CLAUDE_AGENT_USER_AGENT.to_owned()));
    headers.push(("openai-intent", "messages-proxy".to_owned()));
    headers.push(("x-interaction-type", "messages-proxy".to_owned()));
    true
}

/// `lastUserMessageText`.
fn last_user_text(payload: &Json) -> String {
    let message = list(payload, "messages").last();
    let message = message.filter(|message| message.get("role").and_then(Json::as_str) == Some("user"));
    let Some(content) = message.and_then(|message| message.get("content")) else {
        return String::new();
    };
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    let blocks = content.as_array().unwrap_or_default().iter();
    let texts = blocks.filter(|block| is_type(block, "text"));
    let texts = texts.filter_map(|block| block.get("text").and_then(Json::as_str));
    let texts = texts.filter(|text| !text.is_empty() && !text.starts_with("<system-reminder>"));
    texts.collect::<Vec<_>>().join("\n\n")
}

/// `AnthropicCompactClass`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CompactTurn {
    Request,
    AutoContinue,
}

/// `classifyAnthropicCompact`: whether a client compacts its conversation with
/// a request, or goes on after that by itself. The texts are those of
/// copilot-api, letter by letter.
///
/// - <https://github.com/caozhiyuan/copilot-api/blob/main/src/lib/compact.ts>
/// - <https://github.com/caozhiyuan/copilot-api/blob/main/src/routes/messages/preprocess.ts>
pub fn compact_turn(payload: &Json) -> Option<CompactTurn> {
    const TEXT_ONLY_GUARD: &str = "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.";
    const SUMMARY_PROMPT_START: &str = "Your task is to create a detailed summary of the conversation so far";
    const MESSAGE_SECTIONS: [&str; 2] = ["Pending Tasks:", "Current Work:"];
    const SYSTEM_PROMPT_STARTS: [&str; 2] = [
        "You are a helpful AI assistant tasked with summarizing conversations",
        "You are an anchored context summarization assistant for coding sessions.",
    ];
    const AUTO_CONTINUE_PROMPT_STARTS: [&str; 3] = [
        "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.",
        "Continue if you have next steps, or stop and ask for clarification if you are unsure how to proceed.",
        "The previous request exceeded the provider's size limit due to large media attachments. The conversation was compacted and media files were removed from context.",
    ];
    let text = last_user_text(payload);
    let asks = text.contains(TEXT_ONLY_GUARD)
        && text.contains(SUMMARY_PROMPT_START)
        && MESSAGE_SECTIONS.iter().any(|section| text.contains(section));
    if asks {
        return Some(CompactTurn::Request);
    }
    if AUTO_CONTINUE_PROMPT_STARTS.iter().any(|start| text.starts_with(start)) {
        return Some(CompactTurn::AutoContinue);
    }
    let summarizes = |text: &str| SYSTEM_PROMPT_STARTS.iter().any(|start| text.starts_with(start));
    let system = payload.get("system")?;
    let is_summary = system.as_str().is_some_and(summarizes)
        || system.as_array().unwrap_or_default().iter().any(|block| {
            let text = block.get("text").and_then(Json::as_str);
            text.is_some_and(summarizes)
        });
    is_summary.then_some(CompactTurn::Request)
}

/// `deriveAnthropicInitiator`: results of tools are not from a person.
fn is_from_user(payload: &Json) -> bool {
    let last = list(payload, "messages").last();
    let last = last.filter(|message| message.get("role").and_then(Json::as_str) == Some("user"));
    last.is_some_and(|message| match message.get("content").and_then(Json::as_array) {
        Some(blocks) => blocks.iter().any(|block| !is_type(block, "tool_result")),
        None => true,
    })
}

/// `anthropicMessagesHaveImage`. Copilot takes images for text unless it is
/// told that there are some.
/// <https://github.com/caozhiyuan/copilot-api/commit/1f6b98924ae092db9b2010846c32e5cbf10817df>
fn has_image(payload: &Json) -> bool {
    let is_image = |block: &Json| {
        is_type(block, "image")
            || is_type(block, "tool_result") && list(block, "content").iter().any(|inner| is_type(inner, "image"))
    };
    let messages = list(payload, "messages").iter();
    messages.flat_map(|message| list(message, "content")).any(is_image)
}

/// `deriveAnthropicMessagesWireHeaders`, and that of counting tokens, where no
/// turn is told apart.
pub fn wire_headers(turn: Option<CompactTurn>, body: &Json) -> Vec<(&'static str, String)> {
    let is_user = turn.is_none() && is_from_user(body);
    let mut headers = vec![("x-initiator", if is_user { "user" } else { "agent" }.to_owned())];
    if has_image(body) {
        headers.push(("copilot-vision-request", "true".to_owned()));
    }
    if turn == Some(CompactTurn::Request) {
        headers.push(("x-interaction-type", "conversation-compaction".to_owned()));
    }
    headers
}

/// `normalizeCopilotAnthropicBeta`. Without any from the client, thinking gets
/// the one that VS Code sends for it.
///
/// - <https://github.com/microsoft/vscode/blob/a234109a108ad2ca78b7d0883688b0a84e3fab42/extensions/copilot/src/platform/endpoint/node/chatEndpoint.ts#L262-L282>
/// - <https://github.com/microsoft/vscode/blob/a234109a108ad2ca78b7d0883688b0a84e3fab42/extensions/copilot/src/extension/chatSessions/claude/node/claudeLanguageModelServer.ts#L413-L427>
pub fn beta(asked: &[String], payload: &Json) -> Vec<&'static str> {
    let mut beta: Vec<&'static str> = Vec::new();
    for flag in asked {
        let allowed = ALLOWED_BETAS.into_iter().find(|allowed| allowed == flag);
        if let Some(allowed) = allowed.filter(|allowed| !beta.contains(allowed)) {
            beta.push(allowed);
        }
    }
    let has_budget = payload.get("thinking").is_some_and(|thinking| {
        is_type(thinking, "enabled") && thinking.get("budget_tokens").is_some_and(Json::is_truthy)
    });
    if asked.is_empty() && has_budget {
        beta.push(INTERLEAVED_THINKING_BETA);
    }
    if payload.get("context_management").is_some() && !beta.contains(&CONTEXT_MANAGEMENT_BETA) {
        beta.push(CONTEXT_MANAGEMENT_BETA);
    }
    beta
}

/// `parseClaudeFamilyVersion`. More than three digits are a date rather than a
/// minor version.
fn family_and_version(model: &str) -> Option<(&str, f64, f64)> {
    let digits = |text: &str| text.find(|char: char| !char.is_ascii_digit()).unwrap_or(text.len());
    let name = without_date(model).strip_prefix("claude-")?;
    let (family, version) = name.split_once('-')?;
    let (major, rest) = version.split_at(digits(version));
    let is_family = !family.is_empty() && family.bytes().all(|byte| byte.is_ascii_lowercase());
    if !is_family || major.is_empty() {
        return None;
    }
    let is_end = |rest: &str| rest.is_empty() || rest.starts_with('-');
    let minor = rest.strip_prefix(['.', '-']).and_then(|rest| {
        let (minor, rest) = rest.split_at(digits(rest));
        ((1..=3).contains(&minor.len()) && is_end(rest)).then_some(minor)
    });
    if minor.is_none() && !is_end(rest) {
        return None;
    }
    let number = |text: &str| text.parse::<f64>().unwrap_or(f64::INFINITY);
    Some((family, number(major), minor.map_or(0.0, number)))
}

/// `isVersionAtLeast(version, 4, 7)`.
fn is_4_7_or_later((_, major, minor): (&str, f64, f64)) -> bool {
    major > 4.0 || major == 4.0 && minor >= 7.0
}

/// `claudeImageCaps`: Opus looks at more pixels from 4.7 on.
///
/// - <https://docs.claude.com/en/docs/build-with-claude/vision>
/// - <https://docs.claude.com/en/docs/build-with-claude/vision#evaluate-image-size>
pub fn image_caps(model: &str) -> SizeCaps {
    let version = family_and_version(model);
    let is_high = version.is_some_and(|version| version.0 == "opus" && is_4_7_or_later(version));
    let (long_edge, area) = if is_high {
        (2576.0, 3_588_000.0)
    } else {
        (1568.0, 1_176_000.0)
    };
    SizeCaps {
        max_long_edge: Some(long_edge),
        max_short_edge: None,
        max_area: Some(area),
    }
}

/// `collectImageBlocks`: where the sources of images are that are inside of the
/// request.
pub fn image_sources(payload: &Json) -> Vec<Path> {
    let is_inside =
        |block: &Json| is_type(block, "image") && block.get("source").is_some_and(|source| is_type(source, "base64"));
    let mut paths = Vec::new();
    for (message_at, message) in list(payload, "messages").iter().enumerate() {
        for (at, block) in list(message, "content").iter().enumerate() {
            let block_path = [
                Step::Key("messages"),
                Step::At(message_at),
                Step::Key("content"),
                Step::At(at),
            ];
            let mut found = |inner: &[Step]| {
                paths.push([&block_path, inner, &[Step::Key("source")]].concat());
            };
            if is_inside(block) {
                found(&[]);
            } else if is_type(block, "tool_result") {
                let content = list(block, "content").iter().enumerate();
                for (inner, _) in content.filter(|(_, inner)| is_inside(inner)) {
                    found(&[Step::Key("content"), Step::At(inner)]);
                }
            }
        }
    }
    paths
}

/// `promoteAnthropicThinkingDisplay`: has Copilot send what a model thinks, as
/// it otherwise is silent for so long that the connection is cut, after some 60
/// seconds. Whether the client is not to see it, which gets the signatures
/// only.
///
/// - <https://github.com/ericc-ch/copilot-api/issues/223>
/// - <https://github.com/copilot-extensions/user-feedback/issues/2>
/// - <https://github.com/microsoft/vscode-copilot-release/issues/7640>
/// - <https://github.com/anthropics/claude-code/issues/46987>
pub fn show_thinking(payload: &mut JsonObject, model: &str) -> bool {
    let thinking = payload.get("thinking");
    let thinking = thinking.filter(|thinking| is_type(thinking, "enabled") || is_type(thinking, "adaptive"));
    let Some(thinking) = thinking else { return false };
    let display = match thinking.get("display") {
        Some(display) => display.as_str(),
        None if family_and_version(model).is_some_and(is_4_7_or_later) => Some("omitted"),
        None => Some("summarized"),
    };
    let is_omitted = display == Some("omitted");
    if (is_omitted || display == Some("summarized"))
        && let Some(thinking) = payload.get_mut("thinking").and_then(Json::as_object_mut)
    {
        thinking.set("display", "summarized");
    }
    is_omitted
}

/// `omitThinkingTextFromEvent`. `None` if nothing is left of the event.
pub fn without_thinking(mut event: Json) -> Option<Json> {
    let is_of = |key: &str, kind: &str| event.get(key).is_some_and(|value| is_type(value, kind));
    if is_type(&event, "content_block_start") && is_of("content_block", "thinking") {
        let block = event.as_object_mut().and_then(|event| event.get_mut("content_block"));
        if let Some(block) = block.and_then(Json::as_object_mut) {
            block.set("thinking", "");
        }
    } else if is_type(&event, "content_block_delta") && is_of("delta", "thinking_delta") {
        return None;
    }
    Some(event)
}

/// States that a message came by the fast lane, which Copilot does not.
pub fn stamp_fast(event: &mut Json) {
    if !is_type(event, "message_start") {
        return;
    }
    let message = event.as_object_mut().and_then(|event| event.get_mut("message"));
    if let Some(message) = message.and_then(Json::as_object_mut) {
        let mut usage = message
            .get("usage")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        usage.set("speed", "fast");
        message.set("usage", usage);
    }
}

/// `applyTopLevelCacheControl`: moves `cache_control` of the whole request to
/// its last block that can have it, as Copilot has refused it anywhere else.
///
/// - <https://github.com/anthropics/anthropic-sdk-typescript/blob/a53f60d59ca904f3e79296586642aac3ce68ae02/src/resources/messages/messages.ts#L2909-L2913>
/// - <https://github.com/caozhiyuan/copilot-api/issues/269>
fn move_cache_control(payload: &mut JsonObject) {
    let Some(cache_control) = payload.shift_remove("cache_control") else {
        return;
    };
    let is_cacheable = |block: &Json| {
        let kinds = ["text", "image", "tool_use", "tool_result"];
        kinds.into_iter().any(|kind| is_type(block, kind))
    };
    // Where the last such block is. A text is one by itself.
    let messages = payload.get("messages").and_then(Json::as_array).unwrap_or_default();
    let last = messages.iter().enumerate().rev().find_map(|(at, message)| {
        let content = message.get("content")?;
        if content.as_text().is_some() {
            return Some((at, None));
        }
        let block = content.as_array()?.iter().rposition(is_cacheable)?;
        Some((at, Some(block)))
    });
    let Some((at, block)) = last else { return };
    let is_set = |block: usize| {
        let content = messages[at].get("content").and_then(Json::as_array).unwrap_or_default();
        content[block].get("cache_control").is_some()
    };
    if block.is_some_and(is_set) {
        return;
    }
    let message = payload.get_mut("messages").and_then(Json::as_array_mut);
    let content = message.and_then(|messages| messages[at].as_object_mut()?.get_mut("content"));
    let Some(content) = content else { return };
    match block {
        None => {
            let block = json!({ "type": "text", "text": content.clone(), "cache_control": cache_control });
            *content = Json::array(vec![block]);
        }
        Some(block) => {
            let block = content.as_array_mut().and_then(|blocks| blocks[block].as_object_mut());
            if let Some(block) = block {
                block.set("cache_control", cache_control);
            }
        }
    }
}

fn is_extended(block: &Json) -> bool {
    let cache_control = block.get("cache_control").and_then(Json::as_object);
    cache_control.is_some_and(|control| control.contains_key("scope") || control.contains_key("ttl"))
}

/// `stripExtensionsFromBlock`.
fn strip_extensions(block: &mut Json) {
    if !is_extended(block) {
        return;
    }
    let Some(block) = block.as_object_mut() else { return };
    let cache_control = block.get_mut("cache_control").and_then(Json::as_object_mut);
    let is_empty = cache_control.is_some_and(|control| {
        control.shift_remove("scope");
        control.shift_remove("ttl");
        control.is_empty()
    });
    if is_empty {
        block.shift_remove("cache_control");
    }
}

/// `stripCacheControlExtensions`: Copilot knows no `scope` and no `ttl`.
///
/// - <https://github.com/caozhiyuan/copilot-api/issues/143>
/// - <https://github.com/caozhiyuan/copilot-api/issues/144>
/// - <https://github.com/caozhiyuan/copilot-api/issues/269>
fn strip_cache_control_extensions(payload: &mut JsonObject) {
    let has_extended_inside =
        |block: &Json| is_type(block, "tool_result") && list(block, "content").iter().any(is_extended);
    let is_affected = |block: &Json| is_extended(block) || has_extended_inside(block);
    for key in ["system", "tools"] {
        let blocks = payload.get(key).and_then(Json::as_array).unwrap_or_default();
        if blocks.iter().any(is_extended) {
            let blocks = payload.get_mut(key).and_then(Json::as_array_mut);
            blocks.into_iter().flatten().for_each(strip_extensions);
        }
    }
    let is_message_affected = |message: &Json| list(message, "content").iter().any(is_affected);
    let messages = payload.get("messages").and_then(Json::as_array).unwrap_or_default();
    if !messages.iter().any(is_message_affected) {
        return;
    }
    let messages = payload.get_mut("messages").and_then(Json::as_array_mut);
    for message in messages
        .into_iter()
        .flatten()
        .filter(|message| is_message_affected(message))
    {
        let content = message.as_object_mut().and_then(|message| message.get_mut("content"));
        let blocks = content.and_then(Json::as_array_mut);
        for block in blocks.into_iter().flatten().filter(|block| is_affected(block)) {
            strip_extensions(block);
            if has_extended_inside(block) {
                let content = block.as_object_mut().and_then(|block| block.get_mut("content"));
                let inner = content.and_then(Json::as_array_mut);
                inner.into_iter().flatten().for_each(strip_extensions);
            }
        }
    }
}

/// `stripEagerInputStreaming`: "Extra inputs are not permitted".
/// <https://github.com/anthropics/anthropic-sdk-typescript/blob/a53f60d59ca904f3e79296586642aac3ce68ae02/src/resources/messages/messages.ts#L1761>
fn strip_eager_input_streaming(payload: &mut JsonObject) {
    const KEY: &str = "eager_input_streaming";
    let tools = payload.get("tools").and_then(Json::as_array).unwrap_or_default();
    if !tools.iter().any(|tool| tool.get(KEY).is_some()) {
        return;
    }
    let tools = payload.get_mut("tools").and_then(Json::as_array_mut);
    for tool in tools.into_iter().flatten().filter(|tool| tool.get(KEY).is_some()) {
        if let Some(tool) = tool.as_object_mut() {
            tool.shift_remove(KEY);
        }
    }
}

/// The body for `/v1/messages`, but for the model. What `speed` asks for is
/// told by the model, and any other than Anthropic's own is Copilot's to
/// refuse.
/// <https://docs.claude.com/en/build-with-claude/fast-mode>
pub fn shape(payload: &mut JsonObject) {
    if matches!(payload.get("speed").and_then(Json::as_str), Some("fast" | "standard")) {
        payload.shift_remove("speed");
    }
    move_cache_control(payload);
    strip_cache_control_extensions(payload);
    strip_eager_input_streaming(payload);
}

/// `rewriteAnthropicContextWindowError`: a conversation that is too long, told
/// in the words that have Claude Code compact it.
pub fn explain_too_long(error: OperationError) -> OperationError {
    let is_too_long = |text: &str| {
        text.contains("Request body is too large for model context window") || text.contains("context_length_exceeded")
    };
    let is_told = match &error {
        OperationError::Protocol { error, .. } => {
            let text = |key: &str| error.get("error")?.get(key)?.as_str();
            text("message").is_some_and(is_too_long) || text("type").is_some_and(is_too_long)
        }
        OperationError::Raw { body, .. } => !matches!(body, BufferedHttpBody::None) && is_too_long(&body_snippet(body)),
        OperationError::Transport { .. } | OperationError::Internal(_) => false,
    };
    match error {
        OperationError::Protocol { head, .. } | OperationError::Raw { head, .. } if is_told => {
            OperationError::Protocol {
                head: ResponseHead {
                    status: 400,
                    headers: head.headers,
                },
                error: prompt_too_long_body(),
            }
        }
        error => error,
    }
}

/// What a client is told that asks for speed where there is none.
pub fn no_fast_lane(model_id: &str) -> OperationError {
    let message = format!("'{model_id}' does not support the `speed` parameter.");
    OperationError::Protocol {
        head: ResponseHead {
            status: 400,
            headers: HttpHeaders::new(),
        },
        error: json!({
            "type": "error",
            "error": json!({ "type": "invalid_request_error", "message": message }),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_sessions_of_claude_code() {
        let some = |text: &str| Some(text.to_owned());
        assert_eq!(claude_code_session("user_a_account__session_b"), (some("a"), some("b")));
        assert_eq!(claude_code_session("user__account_x_session_"), (None, None));
        let json = r#"{"device_id":"","account_uuid":"u","session_id":"s"}"#;
        assert_eq!(claude_code_session(json), (some("u"), some("s")));
        assert_eq!(claude_code_session("a_session_b\nc"), (None, None));
    }

    #[test]
    fn reads_versions() {
        for (id, version) in [
            ("claude-opus-4.7-high", Some(("opus", 4.0, 7.0))),
            ("claude-opus-4-20250514-x", Some(("opus", 4.0, 0.0))),
            ("claude-sonnet-5", Some(("sonnet", 5.0, 0.0))),
            ("claude-opus-4.2025", None),
            ("claude-3-5-sonnet", None),
        ] {
            assert_eq!(family_and_version(id), version, "{id}");
        }
    }
}
