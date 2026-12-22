//! The calls of Floway's tools in a history, as calls of functions. Port of
//! `expandServerToolHistory`.
//!
//! A client carries back the item of a call, as OpenAI has it, and before it a
//! reasoning item in which Floway sealed what the model said and read.

use anyhow::{Result, anyhow, bail};
use floway_json::{Json, ObjectExt, json, json_object};
use floway_protocols::openai_responses::is_assistant_input_item;
use floway_translate::{SidecarCodec, SidecarValue};

use super::super::affinity::ENCRYPTED_CONTENT;
use super::super::{kind, text};
use super::prepare::Active;
use crate::pipelines::chat::sidecar;

const REPLAY_VERSION: f64 = 1.0;

/// `HostedToolHistoryExpansion`.
pub struct Expansion {
    pub call: Source,
    /// What the model reads.
    pub output: Json,
    /// Messages after all outputs of a batch of calls.
    pub feedback: Vec<Json>,
}

pub enum Source {
    /// As the model made it.
    Replay,
    Synthesized {
        id: String,
        arguments: String,
    },
}

/// `OpenAIResponsesHostedToolCallPayload`.
struct Replay {
    kind: String,
    call: Json,
    data: Option<Json>,
}

impl Replay {
    fn read(sidecar: SidecarValue) -> Result<Self> {
        let read = || {
            let value = sidecar::to_json(sidecar).ok()?;
            let call = value.get("functionCall")?;
            let is_text = |name: &str| text(call, name).is_some();
            let is_call = kind(call) == "function_call"
                && ["call_id", "name", "arguments", "status"].into_iter().all(is_text)
                && value.get("v").and_then(Json::as_f64) == Some(REPLAY_VERSION);
            is_call.then_some(Self {
                kind: text(&value, "type")?.to_owned(),
                call: call.clone(),
                data: value.get("data").cloned(),
            })
        };
        read().ok_or_else(|| anyhow!("Invalid hosted-tool replay data"))
    }
}

/// The item that carries a call back: its `encrypted_content`.
pub fn seal(codec: &dyn SidecarCodec, item_kind: &str, call: &Json, data: Json) -> Result<String> {
    let replay = json!({
        "v": REPLAY_VERSION,
        "type": item_kind,
        "functionCall": call.clone(),
        "data": data,
    });
    let sidecar = sidecar::from_json(&replay)?;
    codec.encode(sidecar).map_err(|error| anyhow!(error))
}

pub fn expand(items: &[Json], active: &[Active], codec: &dyn SidecarCodec) -> Result<Vec<Json>> {
    let mut result = Vec::with_capacity(items.len());
    for turn in items.chunk_by(|left, right| is_assistant_input_item(left) && is_assistant_input_item(right)) {
        if is_assistant_input_item(&turn[0]) {
            expand_turn(turn, active, codec, &mut result)?;
        } else {
            result.extend_from_slice(turn);
        }
    }
    Ok(result)
}

fn expand_turn(turn: &[Json], active: &[Active], codec: &dyn SidecarCodec, result: &mut Vec<Json>) -> Result<()> {
    let mut replays = Vec::new();
    let mut content = Vec::with_capacity(turn.len());
    for item in turn {
        let sealed = text(item, ENCRYPTED_CONTENT).filter(|_| kind(item) == "reasoning");
        let decoded = sealed.map(|sealed| codec.decode(sealed)).transpose();
        match decoded.map_err(|error| anyhow!(error))?.flatten() {
            Some(sidecar) => replays.push(Replay::read(sidecar)?),
            None => content.push(item),
        }
    }

    let mut replays = replays.into_iter().peekable();
    let mut feedback = Vec::new();
    for item in content {
        let replay = replays.next_if(|replay| replay.kind == kind(item));
        let data = replay
            .as_ref()
            .map(|replay| replay.data.as_ref().unwrap_or(&Json::Null));
        let mut expansion = None;
        for entry in active {
            expansion = entry
                .tool
                .expand(item, data)?
                .map(|expansion| (entry.name.as_str(), expansion));
            if expansion.is_some() {
                break;
            }
        }
        let Some((name, expansion)) = expansion else {
            if !matches!(kind(item), "function_call" | "custom_tool_call") {
                result.append(&mut feedback);
            }
            result.push(item.clone());
            continue;
        };
        let call = match (expansion.call, replay) {
            (Source::Replay, Some(replay)) => replay.call,
            (Source::Replay, None) => bail!("Hosted-tool history expansion matched an absent replay"),
            (Source::Synthesized { id, arguments }, _) => json!({
                "type": "function_call",
                "call_id": id,
                "name": name,
                "arguments": arguments,
                "status": "completed",
            }),
        };
        let mut output = json_object! { "type": "function_call_output" };
        output.set("call_id", call.get("call_id").cloned().unwrap_or_default());
        output.set("output", expansion.output);
        result.push(call);
        feedback.push(output.into());
        feedback.extend(expansion.feedback);
    }
    result.append(&mut feedback);
    Ok(())
}
