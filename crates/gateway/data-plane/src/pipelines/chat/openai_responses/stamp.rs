//! Port of `openai-responses/lib/affinity.ts`: the second half, for
//! responses, and of the `stamp-affinity-egress` stage.

use std::collections::HashMap;

use anyhow::{Result, ensure};
use floway_gateway_catalog::GatewayModelCandidate;
use floway_json::{Json, JsonObject, ObjectExt, json, json_object};
use floway_protocols::openai_responses::{GeneratedItem, is_compaction_item};
use floway_upstream_runtime::StreamFailure;

use super::affinity::{ENCRYPTED_CONTENT, FINGERPRINT, Slot, agent_parts, slots};
use super::compact::is_portable_compaction;
use super::kind;
use crate::pipelines::chat::affinity::AffinityIdentity;
use crate::pipelines::common::{Services, Transform};

/// `canCarryAffinity`.
fn can_carry(item: &Json) -> bool {
    !is_portable_compaction(item)
        && (is_compaction_item(item) || matches!(kind(item), "reasoning" | "agent_message" | "program"))
}

/// An item before all others that says where the response came from, if none
/// of them can.
struct Prefix {
    index: u64,
    item: Json,
}

#[derive(Clone, Copy)]
struct First {
    index: u64,
    can_carry: bool,
}

/// `wrapOpenAIResponsesAffinityEgress`: seals what only the upstream can read,
/// and leaves a note of where the response came from in its first item, or in
/// one of its own.
pub struct Stamp {
    services: Services,
    identity: AffinityIdentity,
    /// Carriers by output index, slot and value: an item comes more than once
    /// and has to stay the same.
    wrapped: HashMap<(u64, Slot, Option<String>), String>,
    first: Option<First>,
    prefix: Option<Prefix>,
    sequence_offset: f64,
}

fn output_index(event: &Json) -> u64 {
    event.get("output_index").and_then(Json::as_index).unwrap_or(0)
}

impl Stamp {
    pub fn new(services: &Services, candidate: &GatewayModelCandidate) -> Self {
        Self {
            services: services.clone(),
            identity: AffinityIdentity::of(candidate),
            wrapped: HashMap::new(),
            first: None,
            prefix: None,
            sequence_offset: 0.0,
        }
    }

    fn carrier(&mut self, index: u64, slot: Slot, value: Option<&str>, item: &Json) -> Result<String> {
        let key = (index, slot, value.map(str::to_owned));
        if let Some(carrier) = self.wrapped.get(&key) {
            return Ok(carrier.clone());
        }
        let codec = &self.services.chat().affinity;
        let carrier = codec.wrap(value, &self.identity, &slot.domain(item))?;
        self.wrapped.insert(key, carrier.clone());
        Ok(carrier)
    }

    /// `wrapItem`.
    fn seal(&mut self, item: &mut Json, index: u64) -> Result<()> {
        let mut carriers = Vec::new();
        for (slot, value) in slots(item) {
            carriers.push((slot, self.carrier(index, slot, Some(value), item)?));
        }
        let Some(item) = item.as_object_mut().filter(|_| !carriers.is_empty()) else {
            return Ok(());
        };
        for (slot, carrier) in carriers {
            match slot {
                Slot::EncryptedContent => item.set(ENCRYPTED_CONTENT, carrier),
                Slot::Fingerprint => item.set(FINGERPRINT, carrier),
                Slot::Part(index) => {
                    let parts = item.get_mut("content").and_then(Json::as_array_mut);
                    if let Some(part) = parts.and_then(|parts| parts.get_mut(index)?.as_object_mut()) {
                        part.set(ENCRYPTED_CONTENT, carrier);
                    }
                }
            }
        }
        Ok(())
    }

    /// `ensureItemCarrier`: an item that says where it came from.
    fn note(&mut self, item: &mut Json, index: u64) -> Result<()> {
        if !slots(item).is_empty() {
            return Ok(());
        }
        ensure!(
            can_carry(item),
            "OpenAI Responses item type {} cannot carry affinity",
            kind(item)
        );
        let slot = match agent_parts(item) {
            Some(parts) => Slot::Part(parts.len()),
            None if kind(item) == "program" => Slot::Fingerprint,
            None => Slot::EncryptedContent,
        };
        let carrier = self.carrier(index, slot, None, item)?;
        let Some(item) = item.as_object_mut() else {
            return Ok(());
        };
        match slot {
            Slot::EncryptedContent => item.set(ENCRYPTED_CONTENT, carrier),
            Slot::Fingerprint => item.set(FINGERPRINT, carrier),
            Slot::Part(_) => {
                if let Some(parts) = item.get_mut("content").and_then(Json::as_array_mut) {
                    parts.push(json!({ "type": ENCRYPTED_CONTENT, "encrypted_content": carrier }));
                }
            }
        }
        Ok(())
    }

    /// Learns what comes first. If it cannot say where the response came from,
    /// an item before it does: `insertPrefix`.
    fn open(&mut self, index: u64, item: Option<&Json>, event: &Json, out: &mut Vec<Json>) -> Result<()> {
        if self.first.is_some() {
            return Ok(());
        }
        let can_carry = item.is_some_and(can_carry);
        self.first = item.map(|_| First { index, can_carry });
        if can_carry || self.prefix.is_some() {
            return Ok(());
        }
        let sequence = event.get("sequence_number").and_then(Json::as_f64);
        let added = json!({
            "type": "reasoning",
            "id": GeneratedItem::Reasoning.id(rand::random()),
            "summary": Vec::new(),
        });
        let codec = &self.services.chat().affinity;
        let carrier = codec.wrap_synthetic(&self.identity, &Slot::EncryptedContent.domain(&added))?;
        let mut item = added.clone();
        if let Some(item) = item.as_object_mut() {
            item.set(ENCRYPTED_CONTENT, carrier);
        }
        for (kind, item) in [
            ("response.output_item.added", added),
            ("response.output_item.done", item.clone()),
        ] {
            let number = sequence.map(|sequence| sequence + self.sequence_offset);
            self.sequence_offset += 1.0;
            out.push(json!({
                "type": kind,
                "output_index": index,
                "item": item,
                "sequence_number"?: number,
            }));
        }
        self.prefix = Some(Prefix { index, item });
        Ok(())
    }

    /// `addSequenceOffset` and `shifted`.
    fn shift(&self, event: &mut JsonObject, moves_index: bool) {
        if moves_index
            && let Some(prefix) = &self.prefix
            && let Some(index) = event.get("output_index").and_then(Json::as_index)
            && index >= prefix.index
        {
            event.set("output_index", index + 1);
        }
        if self.sequence_offset != 0.0
            && let Some(number) = event.get("sequence_number").and_then(Json::as_f64)
        {
            event.set("sequence_number", number + self.sequence_offset);
        }
    }

    fn item(&mut self, mut event: Json, is_done: bool, out: &mut Vec<Json>) -> Result<()> {
        let index = output_index(&event);
        let mut item = event.get("item").cloned().unwrap_or(Json::Null);
        self.seal(&mut item, index)?;
        self.open(index, Some(&item), &event, out)?;
        if is_done && self.first.is_some_and(|first| first.can_carry && first.index == index) {
            self.note(&mut item, index)?;
        }
        if let Some(event) = event.as_object_mut() {
            event.set("item", item);
            self.shift(event, true);
        }
        out.push(event);
        Ok(())
    }

    fn response(&mut self, mut event: Json, out: &mut Vec<Json>) -> Result<()> {
        let output = event.get("response").and_then(|response| response.get("output"));
        let mut output = output.and_then(Json::as_array).unwrap_or_default().to_vec();
        for (index, item) in output.iter_mut().enumerate() {
            self.seal(item, index as u64)?;
        }
        let is_normal_end = matches!(kind(&event), "response.completed" | "response.incomplete");
        let is_start = matches!(kind(&event), "response.created" | "response.in_progress");
        if is_normal_end || is_start && !output.is_empty() {
            self.open(0, output.first(), &event, out)?;
        }
        if let Some(first) = self.first.filter(|first| is_normal_end && first.can_carry)
            && let Some(item) = usize::try_from(first.index)
                .ok()
                .and_then(|index| output.get_mut(index))
        {
            self.note(item, first.index)?;
        }
        if let Some(prefix) = &self.prefix {
            let index = usize::try_from(prefix.index).unwrap_or(usize::MAX).min(output.len());
            output.insert(index, prefix.item.clone());
        }
        let stated = event.get("response").and_then(Json::as_object);
        let response = stated.map(|stated| json_object! { ..stated, "output": output });
        if let Some(event) = event.as_object_mut() {
            if let Some(response) = response {
                event.set("response", response);
            }
            self.shift(event, false);
        }
        out.push(event);
        Ok(())
    }

    fn stamp(&mut self, mut event: Json, out: &mut Vec<Json>) -> Result<()> {
        match kind(&event) {
            "response.output_item.added" => self.item(event, false, out),
            "response.output_item.done" => self.item(event, true, out),
            "response.queued"
            | "response.created"
            | "response.in_progress"
            | "response.completed"
            | "response.incomplete"
            | "response.failed" => self.response(event, out),
            _ => {
                if self.sequence_offset != 0.0
                    && let Some(event) = event.as_object_mut()
                {
                    self.shift(event, true);
                }
                out.push(event);
                Ok(())
            }
        }
    }
}

impl Transform for Stamp {
    fn event(&mut self, event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        self.stamp(event, out).map_err(StreamFailure::Internal)
    }
}
