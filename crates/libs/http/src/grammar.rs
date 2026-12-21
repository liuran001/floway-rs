//! `grammar.ts`: the token, field-value and string helpers the request
//! serializer and the response parser share.

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// `TCHAR.test(value)`: a non-empty RFC 9110 token.
pub(crate) fn is_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(is_tchar)
}

/// `JSON.stringify` of a string.
pub(crate) fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The first UTF-16 unit `validateFieldValueBytes` refuses: a control
/// character other than HTAB, or DEL.
pub(crate) fn forbidden_value_unit(value: &str) -> Option<u32> {
    value
        .chars()
        .map(|c| c as u32)
        .find(|&c| (c < 0x20 && c != 0x09) || c == 0x7f)
}

/// `trimFieldValueOws`: strip leading and trailing SP / HTAB.
pub(crate) fn trim_ows(value: &str) -> &str {
    value.trim_matches([' ', '\t'])
}

/// ECMAScript `WhiteSpace` and `LineTerminator`, the set
/// `String.prototype.trim` strips (ECMA-262 §12.2, §12.3).
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{b}'
            | '\u{c}'
            | '\r'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// `String.prototype.trim`.
pub(crate) fn js_trim(value: &str) -> &str {
    value.trim_matches(is_js_whitespace)
}

/// `new TextDecoder().decode(bytes)`: lossy UTF-8 with a leading BOM
/// dropped (WHATWG Encoding §10.2.1, ignoreBOM false).
pub(crate) fn text_decode(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

/// The first CRLF at or after `from`.
pub(crate) fn find_crlf_from(buf: &[u8], from: usize) -> Option<usize> {
    let start = from.min(buf.len());
    buf[start..].windows(2).position(|w| w == b"\r\n").map(|i| i + start)
}

/// `findDoubleCrlfFrom`: the first CRLFCRLF at or after `from`.
pub(crate) fn find_double_crlf_from(buf: &[u8], from: usize) -> Option<usize> {
    let start = from.min(buf.len());
    buf[start..].windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + start)
}
