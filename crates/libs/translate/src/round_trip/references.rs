//! Port of `round-trip/reference/{reference-builder,reference-selection}.ts`:
//! finds the texts of a target's turn in the source's turn that was made of
//! them.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use floway_json::{Json, JsonNumber, SpilledTextError, parse, string};

use super::digest::{Digest, hash};
use super::sidecar::SidecarValue;
use super::text_groups::{EnclosingText, Offset, TextPlacement, TextPlacements};
use super::{Fields, Path, value_at};
use crate::error::TranslateError;

/// A piece of text as the target streamed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FragmentId(usize);

type EmittedFieldId = usize;

#[derive(Debug)]
struct Fragment {
    text: Arc<str>,
    length: Offset,
    placement: Option<(EmittedFieldId, Offset)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldKind {
    Text,
    /// The text spells an object.
    Json,
}

/// A field of the target's turn and the pieces it arrived in.
#[derive(Debug)]
pub(crate) struct ReadField {
    kind: FieldKind,
    valid: bool,
    fragments: Vec<FragmentId>,
}

impl ReadField {
    pub(crate) fn new(kind: FieldKind) -> Self {
        Self {
            kind,
            valid: true,
            fragments: Vec::new(),
        }
    }

    /// The field turned out not to be what its pieces add up to.
    pub(crate) fn invalidate(&mut self) {
        self.valid = false;
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.valid
    }
}

/// A field of the source's turn as its writer has written it so far.
#[derive(Debug)]
pub(crate) struct EmittedField {
    kind: FieldKind,
    id: EmittedFieldId,
    text: String,
    length: Offset,
}

/// `ReferenceBuilder`.
#[derive(Debug, Default)]
pub(crate) struct References {
    fragments: Vec<Fragment>,
    emitted_fields: usize,
}

/// `REFERENCE_OVERHEAD` and the rest are coarse so that what is chosen does not
/// depend on the codec.
const REFERENCE_OVERHEAD: usize = 8;
const HASH_COST_ESTIMATE: usize = 16;
const HASH_TABLE_COST_ESTIMATE: usize = 32;

/// Part of a text the source's turn holds, or all of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Segment {
    hash: usize,
    range: Option<(usize, usize)>,
}

struct Candidate<'f> {
    path: &'f Path,
    kind: FieldKind,
    segments: Vec<Segment>,
    hashes: Vec<usize>,
    savings: usize,
}

impl References {
    pub(crate) fn read(&mut self, field: &mut ReadField, text: &Arc<str>) -> FragmentId {
        let id = FragmentId(self.fragments.len());
        self.fragments.push(Fragment {
            text: text.clone(),
            length: Offset::of(text),
            placement: None,
        });
        field.fragments.push(id);
        id
    }

    pub(crate) fn emitted_field(&mut self, kind: FieldKind) -> EmittedField {
        self.emitted_fields += 1;
        EmittedField {
            kind,
            id: self.emitted_fields - 1,
            text: String::new(),
            length: Offset::default(),
        }
    }

    /// Appends `text`, which `fragments` make up if there are any.
    pub(crate) fn emit(
        &mut self,
        field: &mut EmittedField,
        text: &str,
        fragments: &[FragmentId],
    ) -> Result<(), TranslateError> {
        let mut at = field.length;
        field.text.push_str(text);
        if fragments.is_empty() {
            field.length = field.length + Offset::of(text);
            return Ok(());
        }
        for &FragmentId(id) in fragments {
            let fragment = &mut self.fragments[id];
            if fragment.placement.is_some() {
                return Err(TranslateError::stream(format!(
                    "ReferenceBuilder fragment {id} has multiple output occurrences"
                )));
            }
            fragment.placement = Some((field.id, at));
            at = at + fragment.length;
        }
        if at.bytes != field.text.len() {
            return Err(TranslateError::stream(
                "output IR text and its original parts have different lengths",
            ));
        }
        field.length = at;
        Ok(())
    }

    /// `restoresOriginal`.
    fn spells(&self, field: &ReadField, original: &Json) -> bool {
        if !field.valid {
            return false;
        }
        let pieces = || field.fragments.iter().map(|&FragmentId(id)| &*self.fragments[id].text);
        match field.kind {
            FieldKind::Text => original.as_str().is_some_and(|original| {
                let rest = pieces().try_fold(original, |rest, piece| rest.strip_prefix(piece));
                rest == Some("")
            }),
            FieldKind::Json => {
                original.as_object().is_some()
                    && parse(&pieces().collect::<String>())
                        .is_ok_and(|value| value.as_object().is_some() && same_text(&value, original))
            }
        }
    }

    /// `referenceAssistantTurn`: the turn with references where they pay off,
    /// and the hashes they refer to.
    pub(super) fn refer(
        &self,
        turn: &Json,
        fields: &Fields<ReadField>,
        emitted: &EmittedPlacements,
    ) -> Result<(SidecarValue, Option<Vec<Digest>>), TranslateError> {
        let mut table = HashTable::default();
        let mut candidates = Vec::new();
        for (path, field) in fields {
            let Some(original) = value_at(turn, path) else {
                return Err(TranslateError::stream(
                    "ReferenceBuilder state object does not match its assistant turn",
                ));
            };
            let literal_cost = literal_cost(original);
            if literal_cost <= REFERENCE_OVERHEAD + 4 || field.fragments.is_empty() || !self.spells(field, original) {
                continue;
            }
            let Some(segments) = self.segments(field, emitted, &mut table) else {
                continue;
            };
            let cost = segments.iter().fold(REFERENCE_OVERHEAD, |cost, segment| {
                cost + if segment.range.is_none() { 4 } else { 16 }
            });
            if literal_cost > cost {
                let mut seen = HashSet::new();
                candidates.push(Candidate {
                    path,
                    kind: field.kind,
                    hashes: segments
                        .iter()
                        .map(|segment| segment.hash)
                        .filter(|&hash| seen.insert(hash))
                        .collect(),
                    segments,
                    savings: literal_cost - cost,
                });
            }
        }

        let mut savings_by_hash = vec![0.0; table.digests.len()];
        for candidate in &candidates {
            for &hash in &candidate.hashes {
                savings_by_hash[hash] += candidate.savings as f64 / candidate.hashes.len() as f64;
            }
        }
        candidates.retain(|candidate| {
            candidate
                .hashes
                .iter()
                .all(|&hash| savings_by_hash[hash] > HASH_COST_ESTIMATE as f64)
        });
        let selected: HashSet<usize> = candidates
            .iter()
            .flat_map(|candidate| candidate.hashes.clone())
            .collect();
        let savings: usize = candidates.iter().map(|candidate| candidate.savings).sum();
        // What was dropped may have paid for a hash that is still used.
        if savings <= HASH_TABLE_COST_ESTIMATE + selected.len() * HASH_COST_ESTIMATE {
            return Ok((SidecarValue::from_json(turn)?, None));
        }

        let mut digests = Vec::new();
        let mut compacted = vec![0; table.digests.len()];
        for (index, digest) in table.digests.iter().enumerate() {
            if selected.contains(&index) {
                compacted[index] = digests.len();
                digests.push(*digest);
            }
        }
        let mut native = SidecarValue::from_json(turn)?;
        for Candidate {
            path, kind, segments, ..
        } in candidates
        {
            let parts = segments
                .into_iter()
                .map(|Segment { hash, range }| (compacted[hash], range));
            native.set(path, SidecarValue::reference(kind, parts));
        }
        Ok((native, Some(digests)))
    }

    /// Where the field's pieces are in the source's turn, if they all are.
    fn segments(&self, field: &ReadField, emitted: &EmittedPlacements, table: &mut HashTable) -> Option<Vec<Segment>> {
        let mut resolved = Vec::with_capacity(field.fragments.len());
        for &FragmentId(id) in &field.fragments {
            let fragment = &self.fragments[id];
            let (emitted_field, start) = fragment.placement?;
            let view = emitted.get(&emitted_field)?;
            let start = view.start + start;
            let end = start + fragment.length;
            if view.enclosing.text.get(start.bytes..end.bytes) != Some(&*fragment.text) {
                return None;
            }
            resolved.push((&view.enclosing, start.units, end.units));
        }
        let mut runs = Vec::<(usize, usize, usize, usize)>::new();
        // Thousands of pieces may be in one text, which is worth hashing once.
        let mut last: Option<(&Rc<EnclosingText>, usize)> = None;
        for (enclosing, start, end) in resolved {
            let hash = match last {
                Some((known, hash)) if Rc::ptr_eq(known, enclosing) => hash,
                _ => table.index(enclosing),
            };
            last = Some((enclosing, hash));
            match runs.last_mut() {
                Some((last, _, last_end, _)) if *last == hash && *last_end == start => *last_end = end,
                _ => runs.push((hash, start, end, enclosing.length)),
            }
        }
        let segment = |(hash, start, end, length)| Segment {
            hash,
            range: (start != 0 || end != length).then_some((start, end)),
        };
        Some(runs.into_iter().map(segment).collect())
    }
}

/// The hashes of the source's texts, each once.
#[derive(Default)]
struct HashTable {
    digests: Vec<Digest>,
    by_text: HashMap<Rc<EnclosingText>, usize>,
}

impl PartialEq for EnclosingText {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for EnclosingText {}

impl std::hash::Hash for EnclosingText {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.text.hash(state);
    }
}

impl HashTable {
    fn index(&mut self, text: &Rc<EnclosingText>) -> usize {
        if let Some(index) = self.by_text.get(text) {
            return *index;
        }
        let digest = hash(&text.text);
        let index = self
            .digests
            .iter()
            .position(|known| *known == digest)
            .unwrap_or_else(|| {
                self.digests.push(digest);
                self.digests.len() - 1
            });
        self.by_text.insert(text.clone(), index);
        index
    }
}

fn same_text(left: &Json, right: &Json) -> bool {
    left.stringify()
        .is_ok_and(|left| right.stringify().is_ok_and(|right| left == right))
}

/// `estimateJSONLiteralCost`.
fn literal_cost(value: &Json) -> usize {
    match value {
        Json::Number(JsonNumber::Raw(token)) => token.len(),
        Json::Null | Json::Bool(_) | Json::Number(JsonNumber::Float(_)) => 1,
        Json::Text(_) => value.as_str().map_or(0, string::length),
        Json::Array(items) => items.iter().map(literal_cost).sum(),
        Json::Object(entries) => entries
            .iter()
            .map(|(key, value)| string::length(key) + literal_cost(value))
            .sum(),
    }
}

pub(super) type EmittedPlacements = HashMap<EmittedFieldId, TextPlacement>;

/// `collectEmittedFieldPlacements`: the texts of the source's turn in which the
/// emitted fields are, where the turn holds what was emitted.
pub(super) fn emitted_placements(
    turn: &Json,
    fields: &Fields<EmittedField>,
    placements: &TextPlacements,
) -> Result<EmittedPlacements, SpilledTextError> {
    let mut views = EmittedPlacements::new();
    for (path, field) in fields {
        let value = value_at(turn, path);
        let spelled = match field.kind {
            FieldKind::Text => value.and_then(Json::as_str) == Some(&field.text),
            FieldKind::Json => match value.filter(|value| value.as_object().is_some()) {
                Some(value) => value.stringify()? == field.text,
                None => false,
            },
        };
        if !spelled {
            continue;
        }
        let placement = placements.get(path).filter(|_| field.kind == FieldKind::Text).cloned();
        let placement = placement.unwrap_or_else(|| TextPlacement {
            enclosing: Rc::new(EnclosingText {
                text: field.text.clone(),
                length: field.length.units,
            }),
            start: Offset::default(),
        });
        views.insert(field.id, placement);
    }
    Ok(views)
}
