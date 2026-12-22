//! Port of `openai-chat-completions/lib/affinity.ts` and of the
//! `stamp-affinity-egress` stage.

use std::collections::BTreeMap;

use anyhow::Result;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_json::{Json, JsonObject, ObjectExt, json, json_object};
use floway_protocols::openai_chat_completions::{is_error_event, terminal_finish_reason};
use floway_upstream_runtime::StreamFailure;
use floway_upstream_shared::model::OpaqueBlobCompatibilityIdentity;
use indexmap::IndexMap;

use crate::pipelines::chat::affinity::{AffinityCodec, AffinityIdentity, Carried, Projection, Ranking};
use crate::pipelines::common::{Services, Transform};

const OPAQUE: &str = "openai-chat-completions.reasoning_opaque";
const ENCRYPTED_DETAIL: &str = "openai-chat-completions.reasoning_details.reasoning.encrypted.data";

const REASONING_FIELDS: [&str; 6] = [
    "reasoning_text",
    "reasoning_content",
    "reasoning",
    "reasoning_details",
    "reasoning_items",
    "thinking_blocks",
];

/// The data of a `reasoning.encrypted` detail.
fn encrypted_data(detail: &Json) -> Option<&str> {
    let is_encrypted = detail.get("type").and_then(Json::as_str) == Some("reasoning.encrypted");
    detail.get("data").and_then(Json::as_str).filter(|_| is_encrypted)
}

fn items<'j>(value: &'j Json, name: &str) -> &'j [Json] {
    value.get(name).and_then(Json::as_array).unwrap_or_default()
}

/// The carriers of an assistant message.
struct MessageCarriers {
    opaque: Option<Carried>,
    details: BTreeMap<usize, Carried>,
    has_reasoning: bool,
}

impl MessageCarriers {
    fn all(&self) -> impl Iterator<Item = &Carried> {
        self.details.values().chain(&self.opaque)
    }

    fn has_owned(&self) -> bool {
        self.all().any(|carried| carried.owned().is_some())
    }

    fn rank(&self, candidate: &GatewayModelCandidate) -> Ranking {
        let ranking: Ranking = self.all().map(|carried| carried.rank(candidate)).collect();
        let mut owned = self.all().filter_map(Carried::owned);
        let loses_reasoning = owned.any(|owned| !owned.identity.is_satisfied_by(candidate));
        Ranking {
            degrades: ranking.degrades || loses_reasoning && self.has_reasoning,
            preferred: ranking.preferred,
        }
    }

    fn project(&self, message: &mut JsonObject, target: &OpaqueBlobCompatibilityIdentity) {
        let opaque = self.opaque.as_ref().map(|opaque| opaque.project(target));
        let details: BTreeMap<usize, Projection<'_>> = self
            .details
            .iter()
            .map(|(index, detail)| (*index, detail.project(target)))
            .collect();
        if details.values().chain(&opaque).any(Projection::is_incompatible) {
            message.shift_remove("reasoning_opaque");
            for field in REASONING_FIELDS {
                message.shift_remove(field);
            }
            return;
        }
        match opaque {
            Some(Projection::Restore(value)) => message.set("reasoning_opaque", value),
            Some(Projection::Remove { .. }) => {
                message.shift_remove("reasoning_opaque");
            }
            Some(Projection::Foreign) | None => {}
        }
        if self.details.values().all(|detail| detail.owned().is_none()) {
            return;
        }
        let Some(stated) = message.get_mut("reasoning_details").and_then(Json::as_array_mut) else {
            return;
        };
        let kept = std::mem::take(stated).into_iter().enumerate();
        *stated = kept
            .filter_map(|(index, mut detail)| match details.get(&index) {
                Some(Projection::Remove { .. }) => None,
                Some(Projection::Restore(value)) => {
                    detail.as_object_mut()?.set("data", *value);
                    Some(detail)
                }
                Some(Projection::Foreign) | None => Some(detail),
            })
            .collect();
        if stated.is_empty() {
            message.shift_remove("reasoning_details");
        }
    }
}

/// What a conversation carries, by its message.
#[derive(Default)]
pub struct Carriers(BTreeMap<usize, MessageCarriers>);

impl Carriers {
    /// `unwrapOpenAIChatCompletionsAffinity`.
    pub fn read(payload: &Json, codec: &AffinityCodec) -> Result<Self> {
        let mut messages = BTreeMap::new();
        for (index, message) in items(payload, "messages").iter().enumerate() {
            if message.get("role").and_then(Json::as_str) != Some("assistant") {
                continue;
            }
            let opaque = message.get("reasoning_opaque").and_then(Json::as_str);
            let opaque = opaque.map(|opaque| codec.unwrap(opaque, OPAQUE)).transpose()?;
            let mut details = BTreeMap::new();
            for (index, detail) in items(message, "reasoning_details").iter().enumerate() {
                if let Some(data) = encrypted_data(detail) {
                    details.insert(index, codec.unwrap(data, ENCRYPTED_DETAIL)?);
                }
            }
            if opaque.is_none() && details.is_empty() {
                continue;
            }
            let is_stated = |value: &Json| match value {
                Json::Null => false,
                Json::Text(text) => !text.is_empty(),
                Json::Array(items) => !items.is_empty(),
                _ => true,
            };
            let carriers = MessageCarriers {
                opaque,
                details,
                has_reasoning: REASONING_FIELDS
                    .iter()
                    .any(|field| message.get(field).is_some_and(is_stated)),
            };
            messages.insert(index, carriers);
        }
        Ok(if messages.values().any(MessageCarriers::has_owned) {
            Self(messages)
        } else {
            Self::default()
        })
    }

    pub fn rank(&self, candidate: &GatewayModelCandidate) -> Ranking {
        self.0.values().map(|message| message.rank(candidate)).collect()
    }

    /// `projectOpenAIChatCompletionsAffinityIngress`.
    pub fn project(&self, payload: &mut JsonObject, target: &OpaqueBlobCompatibilityIdentity) {
        if self.0.is_empty() {
            return;
        }
        let Some(messages) = payload.get_mut("messages").and_then(Json::as_array_mut) else {
            return;
        };
        for (index, carriers) in self.0.iter().filter(|(_, carriers)| carriers.has_owned()) {
            if let Some(message) = messages[*index].as_object_mut() {
                carriers.project(message, target);
            }
        }
    }
}

#[derive(Default)]
struct Choice {
    index: Option<Json>,
    opaque: Option<String>,
    finished: bool,
}

/// `wrapOpenAIChatCompletionsAffinityEgress`. One choice is one logical
/// assistant element, so its carrier before the finish reason, or before the
/// end when there is none, is the last word on what came opaque.
pub struct Stamp {
    services: Services,
    identity: AffinityIdentity,
    /// In the order in which they first came.
    choices: IndexMap<Option<u64>, Choice>,
    last_event: Option<Json>,
    failed: bool,
}

const CHUNK_FIELDS: [&str; 5] = ["id", "object", "created", "model", "choices"];

/// `eventWithChoices`.
fn with_choices(event: &Json, choices: Vec<Json>) -> JsonObject {
    json_object!(
        "id"?: event.get("id"),
        "object"?: event.get("object"),
        "created"?: event.get("created"),
        "model"?: event.get("model"),
        "choices": choices,
    )
}

impl Stamp {
    pub fn new(services: &Services, candidate: &GatewayModelCandidate) -> Self {
        Self {
            services: services.clone(),
            identity: AffinityIdentity::of(candidate),
            choices: IndexMap::new(),
            last_event: None,
            failed: false,
        }
    }

    fn codec(&self) -> &AffinityCodec {
        &self.services.chat().affinity
    }

    fn wrap_details(&self, delta: &mut JsonObject) -> Result<()> {
        let details = delta.get_mut("reasoning_details").and_then(Json::as_array_mut);
        for detail in details.into_iter().flatten() {
            let Some(data) = encrypted_data(detail) else { continue };
            let data = self.codec().wrap(Some(data), &self.identity, ENCRYPTED_DETAIL)?;
            if let Some(detail) = detail.as_object_mut() {
                detail.set("data", data);
            }
        }
        Ok(())
    }

    /// The choices' carriers.
    fn carriers(&mut self, choices: &[Option<u64>]) -> Result<Vec<Json>> {
        let mut carriers = Vec::with_capacity(choices.len());
        for index in choices {
            let choice = &self.choices[index];
            let opaque = self.codec().wrap(choice.opaque.as_deref(), &self.identity, OPAQUE)?;
            carriers.push(json!({
                "index"?: choice.index.as_ref(),
                "delta": json!({ "reasoning_opaque": opaque }),
                "finish_reason": Json::Null,
            }));
        }
        for index in choices {
            if let Some(choice) = self.choices.get_mut(index) {
                choice.finished = true;
            }
        }
        Ok(carriers)
    }

    fn stamp(&mut self, event: Json, out: &mut Vec<Json>) -> Result<()> {
        let mut visible = Vec::new();
        let mut finishing = Vec::new();
        let mut finished = Vec::new();
        let choices = items(&event, "choices");
        for choice in choices {
            let index = choice.get("index");
            let key = index.and_then(Json::as_index);
            let state = self.choices.entry(key).or_default();
            if state.finished {
                *state = Choice::default();
            }
            state.index = index.cloned();

            let mut extras = choice.as_object().cloned().unwrap_or_default();
            for field in ["index", "finish_reason"] {
                extras.shift_remove(field);
            }
            let delta = extras.shift_remove("delta");
            let mut delta = delta.as_ref().and_then(Json::as_object).cloned().unwrap_or_default();
            if let Some(opaque) = delta.shift_remove("reasoning_opaque")
                && let Some(opaque) = opaque.as_str()
            {
                state.opaque = Some(opaque.to_owned());
            }
            self.wrap_details(&mut delta)?;
            if !delta.is_empty() || !extras.is_empty() {
                visible.push(json!({ "index"?: index, ..&extras, "delta": delta, "finish_reason": Json::Null }));
            }
            if let Some(reason) = terminal_finish_reason(choice) {
                finishing.push(key);
                finished.push(json!({
                    "index"?: index,
                    "delta": JsonObject::new(),
                    "finish_reason": reason,
                }));
            }
        }

        let fields = event.as_object().cloned().unwrap_or_default();
        let has_more = fields.keys().any(|name| !CHUNK_FIELDS.contains(&name.as_str()));
        if !visible.is_empty() || choices.is_empty() || has_more {
            let mut stamped = with_choices(&event, visible);
            for (name, value) in fields {
                if !CHUNK_FIELDS.contains(&name.as_str()) {
                    stamped.insert(name, value);
                }
            }
            out.push(stamped.into());
        }
        if !finishing.is_empty() {
            out.push(with_choices(&event, self.carriers(&finishing)?).into());
            out.push(with_choices(&event, finished).into());
        }
        self.last_event = Some(event);
        Ok(())
    }

    fn stamp_unfinished(&mut self, out: &mut Vec<Json>) -> Result<()> {
        let unfinished = self.choices.iter().filter(|(_, choice)| !choice.finished);
        let unfinished: Vec<_> = unfinished.map(|(index, _)| *index).collect();
        if unfinished.is_empty() {
            return Ok(());
        }
        let carriers = self.carriers(&unfinished)?;
        if let Some(event) = &self.last_event {
            out.push(with_choices(event, carriers).into());
        }
        Ok(())
    }
}

impl Transform for Stamp {
    fn event(&mut self, event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        if is_error_event(&event) {
            self.failed = true;
            out.push(event);
            return Ok(());
        }
        self.stamp(event, out).map_err(StreamFailure::Internal)
    }

    fn end(&mut self, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        if self.failed {
            return Ok(());
        }
        self.stamp_unfinished(out).map_err(StreamFailure::Internal)
    }
}
