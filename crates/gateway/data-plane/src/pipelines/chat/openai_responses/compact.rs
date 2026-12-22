//! Compactions that any upstream can go on from. Port of
//! `openai-responses/lib/compact.ts` and of the `shim-compact` stage.

use anyhow::{Error, bail, ensure};
use floway_http::HttpHeaders;
use floway_json::{Json, JsonObject, ObjectExt, json, json_object, string};
use floway_protocols::openai_responses::{
    GeneratedItem, ResponsesAccumulator, compaction_to_events, is_compaction_item, opaque_result_to_events,
};
use floway_upstream_runtime::ops::{EventStream, OperationOk, ResponsesAction, ResponsesRequest};
use floway_upstream_runtime::{OperationError, ResponseHead, UpstreamContractError};
use floway_upstream_shared::options::ResponsesCompaction;
use futures_util::{StreamExt, stream};

use super::affinity::ENCRYPTED_CONTENT;
use super::resource::complete_usage;
use super::usage::sum_usage;
use super::{TARGETS, hosted, input, kind, text};
use crate::pipelines::chat::{Attempt, Protocol, opaque_json, pick_target};
use crate::pipelines::common::errors::stream_error;
use crate::pipelines::common::stamp::hex_id;
use crate::pipelines::common::{Attempted, TranslationRecord};

/// Vendored from openai/codex (Apache-2.0):
/// <https://github.com/openai/codex/blob/ba2b67f9cda954bcdda43c2a65ac58e807b996bd/codex-rs/prompts/templates/compact/prompt.md>
const SUMMARIZATION_PROMPT: &str = "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.

Include:
- Current progress and key decisions made
- Important context, constraints, or user preferences
- What remains to be done (clear next steps)
- Any critical data, examples, or references needed to continue

Be concise, structured, and focused on helping the next LLM seamlessly continue the work.";

/// Compactors that share the cache keep the usual system prompt, tools and
/// history, and append one instruction that forbids using tools.
///
/// - <https://github.com/anomalyco/opencode/blob/a34961825be13a31daa76f33a8b47efcd198cfef/packages/core/src/session/compaction.ts#L272-L309>
/// - <https://github.com/microsoft/vscode-copilot-chat/blob/5863f5a7088958050792b5dccbe8b46c6e13eccc/src/extension/prompts/node/agent/summarizedConversationHistory.tsx#L1086-L1106>
const TEXT_ONLY: &str = "Do not call any tools while writing this summary; respond with text only.";

/// Vendored from openai/codex (Apache-2.0):
/// <https://github.com/openai/codex/blob/ba2b67f9cda954bcdda43c2a65ac58e807b996bd/codex-rs/prompts/templates/compact/summary_prefix.md>
/// <https://github.com/openai/codex/blob/ba2b67f9cda954bcdda43c2a65ac58e807b996bd/codex-rs/core/src/compact.rs#L271>
const SUMMARY_PREFIX: &str = "Another language model started to solve this problem and produced a summary of its thinking process. You also have access to the state of the tools that were used by that language model. Use this to build on the work that has already been done and avoid duplicating work. Here is the summary produced by the other language model, use the information in this summary to assist with your own analysis:";

const EXACT_REPEAT_PREFIX: &str =
    "Repeat the following text exactly, which may contain a compaction summary, character for character.";
const EXACT_REPEAT_SUFFIX: &str =
    "Output only the exact summary text, with no preface, explanation, markdown fence, or changes.";

fn message(role: &str, text: &str) -> Json {
    json!({
        "type": "message",
        "role": role,
        "content": vec![json!({ "type": "input_text", "text": text })],
    })
}

/// The items a compaction of Floway's stands for.
fn portable_items(item: &Json) -> Option<Json> {
    if !is_compaction_item(item) {
        return None;
    }
    let items = opaque_json::decode(text(item, ENCRYPTED_CONTENT)?)?;
    let is_item = |item: &Json| text(item, "type").is_some();
    items.as_array()?.iter().all(is_item).then_some(items)
}

/// `isOpenAIResponsesCompactShimItem`.
pub fn is_portable_compaction(item: &Json) -> bool {
    portable_items(item).is_some()
}

/// `encodeShimCompactionPayload`.
fn portable(summary: &str) -> anyhow::Result<String> {
    opaque_json::encode(&Json::from(vec![message("user", summary)]))
}

/// `expandShimCompactionItems`: replaces Floway's compactions by the items
/// they stand for.
fn expand(payload: &mut JsonObject) {
    let items = input(payload);
    if !items.iter().any(is_portable_compaction) {
        return;
    }
    let expanded = items.iter().flat_map(|item| match portable_items(item) {
        Some(items) => items.as_array().unwrap_or_default().to_vec(),
        None => vec![item.clone()],
    });
    let expanded: Vec<_> = expanded.collect();
    payload.set("input", expanded);
}

fn is_trigger(item: &Json) -> bool {
    kind(item) == "compaction_trigger"
}

/// The text an assistant closed: `summaryTextFrom`.
fn summary_of(response: &Json) -> String {
    let items = response.get("output").and_then(Json::as_array).unwrap_or_default();
    let messages = items.iter().filter(|item| kind(item) == "message");
    let parts = messages.flat_map(|item| item.get("content").and_then(Json::as_array).unwrap_or_default());
    parts
        .filter(|part| kind(part) == "output_text")
        .filter_map(|part| text(part, "text"))
        .collect()
}

/// `completeOpenAIResponsesCompaction`. A compaction has to state its usage,
/// and there is no way to say that nobody knows it.
///
/// - <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/public/openapi/openapi.json#L2384-L2429>
/// - <https://github.com/openresponses/openresponses/blob/92c12d96d7b61d6d15e2214daa5e9c6000ab6e1c/public/openapi/openapi.json#L3935-L4008>
pub fn complete_compaction(compaction: &Json, created_at: i64) -> anyhow::Result<Json> {
    let Some(usage) = compaction.get("usage").filter(|usage| !usage.is_null()) else {
        let mut headers = HttpHeaders::new();
        headers.set("content-type", "application/json");
        let message =
            "OpenAI Responses compaction upstream reported no token usage; the compaction resource requires it";
        bail!(UpstreamContractError::new(
            message,
            &ResponseHead { status: 200, headers },
            ""
        ));
    };
    let stated = compaction.as_object().cloned().unwrap_or_default();
    Ok(json!({
        ..&stated,
        "object": "response.compaction",
        "created_at": created_at,
        "usage": complete_usage(usage),
    }))
}

/// `collectOpenAIResponsesStreamToResult`: reads a response to its end, so that
/// whoever measures it sees that.
async fn collect(mut events: EventStream) -> Result<Json, Error> {
    let mut accumulator = ResponsesAccumulator::default();
    while let Some(event) = events.next().await {
        accumulator.accept(&event.map_err(stream_error)?);
    }
    Ok(accumulator.result()?)
}

struct Turn {
    head: ResponseHead,
    response: Json,
    translation: Option<TranslationRecord>,
}

/// Has the upstream answer within Floway. The answer to a turn that failed is
/// the answer to the client.
async fn generate(attempt: Attempt<'_>, payload: JsonObject) -> Result<Turn, Box<Attempted<EventStream>>> {
    let request = ResponsesRequest {
        payload: payload.into(),
        action: ResponsesAction::Generate,
    };
    let Attempted { outcome, translation } = Box::pin(hosted::ask(attempt, request)).await;
    let ok = outcome.map_err(|error| {
        Box::new(Attempted {
            outcome: Err(error),
            translation: None,
        })
    });
    let OperationOk { head, body } = match ok {
        Ok(ok) => ok,
        Err(mut failed) => {
            failed.translation = translation;
            return Err(failed);
        }
    };
    let response = collect(body).await.map_err(|error| Box::new(internal(error)))?;
    Ok(Turn {
        head,
        response,
        translation,
    })
}

fn internal(error: Error) -> Attempted<EventStream> {
    Attempted::from(Err(OperationError::Internal(error)))
}

fn compaction_of(summary: &str, response: &Json) -> anyhow::Result<Json> {
    let stated = response.as_object().cloned().unwrap_or_default();
    let item = json!({
        "type": "compaction",
        "id": GeneratedItem::Compaction.id(rand::random()),
        "encrypted_content": portable(&format!("{SUMMARY_PREFIX}\n{summary}"))?,
    });
    Ok(json!({
        ..&stated,
        "id": hex_id("resp_compact_shim_"),
        "object": "response.compaction",
        "output": vec![item],
    }))
}

/// `runSimulatedCompaction`: asks for a summary behind the conversation as it
/// is, and then once more without its instructions if no text came.
async fn simulate(attempt: Attempt<'_>, payload: &JsonObject) -> Result<Turn, Box<Attempted<EventStream>>> {
    let history = input(payload).iter().filter(|item| !is_trigger(item)).cloned();
    let history: Vec<_> = history.collect();
    let ask = |input: Vec<Json>| generate(attempt, json_object! { ..payload, "input": input, "store": false });

    let mut items = history.clone();
    items.push(message("user", &format!("{SUMMARIZATION_PROMPT}\n\n{TEXT_ONLY}")));
    let first = ask(items).await?;
    let mut summary = summary_of(&first.response);
    let mut turn = first;
    if string::trim(&summary).is_empty() {
        tracing::warn!(
            "OpenAI Responses compact shim cache-sharing summarization returned no assistant text; retrying with the legacy system-prompt summarizer"
        );
        let mut items = vec![message("system", SUMMARIZATION_PROMPT)];
        items.extend(history);
        items.push(message(
            "user",
            "<system-reminder>Produce the handoff summary now per the instructions above.</system-reminder>",
        ));
        let mut second = ask(items).await?;
        summary = summary_of(&second.response);
        if string::trim(&summary).is_empty() {
            return Err(Box::new(internal(Error::msg(
                "OpenAI Responses compact shim: the summarization turn closed no assistant text to summarize",
            ))));
        }
        let usage = sum_usage(turn.response.get("usage"), second.response.get("usage"));
        if let Some(usage) = usage
            && let Some(response) = second.response.as_object_mut()
        {
            response.set("usage", usage);
        }
        turn = second;
    }
    turn.response = compaction_of(&summary, &turn.response).map_err(|error| Box::new(internal(error)))?;
    Ok(turn)
}

/// `runDecryptCompactionOutput`: has the model that wrote a compaction repeat
/// it, and puts the text into one that any upstream can go on from.
async fn decrypt(attempt: Attempt<'_>, head: ResponseHead, native: Json) -> Result<Turn, Box<Attempted<EventStream>>> {
    let stated = native.as_object().cloned().unwrap_or_default();
    let mut usage = stated.get("usage").filter(|usage| !usage.is_null()).cloned();
    let mut translation = None;
    let mut saw_compaction = false;
    let mut output = Vec::new();
    for item in stated.get("output").and_then(Json::as_array).unwrap_or_default() {
        let Some(item) = item
            .as_object()
            .filter(|_| is_compaction_item(item) && text(item, ENCRYPTED_CONTENT).is_some())
        else {
            output.push(item.clone());
            continue;
        };
        saw_compaction = true;
        let items = vec![
            message("system", EXACT_REPEAT_PREFIX),
            item.clone().into(),
            message("system", EXACT_REPEAT_SUFFIX),
        ];
        let turn = generate(attempt, json_object! { "input": items, "store": false }).await?;
        translation = turn.translation.or(translation);
        let repeated = summary_of(&turn.response);
        let sealed = || {
            ensure!(
                !repeated.is_empty(),
                "OpenAI Responses compact decryption: the replay turn closed no assistant text"
            );
            portable(&repeated)
        };
        let sealed = sealed().map_err(|error| Box::new(internal(error)))?;
        usage = sum_usage(usage.as_ref(), turn.response.get("usage"));
        output.push(json!({ ..item, "encrypted_content": sealed }));
    }
    if !saw_compaction {
        return Err(Box::new(internal(Error::msg(
            "OpenAI Responses compact decryption: native compaction returned no compaction output item",
        ))));
    }
    Ok(Turn {
        head,
        response: json!({ ..&stated, "output": output, "usage"?: usage }),
        translation,
    })
}

/// Asks for a response or a compaction. Floway writes compactions for upstreams
/// that have none of their own, or whose own nobody else could read.
pub async fn ask(attempt: Attempt<'_>, mut request: ResponsesRequest) -> Attempted<EventStream> {
    let is_compact = request.action == ResponsesAction::Compact;
    let Some(payload) = request.payload.as_object_mut() else {
        return hosted::ask(attempt, request).await;
    };
    expand(payload);
    if !is_compact && !input(payload).iter().any(is_trigger) {
        return hosted::ask(attempt, request).await;
    }
    let model = &attempt.candidate.model;
    let is_native = pick_target(&TARGETS, model.endpoints) == Some(Protocol::OpenAiResponses);
    let compaction = match model.options.openai_responses_compaction {
        compaction if is_native => compaction,
        _ => ResponsesCompaction::Shim,
    };
    let answered = match compaction {
        ResponsesCompaction::Native => return hosted::ask(attempt, request).await,
        ResponsesCompaction::Shim => simulate(attempt, payload).await,
        ResponsesCompaction::NativeDecrypt => {
            let Attempted { outcome, translation } = hosted::ask(attempt, request).await;
            let OperationOk { head, body } = match outcome {
                Ok(ok) => ok,
                Err(error) => {
                    return Attempted {
                        outcome: Err(error),
                        translation,
                    };
                }
            };
            let native = match collect(body).await {
                Ok(native) => native,
                Err(error) => return internal(error),
            };
            decrypt(attempt, head, native).await
        }
    };
    let turn = match answered {
        Ok(turn) => turn,
        Err(failed) => return *failed,
    };
    let events = if is_compact && compaction == ResponsesCompaction::NativeDecrypt {
        compaction_to_events(&turn.response)
    } else {
        match opaque_result_to_events(&turn.response) {
            Ok(events) => events,
            Err(error) => return internal(error.into()),
        }
    };
    Attempted {
        outcome: Ok(OperationOk {
            head: turn.head,
            body: Box::pin(stream::iter(events).map(Ok)),
        }),
        translation: turn.translation,
    }
}
