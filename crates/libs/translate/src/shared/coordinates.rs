//! Port of `shared/text-coordinate-index.ts`: positions in a text that grows,
//! between UTF-16 code units, in which this crate counts, and the code points
//! or UTF-8 bytes of a protocol.

use floway_json::string::code_units;
use floway_json::{Json, string};

use crate::error::TranslateError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mapping {
    CodePointsToUtf16,
    Utf16ToCodePoints,
    Utf16ToUtf8,
    Utf8ToUtf16,
}

/// Inside a character.
const INVALID: u32 = u32::MAX;

fn stated_range(start: Option<&Json>, end: Option<&Json>) -> Option<(u64, u64)> {
    let (start, end) = (start?.as_index()?, end?.as_index()?);
    (start <= end).then_some((start, end))
}

/// Made when the first citation needs positions, and given every later piece of
/// the text.
#[derive(Debug)]
pub(crate) struct TextCoordinates {
    mapping: Mapping,
    /// The position in the other unit at each position.
    boundaries: Vec<u32>,
    utf16_length: u32,
    /// The length in the other unit.
    other_length: u32,
    unpaired_surrogates: usize,
    ends_in_high_surrogate: bool,
}

impl TextCoordinates {
    pub(crate) fn new(mapping: Mapping, text: &str) -> Self {
        let mut index = Self {
            mapping,
            boundaries: vec![0],
            utf16_length: 0,
            other_length: 0,
            unpaired_surrogates: 0,
            ends_in_high_surrogate: false,
        };
        index.append(text);
        index
    }

    /// The length in the protocol's unit, for an index that maps from it.
    pub(crate) fn length(&self) -> usize {
        self.boundaries.len() - 1
    }

    pub(crate) fn append(&mut self, piece: &str) {
        let mut units = code_units(piece).peekable();
        if self.ends_in_high_surrogate && units.next_if(|unit| (0xdc00..0xe000).contains(unit)).is_some() {
            self.complete_pair();
        }
        let mut last = None;
        for scalar in char::decode_utf16(units) {
            last = Some(match &scalar {
                Ok(_) => 0,
                Err(error) => error.unpaired_surrogate(),
            });
            self.push(scalar.ok());
        }
        if !piece.is_empty() {
            self.ends_in_high_surrogate = last.is_some_and(|unit| (0xd800..0xdc00).contains(&unit));
        }
    }

    /// The text's last unit turned out to be half of a character.
    fn complete_pair(&mut self) {
        self.utf16_length += 1;
        self.unpaired_surrogates = self.unpaired_surrogates.saturating_sub(1);
        match self.mapping {
            Mapping::CodePointsToUtf16 => {
                self.boundaries.pop();
                self.boundaries.push(self.utf16_length);
            }
            Mapping::Utf8ToUtf16 => {
                self.boundaries.pop();
                self.boundaries.extend([INVALID, self.utf16_length]);
            }
            Mapping::Utf16ToCodePoints | Mapping::Utf16ToUtf8 => {
                if let Some(last) = self.boundaries.last_mut() {
                    *last = INVALID;
                }
                // Three bytes for the half, four for the character.
                self.other_length += u32::from(self.mapping == Mapping::Utf16ToUtf8);
                self.boundaries.push(self.other_length);
            }
        }
    }

    /// Adds a character, or `None` for a surrogate without its other half.
    fn push(&mut self, scalar: Option<char>) {
        let units = scalar.map_or(1, char::len_utf16) as u32;
        let bytes = scalar.map_or(3, char::len_utf8);
        self.unpaired_surrogates += usize::from(scalar.is_none());
        self.utf16_length += units;
        match self.mapping {
            Mapping::CodePointsToUtf16 => self.boundaries.push(self.utf16_length),
            Mapping::Utf8ToUtf16 => {
                self.boundaries.extend(std::iter::repeat_n(INVALID, bytes - 1));
                self.boundaries.push(self.utf16_length);
            }
            Mapping::Utf16ToCodePoints | Mapping::Utf16ToUtf8 => {
                if units == 2 {
                    self.boundaries.push(INVALID);
                }
                self.other_length += if self.mapping == Mapping::Utf16ToUtf8 {
                    bytes as u32
                } else {
                    1
                };
                self.boundaries.push(self.other_length);
            }
        }
    }

    /// The range in UTF-16 of one an upstream states.
    pub(crate) fn utf16_range(
        &self,
        start: Option<&Json>,
        end: Option<&Json>,
    ) -> Result<(usize, usize), TranslateError> {
        let is_utf8 = self.mapping == Mapping::Utf8ToUtf16;
        let unit = if is_utf8 { "UTF-8 byte" } else { "code-point" };
        if is_utf8 && self.unpaired_surrogates != 0 {
            return Err(TranslateError::stream(
                "UTF-8 byte coordinates require well-formed Unicode",
            ));
        }
        let Some((start, end)) = stated_range(start, end) else {
            return Err(TranslateError::stream(format!("Invalid {unit} range")));
        };
        if end >= self.boundaries.len() as u64 {
            let unit = if is_utf8 { "UTF-8 byte" } else { "Code-point" };
            return Err(TranslateError::stream(format!("{unit} range exceeds text")));
        }
        match (self.boundaries[start as usize], self.boundaries[end as usize]) {
            (INVALID, _) | (_, INVALID) => Err(TranslateError::stream("UTF-8 byte range splits a character")),
            (start, end) => Ok((start as usize, end as usize)),
        }
    }

    /// The range in UTF-16 of one an upstream states in code points, cut to the
    /// text there is, and whether it was longer.
    pub(crate) fn clamped_utf16_range(
        &self,
        start: Option<&Json>,
        end: Option<&Json>,
    ) -> Result<((usize, usize), bool), TranslateError> {
        let Some((start, end)) = stated_range(start, end) else {
            return Err(TranslateError::stream("Invalid code-point range"));
        };
        let at = |index: u64| self.boundaries[self.length().min(index as usize)] as usize;
        Ok(((at(start), at(end)), end > self.length() as u64))
    }

    /// The range in the protocol's unit of one in UTF-16.
    pub(crate) fn wire_range(&self, (start, end): (usize, usize)) -> Result<(usize, usize), TranslateError> {
        if self.mapping == Mapping::Utf16ToUtf8 && self.unpaired_surrogates != 0 {
            return Err(TranslateError::stream(
                "UTF-8 byte coordinates require well-formed Unicode",
            ));
        }
        let at = |index: usize| self.boundaries.get(index).copied().filter(|at| *at != INVALID);
        match (at(start), at(end)) {
            (Some(from), Some(to)) if start <= end => Ok((from as usize, to as usize)),
            _ => Err(TranslateError::stream(
                "output IR range is outside text or splits a surrogate pair",
            )),
        }
    }

    /// Fails unless the index has been given all of a text of this many UTF-16
    /// units.
    pub(crate) fn assert_covers(&self, text: &str) -> Result<(), TranslateError> {
        let length = string::length(text);
        if length == self.utf16_length as usize {
            Ok(())
        } else {
            Err(TranslateError::stream(format!(
                "Text coordinate index covers {} UTF-16 units, not {length}",
                self.utf16_length
            )))
        }
    }
}
