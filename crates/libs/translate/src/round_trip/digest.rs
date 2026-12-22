//! Port of `round-trip/{hash,turn-digest}.ts`.

use floway_json::string::{code_units, compare_code_units};
use floway_json::{Json, SpilledTextError, json};
use indexmap::IndexMap;
use sha2::Sha256;

pub(crate) type Digest = [u8; 8];

/// `hashRoundTripContent`: the start of the SHA-256 of the text in UTF-16.
pub(crate) fn hash(text: &str) -> Digest {
    use sha2::Digest as _;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 512];
    let mut filled = 0;
    for unit in code_units(text) {
        buffer[filled..filled + 2].copy_from_slice(&unit.to_le_bytes());
        filled += 2;
        if filled == buffer.len() {
            hasher.update(buffer);
            filled = 0;
        }
    }
    hasher.update(&buffer[..filled]);
    let mut digest = Digest::default();
    digest.copy_from_slice(&hasher.finalize()[..8]);
    digest
}

pub(crate) fn digest_of(material: &Json) -> Result<Digest, SpilledTextError> {
    Ok(hash(&material.stringify()?))
}

/// `replayMaterialsByType`: what of a turn has to come back unchanged, grouped
/// so that a client may reorder what its own protocol does not order.
#[derive(Default)]
pub(crate) struct TurnMaterials(IndexMap<String, Vec<Json>>);

impl TurnMaterials {
    pub(crate) fn push(&mut self, kind: &str, material: impl Into<Json>) {
        match self.0.get_mut(kind) {
            Some(group) => group.push(material.into()),
            None => {
                self.0.insert(kind.to_owned(), vec![material.into()]);
            }
        }
    }

    pub(crate) fn finish(mut self) -> Json {
        self.0.sort_by(|left, _, right, _| compare_code_units(left, right));
        self.0
            .into_iter()
            .map(|(kind, group)| json!([kind, group]))
            .collect::<Vec<_>>()
            .into()
    }
}
