//! Port of `gemini-generate-content/lib/affinity.ts`.

use std::collections::BTreeMap;

use anyhow::Result;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_json::{Json, JsonObject, ObjectExt};
use floway_upstream_shared::model::OpaqueBlobCompatibilityIdentity;

use crate::pipelines::chat::affinity::{
    AffinityCodec, Carried, Projection, Ranking, compatibility_of, incompatible_parts,
};

pub const SIGNATURE: &str = "gemini-generate-content.part.thoughtSignature";

/// Whether a part has more than a signature.
pub fn has_content(part: &JsonObject) -> bool {
    part.iter().any(|(name, value)| match name.as_str() {
        "text" => value.as_text().is_some_and(|text| !text.is_empty()),
        "thought" | "thoughtSignature" => false,
        _ => true,
    })
}

fn is_reasoning(part: &Json) -> bool {
    part.get("thought").and_then(Json::as_bool) == Some(true)
        && part.get("functionCall").is_none()
        && part.get("functionResponse").is_none()
}

/// The parts of what the model said.
fn parts(content: &Json) -> Option<&[Json]> {
    let is_model = content.get("role").and_then(Json::as_str) == Some("model");
    content.get("parts")?.as_array().filter(|_| is_model)
}

/// The carriers of a conversation, by content and part.
#[derive(Default)]
pub struct Carriers(BTreeMap<usize, BTreeMap<usize, Carried>>);

impl Carriers {
    /// `unwrapGeminiGenerateContentAffinity`.
    pub fn read(payload: &Json, codec: &AffinityCodec) -> Result<Self> {
        let contents = payload.get("contents").and_then(Json::as_array).unwrap_or_default();
        let mut carriers = BTreeMap::new();
        for (at, content) in contents.iter().enumerate() {
            let mut carried = BTreeMap::new();
            for (at, part) in parts(content).unwrap_or_default().iter().enumerate() {
                let value = part.get("thoughtSignature").and_then(Json::as_str);
                if let Some(value) = value.filter(|value| !value.is_empty()) {
                    carried.insert(at, codec.unwrap(value, SIGNATURE)?);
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
        let contents = payload.get("contents").and_then(Json::as_array).unwrap_or_default();
        let rankings = self.0.iter().map(|(at, carriers)| {
            let ranking: Ranking = carriers.values().map(|carried| carried.rank(candidate)).collect();
            let parts = parts(&contents[*at]).unwrap_or_default();
            let dropped = incompatible_parts(parts, &project(carriers, &target), is_reasoning);
            Ranking {
                degrades: ranking.degrades || !dropped.is_empty(),
                ..ranking
            }
        });
        rankings.collect()
    }

    /// `projectGeminiGenerateContentAffinityIngress`.
    pub fn project(&self, payload: &mut JsonObject, target: &OpaqueBlobCompatibilityIdentity) {
        let is_owned = |carriers: &BTreeMap<usize, Carried>| carriers.values().any(|it| it.owned().is_some());
        if !self.0.values().any(is_owned) {
            return;
        }
        let Some(contents) = payload.get_mut("contents").and_then(Json::as_array_mut) else {
            return;
        };
        let mut at = 0;
        contents.retain_mut(|content| {
            let carriers = self.0.get(&at).filter(|carriers| is_owned(carriers));
            at += 1;
            let Some(carriers) = carriers else { return true };
            let restored = restored(parts(content).unwrap_or_default(), &project(carriers, target));
            let is_kept = !restored.is_empty();
            if let Some(content) = content.as_object_mut() {
                content.set("parts", restored);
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

fn restored(parts: &[Json], projections: &BTreeMap<usize, Projection<'_>>) -> Vec<Json> {
    let dropped = incompatible_parts(parts, projections, is_reasoning);
    let kept = parts.iter().enumerate().filter(|(at, _)| !dropped.contains(at));
    kept.filter_map(|(at, part)| {
        let mut part = part.clone();
        match projections.get(&at) {
            None | Some(Projection::Foreign) => {}
            Some(Projection::Restore(value)) => part.as_object_mut()?.set("thoughtSignature", *value),
            Some(Projection::Remove { .. }) => {
                let part = part.as_object_mut()?;
                part.shift_remove("thoughtSignature");
                if !has_content(part) {
                    return None;
                }
            }
        }
        Some(part)
    })
    .collect()
}
