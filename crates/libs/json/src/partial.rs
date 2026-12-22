//! Port of `parsePartialJSONWithRawNumbers`: the value a JSON text cut off at
//! any point holds so far.

// Derived, by way of Floway, from the partial JSON parser of Anthropic's
// TypeScript SDK (MIT):
// https://github.com/anthropics/anthropic-sdk-typescript/blob/2979ed5cef4b2f059b95af23e08728c01e588f86/src/_vendor/partial-json-parser/parser.ts
// Copyright 2023 Anthropic, PBC.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
// associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute,
// sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
// NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT
// OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

use crate::{Json, ParseError, parse};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Token<'t> {
    /// One of `{}[]`.
    Bracket(u8),
    Colon,
    Comma,
    /// The text between the quotes, escapes and all.
    String(&'t str),
    Number {
        text: &'t str,
        /// The text ends with it, so more digits may follow.
        cut_off: bool,
    },
    /// `true`, `false` or `null`.
    Name(&'t str),
}

/// Parses what there is of a JSON text. What the end leaves open is closed,
/// and what it leaves incomplete is dropped.
pub fn parse_partial(text: &str) -> Result<Json, ParseError> {
    // A complete object or list is the usual case.
    if text.starts_with(['{', '['])
        && let Ok(value) = parse(text)
    {
        return Ok(value);
    }
    let mut tokens = tokenize(text);
    drop_incomplete_end(&mut tokens);
    parse(&closed_text(&tokens, text.len()))
}

fn tokenize(text: &str) -> Vec<Token<'_>> {
    let bytes = text.as_bytes();
    let mut tokens = Vec::new();
    let mut at = 0;
    let run = |from: usize, belongs: &dyn Fn(usize) -> bool| {
        (from..bytes.len()).find(|at| !belongs(*at)).unwrap_or(bytes.len())
    };
    while let Some(&byte) = bytes.get(at) {
        match byte {
            b'{' | b'}' | b'[' | b']' => tokens.push(Token::Bracket(byte)),
            b':' => tokens.push(Token::Colon),
            b',' => tokens.push(Token::Comma),
            b'"' => {
                let start = at + 1;
                let mut end = start;
                // An escape covers the byte after its backslash.
                while end < bytes.len() && bytes[end] != b'"' {
                    end += if bytes[end] == b'\\' { 2 } else { 1 };
                }
                if end >= bytes.len() {
                    return tokens;
                }
                tokens.push(Token::String(&text[start..end]));
                at = end;
            }
            b'0'..=b'9' | b'-' | b'.' => {
                let digits = at + usize::from(byte == b'-');
                let end = run(digits, &|at| match bytes[at] {
                    b'0'..=b'9' | b'.' | b'e' | b'E' => true,
                    b'-' | b'+' => at > digits && matches!(bytes[at - 1], b'e' | b'E'),
                    _ => false,
                });
                tokens.push(Token::Number {
                    text: &text[at..end],
                    cut_off: end == bytes.len(),
                });
                at = end;
                continue;
            }
            b'a'..=b'z' | b'A'..=b'Z' => {
                let end = run(at, &|at| bytes[at].is_ascii_alphabetic());
                let name = &text[at..end];
                at = end;
                if matches!(name, "true" | "false" | "null") {
                    tokens.push(Token::Name(name));
                    continue;
                }
                // The character after an unknown word goes with it.
                at += text[at..].chars().next().map_or(0, char::len_utf8);
                continue;
            }
            // Whitespace, stray backslashes and anything else mean nothing.
            _ => {}
        }
        at += 1;
    }
    tokens
}

fn drop_incomplete_end(tokens: &mut Vec<Token<'_>>) {
    let mut open = Vec::new();
    for token in tokens.iter() {
        match token {
            Token::Bracket(bracket @ (b'{' | b'[')) => open.push(*bracket),
            Token::Bracket(_) => {
                open.pop();
            }
            _ => {}
        }
    }
    let in_object = open.last() == Some(&b'{');
    loop {
        match tokens[..] {
            // A key whose value has not begun, and a key by itself.
            [.., Token::Colon] => {}
            [.., Token::Comma | Token::Bracket(b'{'), Token::String(_)] if in_object => {}
            [.., Token::Number { text, cut_off }] if cut_off || !is_complete_number(text) => {}
            [.., Token::Comma] => {
                tokens.pop();
                return;
            }
            _ => return,
        }
        tokens.pop();
    }
}

/// Whether `text` is a number of the JSON grammar.
fn is_complete_number(text: &str) -> bool {
    matches!(parse(text), Ok(Json::Number(_)))
}

fn closed_text(tokens: &[Token<'_>], length: usize) -> String {
    let mut out = String::with_capacity(length + 16);
    let mut closers = Vec::new();
    for token in tokens {
        match *token {
            Token::Bracket(bracket) => {
                out.push(char::from(bracket));
                match bracket {
                    b'{' => closers.push('}'),
                    b'[' => closers.push(']'),
                    // One that closes nothing leaves a text that cannot parse.
                    _ => {
                        closers.pop();
                    }
                }
            }
            Token::Colon => out.push(':'),
            Token::Comma => out.push(','),
            Token::String(text) => {
                out.push('"');
                out.push_str(text);
                out.push('"');
            }
            Token::Number { text, .. } | Token::Name(text) => out.push_str(text),
        }
    }
    out.extend(closers.iter().rev());
    out
}
