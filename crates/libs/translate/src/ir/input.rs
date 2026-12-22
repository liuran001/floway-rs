//! What a request states, in no protocol's own terms. Port of
//! `ir/input/types.ts`.
//!
//! Scalars that only pass through stay [`Json`], which keeps a number's source
//! token and tells null from absence.

use floway_json::{Json, Text};

#[derive(Debug, Clone, Default)]
pub(crate) struct Settings {
    pub stream: bool,
    pub temperature: Option<Json>,
    pub top_p: Option<Json>,
    pub top_k: Option<Json>,
    pub stop: Option<Vec<Json>>,
    pub seed: Option<Json>,
    /// Unlike `max_output_tokens`, leaves reasoning out.
    pub max_visible_output_tokens: Option<Json>,
    pub max_output_tokens: Option<Json>,
    pub output_format: Option<OutputFormat>,
    pub metadata: Option<Json>,
    pub store: Option<Json>,
    pub service_tier: Option<Json>,
    pub parallel_tool_calls: Option<Json>,
    /// Effort and a budget in tokens are independent controls.
    pub reasoning_effort: Option<Json>,
    pub reasoning_budget: Option<Json>,
    pub reasoning_budget_dynamic: bool,
    pub reasoning_summary: Option<Json>,
    pub verbosity: Option<Json>,
    pub prompt_cache_key: Option<Json>,
    pub prompt_cache_retention: Option<Json>,
    pub prompt_cache_options: Option<Json>,
    pub safety_identifier: Option<Json>,
    pub user: Option<Json>,
    pub logprobs: Option<Json>,
    pub top_logprobs: Option<Json>,
    pub choice_count: Option<Json>,
    pub presence_penalty: Option<Json>,
    pub frequency_penalty: Option<Json>,
}

impl Settings {
    /// `requireStreaming`.
    pub(crate) fn require_streaming(&self) -> Result<bool, crate::TranslateError> {
        if self.stream {
            Ok(true)
        } else {
            Err(crate::TranslateError::stream(
                "A translation target requires a streaming request, but the IR states a non-streaming one.",
            ))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OutputFormatKind {
    JsonSchema,
    /// `text`, `json_object` or whatever else a client names.
    Named(String),
}

#[derive(Debug, Clone)]
pub(crate) struct OutputFormat {
    pub kind: OutputFormatKind,
    pub name: Option<Json>,
    pub description: Option<Json>,
    pub schema: Option<Json>,
    pub strict: Option<Json>,
}

impl OutputFormat {
    pub(crate) fn new(kind: OutputFormatKind) -> Self {
        Self {
            kind,
            name: None,
            description: None,
            schema: None,
            strict: None,
        }
    }
}

/// What a request states about more than its conversation.
#[derive(Debug, Clone, Default)]
pub(crate) struct RequestHeader {
    pub settings: Settings,
    /// Each callable identity appears once.
    pub tools: Vec<Tool>,
    pub tool_choice: Option<ToolChoice>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ToolKind {
    Function,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ToolSelector {
    pub kind: ToolKind,
    pub name: String,
    pub namespace: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Tool {
    pub selector: ToolSelector,
    pub description: Option<Json>,
    /// Of a function.
    pub parameters: Option<Json>,
    /// Of a function.
    pub strict: Option<Json>,
    /// Of a custom tool.
    pub format: Option<CustomToolFormat>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CustomToolFormat {
    Text,
    Grammar { definition: String, syntax: String },
    Unrecognized(Json),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ToolChoice {
    Auto,
    None,
    Required,
    Tool(ToolSelector),
    /// Restricts calls without changing the visible declarations.
    Allowed {
        required: bool,
        tools: Vec<ToolSelector>,
    },
}

#[derive(Debug, Clone)]
pub(crate) enum InputTurn {
    Client(Vec<ClientItem>),
    Assistant(Vec<AssistantItem>),
}

#[derive(Debug, Clone)]
pub(crate) enum ClientItem {
    /// The request's own instruction field.
    Instruction(Vec<Text>),
    /// A `system` or `developer` message.
    System {
        developer: bool,
        content: Vec<Text>,
    },
    User(Vec<Part>),
    ToolResult(ToolResult),
}

#[derive(Debug, Clone)]
pub(crate) struct ToolResult {
    /// Known of every result once `assign_call_ids` has run.
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub output: ToolOutput,
    pub tool_kind: Option<ToolKind>,
    pub is_error: Option<bool>,
    /// Set by `assign_call_ids`.
    pub answered: Option<Box<AnsweredCall>>,
}

/// The call a tool result answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AnsweredCall {
    /// Among all calls of the conversation.
    pub order: usize,
    pub name: String,
    pub call_id: String,
    /// The target's own turn states the call.
    pub restored: bool,
    /// The id the target's own turn states it with.
    pub wire_id: Option<String>,
    /// The target's own turn states it as Chat Completions' `function_call`,
    /// which has no id.
    pub legacy: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum ToolOutput {
    Text(Text),
    Parts(Vec<Part>),
}

#[derive(Debug, Clone)]
pub(crate) enum Part {
    Text(Text),
    Image { image: Media, detail: Option<Json> },
    File { file: Media, filename: Option<Json> },
    Document(Document),
    Audio { media_type: String, data: Text },
}

#[derive(Debug, Clone)]
pub(crate) enum Media {
    Url { url: Text, media_type: Option<String> },
    Data(Text),
    Base64 { media_type: Option<String>, data: Text },
    File(Json),
}

#[derive(Debug, Clone)]
pub(crate) struct Document {
    pub source: DocumentSource,
    pub title: Option<Json>,
    pub context: Option<Json>,
    pub citations: Option<Json>,
    pub cache_control: Option<Json>,
}

#[derive(Debug, Clone)]
pub(crate) enum DocumentSource {
    Media(Media),
    Text { media_type: Json, text: Text },
    Content(Vec<DocumentPart>),
}

#[derive(Debug, Clone)]
pub(crate) struct DocumentPart {
    pub content: DocumentPartContent,
    pub cache_control: Option<Json>,
}

#[derive(Debug, Clone)]
pub(crate) enum DocumentPartContent {
    Text {
        text: Text,
        citations: Option<Json>,
    },
    Image {
        image: Media,
        transformations: Option<Json>,
    },
}

#[derive(Debug, Clone)]
pub(crate) enum AssistantItem {
    Message(Vec<AssistantPart>),
    /// Signed reasoning stays in its sidecar.
    Reasoning {
        id: Option<Json>,
        summary: Option<Vec<Text>>,
        content: Option<Vec<Text>>,
    },
    Call(Call),
}

#[derive(Debug, Clone)]
pub(crate) enum AssistantPart {
    Text(Text),
    Refusal(Text),
}

#[derive(Debug, Clone)]
pub(crate) struct Call {
    /// Known of every call once `assign_call_ids` has run.
    pub call_id: Option<String>,
    pub name: String,
    pub namespace: Option<String>,
    pub input: CallInput,
}

#[derive(Debug, Clone)]
pub(crate) enum CallInput {
    /// The arguments as written, malformed ones too.
    Function(Option<String>),
    Custom(Text),
}

impl Call {
    pub(crate) fn kind(&self) -> ToolKind {
        match self.input {
            CallInput::Function(_) => ToolKind::Function,
            CallInput::Custom(_) => ToolKind::Custom,
        }
    }

    pub(crate) fn selector(&self) -> ToolSelector {
        ToolSelector {
            kind: self.kind(),
            name: self.name.clone(),
            namespace: self.namespace.clone(),
        }
    }
}
