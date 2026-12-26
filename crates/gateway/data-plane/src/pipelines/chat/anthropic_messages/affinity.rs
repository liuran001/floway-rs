//! Port of `anthropic-messages/lib/affinity.ts` and of the
//! `stamp-affinity-egress` stage.

use std::collections::BTreeMap;

use anyhow::Result;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_json::{Json, JsonObject, ObjectExt, json};
use floway_upstream_runtime::StreamFailure;
use floway_upstream_shared::model::OpaqueBlobCompatibilityIdentity;
use indexmap::IndexMap;

use super::kind;
use crate::pipelines::chat::affinity::{
    AffinityCodec, AffinityIdentity, Carried, Projection, Ranking, compatibility_of, incompatible_parts,
};
use crate::pipelines::common::{Services, Transform};

const SIGNATURE: &str = "anthropic-messages.thinking.signature";
const REDACTED: &str = "anthropic-messages.redacted_thinking.data";

fn is_thinking(block: &Json) -> bool {
    kind(block) == "thinking"
}

/// The blocks of an assistant message.
fn blocks(message: &Json) -> Option<&[Json]> {
    let is_assistant = message.get("role").and_then(Json::as_str) == Some("assistant");
    message.get("content")?.as_array().filter(|_| is_assistant)
}

/// The carriers of a conversation, by message and block.
#[derive(Default)]
pub struct Carriers(BTreeMap<usize, BTreeMap<usize, Carried>>);

impl Carriers {
    pub fn has_owned(&self) -> bool {
        !self.0.is_empty()
    }

    /// `unwrapAnthropicMessagesAffinity`.
    pub fn read(payload: &Json, codec: &AffinityCodec) -> Result<Self> {
        let messages = payload.get("messages").and_then(Json::as_array).unwrap_or_default();
        let mut carriers = BTreeMap::new();
        for (at, message) in messages.iter().enumerate() {
            let mut carried = BTreeMap::new();
            for (at, block) in blocks(message).unwrap_or_default().iter().enumerate() {
                let (name, domain) = match kind(block) {
                    "thinking" => ("signature", SIGNATURE),
                    "redacted_thinking" => ("data", REDACTED),
                    _ => continue,
                };
                let value = block.get(name).and_then(Json::as_str);
                if let Some(value) = value.filter(|value| !value.is_empty()) {
                    carried.insert(at, codec.unwrap(value, domain)?);
                }
            }
            if !carried.is_empty() {
                carriers.insert(at, carried);
            }
        }
        let mut all = carriers.values().flat_map(BTreeMap::values);
        Ok(if all.any(|carried| carried.owned().is_some()) {
            Self(carriers)
        } else {
            Self::default()
        })
    }

    pub fn rank(&self, payload: &Json, candidate: &GatewayModelCandidate) -> Ranking {
        if self.0.is_empty() {
            return Ranking::from_iter([]);
        }
        let target = compatibility_of(&candidate.upstream, &candidate.model);
        let messages = payload.get("messages").and_then(Json::as_array).unwrap_or_default();
        let rankings = self.0.iter().map(|(at, carriers)| {
            let ranking: Ranking = carriers.values().map(|carried| carried.rank(candidate)).collect();
            // Thinking can only be replayed with its signature.
            // https://docs.anthropic.com/en/docs/build-with-claude/extended-thinking#preserving-thinking-blocks
            let blocks = blocks(&messages[*at]).unwrap_or_default();
            let dropped = incompatible_parts(blocks, &project(carriers, &target), is_thinking);
            Ranking {
                degrades: ranking.degrades || !dropped.is_empty(),
                ..ranking
            }
        });
        rankings.collect()
    }

    /// `projectAnthropicMessagesAffinityIngress`.
    pub fn project(&self, payload: &mut JsonObject, target: &OpaqueBlobCompatibilityIdentity) {
        let is_owned = |carriers: &BTreeMap<usize, Carried>| carriers.values().any(|it| it.owned().is_some());
        if !self.0.values().any(is_owned) {
            return;
        }
        let Some(messages) = payload.get_mut("messages").and_then(Json::as_array_mut) else {
            return;
        };
        let mut at = 0;
        messages.retain_mut(|message| {
            let carriers = self.0.get(&at).filter(|carriers| is_owned(carriers));
            at += 1;
            let Some(carriers) = carriers else { return true };
            let content = blocks(message).unwrap_or_default();
            let content = restored(content, &project(carriers, target));
            let is_kept = !content.is_empty();
            if let Some(message) = message.as_object_mut() {
                message.set("content", content);
            }
            is_kept
        });
    }
}

fn project<'c>(
    carriers: &'c BTreeMap<usize, Carried>,
    target: &OpaqueBlobCompatibilityIdentity,
) -> BTreeMap<usize, Projection<'c>> {
    let projections = carriers.iter().map(|(at, carried)| (*at, carried.project(target)));
    projections.collect()
}

fn restored(blocks: &[Json], projections: &BTreeMap<usize, Projection<'_>>) -> Vec<Json> {
    let dropped = incompatible_parts(blocks, projections, is_thinking);
    let kept = blocks.iter().enumerate().filter(|(at, _)| !dropped.contains(at));
    kept.filter_map(|(at, block)| {
        let name = if is_thinking(block) { "signature" } else { "data" };
        let mut block = block.clone();
        match projections.get(&at) {
            None | Some(Projection::Foreign) => {}
            Some(Projection::Restore(value)) => block.as_object_mut()?.set(name, *value),
            Some(Projection::Remove { .. }) if name == "data" => return None,
            Some(Projection::Remove { .. }) => {
                block.as_object_mut()?.shift_remove(name);
            }
        }
        Some(block)
    })
    .collect()
}

struct OpenBlock {
    is_thinking: bool,
    initial_signature: Option<String>,
    signature_event: Option<Json>,
}

/// `wrapAnthropicMessagesAffinityEgress`. Blocks have ends, so thinking stays
/// visible while its latest signature waits for one. If the first block cannot
/// have a signature, a redacted one that can goes ahead of it.
pub struct Stamp {
    services: Services,
    identity: AffinityIdentity,
    open: IndexMap<u64, OpenBlock>,
    saw_block: bool,
    /// One once there is a block of Floway's ahead.
    offset: u64,
    has_prefix: bool,
}

fn index(event: &Json) -> u64 {
    event.get("index").and_then(Json::as_index).unwrap_or_default()
}

impl Stamp {
    pub fn new(services: &Services, candidate: &GatewayModelCandidate) -> Self {
        Self {
            services: services.clone(),
            identity: AffinityIdentity::of(candidate),
            open: IndexMap::new(),
            saw_block: false,
            offset: 0,
            has_prefix: false,
        }
    }

    fn wrap(&self, value: Option<&str>, domain: &str) -> Result<String> {
        self.services.chat().affinity.wrap(value, &self.identity, domain)
    }

    fn add_prefix(&mut self, out: &mut Vec<Json>) -> Result<()> {
        if self.has_prefix {
            return Ok(());
        }
        self.has_prefix = true;
        let data = self.wrap(None, REDACTED)?;
        out.push(json!({
            "type": "content_block_start",
            "index": 0_u64,
            "content_block": json!({ "type": "redacted_thinking", "data": data }),
        }));
        out.push(json!({ "type": "content_block_stop", "index": 0_u64 }));
        Ok(())
    }

    fn shifted(&self, mut event: Json) -> Json {
        if self.offset > 0 {
            let index = index(&event) + self.offset;
            if let Some(event) = event.as_object_mut() {
                event.set("index", index);
            }
        }
        event
    }

    /// `event` with the signature of its delta wrapped.
    fn signed(&self, event: Json) -> Result<Json> {
        let mut event = self.shifted(event);
        let signature = event.get("delta").and_then(|delta| delta.get("signature")?.as_str());
        let signature = self.wrap(signature, SIGNATURE)?;
        let delta = event
            .as_object_mut()
            .and_then(|event| event.get_mut("delta")?.as_object_mut());
        if let Some(delta) = delta {
            delta.set("signature", signature);
        }
        Ok(event)
    }

    fn sign(&self, index: u64, block: OpenBlock, out: &mut Vec<Json>) -> Result<()> {
        if let Some(event) = block.signature_event {
            // Where TypeScript puts what it states anew.
            let mut fields = event.as_object().cloned().unwrap_or_default();
            for name in ["index", "delta"] {
                let mut value = fields.shift_remove(name).unwrap_or_default();
                if let Some(delta) = value.as_object_mut()
                    && let Some(signature) = delta.shift_remove("signature")
                {
                    delta.set("signature", signature);
                }
                fields.set(name, value);
            }
            out.push(self.signed(fields.into())?);
        } else if let Some(signature) = block.initial_signature {
            out.push(json!({
                "type": "content_block_delta",
                "index": index + self.offset,
                "delta": json!({
                    "type": "signature_delta",
                    "signature": self.wrap(Some(&signature), SIGNATURE)?,
                }),
            }));
        }
        Ok(())
    }

    fn start(&mut self, mut event: Json, out: &mut Vec<Json>) -> Result<()> {
        let is_first = !std::mem::replace(&mut self.saw_block, true);
        let block = event.get("content_block").cloned().unwrap_or_default();
        let is_redacted = kind(&block) == "redacted_thinking";
        let signature = block.get("signature").and_then(Json::as_str);
        let open = OpenBlock {
            is_thinking: is_thinking(&block),
            initial_signature: signature.filter(|_| is_thinking(&block)).map(str::to_owned),
            signature_event: None,
        };
        if is_first && open.initial_signature.is_none() && !is_redacted {
            self.add_prefix(out)?;
            self.offset = 1;
        }
        self.open.insert(index(&event), open);
        if is_redacted {
            let data = self.wrap(block.get("data").and_then(Json::as_str), REDACTED)?;
            let block = event
                .as_object_mut()
                .and_then(|event| event.get_mut("content_block")?.as_object_mut());
            if let Some(block) = block {
                block.set("data", data);
            }
        }
        out.push(self.shifted(event));
        Ok(())
    }

    fn stamp(&mut self, event: Json, out: &mut Vec<Json>) -> Result<()> {
        let delta = event.get("delta");
        match kind(&event) {
            "content_block_start" => return self.start(event, out),
            "content_block_delta" if delta.map(kind) == Some("signature_delta") => {
                match self.open.get_mut(&index(&event)) {
                    Some(block) if block.is_thinking => block.signature_event = Some(event),
                    _ => out.push(self.signed(event)?),
                }
                return Ok(());
            }
            "content_block_stop" => {
                let index = index(&event);
                if let Some(block) = self.open.shift_remove(&index) {
                    self.sign(index, block, out)?;
                }
            }
            "content_block_delta" => {}
            "message_delta"
                if !delta
                    .and_then(|it| it.get("stop_reason"))
                    .is_some_and(|it| !it.is_null()) =>
            {
                out.push(event);
                return Ok(());
            }
            "message_delta" | "message_stop" => {
                for (index, block) in std::mem::take(&mut self.open) {
                    self.sign(index, block, out)?;
                }
                if !self.saw_block {
                    self.add_prefix(out)?;
                }
                out.push(event);
                return Ok(());
            }
            _ => {
                out.push(event);
                return Ok(());
            }
        }
        out.push(self.shifted(event));
        Ok(())
    }
}

impl Transform for Stamp {
    fn event(&mut self, event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        self.stamp(event, out).map_err(StreamFailure::Internal)
    }
}
