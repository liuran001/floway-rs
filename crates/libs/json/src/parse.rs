//! `parseJSONWithRawNumbers`: a JSON text to a [`Json`] value.

use std::sync::Arc;

use crate::string::lone_surrogate;
use crate::value::{Json, JsonNumber, JsonObject};

/// Containers may nest this deep. V8 has no fixed limit; no API nests its
/// payloads anywhere near this, and dropping, cloning and writing recurse.
const MAX_DEPTH: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message} in JSON at position {position}")]
pub struct ParseError {
    message: &'static str,
    /// Byte offset into the text.
    pub position: usize,
}

/// Parses one JSON value, keeping every number's meaning exact. A repeated
/// key keeps its first position and its last value, as in JavaScript.
pub fn parse(text: &str) -> Result<Json, ParseError> {
    let mut parser = Parser {
        text,
        bytes: text.as_bytes(),
        at: 0,
        unescaped: String::new(),
    };
    let value = parser.value(0)?;
    parser.whitespace();
    if parser.at < parser.bytes.len() {
        return Err(parser.error("Unexpected non-whitespace character after JSON"));
    }
    Ok(value)
}

struct Parser<'t> {
    text: &'t str,
    bytes: &'t [u8],
    at: usize,
    /// What the escaped string being read says so far; kept for its buffer.
    unescaped: String,
}

impl Parser<'_> {
    fn error(&self, message: &'static str) -> ParseError {
        ParseError {
            message,
            position: self.at,
        }
    }

    /// What is wrong when the next byte is not one the grammar allows.
    fn unexpected(&self) -> ParseError {
        self.error(if self.at < self.bytes.len() {
            "Unexpected token"
        } else {
            "Unexpected end of input"
        })
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn whitespace(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.peek() {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        self.at += usize::from(found);
        found
    }

    fn value(&mut self, depth: usize) -> Result<Json, ParseError> {
        self.whitespace();
        match self.peek() {
            Some(b'"') => self.string(|text| Json::from(text)),
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'n') => self.literal("null", Json::Null),
            _ => Err(self.unexpected()),
        }
    }

    fn literal(&mut self, word: &str, value: Json) -> Result<Json, ParseError> {
        if !self.bytes[self.at..].starts_with(word.as_bytes()) {
            return Err(self.unexpected());
        }
        self.at += word.len();
        Ok(value)
    }

    /// Steps into the container at the cursor.
    fn enter(&mut self, depth: usize) -> Result<usize, ParseError> {
        if depth == MAX_DEPTH {
            return Err(self.error("Too deeply nested value"));
        }
        self.at += 1;
        self.whitespace();
        Ok(depth + 1)
    }

    fn array(&mut self, depth: usize) -> Result<Json, ParseError> {
        let depth = self.enter(depth)?;
        let mut items = Vec::new();
        if !self.eat(b']') {
            loop {
                items.push(self.value(depth)?);
                self.whitespace();
                if self.eat(b']') {
                    break;
                }
                if !self.eat(b',') {
                    return Err(self.unexpected());
                }
            }
        }
        Ok(Json::Array(Arc::new(items)))
    }

    fn object(&mut self, depth: usize) -> Result<Json, ParseError> {
        let depth = self.enter(depth)?;
        let mut entries = JsonObject::new();
        if !self.eat(b'}') {
            loop {
                self.whitespace();
                if self.peek() != Some(b'"') {
                    return Err(self.unexpected());
                }
                let key = self.string(str::to_owned)?;
                self.whitespace();
                if !self.eat(b':') {
                    return Err(self.unexpected());
                }
                let value = self.value(depth)?;
                entries.insert(key, value);
                self.whitespace();
                if self.eat(b'}') {
                    break;
                }
                if !self.eat(b',') {
                    return Err(self.unexpected());
                }
            }
        }
        Ok(Json::Object(Arc::new(entries)))
    }

    fn digits(&mut self) -> Result<(), ParseError> {
        let start = self.at;
        while let Some(b'0'..=b'9') = self.peek() {
            self.at += 1;
        }
        if self.at == start {
            return Err(self.unexpected());
        }
        Ok(())
    }

    fn number(&mut self) -> Result<Json, ParseError> {
        let start = self.at;
        self.eat(b'-');
        if !self.eat(b'0') {
            self.digits()?;
        }
        if self.eat(b'.') {
            self.digits()?;
        }
        if self.eat(b'e') || self.eat(b'E') {
            let _signed = self.eat(b'+') || self.eat(b'-');
            self.digits()?;
        }
        Ok(Json::Number(JsonNumber::from_token(&self.text[start..self.at])))
    }

    /// What `make` makes of the string whose opening quote is at the cursor.
    fn string<T>(&mut self, make: impl FnOnce(&str) -> T) -> Result<T, ParseError> {
        self.at += 1;
        self.unescaped.clear();
        loop {
            let run = plain_run(&self.bytes[self.at..]);
            let plain = &self.text[self.at..self.at + run];
            self.at += run;
            match self.peek() {
                Some(b'"') => {
                    self.at += 1;
                    if self.unescaped.is_empty() {
                        return Ok(make(plain));
                    }
                    self.unescaped.push_str(plain);
                    return Ok(make(&self.unescaped));
                }
                Some(b'\\') => {
                    self.unescaped.push_str(plain);
                    self.at += 1;
                    let escaped = self.escape()?;
                    self.unescaped.push(escaped);
                }
                Some(LAST_PLANE) => {
                    self.unescaped.push_str(plain);
                    let character = self.text[self.at..].chars().next().expect("a byte is left");
                    self.at += character.len_utf8();
                    self.unescaped.push(character);
                }
                Some(_) => return Err(self.error("Bad control character in string literal")),
                None => return Err(self.error("Unterminated string")),
            }
        }
    }

    /// The character an escape stands for, from after its backslash.
    fn escape(&mut self) -> Result<char, ParseError> {
        let simple = match self.peek() {
            Some(b'"') => '"',
            Some(b'\\') => '\\',
            Some(b'/') => '/',
            Some(b'b') => '\u{8}',
            Some(b'f') => '\u{c}',
            Some(b'n') => '\n',
            Some(b'r') => '\r',
            Some(b't') => '\t',
            Some(b'u') => {
                self.at += 1;
                return self.unicode_escape();
            }
            _ => return Err(self.error("Bad escaped character")),
        };
        self.at += 1;
        Ok(simple)
    }

    fn unicode_escape(&mut self) -> Result<char, ParseError> {
        let first = self.hex4()?;
        if let 0xd800..=0xdbff = first
            && self.bytes[self.at..].starts_with(b"\\u")
        {
            let after_first = self.at;
            self.at += 2;
            let second = self.hex4()?;
            if let Some(Ok(pair)) = char::decode_utf16([first, second]).next() {
                return Ok(pair);
            }
            self.at = after_first;
        }
        Ok(char::from_u32(first.into()).unwrap_or_else(|| lone_surrogate(first)))
    }

    fn hex4(&mut self) -> Result<u16, ParseError> {
        let mut code = 0;
        for _ in 0..4 {
            let digit = self
                .peek()
                .and_then(|byte| char::from(byte).to_digit(16))
                .and_then(|digit| u16::try_from(digit).ok());
            let Some(digit) = digit else {
                return Err(self.error("Bad Unicode escape"));
            };
            code = code * 16 + digit;
            self.at += 1;
        }
        Ok(code)
    }
}

/// The byte that starts U+100000 and up.
const LAST_PLANE: u8 = 0xf4;

/// The length of the prefix a string holds verbatim: up to a quote, a
/// backslash or a control character. Also stops before characters of the last
/// plane, where lone surrogates are.
pub(crate) fn plain_run(bytes: &[u8]) -> usize {
    let special = |b: u8| (b < 0x20) | (b == b'"') | (b == b'\\') | (b == LAST_PLANE);
    // Whole chunks first: the inner loop has no early exit, so it vectorizes.
    let (chunks, _) = bytes.as_chunks::<32>();
    let clean = chunks
        .iter()
        .take_while(|chunk| !chunk.iter().fold(false, |found, b| found | special(*b)))
        .count()
        * 32;
    clean
        + bytes[clean..]
            .iter()
            .position(|b| special(*b))
            .unwrap_or(bytes.len() - clean)
}
