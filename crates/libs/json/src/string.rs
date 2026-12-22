//! ECMAScript string semantics the ported code relies on.

use std::borrow::Cow;
use std::cmp::Ordering;

/// `String.prototype.trim`: strips ECMAScript WhiteSpace and LineTerminator
/// code points from both ends.
/// <https://tc39.es/ecma262/#sec-string.prototype.trim>
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{9}' | '\u{a}' | '\u{b}' | '\u{c}' | '\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

/// JavaScript strings may hold half a surrogate pair, and clients and relays
/// that cut texts by length do send them, escaped, sometimes with the other
/// half opening the next delta. A Rust string cannot hold one, so parsed JSON
/// has the private use character `U+100000 + unit` in its place, which is
/// written back as the escape.
const LONE_SURROGATE_BASE: u32 = 0x10_0000;

pub fn lone_surrogate(unit: u16) -> char {
    debug_assert!(matches!(unit, 0xd800..=0xdfff));
    char::from_u32(LONE_SURROGATE_BASE + u32::from(unit)).expect("the range is private use")
}

/// The surrogate that `c` stands for.
pub(crate) fn as_lone_surrogate(c: char) -> Option<u16> {
    u32::from(c)
        .checked_sub(LONE_SURROGATE_BASE)
        .and_then(|unit| u16::try_from(unit).ok())
        .filter(|unit| matches!(unit, 0xd800..=0xdfff))
}

/// The UTF-16 code units of the string as JavaScript holds it.
pub fn code_units(s: &str) -> impl Iterator<Item = u16> {
    s.chars().flat_map(|c| {
        let mut units = [0; 2];
        let length = match as_lone_surrogate(c) {
            Some(unit) => {
                units[0] = unit;
                1
            }
            None => c.encode_utf16(&mut units).len(),
        };
        units.into_iter().take(length)
    })
}

/// The string of UTF-16 code units, the reverse of [`code_units`].
pub fn from_code_units(units: &[u16]) -> String {
    char::decode_utf16(units.iter().copied())
        .map(|unit| unit.unwrap_or_else(|unpaired| lone_surrogate(unpaired.unpaired_surrogate())))
        .collect()
}

/// `text.slice(0, length)` when `text` is longer, ending on half a character
/// if that is where the cut falls.
pub fn truncated(text: &str, length: usize) -> Option<String> {
    let mut end = 0;
    for (at, c) in text.char_indices() {
        let (start, width) = (
            end,
            if as_lone_surrogate(c).is_some() {
                1
            } else {
                c.len_utf16()
            },
        );
        end += width;
        if end > length {
            let mut out = text[..at].to_owned();
            if start < length {
                out.push(lone_surrogate(c.encode_utf16(&mut [0; 2])[0]));
            }
            return Some(out);
        }
    }
    None
}

/// The string in WTF-8, which spells an unpaired surrogate as three bytes.
/// Halves that joining two texts brought together make their character.
pub fn wtf8(s: &str) -> Cow<'_, [u8]> {
    // Only the last plane's characters start with this byte.
    if memchr::memchr(0xf4, s.as_bytes()).is_none() || !s.chars().any(|c| as_lone_surrogate(c).is_some()) {
        return Cow::Borrowed(s.as_bytes());
    }
    let mut out = Vec::with_capacity(s.len());
    for unit in char::decode_utf16(code_units(s)) {
        match unit {
            Ok(c) => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            Err(unpaired) => {
                let unit = unpaired.unpaired_surrogate();
                let [high, low] = [(unit >> 6) as u8, unit as u8];
                out.extend([0xed, 0x80 | high & 0x3f, 0x80 | low & 0x3f]);
            }
        }
    }
    Cow::Owned(out)
}

/// `String.prototype.toWellFormed`: halves without their other half become
/// U+FFFD, as `TextEncoder` writes them.
pub fn to_well_formed(s: &str) -> Cow<'_, str> {
    if matches!(wtf8(s), Cow::Borrowed(_)) {
        return Cow::Borrowed(s);
    }
    char::decode_utf16(code_units(s))
        .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect::<String>()
        .into()
}

/// JSON text with the escapes of unpaired surrogates replaced by that of
/// U+FFFD, or `None` if it has none.
pub(crate) fn without_lone_escapes(json: &str) -> Option<String> {
    let unit = |at: usize| -> Option<u16> {
        let digits = json.get(at..at + 6)?.strip_prefix("\\u")?;
        u16::from_str_radix(digits, 16).ok()
    };
    let mut out = String::new();
    let mut copied = 0;
    let mut at = 0;
    while let Some(offset) = memchr::memchr(b'\\', &json.as_bytes()[at..]) {
        at += offset;
        at += match unit(at) {
            None => 2,
            Some(0xd800..=0xdbff) if matches!(unit(at + 6), Some(0xdc00..=0xdfff)) => 12,
            Some(0xd800..=0xdfff) => {
                out.push_str(&json[copied..at]);
                out.push_str("\\ufffd");
                copied = at + 6;
                6
            }
            Some(_) => 6,
        };
        if at >= json.len() {
            break;
        }
    }
    (copied > 0).then(|| out + &json[copied..])
}

/// JavaScript's `<` on strings, and the order of `Array.prototype.sort`
/// without a comparator: UTF-16 code units, which differs from Rust's order
/// for characters outside the BMP.
pub fn compare_code_units(left: &str, right: &str) -> Ordering {
    code_units(left).cmp(code_units(right))
}

/// `string.length`.
pub fn length(s: &str) -> usize {
    code_units(s).count()
}

/// `encodeURIComponent`.
pub fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_of_characters_in_escapes_are_replaced() {
        let read = crate::from_js_text::<serde_json::Value>;
        let text = r#"["a\\ud83d","\ud83d\ude00","\ud83d…","\ude00\ud83d\ud83d\ude00\n","\u00e9"]"#;
        assert_eq!(
            read(text).unwrap(),
            serde_json::json!(["a\\ud83d", "😀", "\u{fffd}…", "\u{fffd}\u{fffd}😀\n", "é"])
        );
        assert_eq!(without_lone_escapes(r#""\ud83d\ude00""#), None);
        for broken in ["\"\\", "\"\\ud83d", "\"\\ud8", "\"\\é\"", "\"\\ud83d\\é\""] {
            assert!(read(broken).is_err());
        }
    }

    #[test]
    fn trims_what_javascript_trims() {
        assert_eq!(trim("\u{feff}\u{a0} a b\u{2028}\n"), "a b");
        // U+0085 is whitespace to Rust, not to ECMAScript.
        assert_eq!(trim("\u{85}a"), "\u{85}a");
    }

    #[test]
    fn compares_and_measures_in_utf16() {
        assert_eq!(compare_code_units("\u{1f600}", "\u{ffff}"), Ordering::Less);
        assert_eq!(length("a\u{1f600}"), 3);
        let half = String::from(lone_surrogate(0xd83d));
        assert_eq!(length(&half), 1);
        assert_eq!(compare_code_units(&half, "\u{1f600}"), Ordering::Less);
        assert_eq!(compare_code_units(&half, "\u{e000}"), Ordering::Less);
    }

    #[test]
    fn writes_wtf8() {
        assert!(
            matches!(wtf8("a\u{1f600}\u{10ffff}"), Cow::Borrowed(bytes) if bytes == "a\u{1f600}\u{10ffff}".as_bytes())
        );
        let (high, low) = (lone_surrogate(0xd83d), lone_surrogate(0xde00));
        assert_eq!(*wtf8(&format!("a{high}b{low}")), *b"a\xed\xa0\xbdb\xed\xb8\x80");
        // Two halves that meet are the character they make up.
        assert_eq!(*wtf8(&format!("{high}{low}{high}")), *b"\xf0\x9f\x98\x80\xed\xa0\xbd");
        assert_eq!(to_well_formed(&format!("{high}{low}{high}")), "\u{1f600}\u{fffd}");
        assert_eq!(to_well_formed("a\u{10ffff}"), "a\u{10ffff}");
    }
}
