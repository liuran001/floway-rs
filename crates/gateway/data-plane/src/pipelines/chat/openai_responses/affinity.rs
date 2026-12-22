//! Port of `openai-responses/lib/affinity.ts`: the first half, for requests.

use anyhow::Result;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_json::{Json, JsonObject, ObjectExt};
use floway_protocols::openai_responses::is_compaction_item;
use floway_upstream_shared::model::OpaqueBlobCompatibilityIdentity;

use super::compact::is_portable_compaction;
use super::{input, input_mut, kind, text};
use crate::pipelines::chat::affinity::{AffinityCodec, AffinityIdentity, Carried, Projection, Ranking};

pub const ENCRYPTED_CONTENT: &str = "encrypted_content";
pub const FINGERPRINT: &str = "fingerprint";

/// Where an item holds what only its upstream can read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Slot {
    EncryptedContent,
    /// Of a `program`.
    Fingerprint,
    /// The `encrypted_content` of a part of an `agent_message`.
    Part(usize),
}

impl Slot {
    /// `carrierDomain`. The kinds of compaction items are aliases.
    pub fn domain(self, item: &Json) -> String {
        let item = if is_compaction_item(item) {
            "compaction"
        } else {
            kind(item)
        };
        match self {
            Self::EncryptedContent => format!("openai-responses.{item}.{ENCRYPTED_CONTENT}"),
            Self::Fingerprint => format!("openai-responses.{item}.{FINGERPRINT}"),
            Self::Part(index) => format!("openai-responses.{item}.content.{index}.{ENCRYPTED_CONTENT}"),
        }
    }
}

/// The parts of an `agent_message` that are a list.
pub fn agent_parts(item: &Json) -> Option<&[Json]> {
    if kind(item) != "agent_message" {
        return None;
    }
    item.get("content").and_then(Json::as_array)
}

/// The values in an item that only its upstream can read.
pub fn slots(item: &Json) -> Vec<(Slot, &str)> {
    let mut slots = Vec::new();
    if let Some(value) = text(item, ENCRYPTED_CONTENT).filter(|_| !is_portable_compaction(item)) {
        slots.push((Slot::EncryptedContent, value));
    }
    if let Some(value) = text(item, FINGERPRINT).filter(|_| kind(item) == "program") {
        slots.push((Slot::Fingerprint, value));
    }
    for (index, part) in agent_parts(item).unwrap_or_default().iter().enumerate() {
        if let Some(value) = text(part, ENCRYPTED_CONTENT).filter(|_| kind(part) == ENCRYPTED_CONTENT) {
            slots.push((Slot::Part(index), value));
        }
    }
    slots
}

/// Whether an item means nothing to any but its upstream:
/// `itemInheritsRequiredTarget`.
fn is_bound(item: &Json) -> bool {
    is_compaction_item(item) && !is_portable_compaction(item) || matches!(kind(item), "program" | "program_output")
}

struct ItemCarriers {
    index: usize,
    is_reasoning: bool,
    carriers: Vec<(Slot, Carried)>,
    /// A target that this item needs although it carries nothing itself.
    inherited: Option<AffinityIdentity>,
    /// The carriers that need the target they came from.
    required: Vec<bool>,
}

impl ItemCarriers {
    fn is_synthetic(&self) -> bool {
        let mut owned = self.carriers.iter().filter_map(|(_, carried)| carried.owned());
        owned.any(|owned| owned.is_synthetic)
    }

    fn rank(&self, candidate: &GatewayModelCandidate) -> Ranking {
        let inherited = self.inherited.as_ref();
        let mut ranking = Ranking {
            degrades: false,
            preferred: inherited.is_none_or(|target| target.is_model_of(candidate)),
        };
        if self.is_synthetic() {
            return ranking;
        }
        for ((_, carried), is_required) in self.carriers.iter().zip(&self.required) {
            let rank = if *is_required {
                carried.rank_required(candidate)
            } else {
                carried.rank(candidate)
            };
            let is_lost = self.is_reasoning
                && carried
                    .owned()
                    .is_some_and(|owned| !owned.identity.is_satisfied_by(candidate));
            ranking.degrades |= rank.degrades || is_lost;
            ranking.preferred &= rank.preferred;
        }
        ranking
    }

    /// The item for `target`, or nothing if it is no use there.
    fn project(&self, item: &mut Json, target: &OpaqueBlobCompatibilityIdentity) -> bool {
        if self.is_synthetic() {
            return false;
        }
        let projections = self
            .carriers
            .iter()
            .map(|(slot, carried)| (*slot, carried.project(target)));
        let projections: Vec<_> = projections.collect();
        let is_lost = |(slot, projection): &(Slot, Projection<'_>)| {
            !matches!(slot, Slot::Part(_)) && projection.is_incompatible()
        };
        if self.is_reasoning && projections.iter().any(is_lost) {
            return false;
        }
        if projections
            .iter()
            .all(|(_, projection)| *projection == Projection::Foreign)
        {
            return true;
        }
        let Some(item) = item.as_object_mut() else { return true };
        let mut without = Vec::new();
        for (slot, projection) in projections {
            let (holder, name) = match slot {
                Slot::EncryptedContent => (Some(&mut *item), ENCRYPTED_CONTENT),
                Slot::Fingerprint => (Some(&mut *item), FINGERPRINT),
                Slot::Part(index) => {
                    if matches!(projection, Projection::Remove { .. }) {
                        without.push(index);
                        continue;
                    }
                    let parts = item.get_mut("content").and_then(Json::as_array_mut);
                    let part = parts.and_then(|parts| parts.get_mut(index)?.as_object_mut());
                    (part, ENCRYPTED_CONTENT)
                }
            };
            let Some(holder) = holder else { continue };
            match projection {
                Projection::Restore(value) => holder.set(name, value),
                Projection::Foreign => {}
                Projection::Remove { .. } => {
                    holder.shift_remove(name);
                }
            }
        }
        if !without.is_empty()
            && let Some(parts) = item.get_mut("content").and_then(Json::as_array_mut)
        {
            for index in without.into_iter().rev() {
                parts.remove(index);
            }
        }
        true
    }
}

/// `unwrapOpenAIResponsesAffinity`: what a request carries that Floway gave
/// its client.
pub struct Carriers(Vec<ItemCarriers>);

impl Carriers {
    pub fn read(payload: &JsonObject, codec: &AffinityCodec) -> Result<Self> {
        let mut items: Vec<ItemCarriers> = Vec::new();
        let mut latest: Option<AffinityIdentity> = None;
        for (index, item) in input(payload).iter().enumerate() {
            let carriers = slots(item)
                .into_iter()
                .map(|(slot, value)| Ok((slot, codec.unwrap(value, &slot.domain(item))?)))
                .collect::<Result<Vec<_>>>()?;
            // A compaction that its upstream left empty needs nothing.
            let needs_origin = |carried: &Carried| {
                if is_compaction_item(item) {
                    carried.owned().is_some_and(|owned| owned.value.is_some())
                } else {
                    is_bound(item)
                }
            };
            let required = carriers.iter().map(|(_, carried)| needs_origin(carried)).collect();
            let owned = carriers.iter().filter_map(|(_, carried)| carried.owned()).next_back();
            if let Some(owned) = owned {
                latest = Some(owned.identity.clone());
            }
            let inherited = latest.clone().filter(|_| carriers.is_empty() && is_bound(item));
            if carriers.is_empty() && inherited.is_none() {
                continue;
            }
            items.push(ItemCarriers {
                index,
                is_reasoning: kind(item) == "reasoning",
                carriers,
                inherited,
                required,
            });
        }
        Ok(Self(items))
    }

    /// The targets the conversation cannot go on without, in its order.
    pub fn required(&self) -> Vec<&AffinityIdentity> {
        fn of_item(item: &ItemCarriers) -> impl Iterator<Item = &AffinityIdentity> {
            let carriers = item.carriers.iter().zip(&item.required);
            let needed = carriers.filter(|(_, is_required)| **is_required);
            let owned = needed.filter_map(|((_, carried), _)| carried.owned());
            owned.map(|owned| &owned.identity).chain(&item.inherited)
        }
        self.0.iter().flat_map(of_item).collect()
    }

    /// `evaluateOpenAIResponsesCandidateRanking`, for a candidate that has
    /// what is [required](Self::required).
    pub fn rank(&self, candidate: &GatewayModelCandidate) -> Ranking {
        self.0.iter().map(|item| item.rank(candidate)).collect()
    }

    /// `projectOpenAIResponsesAffinityIngress`.
    pub fn project(&self, payload: &mut JsonObject, target: &OpaqueBlobCompatibilityIdentity) {
        if self
            .0
            .iter()
            .all(|item| item.carriers.iter().all(|(_, carried)| carried.owned().is_none()))
        {
            return;
        }
        let items = input_mut(payload);
        let mut without = Vec::new();
        for carriers in &self.0 {
            if let Some(item) = items.get_mut(carriers.index)
                && !carriers.project(item, target)
            {
                without.push(carriers.index);
            }
        }
        let Some(first) = without.first().copied() else { return };
        let mut index = first;
        let mut without = without.into_iter().peekable();
        let kept = items.split_off(first).into_iter().filter(|_| {
            let goes = without.next_if_eq(&index).is_some();
            index += 1;
            !goes
        });
        let kept: Vec<_> = kept.collect();
        items.extend(kept);
    }
}
