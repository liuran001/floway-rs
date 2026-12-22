//! Port of `canonical-history.ts`: fingerprints of a conversation's items that
//! do not change when a client replays them reworded.
//!
//! The canonical form is only hashed, never sent. It leaves out what clients
//! drop or add in replays, joins adjacent texts, and folds adjacent assistant
//! messages into one, also across `reasoning` items and turns. Its records are
//! self-delimiting, so they follow one another in one hash stream.

use floway_json::{Json, JsonNumber, JsonObject, Text, parse, string::compare_code_units};

use super::hash_framing::{
    HashByteSink, HashStream, StreamHasher, write_array_start, write_container_end, write_joined_text,
    write_object_start, write_object_with, write_str, write_value,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PureKind {
    OutputText,
    InputText,
    Refusal,
}

impl PureKind {
    fn name(self) -> &'static str {
        match self {
            Self::OutputText => "output_text",
            Self::InputText => "input_text",
            Self::Refusal => "refusal",
        }
    }

    fn field(self) -> &'static str {
        match self {
            Self::Refusal => "refusal",
            _ => "text",
        }
    }
}

/// Adjacent content parts of one kind that carry nothing but text.
#[derive(Debug, Clone)]
struct PureText {
    kind: PureKind,
    pieces: Vec<Text>,
}

impl PureText {
    /// The part's text, or `None` when it carries anything that counts besides.
    fn read(part: &Json, is_assistant: bool) -> Option<Self> {
        let part = part.as_object()?;
        let kind = match effective_type(part, is_assistant)? {
            "output_text" => PureKind::OutputText,
            "input_text" => PureKind::InputText,
            "refusal" => PureKind::Refusal,
            _ => return None,
        };
        let text = part.get(kind.field())?.as_text()?;
        let more = |(key, value): (&String, &Json)| {
            key != "type" && key != kind.field() && keep_part_key(Some(kind.name()), key, value)
        };
        (!part.iter().any(more)).then(|| Self {
            kind,
            pieces: vec![text.clone()],
        })
    }

    fn is_empty(&self) -> bool {
        self.pieces.iter().all(Text::is_empty)
    }

    /// `{ [field]: text, type }`, whose keys are in order.
    fn write<S: HashByteSink>(&self, sink: &mut S) -> Result<(), S::Error> {
        write_object_start(sink)?;
        write_str(self.kind.field(), sink)?;
        write_joined_text(&self.pieces, sink)?;
        write_str("type", sink)?;
        write_str(self.kind.name(), sink)?;
        write_container_end(sink)
    }
}

/// Assistant `input_text`, which some upstreams emit, becomes `output_text`
/// before a replay.
fn effective_type(part: &JsonObject, is_assistant: bool) -> Option<&str> {
    match part.get("type").and_then(Json::as_str) {
        Some("input_text") if is_assistant => Some("output_text"),
        kind => kind,
    }
}

fn is_text(value: &Json, text: &str) -> bool {
    value.as_str() == Some(text)
}

fn keep_part_key(effective_type: Option<&str>, key: &str, value: &Json) -> bool {
    match key {
        "id" | "created_at" | "created_by" | "incomplete_details" => return false,
        "status" if is_text(value, "completed") => return false,
        _ => {}
    }
    match effective_type {
        Some("output_text") => !matches!(key, "parsed" | "logprobs" | "annotations"),
        Some("refusal") => key != "parsed",
        // OpenAI treats an omitted, null and `auto` `detail` alike.
        Some("input_image") => !(key == "detail" && (value.is_null() || is_text(value, "auto"))),
        _ => true,
    }
}

fn write_part<S: HashByteSink>(part: &Json, is_assistant: bool, sink: &mut S) -> Result<(), S::Error> {
    let Some(entries) = part.as_object() else {
        return write_value(part, sink);
    };
    let kind = effective_type(entries, is_assistant);
    write_object_with(
        entries,
        sink,
        |key, value| keep_part_key(kind, key, value),
        |key, value, sink| match kind {
            Some(kind) if key == "type" => write_str(kind, sink),
            _ => write_value(value, sink),
        },
    )
}

/// What content comes down to: adjacent plain texts of a kind become one,
/// empty ones none, and all other parts stay.
#[derive(Debug, Clone)]
enum Part<Other> {
    Pure(PureText),
    Other(Other),
}

fn push_part<Other>(parts: &mut Vec<Part<Other>>, part: Part<Other>) {
    match (parts.last_mut(), part) {
        (_, Part::Pure(text)) if text.is_empty() => {}
        (Some(Part::Pure(last)), Part::Pure(text)) if last.kind == text.kind => last.pieces.extend(text.pieces),
        (_, part) => parts.push(part),
    }
}

fn write_parts<S: HashByteSink, Other>(
    parts: &[Part<Other>],
    sink: &mut S,
    write_other: impl Fn(&Other, &mut S) -> Result<(), S::Error>,
) -> Result<(), S::Error> {
    write_array_start(sink)?;
    for part in parts {
        match part {
            Part::Pure(text) => text.write(sink)?,
            Part::Other(other) => write_other(other, sink)?,
        }
    }
    write_container_end(sink)
}

fn write_content<S: HashByteSink>(content: &[Json], is_assistant: bool, sink: &mut S) -> Result<(), S::Error> {
    let mut parts = Vec::new();
    for part in content {
        push_part(
            &mut parts,
            PureText::read(part, is_assistant).map_or(Part::Other(part), Part::Pure),
        );
    }
    write_parts(&parts, sink, |part, sink| write_part(part, is_assistant, sink))
}

fn keep_item_key(kind: Option<&str>, key: &str, value: &Json) -> bool {
    match key {
        "created_at" | "created_by" | "incomplete_details" => return false,
        "id" if kind != Some("item_reference") => return false,
        "status" if is_text(value, "completed") => return false,
        _ => {}
    }
    match kind {
        Some("message") => key != "phase",
        // `web_search_call.results` is rejected in replays.
        Some("web_search_call") => key != "results",
        Some("file_search_call") => !(key == "results" && value.is_null()),
        Some("code_interpreter_call") => !(key == "outputs" && value.is_null()),
        Some("function_call") if key == "parsed_arguments" => false,
        // Calls in the default namespace may come back with an explicit null.
        Some("function_call" | "custom_tool_call") => !(matches!(key, "namespace" | "caller") && value.is_null()),
        Some("function_call_output" | "custom_tool_call_output") => !(key == "caller" && value.is_null()),
        _ => true,
    }
}

/// `JSON.parse` in place of the source tokens [`parse`] keeps.
fn with_js_numbers(value: Json) -> Json {
    match value {
        Json::Number(number) => Json::Number(JsonNumber::Float(number.as_f64())),
        Json::Array(items) => Json::array(items.iter().cloned().map(with_js_numbers).collect()),
        Json::Object(entries) => Json::object(
            entries
                .iter()
                .map(|(key, value)| (key.as_str(), with_js_numbers(value.clone()))),
        ),
        value => value,
    }
}

/// Arguments by their meaning, which survives another serializer, in an object
/// that tells them from a text that is not JSON.
fn write_json_text<S: HashByteSink>(text: &str, sink: &mut S) -> Result<(), S::Error> {
    write_object_start(sink)?;
    match parse(text) {
        Ok(value) => {
            write_str("parsed", sink)?;
            write_value(&with_js_numbers(value), sink)?;
        }
        Err(_) => {
            write_str("raw", sink)?;
            write_str(text, sink)?;
        }
    }
    write_container_end(sink)
}

fn write_item<S: HashByteSink>(item: &JsonObject, sink: &mut S) -> Result<(), S::Error> {
    let kind = item.get("type").and_then(Json::as_str);
    write_object_with(
        item,
        sink,
        |key, value| keep_item_key(kind, key, value),
        |key, value, sink| match (kind, key, value) {
            (Some("message"), "content", Json::Text(text)) => {
                let is_assistant = item.get("role").is_some_and(|role| is_text(role, "assistant"));
                let kind = if is_assistant {
                    PureKind::OutputText
                } else {
                    PureKind::InputText
                };
                let mut parts: Vec<Part<()>> = Vec::new();
                push_part(
                    &mut parts,
                    Part::Pure(PureText {
                        kind,
                        pieces: vec![text.clone()],
                    }),
                );
                write_parts(&parts, sink, |(), _| Ok(()))
            }
            (Some("message"), "content", Json::Array(content)) => {
                let is_assistant = item.get("role").is_some_and(|role| is_text(role, "assistant"));
                write_content(content, is_assistant, sink)
            }
            (Some("function_call"), "arguments", Json::Text(Text::Inline(arguments))) => {
                write_json_text(arguments, sink)
            }
            (Some("function_call_output" | "custom_tool_call_output"), "output", Json::Array(output)) => {
                write_content(output, false, sink)
            }
            (Some("shell_call_output"), "output", Json::Array(output)) => {
                write_array_start(sink)?;
                for entry in output.iter() {
                    match entry.as_object() {
                        Some(entry) => write_object_with(
                            entry,
                            sink,
                            |key, _| key != "created_by",
                            |_, value, sink| write_value(value, sink),
                        )?,
                        None => write_value(entry, sink)?,
                    }
                }
                write_container_end(sink)
            }
            _ => write_value(value, sink),
        },
    )
}

/// An assistant message that a later one may still continue. It holds
/// checkpoints and texts, and nothing of the request it came in.
#[derive(Debug, Clone)]
struct PendingMessage<C> {
    /// Members besides `content`, `role` and `type`, in order.
    extras: Vec<(String, C)>,
    content: Vec<Part<C>>,
}

impl<C: Clone + PartialEq> PendingMessage<C> {
    fn read<H: StreamHasher<Checkpoint = C>>(hasher: &H, item: &JsonObject) -> Result<Option<Self>, H::Error> {
        let is = |key: &str, text: &str| item.get(key).is_some_and(|value| is_text(value, text));
        if !is("type", "message") || !is("role", "assistant") {
            return Ok(None);
        }
        let mut parts = Vec::new();
        match item.get("content") {
            Some(Json::Text(text)) => push_part(
                &mut parts,
                Part::Pure(PureText {
                    kind: PureKind::OutputText,
                    pieces: vec![text.clone()],
                }),
            ),
            Some(Json::Array(content)) => {
                for part in content.iter() {
                    let part = match PureText::read(part, true) {
                        Some(text) => Part::Pure(text),
                        None => {
                            let mut stream = hasher.stream();
                            write_part(part, true, &mut stream)?;
                            Part::Other(stream.checkpoint())
                        }
                    };
                    push_part(&mut parts, part);
                }
            }
            _ => return Ok(None),
        }
        let mut entries: Vec<_> = item
            .iter()
            .filter(|(key, value)| {
                !matches!(key.as_str(), "type" | "role" | "content") && keep_item_key(Some("message"), key, value)
            })
            .collect();
        entries.sort_by(|(left, _), (right, _)| compare_code_units(left, right));
        let mut extras = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            let mut stream = hasher.stream();
            write_value(value, &mut stream)?;
            extras.push((key.clone(), stream.checkpoint()));
        }
        Ok(Some(Self { extras, content: parts }))
    }

    fn write<S: HashStream<Checkpoint = C>>(&self, stream: &mut S) -> Result<(), S::Error> {
        write_object_start(stream)?;
        let mut extras = self.extras.iter().peekable();
        for key in ["content", "role", "type"] {
            while let Some((extra, value)) = extras.next_if(|(extra, _)| extra.as_str() < key) {
                write_str(extra, stream)?;
                stream.write_checkpoint(value)?;
            }
            write_str(key, stream)?;
            match key {
                "content" => write_parts(&self.content, stream, |part, stream| stream.write_checkpoint(part))?,
                "role" => write_str("assistant", stream)?,
                _ => write_str("message", stream)?,
            }
        }
        for (extra, value) in extras {
            write_str(extra, stream)?;
            stream.write_checkpoint(value)?;
        }
        write_container_end(stream)
    }
}

/// The history up to some item. Its last assistant message stays open.
#[derive(Debug, Clone)]
pub struct CanonicalHistory<C> {
    sealed: C,
    pending: Option<PendingMessage<C>>,
}

impl<C: Clone + PartialEq> CanonicalHistory<C> {
    /// An empty history that follows what `seed` was taken over.
    pub fn new(seed: C) -> Self {
        Self {
            sealed: seed,
            pending: None,
        }
    }

    pub fn finalize<H: StreamHasher<Checkpoint = C>>(&self, hasher: &H) -> Result<String, H::Error> {
        let Some(pending) = &self.pending else {
            return hasher.finalize(&self.sealed);
        };
        let mut stream = hasher.resume(&self.sealed)?;
        pending.write(&mut stream)?;
        hasher.finalize(&stream.checkpoint())
    }

    pub fn advance<'i, H: StreamHasher<Checkpoint = C>>(
        &self,
        hasher: &H,
        items: impl IntoIterator<Item = &'i Json>,
    ) -> Result<Self, H::Error> {
        let mut cursor = CanonicalHistoryCursor::new(hasher, self)?;
        for item in items {
            cursor.feed(item)?;
        }
        Ok(cursor.state())
    }
}

/// Reads items into a history one by one.
pub struct CanonicalHistoryCursor<'h, H: StreamHasher + 'h> {
    hasher: &'h H,
    stream: H::Stream<'h>,
    pending: Option<PendingMessage<H::Checkpoint>>,
}

impl<'h, H: StreamHasher> CanonicalHistoryCursor<'h, H> {
    pub fn new(hasher: &'h H, history: &CanonicalHistory<H::Checkpoint>) -> Result<Self, H::Error> {
        Ok(Self {
            hasher,
            stream: hasher.resume(&history.sealed)?,
            pending: history.pending.clone(),
        })
    }

    pub fn feed(&mut self, item: &Json) -> Result<(), H::Error> {
        let Some(item) = item.as_object() else {
            self.flush()?;
            return write_value(item, &mut self.stream);
        };
        if item.get("type").is_some_and(|kind| is_text(kind, "reasoning")) {
            return Ok(());
        }
        let Some(message) = PendingMessage::read(self.hasher, item)? else {
            self.flush()?;
            return write_item(item, &mut self.stream);
        };
        match &mut self.pending {
            Some(pending) if pending.extras == message.extras => {
                for part in message.content {
                    push_part(&mut pending.content, part);
                }
            }
            pending => {
                if let Some(pending) = pending.replace(message) {
                    pending.write(&mut self.stream)?;
                }
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<(), H::Error> {
        if let Some(pending) = self.pending.take() {
            pending.write(&mut self.stream)?;
        }
        Ok(())
    }

    /// The hash of the history so far, whose last message no longer continues.
    pub fn flush_and_finalize(&mut self) -> Result<String, H::Error> {
        self.flush()?;
        self.hasher.finalize(&self.stream.checkpoint())
    }

    pub fn state(&mut self) -> CanonicalHistory<H::Checkpoint> {
        CanonicalHistory {
            sealed: self.stream.checkpoint(),
            pending: self.pending.clone(),
        }
    }
}
