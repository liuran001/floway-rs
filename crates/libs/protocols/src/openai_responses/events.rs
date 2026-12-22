//! Port of `from-result.ts`, `web-search-lifecycle.ts` and
//! `image-generation-lifecycle.ts`: the events of a finished response.

use floway_json::{Json, JsonObject, ObjectExt as _, json};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExpandError {
    #[error("Cannot expand nonterminal OpenAI Responses status '{0}' into terminal events")]
    NonterminalStatus(String),
    #[error("OpenAI Responses result states no terminal status (got {0})")]
    NoTerminalStatus(String),
    #[error("OpenAI Responses {0} output item is missing its id")]
    MissingItemId(&'static str),
}

fn terminal_event_name(response: &Json) -> Result<&'static str, ExpandError> {
    let status = response.get("status");
    match status.and_then(Json::as_str) {
        Some("completed") => Ok("response.completed"),
        Some("failed") => Ok("response.failed"),
        Some("incomplete") => Ok("response.incomplete"),
        Some(status @ ("queued" | "in_progress" | "cancelled")) => {
            Err(ExpandError::NonterminalStatus(status.to_owned()))
        }
        _ => Err(ExpandError::NoTerminalStatus(match status {
            None => "undefined".to_owned(),
            Some(status) => status.stringify().unwrap_or_default(),
        })),
    }
}

/// The response a stream starts with: in progress, and with the output and
/// the errors its later events bring still to come.
fn start_snapshot(response: &Json) -> Json {
    let mut snapshot = response.as_object().cloned().unwrap_or_default();
    for key in ["error", "incomplete_details", "output"] {
        snapshot.shift_remove(key);
    }
    snapshot.set("status", "in_progress");
    snapshot.set("output", Json::array(Vec::new()));
    snapshot.set("error", Json::Null);
    snapshot.set("incomplete_details", Json::Null);
    snapshot.into()
}

fn added(index: u64, item: impl Into<Json>) -> Json {
    json!({ "type": "response.output_item.added", "output_index": index, "item": item.into() })
}

fn done(index: u64, item: &Json) -> Json {
    json!({ "type": "response.output_item.done", "output_index": index, "item": item })
}

fn has_text(text: Option<&Json>) -> bool {
    text.and_then(Json::as_str).is_some_and(|text| !text.is_empty())
}

fn list<'v>(value: &'v Json, key: &str) -> &'v [Json] {
    value.get(key).and_then(Json::as_array).unwrap_or_default()
}

fn message_events(item: &Json, index: u64, events: &mut Vec<Json>) {
    let id = item.get("id");
    let is_text = |part: &Json| part.get("type").and_then(Json::as_str) == Some("output_text");
    let empty_part = |part: &Json| {
        if is_text(part) {
            json!({ "type": "output_text", "text": "", "annotations": json!([]) })
        } else {
            json!({ "type": "refusal", "refusal": "" })
        }
    };
    let content = list(item, "content");
    events.push(added(
        index,
        json!({
            "type": "message",
            "id"?: id,
            "status": "in_progress",
            "role": "assistant",
            "content": content.iter().map(empty_part).collect::<Vec<_>>(),
        }),
    ));
    for (content_index, part) in content.iter().enumerate() {
        let event = |kind: &str, member: &str, value: Option<Json>| {
            let mut event = floway_json::json_object! {
                "type": kind,
                "item_id"?: id,
                "output_index": index,
                "content_index": content_index as u64,
            };
            if let Some(value) = value {
                event.set(member, value);
            }
            Json::from(event)
        };
        let (field, delta, done) = if is_text(part) {
            ("text", "response.output_text.delta", "response.output_text.done")
        } else {
            ("refusal", "response.refusal.delta", "response.refusal.done")
        };
        let text = part.get(field);
        events.push(event("response.content_part.added", "part", Some(empty_part(part))));
        if has_text(text) {
            events.push(event(delta, "delta", text.cloned()));
        }
        events.push(event(done, field, text.cloned()));
        events.push(event("response.content_part.done", "part", Some(part.clone())));
    }
    events.push(done(index, item));
}

fn reasoning_events(item: &Json, index: u64, events: &mut Vec<Json>) {
    let id = item.get("id");
    events.push(added(
        index,
        json!({ "type": "reasoning", "id"?: id, "summary": json!([]) }),
    ));
    for (summary_index, part) in list(item, "summary").iter().enumerate() {
        let event = |kind: &str, member: &str, value: Json| {
            let mut event = floway_json::json_object! {
                "type": kind,
                "item_id"?: id,
                "output_index": index,
                "summary_index": summary_index as u64,
            };
            event.set(member, value);
            Json::from(event)
        };
        let empty = json!({ "type": "summary_text", "text": "" });
        events.push(event("response.reasoning_summary_part.added", "part", empty));
        if let Some(text) = part.get("text").filter(|text| has_text(Some(text))) {
            events.push(event("response.reasoning_summary_text.delta", "delta", text.clone()));
            events.push(event("response.reasoning_summary_text.done", "text", text.clone()));
        }
        events.push(event("response.reasoning_summary_part.done", "part", part.clone()));
    }
    events.push(done(index, item));
}

/// The events of a call whose `field` streams as text.
fn call_events(
    item: &Json,
    index: u64,
    kind: &'static str,
    (field, delta, field_done): (&str, &str, &str),
    status: Option<&str>,
    events: &mut Vec<Json>,
) -> Result<(), ExpandError> {
    let id = item.get("id").ok_or(ExpandError::MissingItemId(kind))?;
    let text = item.get(field);
    let mut started: JsonObject = item.as_object().cloned().unwrap_or_default();
    started.set(field, "");
    if let Some(status) = status {
        started.set("status", status);
    }
    events.push(added(index, started));
    if has_text(text) {
        events.push(json!({ "type": delta, "item_id": id, "output_index": index, "delta"?: text }));
    }
    let mut finished = floway_json::json_object! { "type": field_done, "item_id": id, "output_index": index };
    if let Some(text) = text {
        finished.set(field, text);
    }
    events.push(finished.into());
    events.push(done(index, item));
    Ok(())
}

/// The events of a hosted call before and after its backend answers. They have
/// no sequence numbers.
#[derive(Debug, Clone, PartialEq)]
pub struct CallLifecycle {
    pub start: Vec<Json>,
    pub end: Vec<Json>,
}

/// `webSearchCallLifecycleEvents`. Native upstreams state `action` only when
/// the call is done. It is known from the start here, and typed SDKs require
/// it (openai-python's `ResponseFunctionWebSearch.action`).
/// <https://github.com/openai/openai-python/blob/HEAD/src/openai/types/responses/response_function_web_search.py>
pub fn web_search_call_lifecycle(item: &Json, index: u64) -> CallLifecycle {
    let id = item.get("id");
    let event = |kind: &str| json!({ "type": kind, "output_index": index, "item_id"?: id });
    let started = json!({
        "type": "web_search_call",
        "id"?: id,
        "status": "in_progress",
        "action"?: item.get("action"),
    });
    CallLifecycle {
        start: vec![
            added(index, started),
            event("response.web_search_call.in_progress"),
            event("response.web_search_call.searching"),
        ],
        end: vec![event("response.web_search_call.completed"), done(index, item)],
    }
}

/// `imageGenerationCallLifecycleEvents`.
pub fn image_generation_call_lifecycle(item: &Json, index: u64) -> CallLifecycle {
    let id = item.get("id");
    let event = |kind: &str| json!({ "type": kind, "output_index": index, "item_id"?: id });
    let started = json!({
        "type": "image_generation_call",
        "id"?: id,
        "status": "in_progress",
        "result": Json::Null,
    });
    let is_completed = item.get("status").and_then(Json::as_str) == Some("completed");
    let completed = is_completed.then(|| event("response.image_generation_call.completed"));
    CallLifecycle {
        start: vec![
            added(index, started),
            event("response.image_generation_call.in_progress"),
            event("response.image_generation_call.generating"),
        ],
        end: completed.into_iter().chain([done(index, item)]).collect(),
    }
}

fn item_events(item: &Json, index: u64, events: &mut Vec<Json>) -> Result<(), ExpandError> {
    let hosted = |lifecycle: CallLifecycle, events: &mut Vec<Json>| {
        events.extend(lifecycle.start);
        events.extend(lifecycle.end);
    };
    match item.get("type").and_then(Json::as_str) {
        Some("message") => message_events(item, index, events),
        Some("reasoning") => reasoning_events(item, index, events),
        Some("function_call") => {
            let fields = (
                "arguments",
                "response.function_call_arguments.delta",
                "response.function_call_arguments.done",
            );
            call_events(item, index, "function_call", fields, Some("in_progress"), events)?;
        }
        Some("custom_tool_call") => {
            let fields = (
                "input",
                "response.custom_tool_call_input.delta",
                "response.custom_tool_call_input.done",
            );
            call_events(item, index, "custom_tool_call", fields, None, events)?;
        }
        Some("web_search_call") => hosted(web_search_call_lifecycle(item, index), events),
        Some("image_generation_call") => hosted(image_generation_call_lifecycle(item, index), events),
        _ => events.extend([added(index, item), done(index, item)]),
    }
    Ok(())
}

fn number(events: Vec<Json>) -> Vec<Json> {
    let mut events = events;
    for (index, event) in events.iter_mut().enumerate() {
        if let Some(event) = event.as_object_mut() {
            event.set("sequence_number", index as u64);
        }
    }
    events
}

/// `openaiResponsesResultToEvents`: the stream that a finished response
/// stands for.
pub fn result_to_events(response: &Json) -> Result<Vec<Json>, ExpandError> {
    let started = start_snapshot(response);
    let mut events = vec![
        json!({ "type": "response.created", "response": &started }),
        json!({ "type": "response.in_progress", "response": started }),
    ];
    for (index, item) in list(response, "output").iter().enumerate() {
        item_events(item, index as u64, &mut events)?;
    }
    events.push(json!({ "type": terminal_event_name(response)?, "response": response }));
    Ok(number(events))
}

/// [`result_to_events`] of a result whose items are opaque or shaped as input,
/// so that they are not taken apart.
pub fn opaque_result_to_events(result: &Json) -> Result<Vec<Json>, ExpandError> {
    Ok(untaken(result, terminal_event_name(result)?))
}

/// `openaiResponsesCompactionToEvents`. A compaction states no status.
pub fn compaction_to_events(compaction: &Json) -> Vec<Json> {
    untaken(compaction, "response.completed")
}

fn untaken(result: &Json, terminal: &str) -> Vec<Json> {
    let started = start_snapshot(result);
    let mut events = vec![
        json!({ "type": "response.created", "response": &started }),
        json!({ "type": "response.in_progress", "response": started }),
    ];
    for (index, item) in list(result, "output").iter().enumerate() {
        events.extend([added(index as u64, item), done(index as u64, item)]);
    }
    events.push(json!({ "type": terminal, "response": result }));
    number(events)
}
