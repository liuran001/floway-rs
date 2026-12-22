//! Repairs JSON that a model wrote almost right. Port of the package
//! `jsonrepair` 3.15.0, which the TypeScript gateway uses for the arguments of
//! its own tools.
//!
//! <https://github.com/josdejong/jsonrepair/blob/v3.15.0/src/regular/jsonrepair.ts>
//!
//! Copyright (c) 2020-2026 by Jos de Jong, under the ISC License:
//!
//! Permission to use, copy, modify, and/or distribute this software for any
//! purpose with or without fee is hereby granted, provided that the above
//! copyright notice and this permission notice appear in all copies.
//!
//! THE SOFTWARE IS PROVIDED "AS IS" AND ISC DISCLAIMS ALL WARRANTIES WITH REGARD
//! TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF MERCHANTABILITY AND
//! FITNESS. IN NO EVENT SHALL ISC BE LIABLE FOR ANY SPECIAL, DIRECT, INDIRECT,
//! OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF
//! USE, DATA OR PROFITS, WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER
//! TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE
//! OF THIS SOFTWARE.

mod chars;

use chars::{
    Entity, insert_before_last_whitespace, is_control, is_delimiter, is_digit, is_double_quote_like, is_name,
    is_name_start, is_quote, is_single_quote_like, is_special_whitespace, is_start_of_value, is_unquoted_delimiter,
    is_url, is_whitespace, match_entity, strip_last,
};

/// How deep values, strings joined with `+` and further attempts at a string
/// may be nested. JavaScript fails too, though later, once its stack is used
/// up. Some texts would have a string be read anew forever.
const MAX_DEPTH: usize = 512;

/// The text cannot be repaired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Beyond;

type Repaired<T> = Result<T, Beyond>;

/// JSON that says what `text` seems to mean, or `None` if that cannot be told.
/// JSON that is right already may still be changed: a string with an opening
/// bracket before a closing one of the document looks as if its end were
/// wrong. So parse first, and repair what does not parse.
pub fn repair(text: &str) -> Option<String> {
    let mut repair = Repair {
        text: text.chars().collect(),
        i: 0,
        output: String::with_capacity(text.len() + 16),
        depth: 0,
    };
    repair.document().ok()?;
    Some(repair.output)
}

struct Repair {
    text: Vec<char>,
    /// The place in `text`. It may lie past its end.
    i: usize,
    output: String,
    depth: usize,
}

impl Repair {
    fn at(&self, index: usize) -> Option<char> {
        self.text.get(index).copied()
    }

    fn here(&self) -> Option<char> {
        self.at(self.i)
    }

    fn slice(&self, start: usize, end: usize) -> &[char] {
        let end = end.min(self.text.len());
        &self.text[start.min(end)..end]
    }

    fn is_over(&self) -> bool {
        self.i >= self.text.len()
    }

    fn starts_with(&self, token: &str) -> bool {
        let mut index = self.i;
        token.chars().all(|char| {
            index += 1;
            self.at(index - 1) == Some(char)
        })
    }

    fn is_whitespace_at(&self, index: usize) -> bool {
        self.at(index).is_some_and(is_whitespace)
    }

    fn document(&mut self) -> Repaired<()> {
        self.skip_code_fence(["```", "[```", "{```"]);
        if !self.value()? {
            return Err(Beyond);
        }
        self.skip_code_fence(["```", "```]", "```}"]);
        let has_comma = self.take(',');
        if has_comma {
            self.space(true);
        }
        let ends_line = self.output.trim_end_matches([' ', '\t', '\r']).ends_with([',', '\n']);
        if is_start_of_value(self.here()) && ends_line {
            if !has_comma {
                insert_before_last_whitespace(&mut self.output, ',');
            }
            self.lines()?;
        } else if has_comma {
            strip_last(&mut self.output, ',', false);
        }
        while matches!(self.here(), Some('}' | ']')) {
            self.i += 1;
            self.space(true);
        }
        self.is_over().then_some(()).ok_or(Beyond)
    }

    fn value(&mut self) -> Repaired<bool> {
        if self.depth == MAX_DEPTH {
            return Err(Beyond);
        }
        self.depth += 1;
        self.space(true);
        let found = self.object()?
            || self.array()?
            || self.string(false, None)?
            || self.number()
            || self.keyword()
            || self.unquoted(false)?
            || self.regex();
        self.space(true);
        self.depth -= 1;
        Ok(found)
    }

    /// Copies white space and leaves comments out.
    fn space(&mut self, with_newlines: bool) {
        self.whitespace(with_newlines);
        while self.comment() && self.whitespace(with_newlines) {}
    }

    fn whitespace(&mut self, with_newlines: bool) -> bool {
        let start = self.i;
        while let Some(char) = self.here() {
            if is_whitespace(char) && (with_newlines || char != '\n') {
                self.output.push(char);
            } else if is_special_whitespace(char) {
                self.output.push(' ');
            } else {
                break;
            }
            self.i += 1;
        }
        self.i > start
    }

    fn comment(&mut self) -> bool {
        if self.starts_with("/*") {
            while !self.is_over() && !self.starts_with("*/") {
                self.i += 1;
            }
            self.i += 2;
            return true;
        }
        if self.starts_with("//") {
            while !self.is_over() && self.here() != Some('\n') {
                self.i += 1;
            }
            return true;
        }
        false
    }

    /// Leaves out one of `fences`, with its language.
    fn skip_code_fence(&mut self, fences: [&str; 3]) {
        self.whitespace(true);
        let Some(fence) = fences.into_iter().find(|fence| self.starts_with(fence)) else {
            return;
        };
        self.i += fence.len();
        if self.here().is_some_and(is_name_start) {
            while self.here().is_some_and(is_name) {
                self.i += 1;
            }
        }
        self.space(true);
    }

    fn take(&mut self, char: char) -> bool {
        let found = self.skip(char);
        if found {
            self.output.push(char);
        }
        found
    }

    fn skip(&mut self, char: char) -> bool {
        let found = self.here() == Some(char);
        self.i += usize::from(found);
        found
    }

    /// Leaves out the dots of `[1, 2, ...]`.
    fn skip_ellipsis(&mut self) {
        self.space(true);
        if self.starts_with("...") {
            self.i += 3;
            self.space(true);
            self.skip(',');
        }
    }

    fn open(&mut self, bracket: char) -> bool {
        if !self.take(bracket) {
            return false;
        }
        self.space(true);
        if self.skip(',') {
            self.space(true);
        }
        true
    }

    fn close(&mut self, bracket: char) {
        if !self.take(bracket) {
            insert_before_last_whitespace(&mut self.output, bracket);
        }
    }

    fn object(&mut self) -> Repaired<bool> {
        if !self.open('{') {
            return Ok(false);
        }
        let mut is_first = true;
        while !self.is_over() && self.here() != Some('}') {
            if !is_first {
                if !self.take(',') {
                    insert_before_last_whitespace(&mut self.output, ',');
                }
                self.space(true);
            }
            self.skip_ellipsis();
            if !self.string(false, None)? && !self.unquoted(true)? {
                if !matches!(self.here(), Some('}' | '{' | ']' | '[') | None) {
                    return Err(Beyond);
                }
                if !is_first {
                    strip_last(&mut self.output, ',', false);
                }
                break;
            }
            self.space(true);
            let has_colon = self.take(':');
            let is_cut = self.is_over();
            if !has_colon {
                if !is_start_of_value(self.here()) && !is_cut {
                    return Err(Beyond);
                }
                insert_before_last_whitespace(&mut self.output, ':');
            }
            if !self.value()? {
                if !has_colon && !is_cut {
                    return Err(Beyond);
                }
                self.output.push_str("null");
            }
            is_first = false;
        }
        self.close('}');
        Ok(true)
    }

    fn array(&mut self) -> Repaired<bool> {
        if !self.open('[') {
            return Ok(false);
        }
        let mut is_first = true;
        while !self.is_over() && self.here() != Some(']') {
            if !is_first && !self.take(',') {
                insert_before_last_whitespace(&mut self.output, ',');
            }
            self.skip_ellipsis();
            if !self.value()? {
                if !is_first {
                    strip_last(&mut self.output, ',', false);
                }
                break;
            }
            is_first = false;
        }
        self.close(']');
        Ok(true)
    }

    /// The values after the first one, each on its own line. All of them become
    /// one list.
    fn lines(&mut self) -> Repaired<()> {
        let mut is_first = true;
        loop {
            if !is_first && !self.take(',') {
                insert_before_last_whitespace(&mut self.output, ',');
            }
            is_first = false;
            if !self.value()? {
                break;
            }
        }
        strip_last(&mut self.output, ',', false);
        self.output = format!("[\n{}\n]", self.output);
        Ok(())
    }

    fn entity(&self) -> Option<Entity> {
        (self.here() == Some('&'))
            .then(|| match_entity(self.slice(self.i, self.i + chars::MAX_ENTITY)))
            .flatten()
    }

    /// A string in quotes of any kind. At first its end is taken to be right.
    /// If that cannot be, it is read again, up to the next delimiter or up to
    /// `stop`.
    fn string(&mut self, stop_at_delimiter: bool, stop: Option<usize>) -> Repaired<bool> {
        if self.depth == MAX_DEPTH {
            return Err(Beyond);
        }
        self.depth += 1;
        let found = self.read_string(stop_at_delimiter, stop)?;
        self.depth -= 1;
        Ok(found)
    }

    fn read_string(&mut self, stop_at_delimiter: bool, stop: Option<usize>) -> Repaired<bool> {
        let is_escaped = self.skip('\\');
        if is_escaped && !self.here().is_some_and(is_quote) {
            return Err(Beyond);
        }
        let opening = self.entity().filter(|entity| matches!(entity.char, '"' | '\''));
        let Some(quote) = self.here().filter(|char| is_quote(*char) || opening.is_some()) else {
            return Ok(false);
        };
        let is_end_quote = |char: char| match quote {
            '"' | '\'' => char == quote,
            quote if is_single_quote_like(quote) => is_single_quote_like(char),
            _ => is_double_quote_like(char),
        };
        let start = self.i;
        let start_of_output = self.output.len();
        let mut string = String::from('"');
        self.i += opening.map_or(1, |entity| entity.length);
        loop {
            let char = match self.here() {
                None => {
                    let last = self.last_before(self.i);
                    // `last` lies past the end after a backslash there.
                    if !stop_at_delimiter && self.at(last).is_none_or(is_delimiter) {
                        self.i = start;
                        self.output.truncate(start_of_output);
                        return self.string(true, None);
                    }
                    insert_before_last_whitespace(&mut string, '"');
                    self.output.push_str(&string);
                    return Ok(true);
                }
                Some(_) if stop == Some(self.i) => {
                    insert_before_last_whitespace(&mut string, '"');
                    self.output.push_str(&string);
                    return Ok(true);
                }
                Some(char) => char,
            };
            let entity = opening.and_then(|_| self.entity());
            let is_end = match (entity, opening) {
                (Some(entity), Some(opening)) => entity.char == opening.char,
                _ => is_end_quote(char),
            };
            if is_end {
                let place = self.i;
                let length = string.len();
                string.push('"');
                self.i += entity.map_or(1, |entity| entity.length);
                self.output.push_str(&string);
                self.space(false);
                if stop_at_delimiter || self.is_end_of_string(&string) {
                    self.concatenated()?;
                    return Ok(true);
                }
                if self.here() == Some('\\') {
                    return Err(Beyond);
                }
                let before = self.last_before(place);
                let retry = match self.at(before) {
                    // As in `{"a":"b,c,"d":"e"}`: the quote opens the next
                    // string, and the end of this one is missing.
                    Some(',') => Some((false, Some(before))),
                    Some(char) if is_delimiter(char) => Some((true, None)),
                    _ => None,
                };
                self.output.truncate(start_of_output);
                if let Some((stop_at_delimiter, stop)) = retry {
                    self.i = start;
                    return self.string(stop_at_delimiter, stop);
                }
                self.i = place + entity.map_or(1, |entity| entity.length);
                string.insert(length, '\\');
            } else if stop_at_delimiter && is_unquoted_delimiter(char) {
                if self.opens_url(start + 1) {
                    while let Some(char) = self.here().filter(|char| is_url(*char)) {
                        string.push(char);
                        self.i += 1;
                    }
                }
                insert_before_last_whitespace(&mut string, '"');
                self.output.push_str(&string);
                self.concatenated()?;
                return Ok(true);
            } else if let Some(entity) = entity {
                match (entity.char, is_control(entity.char)) {
                    ('"', _) => string.push_str("\\\""),
                    (_, Some(escaped)) => string.push_str(escaped),
                    (char, None) => string.push(char),
                }
                self.i += entity.length;
            } else if char == '\\' {
                self.escape(&mut string)?;
            } else {
                match is_control(char) {
                    _ if char == '"' && self.i.checked_sub(1).and_then(|before| self.at(before)) != Some('\\') => {
                        string.push_str("\\\"");
                    }
                    Some(escaped) => string.push_str(escaped),
                    None if char < ' ' => return Err(Beyond),
                    None => string.push(char),
                }
                self.i += 1;
            }
            if is_escaped {
                self.skip('\\');
            }
        }
    }

    /// What follows a backslash in a string.
    fn escape(&mut self, string: &mut String) -> Repaired<()> {
        match self.at(self.i + 1) {
            Some(char @ ('"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't')) => {
                string.extend(['\\', char]);
                self.i += 2;
            }
            Some('u') => {
                let digits = self.slice(self.i + 2, self.i + 6).iter();
                let end = self.i + 2 + digits.take_while(|char| char.is_ascii_hexdigit()).count();
                if end == self.i + 6 {
                    string.extend(self.slice(self.i, end));
                    self.i = end;
                } else if end >= self.text.len() {
                    // The text was cut within the escape.
                    self.i = self.text.len();
                } else {
                    return Err(Beyond);
                }
            }
            // As in a shell script.
            Some('\n') => {
                string.push_str("\\n");
                self.i += 2;
            }
            other => {
                string.extend(other);
                self.i += 2;
            }
        }
        Ok(())
    }

    /// Whether what comes after a quote says that it closes `string`.
    fn is_end_of_string(&self, string: &str) -> bool {
        let Some(char) = self.here() else { return true };
        (is_delimiter(char) && !chars::is_inside_bracket(string, char))
            || (is_quote(char) && !self.is_next_quote_last())
            || is_digit(char)
    }

    /// Whether the quote here ends the string: as in `"The TV is 72""`.
    fn is_next_quote_last(&self) -> bool {
        let mut next = self.i + 1;
        while self.is_whitespace_at(next) {
            next += 1;
        }
        self.at(next).is_none_or(is_delimiter)
    }

    /// The last place before `index` that is not white space.
    fn last_before(&self, index: usize) -> usize {
        let mut last = index.saturating_sub(1);
        while last > 0 && self.is_whitespace_at(last) {
            last -= 1;
        }
        last
    }

    /// Whether the text from `start` begins as `https://` does, and is here at
    /// its first slash.
    fn opens_url(&self, start: usize) -> bool {
        const SCHEMES: [&str; 7] = ["http", "https", "ftp", "mailto", "file", "data", "irc"];
        let prefix: String = self.slice(start, self.i + 2).iter().collect();
        prefix
            .strip_suffix("://")
            .is_some_and(|scheme| SCHEMES.contains(&scheme))
    }

    /// `"hello" + "world"`.
    fn concatenated(&mut self) -> Repaired<()> {
        self.space(true);
        while self.here() == Some('+') {
            self.i += 1;
            self.space(true);
            strip_last(&mut self.output, '"', true);
            let start = self.output.len();
            if self.string(false, None)? {
                self.output.remove(start);
            } else {
                insert_before_last_whitespace(&mut self.output, '"');
            }
        }
        Ok(())
    }

    fn digits(&mut self, number: &mut String) {
        while let Some(char) = self.here().filter(|char| is_digit(*char)) {
            number.push(char);
            self.i += 1;
        }
    }

    fn is_digit_here(&self) -> bool {
        self.here().is_some_and(is_digit)
    }

    fn is_end_of_number(&self) -> bool {
        self.here().is_none_or(|char| is_delimiter(char) || is_whitespace(char))
    }

    fn number(&mut self) -> bool {
        let start = self.i;
        let mut number = String::new();
        if self.skip('-') {
            number.push('-');
            if self.is_end_of_number() {
                number.push('0');
            }
        }
        let mut is_text = self.here() == Some('0') && self.at(self.i + 1).is_some_and(is_digit);
        self.digits(&mut number);
        if self.skip('.') {
            if number.is_empty() || number == "-" {
                number.push('0');
            }
            number.push('.');
            if !self.is_digit_here() {
                number.push('0');
            }
            self.digits(&mut number);
        }
        if self.i == start {
            return false;
        }
        if let Some(exponent @ ('e' | 'E')) = self.here() {
            is_text |= number == "-";
            number.push(exponent);
            self.i += 1;
            if let Some(sign @ ('-' | '+')) = self.here() {
                number.push(sign);
                self.i += 1;
            }
            if !self.is_digit_here() {
                number.push('0');
            }
            self.digits(&mut number);
        }
        if !self.is_end_of_number() {
            self.i = start;
            return false;
        }
        if is_text {
            self.output.push('"');
            let from = start.min(self.text.len());
            self.output.extend(&self.text[from..self.i]);
            self.output.push('"');
        } else {
            self.output.push_str(&number);
        }
        true
    }

    /// The keywords of JSON and of Python.
    fn keyword(&mut self) -> bool {
        let keywords = [
            ("true", "true"),
            ("false", "false"),
            ("null", "null"),
            ("True", "true"),
            ("False", "false"),
            ("None", "null"),
        ];
        let found = keywords
            .into_iter()
            .find(|(name, _)| self.starts_with(name) && !self.at(self.i + name.len()).is_some_and(is_name));
        if let Some((name, value)) = found {
            self.output.push_str(value);
            self.i += name.len();
        }
        found.is_some()
    }

    /// A string without quotes, or a call such as `NumberLong("2")` or
    /// `callback({...});`, of which only the argument stays.
    fn unquoted(&mut self, is_key: bool) -> Repaired<bool> {
        let start = self.i;
        if self.here().is_some_and(is_name_start) {
            while self.here().is_some_and(is_name) {
                self.i += 1;
            }
            let mut next = self.i;
            while self.is_whitespace_at(next) {
                next += 1;
            }
            if self.at(next) == Some('(') {
                self.i = next + 1;
                self.value()?;
                if self.skip(')') {
                    self.skip(';');
                }
                return Ok(true);
            }
        }
        while self
            .here()
            .is_some_and(|char| !is_unquoted_delimiter(char) && !is_quote(char) && !(is_key && char == ':'))
        {
            self.i += 1;
        }
        if self.opens_url(start) {
            while self.here().is_some_and(is_url) {
                self.i += 1;
            }
        }
        if self.i <= start {
            return Ok(false);
        }
        while self.i > 0 && self.is_whitespace_at(self.i - 1) {
            self.i -= 1;
        }
        let symbol: String = self.slice(start, self.i).iter().collect();
        if symbol == "undefined" {
            self.output.push_str("null");
        } else {
            self.quote(&symbol);
        }
        // The end quote of a string whose first one is missing.
        self.skip('"');
        Ok(true)
    }

    fn quote(&mut self, text: &str) {
        self.output.push_str(&serde_json::Value::from(text).to_string());
    }

    fn regex(&mut self) -> bool {
        if self.here() != Some('/') {
            return false;
        }
        let start = self.i;
        self.i += 1;
        while !self.is_over() && (self.here() != Some('/') || self.at(self.i - 1) == Some('\\')) {
            self.i += 1;
        }
        self.i += 1;
        let regex: String = self.slice(start, self.i).iter().collect();
        self.quote(&regex);
        true
    }
}
