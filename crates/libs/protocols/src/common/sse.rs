//! Server-sent events. Port of `common/sse.ts`, `common/parse-sse.ts` and the
//! patched `eventsource-parser` it reads with.

use floway_json::Json;
use memchr::memchr2;

/// An event an upstream or a client frame carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

impl SseFrame {
    pub fn new(data: impl Into<String>) -> Self {
        Self {
            event: None,
            data: data.into(),
        }
    }

    pub fn named(event: impl Into<String>, data: impl Into<String>) -> Self {
        Self {
            event: Some(event.into()),
            data: data.into(),
        }
    }
}

/// What a reader yields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseReadable {
    Event(SseFrame),
    /// An object literal the stream carried without SSE framing. Some
    /// upstreams finish a stream with a bare JSON error body, which the SSE
    /// grammar does not claim; a reader that expects one needs to see that it
    /// arrived unframed.
    Raw(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseWritable {
    Event(SseFrame),
    /// Bytes written as they are, without SSE field framing.
    Raw(String),
    Comment(String),
}

/// One step of a protocol's own stream.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame<E = Json> {
    Event(E),
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("SSE event name cannot contain CR or LF")]
pub struct InvalidEventName;

impl SseWritable {
    /// Appends the frame as it goes over the wire.
    pub fn write(&self, out: &mut Vec<u8>) -> Result<(), InvalidEventName> {
        match self {
            Self::Raw(data) => out.extend_from_slice(data.as_bytes()),
            Self::Comment(comment) => {
                write_lines(": ", comment, out);
                out.push(b'\n');
            }
            Self::Event(frame) => {
                if let Some(event) = frame.event.as_deref().filter(|event| !event.is_empty()) {
                    if event.contains(['\r', '\n']) {
                        return Err(InvalidEventName);
                    }
                    out.extend_from_slice(b"event: ");
                    out.extend_from_slice(event.as_bytes());
                    out.push(b'\n');
                }
                write_lines("data: ", &frame.data, out);
                out.push(b'\n');
            }
        }
        Ok(())
    }
}

/// Every line of `text`, however it is terminated, behind `prefix`.
fn write_lines(prefix: &str, text: &str, out: &mut Vec<u8>) {
    let mut rest = text.as_bytes();
    loop {
        out.extend_from_slice(prefix.as_bytes());
        let end = memchr2(b'\r', b'\n', rest);
        out.extend_from_slice(&rest[..end.unwrap_or(rest.len())]);
        out.push(b'\n');
        let Some(end) = end else { return };
        let pair = rest[end..].starts_with(b"\r\n");
        rest = &rest[end + 1 + usize::from(pair)..];
    }
}

/// Reads the bytes of an event stream, in whatever pieces they arrive.
/// <https://html.spec.whatwg.org/multipage/server-sent-events.html#parsing-an-event-stream>
#[derive(Debug, Default)]
pub struct SseParser {
    /// The start of a line whose end has not arrived.
    partial: Vec<u8>,
    /// The last line ended in a CR; an LF that follows belongs to it.
    after_cr: bool,
    past_first_line: bool,
    event: Option<String>,
    data: Option<String>,
    /// The data came from a line the SSE grammar does not claim. It runs to
    /// the blank line that ends the event, so a pretty-printed body keeps its
    /// continuation lines, even those that would parse as fields.
    bare: bool,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads `chunk` and appends the frames it completes to `out`.
    pub fn feed(&mut self, mut chunk: &[u8], out: &mut Vec<SseReadable>) {
        while let Some(&first) = chunk.first() {
            if std::mem::take(&mut self.after_cr) && first == b'\n' {
                chunk = &chunk[1..];
                continue;
            }
            let Some(end) = memchr2(b'\n', b'\r', chunk) else {
                self.partial.extend_from_slice(chunk);
                return;
            };
            if self.partial.is_empty() {
                self.line(&chunk[..end], out);
            } else {
                let mut line = std::mem::take(&mut self.partial);
                line.extend_from_slice(&chunk[..end]);
                self.line(&line, out);
                line.clear();
                self.partial = line;
            }
            self.after_cr = chunk[end] == b'\r';
            chunk = &chunk[end + 1..];
        }
    }

    /// Reads the end of the stream. An event counts even when its peer closed
    /// without writing the blank line.
    pub fn finish(mut self, out: &mut Vec<SseReadable>) {
        let line = std::mem::take(&mut self.partial);
        if !line.is_empty() {
            self.line(&line, out);
        }
        self.dispatch(out);
    }

    fn line(&mut self, mut line: &[u8], out: &mut Vec<SseReadable>) {
        if !std::mem::replace(&mut self.past_first_line, true) {
            // The text decoder takes one byte order mark away and the parser
            // another, also when it was decoded as Latin-1.
            line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
            line = (line.strip_prefix(b"\xef\xbb\xbf"))
                .or_else(|| line.strip_prefix("\u{ef}\u{bb}\u{bf}".as_bytes()))
                .unwrap_or(line);
        }
        if line.is_empty() {
            return self.dispatch(out);
        }
        // A line ends at an ASCII byte, so decoding lines one by one replaces
        // the same invalid sequences as decoding the stream does.
        if self.bare {
            return self.append_data(line);
        }
        let (name, value) = match memchr::memchr(b':', line) {
            Some(colon) => {
                let value = &line[colon + 1..];
                (&line[..colon], value.strip_prefix(b" ").unwrap_or(value))
            }
            None => (line, &[][..]),
        };
        match name {
            b"data" => self.append_data(value),
            b"event" => {
                self.event = (!value.is_empty()).then(|| String::from_utf8_lossy(value).into_owned());
            }
            // An object literal is not an SSE field. Gemini writes a bare JSON
            // error body after the stream has already started.
            _ if line[0] == b'{' => {
                self.append_data(line);
                self.bare = true;
            }
            _ => {}
        }
    }

    fn append_data(&mut self, line: &[u8]) {
        let line = String::from_utf8_lossy(line);
        match &mut self.data {
            None => self.data = Some(line.into_owned()),
            Some(data) => {
                data.push('\n');
                data.push_str(&line);
            }
        }
    }

    fn dispatch(&mut self, out: &mut Vec<SseReadable>) {
        let event = self.event.take();
        let bare = std::mem::take(&mut self.bare);
        if let Some(data) = self.data.take() {
            out.push(if bare {
                SseReadable::Raw(data)
            } else {
                SseReadable::Event(SseFrame { event, data })
            });
        }
    }
}
