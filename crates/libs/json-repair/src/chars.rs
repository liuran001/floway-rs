//! Port of `jsonrepair/src/utils/stringUtils.ts`.

pub fn is_digit(char: char) -> bool {
    char.is_ascii_digit()
}

pub fn is_delimiter(char: char) -> bool {
    matches!(char, ':' | '(' | ')') || is_unquoted_delimiter(char)
}

/// What ends a string without quotes, which may hold a slash.
pub fn is_unquoted_delimiter(char: char) -> bool {
    matches!(char, ',' | '[' | ']' | '/' | '{' | '}' | '\n' | '+')
}

pub fn is_name_start(char: char) -> bool {
    char.is_ascii_alphabetic() || matches!(char, '_' | '$')
}

pub fn is_name(char: char) -> bool {
    is_name_start(char) || is_digit(char)
}

/// The characters of a URL, but for the brackets and the comma.
pub fn is_url(char: char) -> bool {
    char.is_ascii_alphanumeric() || "-._~:/?#@!$&'()*+;=".contains(char)
}

pub fn is_start_of_value(char: Option<char>) -> bool {
    char.is_some_and(|char| is_quote(char) || char.is_ascii_alphanumeric() || matches!(char, '[' | '{' | '_' | '-'))
}

/// How a string states the control character `char`, if it has a short way.
pub fn is_control(char: char) -> Option<&'static str> {
    Some(match char {
        '\u{8}' => "\\b",
        '\u{c}' => "\\f",
        '\n' => "\\n",
        '\r' => "\\r",
        '\t' => "\\t",
        _ => return None,
    })
}

pub fn is_whitespace(char: char) -> bool {
    matches!(char, ' ' | '\n' | '\t' | '\r')
}

/// <https://jkorpela.fi/chars/spaces.html>
pub fn is_special_whitespace(char: char) -> bool {
    matches!(
        char,
        '\u{a0}' | '\u{180e}' | '\u{2000}'..='\u{200b}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

pub fn is_quote(char: char) -> bool {
    is_double_quote_like(char) || is_single_quote_like(char)
}

pub fn is_double_quote_like(char: char) -> bool {
    matches!(char, '"' | '\u{201c}' | '\u{201d}')
}

pub fn is_single_quote_like(char: char) -> bool {
    matches!(char, '\'' | '\u{2018}' | '\u{2019}' | '`' | '\u{b4}')
}

/// Whether `text` ends within brackets that `closing` would close.
pub fn is_inside_bracket(text: &str, closing: char) -> bool {
    let opening = match closing {
        ')' => '(',
        ']' => '[',
        '}' => '{',
        _ => return false,
    };
    text.matches(opening).count() > text.matches(closing).count()
}

/// Takes the last `char` out of `text`, and with `rest` all that follows it.
pub fn strip_last(text: &mut String, char: char, rest: bool) {
    if let Some(index) = text.rfind(char) {
        if rest {
            text.truncate(index);
        } else {
            text.remove(index);
        }
    }
}

pub fn insert_before_last_whitespace(text: &mut String, char: char) {
    let index = text.trim_end_matches(is_whitespace).len();
    text.insert(index, char);
}

/// An entity of HTML, and how many characters state it.
#[derive(Debug, Clone, Copy)]
pub struct Entity {
    pub char: char,
    pub length: usize,
}

/// The longest one is `&#x10FFFF;`.
pub const MAX_ENTITY: usize = 12;

/// The entity that `text` begins with.
pub fn match_entity(text: &[char]) -> Option<Entity> {
    let end = text.iter().position(|char| *char == ';')?;
    let name: String = text.get(1..end)?.iter().collect();
    let char = match name.as_str() {
        "quot" => '"',
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "apos" => '\'',
        name => {
            let digits = name.strip_prefix('#')?;
            let (digits, radix) = match digits.strip_prefix(['x', 'X']) {
                Some(digits) => (digits, 16),
                None => (digits, 10),
            };
            // As `parseInt` does, after white space and up to what is no digit.
            let digits = digits.trim_start();
            let end = digits.find(|char: char| !char.is_digit(radix)).unwrap_or(digits.len());
            char::from_u32(u32::from_str_radix(&digits[..end], radix).ok()?)?
        }
    };
    Some(Entity { char, length: end + 1 })
}
