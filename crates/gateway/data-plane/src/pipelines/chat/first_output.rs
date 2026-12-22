//! Whether an event brings the first of the model's output, by which time to
//! first token is taken. Port of
//! `pipelines/chat/common/lib/first-output-token.ts`.

use floway_json::Json;

fn is_text(value: Option<&Json>) -> bool {
    value.and_then(Json::as_str).is_some_and(|text| !text.is_empty())
}

fn items(value: Option<&Json>) -> &[Json] {
    value.and_then(Json::as_array).unwrap_or_default()
}

fn kind(value: &Json) -> &str {
    value.get("type").and_then(Json::as_str).unwrap_or_default()
}

/// Empty text blocks can be announced before upstream generation is invoked.
/// Thinking blocks observed in model-backed producers instead follow generated
/// reasoning, including hidden thinking that never exposes readable text.
///
/// - <https://github.com/xwteam/gemini2api/blob/6b60269a93f075b7cd71d3e0b3161956f10aadef/app/routers/claude.py#L218-L246>
/// - <https://github.com/vllm-project/vllm/blob/3709632ff2944a5f2ecdacc84ede5cd134b7ae08/vllm/entrypoints/anthropic/serving.py#L1065-L1093>
/// - <https://platform.claude.com/docs/en/build-with-claude/streaming#thinking-delta>
pub fn is_anthropic_messages_output(event: &Json) -> bool {
    match kind(event) {
        "content_block_start" => {
            let Some(block) = event.get("content_block") else {
                return false;
            };
            match kind(block) {
                "text" => is_text(block.get("text")),
                "tool_use" | "server_tool_use" | "mcp_tool_use" => is_text(block.get("name")),
                "thinking"
                | "redacted_thinking"
                // https://platform.claude.com/docs/en/agents-and-tools/tool-use/server-tools#the-server_tool_use-block
                | "web_search_tool_result"
                | "web_fetch_tool_result"
                | "advisor_tool_result"
                | "code_execution_tool_result"
                | "bash_code_execution_tool_result"
                | "text_editor_code_execution_tool_result"
                | "tool_search_tool_result"
                | "mcp_tool_result" => true,
                // Among them `container_upload`, `mcp_tool_listing`,
                // `fallback` and `compaction`.
                // https://github.com/anthropics/anthropic-sdk-typescript/blob/2979ed5cef4b2f059b95af23e08728c01e588f86/src/resources/beta/messages/messages.ts#L4869-L4887
                _ => false,
            }
        }
        // https://github.com/anthropics/anthropic-sdk-typescript/blob/2979ed5cef4b2f059b95af23e08728c01e588f86/src/resources/beta/messages/messages.ts#L6139-L6145
        // https://github.com/anthropics/anthropic-sdk-python/blob/b4b7916deaf4e5570cd627b1ae7ee4394a4de39f/src/anthropic/types/beta/beta_usage.py#L38-L72
        "content_block_delta" => event.get("delta").is_some_and(|delta| match kind(delta) {
            "text_delta" => is_text(delta.get("text")),
            "thinking_delta" => is_text(delta.get("thinking")),
            "input_json_delta" => is_text(delta.get("partial_json")),
            "citations_delta" => delta.get("citation").is_some(),
            _ => false,
        }),
        _ => false,
    }
}

/// <https://ai.google.dev/api/generate-content#Part>
pub fn is_gemini_generate_content_output(event: &Json) -> bool {
    let is_output = |part: &Json| {
        is_text(part.get("text"))
            || is_text(part.get("functionCall").and_then(|call| call.get("name")))
            || part.get("inlineData").is_some()
            || part.get("executableCode").is_some()
    };
    items(event.get("candidates")).iter().any(|candidate| {
        let content = candidate.get("content");
        items(content.and_then(|content| content.get("parts")))
            .iter()
            .any(is_output)
    })
}

/// Whether an item is the model's output, or `None` for one of an unknown
/// type.
///
/// - <https://github.com/vllm-project/vllm/blob/3709632ff2944a5f2ecdacc84ede5cd134b7ae08/vllm/entrypoints/openai/responses/streaming_events.py#L562-L595>
/// - <https://developers.openai.com/api/docs/guides/reasoning#reasoning-summaries>
fn is_responses_item_output(item: &Json) -> Option<bool> {
    Some(match kind(item) {
        "message"
        | "reasoning"
        | "function_call"
        | "custom_tool_call"
        | "mcp_call"
        | "mcp_approval_request"
        | "web_search_call"
        | "file_search_call"
        | "computer_call"
        | "tool_search_call"
        | "program"
        | "agent_message"
        | "multi_agent_call"
        | "code_interpreter_call"
        | "local_shell_call"
        | "shell_call"
        | "apply_patch_call"
        | "image_generation_call"
        // https://developers.openai.com/api/docs/guides/tools-tool-search#hosted-tool-search
        // https://developers.openai.com/api/docs/guides/tools-shell#shell-output-in-responses
        // https://developers.openai.com/api/docs/guides/tools-programmatic-tool-calling#understand-program-response-items
        | "tool_search_output"
        | "program_output"
        | "multi_agent_call_output"
        | "shell_call_output" => true,
        // https://github.com/openai/openai-node/blob/61539248cbe04665de68a71e6fd878127ae4db87/src/resources/responses/responses.ts#L5726-L5754
        "function_call_output"
        | "custom_tool_call_output"
        | "computer_call_output"
        | "local_shell_call_output"
        | "apply_patch_call_output"
        | "additional_tools"
        | "mcp_approval_response"
        // https://github.com/sgl-project/sglang/blob/de487f8039e06853b5f376fd5f068ea9d7c400bb/sgl-model-gateway/src/routers/grpc/regular/responses/streaming.rs#L542-L613
        | "mcp_list_tools"
        // https://developers.openai.com/api/docs/guides/compaction
        // https://github.com/openai/codex/blob/e0a64cf2bc4535eb330c22857260a7856c1e8749/codex-rs/protocol/src/models.rs#L1226-L1252
        | "compaction"
        | "compaction_summary"
        | "context_compaction" => false,
        _ => return None,
    })
}

/// <https://github.com/openai/openai-python/tree/ef676dbc199bc09d12a1d051f3b8b2486aa53dc2/src/openai/types/responses>
pub fn is_openai_responses_output(event: &Json) -> bool {
    let is_item = |item: Option<&Json>, unknown: bool| {
        item.filter(|item| !item.is_null())
            .is_some_and(|item| is_responses_item_output(item).unwrap_or(unknown))
    };
    match kind(event) {
        "response.output_item.added" => is_item(event.get("item"), true),
        "response.output_item.done" => is_item(event.get("item"), false),
        // https://github.com/openai/openai-node/blob/1bbc425c836eca65222e7a3a2e79e53a6881ce9c/src/resources/responses/responses.ts#L7769-L7886
        "response.shell_call_output_content.delta" => event
            .get("delta")
            .is_some_and(|delta| is_text(delta.get("stdout")) || is_text(delta.get("stderr"))),
        "response.shell_call_output_content.done" => true,
        // https://github.com/openresponses/openresponses/blob/7078a8f1aecd3d1cd41c9891e21c307fcda7f4af/schema/events.tsp#L5-L37
        "response.completed" | "response.incomplete" | "response.failed" => {
            let response = event.get("response");
            let output = items(response.and_then(|response| response.get("output")));
            output.iter().any(|item| is_item(Some(item), false))
        }
        "response.content_part.added"
        | "response.content_part.done"
        | "response.reasoning_summary_part.added"
        | "response.reasoning_summary_part.done" => event
            .get("part")
            .is_some_and(|part| is_text(part.get("text")) || is_text(part.get("refusal"))),
        "response.output_text.done"
        | "response.reasoning.done"
        | "response.reasoning_text.done"
        | "response.reasoning_summary_text.done" => is_text(event.get("text")),
        "response.refusal.done" => is_text(event.get("refusal")),
        "response.function_call_arguments.done" | "response.mcp_call_arguments.done" => is_text(event.get("arguments")),
        "response.custom_tool_call_input.done" => is_text(event.get("input")),
        "response.code_interpreter_call_code.done" => is_text(event.get("code")),
        "response.shell_call_command.added" | "response.shell_call_command.done" => is_text(event.get("command")),
        "response.apply_patch_call_operation_diff.done" => is_text(event.get("diff")),
        kind => kind.starts_with("response.") && kind.ends_with(".delta") && is_text(event.get("delta")),
    }
}

/// - <https://github.com/openai/openai-python/blob/ef676dbc199bc09d12a1d051f3b8b2486aa53dc2/src/openai/types/chat/chat_completion_chunk.py#L37-L79>
/// - <https://github.com/OpenRouterTeam/docs/blob/427f46bb902c41b6c475dc46e9541c2c4ab9cc90/guides/best-practices/reasoning-tokens.mdx>
pub fn is_openai_chat_completions_output(event: &Json) -> bool {
    let is_call = |call: &Json| {
        let states = |of, name| is_text(call.get(of).and_then(|stated: &Json| stated.get(name)));
        states("function", "name")
            || states("function", "arguments")
            || states("custom", "name")
            || states("custom", "input")
    };
    let is_reasoning_detail = |detail: &Json| match kind(detail) {
        "reasoning.text" => is_text(detail.get("text")),
        "reasoning.summary" => is_text(detail.get("summary")),
        _ => false,
    };
    let is_reasoning_item = |item: &Json| {
        let mut summary = items(item.get("summary")).iter();
        kind(item) == "reasoning" && summary.any(|part| is_text(part.get("text")))
    };
    let choices = items(event.get("choices")).iter();
    choices.filter_map(|choice| choice.get("delta")).any(|delta| {
        let texts = ["content", "refusal", "reasoning", "reasoning_content", "reasoning_text"];
        let of = |name, field| is_text(delta.get(name).and_then(|stated: &Json| stated.get(field)));
        texts.into_iter().any(|name| is_text(delta.get(name)))
            || of("audio", "data")
            || of("audio", "transcript")
            || of("function_call", "name")
            || of("function_call", "arguments")
            || items(delta.get("tool_calls")).iter().any(is_call)
            || items(delta.get("reasoning_details")).iter().any(is_reasoning_detail)
            || items(delta.get("reasoning_items")).iter().any(is_reasoning_item)
    })
}
