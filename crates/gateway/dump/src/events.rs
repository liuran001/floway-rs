//! The events of a stream as a dump stores them.

use std::fmt::Write as _;

use floway_json::{Json, Unspiller};
use floway_platform::FileStore;
use floway_protocols::common::Frame;

enum Part {
    /// Whole items with the commas between them.
    Text(String),
    /// An event with spilled text, read back when the dump is written.
    Spilled(Json),
}

/// `DumpStreamEvent[]`, kept as the JSON it is stored as.
#[derive(Default)]
pub struct DumpEvents {
    parts: Vec<Part>,
}

impl DumpEvents {
    pub fn is_empty(&self) -> bool {
        self.parts.is_empty()
    }

    /// Adds a frame seen `ts` milliseconds after the request started.
    pub fn push(&mut self, frame: &Frame, ts: i64) {
        let is_first = self.is_empty();
        if !matches!(self.parts.last(), Some(Part::Text(_))) {
            self.parts.push(Part::Text(String::new()));
        }
        let Some(Part::Text(text)) = self.parts.last_mut() else {
            unreachable!("the last part is text");
        };
        if !is_first {
            text.push(',');
        }
        let event = match frame {
            Frame::Done => {
                text.push_str(r#"{"frame":{"type":"done"},"ts":"#);
                write!(text, "{ts}}}").expect("writing to a String cannot fail");
                return;
            }
            Frame::Event(event) => event,
        };
        text.push_str(r#"{"frame":{"type":"event","event":"#);
        match event.stringify() {
            Ok(event) => {
                text.push_str(&event);
                write!(text, r#"}},"ts":{ts}}}"#).expect("writing to a String cannot fail");
            }
            Err(_) => {
                self.parts.push(Part::Spilled(event.clone()));
                self.parts.push(Part::Text(format!(r#"}},"ts":{ts}}}"#)));
            }
        }
    }

    /// The JSON text of the list, in pieces.
    pub(crate) fn into_json(self, files: &FileStore) -> anyhow::Result<Vec<String>> {
        let mut texts = Vec::with_capacity(self.parts.len() + 2);
        texts.push("[".to_owned());
        for part in self.parts {
            texts.push(match part {
                Part::Text(text) => text,
                Part::Spilled(event) => Unspiller::new(files).all(&event)?.stringify()?,
            });
        }
        texts.push("]".to_owned());
        Ok(texts)
    }
}
