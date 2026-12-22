//! Port of `round-trip/text-groups.ts`: texts of a turn that a client may join
//! or split differently are hashed as one.

use std::collections::HashMap;
use std::rc::Rc;

use floway_json::string;
use indexmap::IndexMap;

use super::Path;

/// A text and where a field's part of it starts.
#[derive(Debug, Clone)]
pub(crate) struct TextPlacement {
    pub enclosing: Rc<EnclosingText>,
    pub start: Offset,
}

#[derive(Debug)]
pub(crate) struct EnclosingText {
    pub text: String,
    /// In UTF-16 code units.
    pub length: usize,
}

/// A position in a text, in UTF-16 code units, which sidecars count in, and in
/// bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Offset {
    pub units: usize,
    pub bytes: usize,
}

impl std::ops::Add for Offset {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            units: self.units + other.units,
            bytes: self.bytes + other.bytes,
        }
    }
}

impl Offset {
    pub(crate) fn of(text: &str) -> Self {
        Self {
            units: string::length(text),
            bytes: text.len(),
        }
    }
}

pub(crate) type TextPlacements = HashMap<Path, TextPlacement>;

/// Joins the texts of each channel in order, and tells where each went.
pub(crate) fn group_texts<'t, Channel: std::hash::Hash + Eq>(
    texts: impl IntoIterator<Item = (Channel, Path, &'t str)>,
) -> TextPlacements {
    let mut channels = IndexMap::<Channel, (String, Offset, Vec<(Path, Offset)>)>::new();
    for (channel, path, text) in texts {
        let (joined, end, fields) = channels.entry(channel).or_default();
        fields.push((path, *end));
        joined.push_str(text);
        *end = *end + Offset::of(text);
    }
    let mut placements = TextPlacements::new();
    for (text, end, fields) in channels.into_values() {
        let enclosing = Rc::new(EnclosingText {
            text,
            length: end.units,
        });
        placements.extend(fields.into_iter().map(|(path, start)| {
            let enclosing = enclosing.clone();
            (path, TextPlacement { enclosing, start })
        }));
    }
    placements
}
