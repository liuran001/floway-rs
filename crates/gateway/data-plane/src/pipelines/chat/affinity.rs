//! Binds what only one upstream can read, such as encrypted reasoning, to that
//! upstream while the client carries it from turn to turn. Port of
//! `pipelines/chat/common/lib/{affinity,opaque-blob-affinity}.ts` and of the
//! `unwrap-affinity` stage.
//!
//! A *carrier* is such a value with Floway's encrypted note of where it came
//! from behind it.

use std::collections::{BTreeMap, BTreeSet};

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use anyhow::{Context, Result, anyhow, ensure};
use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_contracts::aliases::AliasRules;
use floway_gateway_repo::server_secret::{ServerSecretDomain, derive_server_secret_subkey};
use floway_json::from_js_text;
use floway_upstream_runtime::opaque_trailer::{
    MAX_OPAQUE_TRAILER_BYTES, OpaqueValueOrigin, append_opaque_trailer, decode_opaque_value, encode_opaque_value,
    split_opaque_trailer,
};
use floway_upstream_shared::model::{OpaqueBlobCompatibilityIdentity, UpstreamModel};
use floway_upstream_shared::record::UpstreamSnapshot;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Target {
    upstream_id: String,
    model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rules: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Compatibility {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upstream_id: Option<String>,
    key: String,
}

/// `AffinityData`, the note itself.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Note {
    version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    synthetic_item: Option<bool>,
    affinity: Target,
    opaque_blob_compatibility_identity: Compatibility,
}

const VERSION: u8 = 2;

impl Note {
    fn read(text: &[u8]) -> Option<(Self, Option<OpaqueValueOrigin>)> {
        let note: Self = from_js_text(std::str::from_utf8(text).ok()?).ok()?;
        let origin = match note.origin.as_deref() {
            None => None,
            Some("raw") => Some(OpaqueValueOrigin::Raw),
            Some("base64") => Some(OpaqueValueOrigin::Base64),
            Some("base64url") => Some(OpaqueValueOrigin::Base64Url),
            Some(_) => return None,
        };
        let is_valid = note.version == VERSION
            && !note.opaque_blob_compatibility_identity.key.is_empty()
            && match note.synthetic_item {
                None => true,
                Some(is_synthetic) => is_synthetic && origin.is_none(),
            };
        is_valid.then_some((note, origin))
    }
}

/// `AffinityIdentity`: the upstream, model and rules a value came from, and
/// which others can read it.
#[derive(Debug, Clone, PartialEq)]
pub struct AffinityIdentity {
    target: Target,
    compatibility: OpaqueBlobCompatibilityIdentity,
}

fn rules_of(rules: &AliasRules) -> Map<String, Value> {
    match serde_json::to_value(rules) {
        Ok(Value::Object(rules)) => rules,
        _ => unreachable!("rules are an object"),
    }
}

/// `targetCompatibilityIdentity`.
pub fn compatibility_of(upstream: &UpstreamSnapshot, model: &UpstreamModel) -> OpaqueBlobCompatibilityIdentity {
    let scope = &model.opaque_blob_compatibility_scope;
    scope.identity(&upstream.id, &model.upstream_model_id)
}

impl AffinityIdentity {
    pub fn of(candidate: &GatewayModelCandidate) -> Self {
        Self {
            target: Target {
                upstream_id: candidate.upstream.id.clone(),
                model_id: candidate.model.id.clone(),
                rules: candidate.rules.as_deref().map(rules_of),
            },
            compatibility: compatibility_of(&candidate.upstream, &candidate.model),
        }
    }

    pub fn compatibility(&self) -> &OpaqueBlobCompatibilityIdentity {
        &self.compatibility
    }

    /// `candidateSatisfiesAffinityIdentity`.
    pub fn is_satisfied_by(&self, candidate: &GatewayModelCandidate) -> bool {
        compatibility_of(&candidate.upstream, &candidate.model) == self.compatibility
    }

    pub fn is_model_of(&self, candidate: &GatewayModelCandidate) -> bool {
        candidate.upstream.id == self.target.upstream_id && candidate.model.id == self.target.model_id
    }

    /// Alias targets always have rules, while a model addressed directly has
    /// none. Both are the same variant when the rules are empty, which lets a
    /// conversation from before an alias follow its model after an alias of
    /// the same name starts shadowing it.
    fn is_exactly(&self, candidate: &GatewayModelCandidate) -> bool {
        self.is_model_of(candidate)
            && candidate.rules.as_deref().map(rules_of).unwrap_or_default()
                == self.target.rules.clone().unwrap_or_default()
    }
}

/// What a client carried that Floway gave it.
#[derive(Debug, Clone, PartialEq)]
pub struct Owned {
    /// Absent if the upstream gave none and Floway only left its note.
    pub value: Option<String>,
    /// The item around the carrier is Floway's too.
    pub is_synthetic: bool,
    pub identity: AffinityIdentity,
}

/// `DecodedAffinityBlob`.
#[derive(Debug, Clone, PartialEq)]
pub enum Carried {
    /// Not Floway's, or not intact.
    Foreign,
    Owned(Owned),
}

impl Carried {
    pub fn owned(&self) -> Option<&Owned> {
        match self {
            Self::Owned(owned) => Some(owned),
            Self::Foreign => None,
        }
    }
}

pub struct AffinityCodec(Box<Aes256Gcm>);

const IV: usize = 12;
const TAG: usize = 16;

/// `authenticatedCarrierData`: the note only holds for the value it was
/// written for, in the field of the protocol it was written for.
fn authenticated(domain: &str, original: &[u8]) -> Vec<u8> {
    let length = u16::try_from(domain.len()).expect("domains are short");
    [&length.to_be_bytes(), domain.as_bytes(), original].concat()
}

impl AffinityCodec {
    pub fn new(server_secret: &str) -> Result<Self> {
        let key = derive_server_secret_subkey(server_secret, ServerSecretDomain::Affinity)?;
        Ok(Self(Box::new(Aes256Gcm::new(&key.into()))))
    }

    /// Notes behind `value` where it came from. Without a value the carrier is
    /// the note alone.
    pub fn wrap(&self, value: Option<&str>, identity: &AffinityIdentity, domain: &str) -> Result<String> {
        self.seal(value, false, identity, domain)
    }

    /// [Wraps](Self::wrap) no value, for an item that is itself Floway's.
    pub fn wrap_synthetic(&self, identity: &AffinityIdentity, domain: &str) -> Result<String> {
        self.seal(None, true, identity, domain)
    }

    fn seal(
        &self,
        value: Option<&str>,
        is_synthetic: bool,
        identity: &AffinityIdentity,
        domain: &str,
    ) -> Result<String> {
        let original = value.map(decode_opaque_value);
        let note = serde_json::to_vec(&Note {
            version: VERSION,
            origin: original.as_ref().map(|original| original.origin.as_str().to_owned()),
            synthetic_item: is_synthetic.then_some(true),
            affinity: identity.target.clone(),
            opaque_blob_compatibility_identity: Compatibility {
                upstream_id: identity.compatibility.upstream_id.clone(),
                key: identity.compatibility.key.clone(),
            },
        })?;
        let iv: [u8; IV] = rand::random();
        let bytes = original.as_ref().map_or(&[][..], |original| &original.bytes);
        let sealed = Payload {
            msg: &note,
            aad: &authenticated(domain, bytes),
        };
        let sealed = self.0.encrypt(&iv.into(), sealed);
        let sealed = [
            &iv[..],
            &sealed.map_err(|_| anyhow!("Encrypting affinity data failed"))?,
        ]
        .concat();
        ensure!(
            sealed.len() <= MAX_OPAQUE_TRAILER_BYTES,
            "Encrypted affinity data exceeds the 2-byte length marker"
        );
        append_opaque_trailer(original.as_ref(), &sealed)
    }

    pub fn unwrap(&self, value: &str, domain: &str) -> Result<Carried> {
        Ok(self.open(value, domain)?.map_or(Carried::Foreign, Carried::Owned))
    }

    fn open(&self, value: &str, domain: &str) -> Result<Option<Owned>> {
        let Some(framed) = split_opaque_trailer(value, IV + TAG) else {
            return Ok(None);
        };
        let (iv, sealed) = framed
            .trailer()
            .split_first_chunk::<IV>()
            .context("a trailer shorter than asked for")?;
        let original = framed.original();
        let sealed = Payload {
            msg: sealed,
            aad: &authenticated(domain, original),
        };
        let Some((note, origin)) = self
            .0
            .decrypt(&(*iv).into(), sealed)
            .ok()
            .and_then(|note| Note::read(&note))
        else {
            return Ok(None);
        };
        let value = match origin {
            Some(origin) => Some(encode_opaque_value(original, origin)?),
            None if original.is_empty() => None,
            None => return Ok(None),
        };
        Ok(Some(Owned {
            value,
            is_synthetic: note.synthetic_item.is_some(),
            identity: AffinityIdentity {
                target: note.affinity,
                compatibility: OpaqueBlobCompatibilityIdentity {
                    upstream_id: note.opaque_blob_compatibility_identity.upstream_id,
                    key: note.opaque_blob_compatibility_identity.key,
                },
            },
        }))
    }
}

/// How well a candidate suits what the client carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ranking {
    /// Part of the conversation is lost on it.
    pub degrades: bool,
    /// It is where the conversation was.
    pub preferred: bool,
}

/// What becomes of one carrier on the way to a target:
/// `OpaqueBlobIngressAction`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Projection<'c> {
    /// The upstream gets its own value back.
    Restore(&'c str),
    /// The value is as the client sent it.
    Foreign,
    /// The upstream cannot read it, or there is none.
    Remove { is_incompatible: bool },
}

impl Projection<'_> {
    pub fn is_incompatible(&self) -> bool {
        matches!(self, Self::Remove { is_incompatible: true })
    }
}

impl Carried {
    /// `projectOpaqueBlobForTarget`.
    pub fn project(&self, target: &OpaqueBlobCompatibilityIdentity) -> Projection<'_> {
        match self {
            Self::Foreign => Projection::Foreign,
            Self::Owned(owned) => {
                let is_incompatible = owned.identity.compatibility != *target;
                match &owned.value {
                    Some(value) if !is_incompatible => Projection::Restore(value),
                    _ => Projection::Remove { is_incompatible },
                }
            }
        }
    }

    /// `projectOptionalAffinityBlob`, as far as it ranks the candidate.
    pub fn rank(&self, candidate: &GatewayModelCandidate) -> Ranking {
        let Self::Owned(owned) = self else {
            return Ranking {
                degrades: false,
                preferred: true,
            };
        };
        let is_compatible = owned.identity.is_satisfied_by(candidate);
        Ranking {
            degrades: owned.value.is_some() && !is_compatible,
            preferred: owned.value.is_none() || is_compatible && owned.identity.is_exactly(candidate),
        }
    }

    /// `projectRequiredAffinityBlob`, as far as it ranks a candidate that
    /// satisfies the carrier.
    pub fn rank_required(&self, candidate: &GatewayModelCandidate) -> Ranking {
        Ranking {
            degrades: false,
            preferred: self.owned().is_none_or(|owned| owned.identity.is_model_of(candidate)),
        }
    }
}

impl FromIterator<Ranking> for Ranking {
    fn from_iter<I: IntoIterator<Item = Ranking>>(rankings: I) -> Self {
        let mut all = Self {
            degrades: false,
            preferred: true,
        };
        for ranking in rankings {
            all.degrades |= ranking.degrades;
            all.preferred &= ranking.preferred;
        }
        all
    }
}

/// `incompatibleReasoningParts`: which of an assistant turn's parts have to go
/// because the target cannot read what they came with. A part without a
/// carrier shares its turn's affinity. A carrier takes precedence, including a
/// foreign one that cannot be classified.
pub fn incompatible_parts<P>(
    parts: &[P],
    projections: &BTreeMap<usize, Projection<'_>>,
    is_reasoning: impl Fn(&P) -> bool,
) -> BTreeSet<usize> {
    if !projections.values().any(Projection::is_incompatible) {
        return BTreeSet::new();
    }
    let goes = |index: &usize| projections.get(index).is_none_or(Projection::is_incompatible);
    let reasoning = parts.iter().enumerate().filter(|(_, part)| is_reasoning(part));
    reasoning.map(|(index, _)| index).filter(goes).collect()
}

/// `defineAffinityAnalysis` and `selectAffinityCandidates`: the candidates that
/// satisfy all of `required`, the ones that suit the conversation best first.
/// If there are none, the error tells the client so.
pub fn select_candidates(
    candidates: Vec<GatewayModelCandidate>,
    required: &[&AffinityIdentity],
    rank: impl Fn(&GatewayModelCandidate) -> Ranking,
) -> Result<Vec<GatewayModelCandidate>, String> {
    let mut targets: Vec<&AffinityIdentity> = Vec::new();
    for target in required {
        if targets.iter().all(|known| known.compatibility != target.compatibility) {
            targets.push(target);
        }
    }
    let name = |identity: &AffinityIdentity| {
        let Target {
            upstream_id, model_id, ..
        } = &identity.target;
        format!("'{upstream_id}/{model_id}'")
    };
    if targets.len() > 1 {
        let targets: Vec<_> = targets.into_iter().map(name).collect();
        return Err(format!(
            "Client-carried state requires multiple incompatible targets: {}.",
            targets.join(", ")
        ));
    }
    let mut accepted = candidates;
    if let Some(target) = targets.first() {
        accepted.retain(|candidate| target.is_satisfied_by(candidate));
        if accepted.is_empty() {
            let target = name(target);
            return Err(format!("Client-carried state requires unavailable target {target}."));
        }
    }
    // Among candidates that all lose something, none is better.
    let ranked = accepted.into_iter().map(|candidate| {
        let ranking = rank(&candidate);
        (
            candidate,
            if ranking.degrades {
                2
            } else {
                u8::from(!ranking.preferred)
            },
        )
    });
    let mut ranked: Vec<_> = ranked.collect();
    ranked.sort_by_key(|(_, rank)| *rank);
    Ok(ranked.into_iter().map(|(candidate, _)| candidate).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

    fn identity(upstream: &str) -> AffinityIdentity {
        AffinityIdentity {
            target: Target {
                upstream_id: upstream.into(),
                model_id: "m".into(),
                rules: None,
            },
            compatibility: OpaqueBlobCompatibilityIdentity {
                upstream_id: None,
                key: "k".into(),
            },
        }
    }

    #[test]
    fn carriers_come_back_only_where_they_were_given() {
        let codec = AffinityCodec::new(SECRET).unwrap();
        for value in [None, Some(""), Some("c2ln"), Some("_-8"), Some("naïve 🦀")] {
            let carrier = codec.wrap(value, &identity("u1"), "field").unwrap();
            let owned = Owned {
                value: value.map(str::to_owned),
                is_synthetic: false,
                identity: identity("u1"),
            };
            assert_eq!(codec.unwrap(&carrier, "field").unwrap(), Carried::Owned(owned));
            assert_eq!(codec.unwrap(&carrier, "other").unwrap(), Carried::Foreign);
        }
        let synthetic = codec.wrap_synthetic(&identity("u1"), "field").unwrap();
        assert!(codec.unwrap(&synthetic, "field").unwrap().owned().unwrap().is_synthetic);
        for foreign in ["", "x", "AAAA", "c2lnbmF0dXJlIG9mIHNvbWVvbmUgZWxzZSwgbG9uZyBlbm91Z2g="] {
            assert_eq!(codec.unwrap(foreign, "field").unwrap(), Carried::Foreign);
        }
    }
}
