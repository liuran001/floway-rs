//! The invocations of former turns, as the model that made them saw them: its
//! calls of functions and their responses. Port of `expandServerToolHistory`
//! and of `createHostedToolHistoryExpander`.

use std::collections::HashMap;

use anyhow::{Result, anyhow, bail};
use floway_json::{Json, ObjectExt, json};
use floway_translate::SidecarCodec;

use super::{Active, REPLAY_VERSION, function_response};
use crate::pipelines::chat::sidecar;

fn is_object(value: Option<&Json>) -> bool {
    value.is_some_and(|value| value.as_object().is_some())
}

fn is_text(value: Option<&Json>) -> bool {
    value.is_some_and(|value| value.as_str().is_some())
}

/// `HostedToolReplayPayload`: what a call of Floway's carried along.
struct Replay {
    tool_type: String,
    function_call: Json,
    signature: Option<Json>,
    data: Option<Json>,
    is_used: bool,
}

impl Replay {
    fn read(value: &Json) -> Result<Self> {
        let signature = value.get("upstreamThoughtSignature");
        let is_valid = value.get("v").and_then(Json::as_f64) == Some(REPLAY_VERSION)
            && is_text(value.get("functionCall").and_then(|call| call.get("name")))
            && (signature.is_none() || is_text(signature));
        let (Some(tool_type), Some(function_call), true) = (
            value.get("toolType").and_then(Json::as_str),
            value.get("functionCall"),
            is_valid,
        ) else {
            bail!("Invalid hosted-tool replay data");
        };
        Ok(Self {
            tool_type: tool_type.to_owned(),
            function_call: function_call.clone(),
            signature: signature.cloned(),
            data: value.get("data").cloned(),
            is_used: false,
        })
    }
}

/// `isHostedToolReplayData`.
fn is_replay_data(data: &Json) -> bool {
    let is_part = |part: &Json| {
        let inline = part.get("inlineData");
        let field = |name| inline.and_then(|inline| inline.get(name));
        is_text(field("mimeType"))
            && is_text(field("data"))
            && (field("displayName").is_none() || is_text(field("displayName")))
    };
    let parts = data.get("responseParts");
    is_object(data.get("toolCallArgs"))
        && is_object(data.get("response"))
        && parts.is_none_or(|parts| parts.as_array().is_some_and(|parts| parts.iter().all(is_part)))
}

/// A call and its response.
struct Call {
    tool_type: String,
    function_call: Json,
    signature: Option<Json>,
    response: Json,
    response_parts: Option<Json>,
    is_consumed: bool,
}

impl Call {
    fn part(&self) -> Json {
        json!({ "functionCall": self.function_call.clone(), "thoughtSignature"?: self.signature.as_ref() })
    }

    fn response_part(&self) -> Json {
        let parts = self
            .response_parts
            .as_ref()
            .and_then(Json::as_array)
            .unwrap_or_default();
        function_response(&self.function_call, self.response.clone(), parts)
    }
}

/// `HostedToolHistoryInvocation`, from a `toolCall` or a `toolResponse`.
#[derive(Clone, Copy)]
struct Invocation<'j> {
    tool_type: &'j str,
    id: Option<&'j Json>,
    args: Option<&'j Json>,
    response: Option<&'j Json>,
}

/// The function call and the response of `invocation`. `None` if no active
/// tool knows it.
fn expand(active: &[Active], invocation: Invocation<'_>, replay: Option<&Replay>) -> Result<Option<Call>> {
    let Some(entry) = active
        .iter()
        .find(|entry| entry.tool.wire_type() == invocation.tool_type)
    else {
        return Ok(None);
    };
    let tool_type = invocation.tool_type.to_owned();
    if let Some(replay) = replay {
        let data = replay.data.as_ref().filter(|data| is_replay_data(data));
        let data = data.ok_or_else(|| anyhow!(entry.tool.invalid_replay()))?;
        if invocation.args.is_none() || data.get("toolCallArgs") == invocation.args {
            return Ok(Some(Call {
                tool_type,
                function_call: replay.function_call.clone(),
                signature: replay.signature.clone(),
                response: data.get("response").cloned().unwrap_or_default(),
                response_parts: data.get("responseParts").cloned(),
                is_consumed: false,
            }));
        }
    }
    Ok(Some(Call {
        tool_type,
        function_call: json!({
            "name": entry.name.as_str(),
            "id"?: invocation.id,
            "args": invocation.args.cloned().unwrap_or_else(|| json!({})),
        }),
        signature: None,
        response: invocation
            .response
            .cloned()
            .unwrap_or_else(|| json!({ "notice": entry.tool.missing_history_notice() })),
        response_parts: None,
        is_consumed: false,
    }))
}

fn is_invocation(part: &Json) -> bool {
    part.get("toolCall").is_some() || part.get("toolResponse").is_some()
}

/// The replays of a content's parts, which are taken for one call each.
struct Replays {
    all: Vec<Replay>,
    by_part: HashMap<usize, usize>,
    by_id: HashMap<String, usize>,
    unkeyed: Vec<usize>,
}

fn id_of(invocation: Option<&Json>) -> Option<&str> {
    invocation?.get("id")?.as_str()
}

impl Replays {
    fn read(parts: &[Json], codec: &dyn SidecarCodec) -> Result<Self> {
        let mut replays = Self {
            all: Vec::new(),
            by_part: HashMap::new(),
            by_id: HashMap::new(),
            unkeyed: Vec::new(),
        };
        for (at, part) in parts.iter().enumerate() {
            let signature = part.get("thoughtSignature").and_then(Json::as_str);
            let Some(signature) = signature.filter(|signature| !signature.is_empty()) else {
                continue;
            };
            let Some(decoded) = codec.decode(signature).map_err(|error| anyhow!(error))? else {
                continue;
            };
            let place = replays.all.len();
            replays.all.push(Replay::read(&sidecar::to_json(decoded)?)?);
            replays.by_part.insert(at, place);
            match id_of(part.get("toolResponse")).or_else(|| id_of(part.get("toolCall"))) {
                Some(id) => {
                    replays.by_id.insert(id.to_owned(), place);
                }
                None => replays.unkeyed.push(place),
            }
        }
        Ok(replays)
    }

    /// `takeReplay`.
    fn take(&mut self, part: usize, id: Option<&str>, tool_type: &str) -> Option<&Replay> {
        let is_free = |at: &usize| !self.all[*at].is_used && self.all[*at].tool_type == tool_type;
        let own = self.by_part.get(&part).copied().filter(is_free);
        let place = own.or_else(|| match id {
            Some(id) => self.by_id.get(id).copied().filter(is_free),
            None => self.unkeyed.iter().copied().find(is_free),
        })?;
        let replay = &mut self.all[place];
        replay.is_used = true;
        Some(replay)
    }
}

/// The turns that a content of the model becomes.
#[derive(Default)]
struct Turns {
    out: Vec<Json>,
    model: Vec<Json>,
    responses: Vec<Json>,
}

impl Turns {
    fn flush_model(&mut self) {
        if !self.model.is_empty() {
            let parts = std::mem::take(&mut self.model);
            self.out.push(json!({ "role": "model", "parts": parts }));
        }
    }

    fn flush_responses(&mut self) {
        if !self.responses.is_empty() {
            self.flush_model();
            let parts = std::mem::take(&mut self.responses);
            self.out.push(json!({ "role": "user", "parts": parts }));
        }
    }
}

fn expand_content(parts: &[Json], active: &[Active], codec: &dyn SidecarCodec, turns: &mut Turns) -> Result<()> {
    let mut replays = Replays::read(parts, codec)?;
    let responses = parts.iter().filter_map(|part| {
        let response = part.get("toolResponse")?;
        Some((id_of(Some(response))?, response.get("response")?))
    });
    let responses: HashMap<_, _> = responses.collect();
    let mut calls: Vec<(Option<&str>, Call)> = Vec::new();

    for (at, part) in parts.iter().enumerate() {
        let (call, response) = (part.get("toolCall"), part.get("toolResponse"));
        let Some(stated) = call.or(response) else {
            turns.flush_responses();
            turns.model.push(part.clone());
            continue;
        };
        let id = id_of(Some(stated));
        let tool_type = stated.get("toolType").and_then(Json::as_str).unwrap_or_default();
        if call.is_none() {
            // Of calls with the same ID the last one counts.
            let is_of = |(call_id, call): &&mut (Option<&str>, Call)| {
                *call_id == id && (id.is_some() || !call.is_consumed && call.tool_type == tool_type)
            };
            let made = if id.is_some() {
                calls.iter_mut().rev().find(is_of)
            } else {
                calls.iter_mut().find(is_of)
            };
            let made = made.filter(|(_, call)| !call.is_consumed && call.tool_type == tool_type);
            if let Some((_, call)) = made {
                call.is_consumed = true;
                turns.responses.push(call.response_part());
                continue;
            }
        }
        let invocation = Invocation {
            tool_type,
            id: stated.get("id"),
            args: call.and_then(|call| call.get("args")),
            response: match call {
                Some(_) => id.and_then(|id| responses.get(id).copied()),
                None => stated.get("response"),
            },
        };
        let Some(expanded) = expand(active, invocation, replays.take(at, id, tool_type))? else {
            turns.model.push(part.clone());
            continue;
        };
        turns.model.push(expanded.part());
        if call.is_some() {
            calls.push((id, expanded));
        } else {
            turns.responses.push(expanded.response_part());
        }
    }
    turns.flush_responses();
    turns.flush_model();
    Ok(())
}

/// `expandServerToolHistory`.
pub fn expand_history(payload: &mut Json, active: &[Active], codec: &dyn SidecarCodec) -> Result<()> {
    let Some(payload) = payload.as_object_mut() else {
        return Ok(());
    };
    let contents = payload.get("contents").and_then(Json::as_array).unwrap_or_default();
    let mut turns = Turns::default();
    for content in contents {
        let is_model = content.get("role").and_then(Json::as_str) == Some("model");
        let parts = content.get("parts").and_then(Json::as_array).filter(|_| is_model);
        match parts.filter(|parts| parts.iter().any(is_invocation)) {
            Some(parts) => expand_content(parts, active, codec, &mut turns)?,
            None => turns.out.push(content.clone()),
        }
    }
    payload.set("contents", turns.out);
    Ok(())
}
