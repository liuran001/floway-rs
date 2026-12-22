//! ECMAScript string semantics the ported code relies on.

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

/// JavaScript's `<` on strings, and the order of `Array.prototype.sort`
/// without a comparator: UTF-16 code units, which differs from Rust's order
/// for characters outside the BMP.
pub fn compare_code_units(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

/// `string.length`.
pub fn length(s: &str) -> usize {
    s.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::*;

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
    }
}
