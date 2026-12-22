//! What a response has stated so far, in no protocol's own terms, and the
//! steps it is stated in. Port of `ir/output`.
//!
//! TypeScript passes writes to JSON paths from the reader of the target's
//! stream to the writer of the source's, and each keeps the state they add up
//! to. Here both share one [`Output`]: a reader changes it through [`Ir`],
//! which shows the writer the state as of each change.

use std::sync::Arc;

use floway_json::{Json, Text};
use floway_protocols::common::Frame;

use crate::error::TranslateError;
use crate::round_trip::{FragmentId, RoundTrip};
use crate::{Ambient, EventWriter, WriteContext};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ItemPath {
    pub choice: usize,
    pub item: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct PartPath {
    pub choice: usize,
    pub item: usize,
    pub part: usize,
}

impl PartPath {
    pub(crate) fn item(self) -> ItemPath {
        ItemPath {
            choice: self.choice,
            item: self.item,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum ReasoningField {
    Summary,
    Content,
}

/// A text that arrives in pieces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum TextPath {
    /// The text of a text or refusal part.
    Part(PartPath),
    AudioData(PartPath),
    AudioTranscript(PartPath),
    Reasoning(ItemPath, ReasoningField, usize),
    /// A call's arguments or freeform input.
    CallInput(ItemPath),
}

impl TextPath {
    pub(crate) fn item(self) -> ItemPath {
        match self {
            Self::Part(part) | Self::AudioData(part) | Self::AudioTranscript(part) => part.item(),
            Self::Reasoning(item, ..) | Self::CallInput(item) => item,
        }
    }

    pub(crate) fn part(self) -> Option<PartPath> {
        match self {
            Self::Part(part) | Self::AudioData(part) | Self::AudioTranscript(part) => Some(part),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Output {
    pub choices: Vec<Choice>,
    pub model: Option<Arc<str>>,
    pub service_tier: Option<Arc<str>>,
    pub usage: Option<Usage>,
}

#[derive(Debug)]
pub(crate) struct Choice {
    pub items: Vec<Item>,
    pub refusal_details: Option<RefusalDetails>,
    pub logprobs: Option<Vec<LogprobGroup>>,
    pub open: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RefusalDetails {
    pub category: Json,
    pub explanation: Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogprobScope {
    Choice,
    TextPart { item: usize, part: usize },
}

#[derive(Debug)]
pub(crate) struct LogprobGroup {
    pub scope: LogprobScope,
    /// `{ token, logprob, bytes?, top_logprobs? }` each.
    pub tokens: Vec<Json>,
}

#[derive(Debug)]
pub(crate) struct Item {
    pub content: ItemContent,
    pub open: bool,
}

#[derive(Debug)]
pub(crate) enum ItemContent {
    Message(Vec<Part>),
    Reasoning {
        summary: Option<Vec<String>>,
        content: Option<Vec<String>>,
    },
    Call(OutputCall),
}

#[derive(Debug)]
pub(crate) struct OutputCall {
    pub custom: bool,
    pub id: CallId,
    pub name: String,
    pub namespace: Option<String>,
    pub input: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallId {
    /// It may still arrive, until the call ends.
    Unknown,
    /// None will arrive.
    Absent,
    Known(String),
}

#[derive(Debug)]
pub(crate) struct Part {
    pub content: PartContent,
    pub open: bool,
}

#[derive(Debug)]
pub(crate) enum PartContent {
    Text {
        text: String,
        /// `Some(None)` is null.
        annotations: Option<Option<Vec<Citation>>>,
    },
    Refusal(String),
    Image {
        data: Text,
        media_type: Option<String>,
    },
    Audio {
        data: Option<String>,
        transcript: Option<String>,
        media_type: Option<String>,
    },
}

impl PartContent {
    pub(crate) fn text() -> Self {
        Self::Text {
            text: String::new(),
            annotations: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CitationKind {
    Url,
    Document,
    SearchResult,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Citation {
    pub kind: CitationKind,
    pub source: Option<Json>,
    pub label: Option<Json>,
    pub source_text: Option<Json>,
    /// First page and the one after the last, counted from one.
    pub page_range: Option<(Json, Json)>,
    /// In UTF-16 code units of the part's text.
    pub text_range: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UsageField {
    /// Cache reads and writes included.
    Input,
    Output,
    Total,
    CachedInput,
    CacheCreationInput,
    Reasoning,
    InputAudio,
    InputImage,
    InputText,
    OutputAudio,
    OutputText,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Usage([Option<u64>; 11]);

impl Usage {
    pub(crate) fn get(&self, field: UsageField) -> Option<u64> {
        self.0[field as usize]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ItemStatus {
    Completed,
    Incomplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
}

/// One change of the [`Output`], which already holds it, or an event.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Record<'r> {
    Start {
        id: Option<&'r str>,
        created: Option<&'r Json>,
    },
    Model,
    ServiceTier,
    /// One count, or the first sign of any.
    Usage,
    ChoiceStart(usize),
    ItemStart(ItemPath),
    PartStart(PartPath),
    /// A text of a reasoning item or an audio part, still empty.
    TextStart(TextPath),
    Append {
        at: TextPath,
        text: &'r Arc<str>,
        /// The pieces of the target's own fields the text came from.
        fragments: &'r [FragmentId],
    },
    CallId(ItemPath),
    CallName(ItemPath),
    /// All of a part's annotations.
    Annotations(PartPath),
    Annotation(PartPath, usize),
    LogprobGroup {
        choice: usize,
        group: usize,
    },
    Logprob {
        choice: usize,
        group: usize,
        token: usize,
    },
    /// A change no writer states by itself.
    Other(usize),
    PartEnd(PartPath),
    ItemEnd {
        item: ItemPath,
        status: Option<ItemStatus>,
    },
    ChoiceEnd {
        choice: usize,
        reason: FinishReason,
    },
    Finish(ItemStatus),
    Error(&'r floway_json::JsonObject),
    Ping,
}

impl Record<'_> {
    /// The choice the record changes, if any.
    pub(crate) fn written_choice(&self) -> Option<usize> {
        match self {
            Self::ItemStart(item) | Self::CallId(item) | Self::CallName(item) => Some(item.choice),
            Self::PartStart(part) | Self::Annotations(part) | Self::Annotation(part, _) => Some(part.choice),
            Self::TextStart(at) | Self::Append { at, .. } => Some(at.item().choice),
            Self::ChoiceStart(choice)
            | Self::Other(choice)
            | Self::LogprobGroup { choice, .. }
            | Self::Logprob { choice, .. } => Some(*choice),
            _ => None,
        }
    }

    /// The part the record belongs to.
    pub(crate) fn part(&self) -> Option<PartPath> {
        match self {
            Self::PartStart(part) | Self::Annotations(part) | Self::Annotation(part, _) | Self::PartEnd(part) => {
                Some(*part)
            }
            Self::TextStart(at) | Self::Append { at, .. } => at.part(),
            _ => None,
        }
    }

    /// The item the record belongs to, or its part does.
    pub(crate) fn item(&self) -> Option<ItemPath> {
        match self {
            Self::ItemStart(item) | Self::CallId(item) | Self::CallName(item) | Self::ItemEnd { item, .. } => {
                Some(*item)
            }
            Self::TextStart(at) | Self::Append { at, .. } => Some(at.item()),
            _ => self.part().map(PartPath::item),
        }
    }
}

impl Output {
    pub(crate) fn item(&self, path: ItemPath) -> &Item {
        &self.choices[path.choice].items[path.item]
    }

    fn item_mut(&mut self, path: ItemPath) -> &mut Item {
        &mut self.choices[path.choice].items[path.item]
    }

    /// The call `path` was opened as.
    pub(crate) fn call(&self, path: ItemPath) -> Option<&OutputCall> {
        match &self.item(path).content {
            ItemContent::Call(call) => Some(call),
            _ => None,
        }
    }

    pub(crate) fn part(&self, path: PartPath) -> &Part {
        match &self.item(path.item()).content {
            ItemContent::Message(parts) => &parts[path.part],
            _ => unreachable!("only messages have parts"),
        }
    }

    fn part_mut(&mut self, path: PartPath) -> &mut Part {
        match &mut self.item_mut(path.item()).content {
            ItemContent::Message(parts) => &mut parts[path.part],
            _ => unreachable!("only messages have parts"),
        }
    }

    pub(crate) fn text(&self, path: TextPath) -> Option<&str> {
        match path {
            TextPath::Part(part) => match &self.part(part).content {
                PartContent::Text { text, .. } | PartContent::Refusal(text) => Some(text),
                _ => None,
            },
            TextPath::AudioData(part) => match &self.part(part).content {
                PartContent::Audio { data, .. } => data.as_deref(),
                _ => None,
            },
            TextPath::AudioTranscript(part) => match &self.part(part).content {
                PartContent::Audio { transcript, .. } => transcript.as_deref(),
                _ => None,
            },
            TextPath::Reasoning(item, field, index) => match (&self.item(item).content, field) {
                (ItemContent::Reasoning { summary: texts, .. }, ReasoningField::Summary)
                | (ItemContent::Reasoning { content: texts, .. }, ReasoningField::Content) => {
                    texts.as_ref()?.get(index).map(String::as_str)
                }
                _ => None,
            },
            TextPath::CallInput(item) => self.call(item).map(|call| call.input.as_str()),
        }
    }

    fn text_mut(&mut self, path: TextPath) -> Option<&mut String> {
        match path {
            TextPath::Part(part) => match &mut self.part_mut(part).content {
                PartContent::Text { text, .. } | PartContent::Refusal(text) => Some(text),
                _ => None,
            },
            TextPath::AudioData(part) => match &mut self.part_mut(part).content {
                PartContent::Audio { data, .. } => data.as_mut(),
                _ => None,
            },
            TextPath::AudioTranscript(part) => match &mut self.part_mut(part).content {
                PartContent::Audio { transcript, .. } => transcript.as_mut(),
                _ => None,
            },
            TextPath::Reasoning(item, field, index) => match (&mut self.item_mut(item).content, field) {
                (ItemContent::Reasoning { summary: texts, .. }, ReasoningField::Summary)
                | (ItemContent::Reasoning { content: texts, .. }, ReasoningField::Content) => {
                    texts.as_mut()?.get_mut(index)
                }
                _ => None,
            },
            TextPath::CallInput(item) => match &mut self.item_mut(item).content {
                ItemContent::Call(call) => Some(&mut call.input),
                _ => None,
            },
        }
    }

    pub(crate) fn is_item_open(&self, path: ItemPath) -> bool {
        self.item(path).open
    }

    pub(crate) fn is_part_open(&self, path: PartPath) -> bool {
        self.part(path).open
    }

    /// The call's id, once it is known whether it has one.
    pub(crate) fn settled_call_id(&self, path: ItemPath) -> Option<CallId> {
        match &self.call(path)?.id {
            CallId::Unknown if self.is_item_open(path) => None,
            CallId::Unknown => Some(CallId::Absent),
            id => Some(id.clone()),
        }
    }
}

/// `createIRBuilder` and `consumeIRRecords`: what a reader changes the
/// [`Output`] through. A change of what has already ended breaks the stream.
pub(crate) struct Ir {
    pub output: Output,
    pub round_trip: RoundTrip,
    pub ambient: Ambient,
    writer: Box<dyn EventWriter>,
    /// What the writer has written since the last [`take`](Self::take).
    frames: Vec<Frame>,
    /// What the reader did that a response cannot do.
    broken: Option<TranslateError>,
    writer_failure: Option<TranslateError>,
    started: bool,
    finished: bool,
}

impl Ir {
    pub(crate) fn new(writer: Box<dyn EventWriter>, round_trip: RoundTrip, ambient: Ambient) -> Self {
        Self {
            output: Output::default(),
            round_trip,
            ambient,
            writer,
            frames: Vec::new(),
            broken: None,
            writer_failure: None,
            started: false,
            finished: false,
        }
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished
    }

    /// The frames written for one frame of the target. A frame that breaks the
    /// target's protocol states nothing, whatever came before in it, but where
    /// the source cannot state something, what precedes it stands.
    pub(crate) fn take(
        &mut self,
        read: Result<(), TranslateError>,
        out: &mut Vec<Frame>,
    ) -> Result<(), TranslateError> {
        let frames = std::mem::take(&mut self.frames);
        read?;
        if let Some(broken) = self.broken.take() {
            return Err(broken);
        }
        out.extend(frames);
        self.writer_failure.take().map_or(Ok(()), Err)
    }

    fn breaks(&mut self, message: &str) {
        self.broken.get_or_insert_with(|| TranslateError::stream(message));
    }

    fn show(&mut self, record: Record<'_>) {
        if self.writer_failure.is_some() || self.broken.is_some() {
            return;
        }
        if self.finished {
            return self.breaks("output IR record arrived after finish");
        }
        match record {
            Record::Start { .. } if self.started => return self.breaks("Duplicate output IR start"),
            Record::Start { .. } => self.started = true,
            Record::Finish(_) if !self.started => return self.breaks("output IR finish arrived before start"),
            Record::Finish(_) | Record::Error(_) => self.finished = true,
            _ => {}
        }
        let mut context = WriteContext {
            output: &self.output,
            round_trip: &mut self.round_trip,
            ambient: &self.ambient,
            out: &mut self.frames,
        };
        if let Err(error) = self.writer.record(&mut context, &record) {
            self.writer_failure = Some(error);
        }
    }

    pub(crate) fn start(&mut self, id: Option<&str>, created: Option<&Json>) {
        self.show(Record::Start { id, created });
    }

    pub(crate) fn model(&mut self, model: &Arc<str>) {
        if self.output.model.as_ref() != Some(model) {
            self.output.model = Some(model.clone());
            self.show(Record::Model);
        }
    }

    pub(crate) fn service_tier(&mut self, tier: &Arc<str>) {
        if self.output.service_tier.as_ref() != Some(tier) {
            self.output.service_tier = Some(tier.clone());
            self.show(Record::ServiceTier);
        }
    }

    /// Counts add up over a response, so each replaces the last.
    pub(crate) fn usage(&mut self, counts: &[(UsageField, u64)]) {
        if self.output.usage.is_none() {
            self.output.usage = Some(Usage::default());
            self.show(Record::Usage);
        }
        for &(field, count) in counts {
            let slot = &mut self.output.usage.get_or_insert_default().0[field as usize];
            if *slot != Some(count) {
                *slot = Some(count);
                self.show(Record::Usage);
            }
        }
    }

    /// Opens the choice, which must follow the last one or be open already.
    pub(crate) fn choice(&mut self, index: usize) -> Result<(), TranslateError> {
        if index > self.output.choices.len() {
            return Err(TranslateError::stream(format!(
                "output IR choice index is out of sequence: {index}"
            )));
        }
        if index == self.output.choices.len() {
            self.output.choices.push(Choice {
                items: Vec::new(),
                refusal_details: None,
                logprobs: None,
                open: true,
            });
            self.show(Record::ChoiceStart(index));
        }
        Ok(())
    }

    /// Whether the choice, item and part a change goes to are still open.
    fn writable(&mut self, choice: usize, item: Option<usize>, part: Option<usize>) -> bool {
        let entry = &self.output.choices[choice];
        let item = item.map(|item| &entry.items[item]);
        let part_open = match (item.map(|item| &item.content), part) {
            (Some(ItemContent::Message(parts)), Some(part)) => parts[part].open,
            _ => true,
        };
        let open = entry.open && item.is_none_or(|item| item.open) && part_open;
        if !open {
            self.breaks("output IR write targets what has ended");
        }
        open
    }

    fn item_writable(&mut self, path: ItemPath) -> bool {
        self.writable(path.choice, Some(path.item), None)
    }

    fn part_writable(&mut self, path: PartPath) -> bool {
        self.writable(path.choice, Some(path.item), Some(path.part))
    }

    /// Opens an item of an open choice.
    pub(crate) fn item(&mut self, choice: usize, content: ItemContent) -> ItemPath {
        self.writable(choice, None, None);
        let items = &mut self.output.choices[choice].items;
        let path = ItemPath {
            choice,
            item: items.len(),
        };
        items.push(Item { content, open: true });
        self.show(Record::ItemStart(path));
        path
    }

    pub(crate) fn message(&mut self, choice: usize) -> ItemPath {
        self.item(choice, ItemContent::Message(Vec::new()))
    }

    /// Opens a part of a message.
    pub(crate) fn part(&mut self, item: ItemPath, content: PartContent) -> PartPath {
        self.item_writable(item);
        let ItemContent::Message(parts) = &mut self.output.item_mut(item).content else {
            unreachable!("only messages have parts");
        };
        let path = PartPath {
            choice: item.choice,
            item: item.item,
            part: parts.len(),
        };
        parts.push(Part { content, open: true });
        self.show(Record::PartStart(path));
        path
    }

    /// Adds the reasoning text or audio field unless it is there. Texts of a
    /// list are added in order.
    pub(crate) fn ensure_text(&mut self, at: TextPath) {
        if self.output.text(at).is_some() {
            return;
        }
        if !self.writable(at.item().choice, Some(at.item().item), at.part().map(|part| part.part)) {
            return;
        }
        match at {
            TextPath::AudioData(part) => {
                if let PartContent::Audio { data, .. } = &mut self.output.part_mut(part).content {
                    *data = Some(String::new());
                }
            }
            TextPath::AudioTranscript(part) => {
                if let PartContent::Audio { transcript, .. } = &mut self.output.part_mut(part).content {
                    *transcript = Some(String::new());
                }
            }
            TextPath::Reasoning(item, field, index) => {
                self.ensure_reasoning(item, field);
                let Some(texts) = self.reasoning_mut(item, field) else {
                    return;
                };
                if texts.len() != index {
                    return self.breaks("output IR array insertion must use the next index");
                }
                texts.push(String::new());
            }
            TextPath::Part(_) | TextPath::CallInput(_) => return,
        }
        self.show(Record::TextStart(at));
    }

    fn reasoning_mut(&mut self, item: ItemPath, field: ReasoningField) -> Option<&mut Vec<String>> {
        match (&mut self.output.item_mut(item).content, field) {
            (ItemContent::Reasoning { summary: texts, .. }, ReasoningField::Summary)
            | (ItemContent::Reasoning { content: texts, .. }, ReasoningField::Content) => texts.as_mut(),
            _ => None,
        }
    }

    /// Adds the list of texts, still empty, unless it is there.
    pub(crate) fn ensure_reasoning(&mut self, item: ItemPath, field: ReasoningField) {
        let ItemContent::Reasoning { summary, content } = &mut self.output.item_mut(item).content else {
            return;
        };
        let texts = match field {
            ReasoningField::Summary => summary,
            ReasoningField::Content => content,
        };
        if texts.is_none() {
            *texts = Some(Vec::new());
            self.item_writable(item);
            self.show(Record::Other(item.choice));
        }
    }

    pub(crate) fn append(&mut self, at: TextPath, text: &Arc<str>, fragments: &[FragmentId]) {
        let item = at.item();
        if !self.writable(item.choice, Some(item.item), at.part().map(|part| part.part)) {
            return;
        }
        let Some(target) = self.output.text_mut(at) else {
            return self.breaks("output IR append requires a string target");
        };
        if text.is_empty() {
            return;
        }
        target.push_str(text);
        self.show(Record::Append { at, text, fragments });
    }

    fn call_mut(&mut self, path: ItemPath) -> Option<&mut OutputCall> {
        if !self.item_writable(path) {
            return None;
        }
        match &mut self.output.item_mut(path).content {
            ItemContent::Call(call) => Some(call),
            _ => None,
        }
    }

    pub(crate) fn call_id(&mut self, path: ItemPath, id: CallId) {
        if let Some(call) = self.call_mut(path)
            && call.id != id
        {
            call.id = id;
            self.show(Record::CallId(path));
        }
    }

    pub(crate) fn call_name(&mut self, path: ItemPath, name: &str) {
        if let Some(call) = self.call_mut(path)
            && call.name != name
        {
            name.clone_into(&mut call.name);
            self.show(Record::CallName(path));
        }
    }

    pub(crate) fn call_namespace(&mut self, path: ItemPath, namespace: Option<&str>) {
        if let Some(call) = self.call_mut(path) {
            call.namespace = namespace.map(str::to_owned);
            self.show(Record::Other(path.choice));
        }
    }

    pub(crate) fn annotations(&mut self, path: PartPath, citations: Vec<Citation>) {
        if self.part_writable(path)
            && let PartContent::Text { annotations, .. } = &mut self.output.part_mut(path).content
        {
            *annotations = Some(Some(citations));
            self.show(Record::Annotations(path));
        }
    }

    /// Adds one to the annotations the part already lists.
    pub(crate) fn annotation(&mut self, path: PartPath, citation: Citation) {
        if self.part_writable(path)
            && let PartContent::Text {
                annotations: Some(Some(annotations)),
                ..
            } = &mut self.output.part_mut(path).content
        {
            annotations.push(citation);
            let index = annotations.len() - 1;
            self.show(Record::Annotation(path, index));
        }
    }

    /// States the format of an image that opened without one.
    pub(crate) fn image_type(&mut self, path: PartPath, stated: &str) {
        if self.part_writable(path)
            && let PartContent::Image { media_type, .. } = &mut self.output.part_mut(path).content
        {
            *media_type = Some(stated.to_owned());
            self.show(Record::Other(path.choice));
        }
    }

    pub(crate) fn refusal_details(&mut self, choice: usize, details: RefusalDetails) {
        if self.writable(choice, None, None) {
            self.output.choices[choice].refusal_details = Some(details);
            self.show(Record::Other(choice));
        }
    }

    /// Adds the choice's groups of token log probabilities, none yet, unless
    /// they are there.
    pub(crate) fn ensure_logprobs(&mut self, choice: usize) {
        self.writable(choice, None, None);
        if self.output.choices[choice].logprobs.is_none() {
            self.output.choices[choice].logprobs = Some(Vec::new());
            self.show(Record::Other(choice));
        }
    }

    /// Opens a group of token log probabilities and returns its index.
    pub(crate) fn logprob_group(&mut self, choice: usize, scope: LogprobScope) -> usize {
        self.ensure_logprobs(choice);
        let groups = self.output.choices[choice].logprobs.get_or_insert_default();
        let group = groups.len();
        groups.push(LogprobGroup {
            scope,
            tokens: Vec::new(),
        });
        self.show(Record::LogprobGroup { choice, group });
        group
    }

    pub(crate) fn logprob(&mut self, choice: usize, group: usize, token: Json) {
        if self.writable(choice, None, None)
            && let Some(groups) = &mut self.output.choices[choice].logprobs
        {
            let tokens = &mut groups[group].tokens;
            tokens.push(token);
            let token = tokens.len() - 1;
            self.show(Record::Logprob { choice, group, token });
        }
    }

    pub(crate) fn end_part(&mut self, path: PartPath) {
        let part = self.output.part_mut(path);
        if part.open {
            part.open = false;
            self.show(Record::PartEnd(path));
        }
    }

    /// Ends the item and the parts it still has open.
    pub(crate) fn end_item(&mut self, path: ItemPath, status: Option<ItemStatus>) {
        if !self.output.is_item_open(path) {
            return;
        }
        if let ItemContent::Message(parts) = &self.output.item(path).content {
            for part in 0..parts.len() {
                self.end_part(PartPath {
                    choice: path.choice,
                    item: path.item,
                    part,
                });
            }
        }
        self.output.item_mut(path).open = false;
        self.show(Record::ItemEnd { item: path, status });
    }

    pub(crate) fn end_choice(&mut self, choice: usize, reason: FinishReason) {
        let entry = &mut self.output.choices[choice];
        if !entry.open {
            return;
        }
        if entry.items.iter().any(|item| item.open) {
            return self.breaks("output IR choice ended with an open item");
        }
        entry.open = false;
        self.show(Record::ChoiceEnd { choice, reason });
    }

    pub(crate) fn finish(&mut self, status: ItemStatus) {
        if self.output.choices.iter().any(|choice| choice.open) {
            return self.breaks("output IR finish arrived with open units");
        }
        self.show(Record::Finish(status));
    }

    pub(crate) fn error(&mut self, error: &floway_json::JsonObject) {
        self.show(Record::Error(error));
    }

    pub(crate) fn ping(&mut self) {
        self.show(Record::Ping);
    }
}
