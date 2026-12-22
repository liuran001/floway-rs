//! ECMAScript string helpers the contracts rely on.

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
