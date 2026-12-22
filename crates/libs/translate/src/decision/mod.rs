//! Port of `decision`: requests and answers between the decision APIs of
//! TypeSafe (System One), OpenAI and Gemini.
//!
//! A request carries evidence and typed questions about it. Between two APIs
//! it goes through [`DecisionRequest`]; an upstream of the client's own API
//! gets the body as the client sent it, apart from the model.

mod gemini;
mod openai;
mod systemone;

use std::fmt;

use floway_json::{Json, JsonNumber, JsonObject, ObjectExt, SpilledTextError, is_array_index, js_number_string};
use floway_protocols::decision::DecisionProtocol;
pub use systemone::parse_system_one_multipart_request;

/// What is wrong with a request or an answer, or why an API cannot express it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct DecisionError(pub String);

impl From<SpilledTextError> for DecisionError {
    fn from(error: SpilledTextError) -> Self {
        Self(error.to_string())
    }
}

type Result<T> = std::result::Result<T, DecisionError>;

fn fail<T>(message: impl Into<String>) -> Result<T> {
    Err(DecisionError(message.into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Image,
    Audio,
    Video,
    Document,
}

impl MediaKind {
    const ALL: [Self; 4] = [Self::Image, Self::Audio, Self::Video, Self::Document];

    fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Document => "document",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum MediaSource {
    /// Base64, a text.
    Data {
        data: Json,
        mime_type: String,
    },
    Uri(String),
}

#[derive(Debug, Clone, PartialEq)]
struct Media {
    kind: MediaKind,
    source: MediaSource,
}

#[derive(Debug, Clone, PartialEq)]
enum Part {
    Text(String),
    /// An object or an array.
    Json(Json),
    Media(Media),
}

/// The evidence, or what a question asks.
#[derive(Debug, Clone, PartialEq)]
enum Content {
    /// A text.
    Text(Json),
    /// An object or an array, and the images that System One's references in
    /// evidence stand for.
    Json {
        value: Json,
        images: Vec<Media>,
    },
    Parts(Vec<Part>),
}

impl Content {
    /// `stateParts`: the parts that may be media.
    fn media(&self) -> impl Iterator<Item = (usize, &Media)> {
        let (parts, images): (&[Part], &[Media]) = match self {
            Self::Text(_) => (&[], &[]),
            Self::Json { images, .. } => (&[], images),
            Self::Parts(parts) => (parts, &[]),
        };
        let of_parts = parts.iter().enumerate().filter_map(|(index, part)| match part {
            Part::Media(media) => Some((index, media)),
            Part::Text(_) | Part::Json(_) => None,
        });
        of_parts.chain(images.iter().enumerate())
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ChoiceOption {
    /// A text or, from OpenAI, a boolean, which is not the text of its name.
    value: Json,
    description: Option<Json>,
}

#[derive(Debug, Clone, PartialEq)]
struct ScoreLevel {
    label: Json,
    description: Option<Json>,
}

impl ScoreLevel {
    /// `levelEntry`: the level where an API describes it in one value.
    fn entry(&self) -> Json {
        match &self.description {
            None => self.label.clone(),
            Some(description) => floway_json::json!({ "label": &self.label, "description": description }),
        }
    }
}

/// What makes an answer yes and what makes it no.
#[derive(Debug, Clone, PartialEq)]
struct NoulCriteria {
    yes: Option<Json>,
    no: Option<Json>,
}

/// Descriptions are a text, an object or an array.
#[derive(Debug, Clone, PartialEq)]
enum Criteria {
    Noul(Option<NoulCriteria>),
    Choice(Vec<ChoiceOption>),
    /// From the lowest to the highest.
    Score(Vec<ScoreLevel>),
}

#[derive(Debug, Clone, PartialEq)]
struct Question {
    name: String,
    /// A question may say everything in its criteria.
    instructions: Option<Content>,
    criteria: Criteria,
}

/// `CanonicalDecisionRequest`.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionRequest {
    pub source: DecisionProtocol,
    pub model: String,
    /// The body as the client sent it.
    pub raw: JsonObject,
    state: Content,
    questions: Vec<Question>,
    /// The first question that refers to an image where only System One can,
    /// and the reference.
    /// <https://docs.typesafe.ai/images>
    uncarried_asset: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
struct LevelProbability {
    level: f64,
    label: Option<Json>,
    probability: JsonNumber,
}

/// Numbers keep the upstream's spelling.
#[derive(Debug, Clone, PartialEq)]
enum Verdict {
    /// The probability of yes.
    Noul(JsonNumber),
    Choice {
        /// A text or a boolean, as in [`ChoiceOption`].
        choice: Json,
        confidence: JsonNumber,
        probabilities: Vec<(Json, JsonNumber)>,
    },
    Score {
        score: JsonNumber,
        confidence: JsonNumber,
        /// The description of each level by its number.
        legend: Option<JsonObject>,
        probabilities: Vec<LevelProbability>,
    },
    Refusal,
}

#[derive(Debug, Clone, PartialEq)]
struct Answer {
    name: String,
    verdict: Verdict,
}

/// The upstream's input policy rejected the prompt, so nothing was answered.
/// <https://aistudio.google.com/api-reference/decisions#Resource:PromptFeedback>
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    reason: String,
    message: Option<String>,
}

impl fmt::Display for Blocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)?;
        match &self.message {
            Some(message) => write!(f, ": {message}"),
            None => Ok(()),
        }
    }
}

/// The cached and cache-writing tokens are part of the input tokens.
/// <https://developers.openai.com/api/reference/resources/decisions/methods/create>
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DecisionUsage {
    pub input_tokens: Option<f64>,
    pub cached_tokens: Option<f64>,
    pub cache_write_tokens: Option<f64>,
    pub output_tokens: Option<f64>,
}

/// `CanonicalDecisionResponse`.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionResponse {
    /// The body as the upstream sent it.
    pub raw: JsonObject,
    pub usage: DecisionUsage,
    model: Option<String>,
    answers: Vec<Answer>,
    blocked: Option<Blocked>,
}

/// OpenAI's bounds, which hold for System One too.
/// <https://developers.openai.com/api/reference/resources/decisions/methods/create>
const CHOICE_OPTIONS: (usize, usize) = (2, 255);
const SCORE_LEVELS: (usize, usize) = (2, 10);

fn is_text(value: &Json) -> bool {
    value.as_str().is_some()
}

fn is_structure(value: &Json) -> bool {
    value.as_object().is_some() || value.as_array().is_some()
}

fn required_text<'j>(value: Option<&'j Json>, field: &str) -> Result<&'j str> {
    match value.and_then(Json::as_str) {
        Some(value) if !value.is_empty() => Ok(value),
        _ => fail(format!("{field} must be a non-empty string")),
    }
}

fn optional_text<'j>(value: Option<&'j Json>, field: &str) -> Result<Option<&'j Json>> {
    match value {
        Some(value) if !is_text(value) => fail(format!("{field} must be a string")),
        value => Ok(value),
    }
}

fn finite_number(value: Option<&Json>, field: &str) -> Result<JsonNumber> {
    let number = value.and_then(Json::as_number);
    match number.filter(|number| number.as_finite().is_some()) {
        Some(number) => Ok(number.clone()),
        None => fail(format!("{field} must be a finite number")),
    }
}

fn check_count(count: usize, (min, max): (usize, usize), field: &str, unit: &str) -> Result<()> {
    match (min..=max).contains(&count) {
        true => Ok(()),
        false => fail(format!("{field} must have {min}-{max} {unit}")),
    }
}

/// A value inside an error message, as `JSON.stringify` puts it there.
fn quoted(value: Option<&Json>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(value) => value.stringify().unwrap_or_else(|error| error.to_string()),
    }
}

fn quote(text: &str) -> String {
    quoted(Some(&text.into()))
}

/// The place of a key in a JavaScript object: array indices come first, in
/// their order.
fn key_order(key: &str) -> u64 {
    let index = key.parse().ok().filter(|_| is_array_index(key));
    index.unwrap_or(u64::MAX)
}

/// `Object.entries(object)`.
fn entries(object: &JsonObject) -> Vec<(&String, &Json)> {
    let mut entries: Vec<_> = object.iter().collect();
    entries.sort_by_key(|(key, _)| key_order(key));
    entries
}

/// `Object.fromEntries(entries)`.
fn from_entries(entries: impl IntoIterator<Item = (String, Json)>) -> JsonObject {
    let mut object: JsonObject = entries.into_iter().collect();
    object.sort_by(|left, _, right, _| key_order(left).cmp(&key_order(right)));
    object
}

fn unsupported_fields(body: &JsonObject, supported: &[&str], api: &str) -> Result<()> {
    let keys = entries(body).into_iter().map(|(key, _)| key.as_str());
    let unsupported: Vec<&str> = keys.filter(|key| !supported.contains(key)).collect();
    match unsupported.is_empty() {
        true => Ok(()),
        false => fail(format!("{api} does not support {}", unsupported.join(", "))),
    }
}

/// The questions or the answers of an API that keys them by name.
fn by_name<'j>(value: Option<&'j Json>, field: &str) -> Result<Vec<(&'j String, &'j Json)>> {
    match value.and_then(Json::as_object) {
        Some(named) => Ok(entries(named)),
        None => fail(format!("{field} must be an object keyed by question name")),
    }
}

/// The text of a [`ChoiceOption::value`].
fn option_key(value: &Json) -> String {
    match value.as_bool() {
        Some(value) => value.to_string(),
        None => value.as_str().unwrap_or_default().to_owned(),
    }
}

/// `String(level)`.
fn level_key(level: f64) -> String {
    js_number_string(level).unwrap_or_else(|| "NaN".to_owned())
}

/// The first two options that would share a key, if any do.
fn check_option_keys(question: &str, options: &[ChoiceOption], label: &str) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    match options.iter().all(|option| seen.insert(option_key(&option.value))) {
        true => Ok(()),
        false => fail(format!(
            "choice question {question} has values that collapse to the same {label}"
        )),
    }
}

/// `parseDecisionRequest`.
pub fn parse_decision_request(source: DecisionProtocol, body: &Json) -> Result<DecisionRequest> {
    let Some(raw) = body.as_object() else {
        return fail("Decision request body must be an object");
    };
    let model = required_text(raw.get("model"), "model")?.to_owned();
    let (state, questions) = match source {
        DecisionProtocol::TypesafeSystemone => {
            let (state, questions, uncarried_asset) = systemone::read_request(raw)?;
            return Ok(DecisionRequest {
                source,
                model,
                raw: raw.clone(),
                state,
                questions,
                uncarried_asset,
            });
        }
        DecisionProtocol::OpenAIDecisions => openai::read_request(raw)?,
        DecisionProtocol::GeminiDecisions => gemini::read_request(raw)?,
    };
    Ok(DecisionRequest {
        source,
        model,
        raw: raw.clone(),
        state,
        questions,
        uncarried_asset: None,
    })
}

impl DecisionRequest {
    fn check(&self, target: DecisionProtocol) -> Result<()> {
        if target == self.source {
            return Ok(());
        }
        if let Some((question, reference)) = &self.uncarried_asset {
            let reference = quote(reference);
            return fail(format!(
                "question {question} references the image asset {reference}, which only System One can express"
            ));
        }
        match target {
            DecisionProtocol::TypesafeSystemone => systemone::check_request(self),
            DecisionProtocol::OpenAIDecisions => openai::check_request(self),
            DecisionProtocol::GeminiDecisions => gemini::check_request(self),
        }
    }

    /// `decisionRequestIncompatibility`: why an upstream of `target` cannot
    /// take the request, if it cannot.
    pub fn incompatibility(&self, target: DecisionProtocol) -> Option<String> {
        self.check(target).err().map(|error| error.0)
    }

    /// `serializeDecisionRequest`: the body for an upstream of `target`.
    pub fn serialize(&self, target: DecisionProtocol, model: &str) -> Result<JsonObject> {
        self.check(target)?;
        if target == self.source {
            let mut body = self.raw.clone();
            body.set("model", model);
            return Ok(body);
        }
        match target {
            DecisionProtocol::TypesafeSystemone => systemone::write_request(self, model),
            DecisionProtocol::OpenAIDecisions => openai::write_request(self, model),
            DecisionProtocol::GeminiDecisions => gemini::write_request(self, model),
        }
    }
}

/// `parseDecisionResponse`.
pub fn parse_decision_response(protocol: DecisionProtocol, body: &JsonObject) -> Result<DecisionResponse> {
    let usage = body.get("usage").filter(|usage| usage.as_object().is_some());
    let usage = usage.map(|usage| match protocol {
        DecisionProtocol::GeminiDecisions => gemini::read_usage(usage),
        _ => openai::read_usage(usage),
    });
    let mut response = DecisionResponse {
        raw: body.clone(),
        usage: usage.unwrap_or_default(),
        model: None,
        answers: Vec::new(),
        blocked: None,
    };
    if protocol != DecisionProtocol::GeminiDecisions {
        response.model = body.get("model").and_then(Json::as_str).map(str::to_owned);
    }
    match protocol {
        DecisionProtocol::TypesafeSystemone => response.answers = systemone::read_answers(body)?,
        DecisionProtocol::OpenAIDecisions => response.answers = openai::read_answers(body)?,
        DecisionProtocol::GeminiDecisions => match gemini::read_blocked(body)? {
            Some(blocked) => response.blocked = Some(blocked),
            None => response.answers = gemini::read_answers(body)?,
        },
    }
    Ok(response)
}

impl DecisionResponse {
    /// Why nothing was answered, if the upstream's input policy rejected the
    /// prompt.
    pub fn blocked(&self) -> Option<&Blocked> {
        self.blocked.as_ref()
    }

    /// `renderDecisionResponse`: the answer for a client of `target`.
    pub fn render(&self, target: DecisionProtocol) -> Result<JsonObject> {
        let refuse = |blocked: &Blocked, api: &str| {
            fail(format!(
                "the upstream blocked the prompt under its input policy ({blocked}), which {api} cannot express"
            ))
        };
        match (target, &self.blocked) {
            (DecisionProtocol::TypesafeSystemone, None) => systemone::write_response(self),
            (DecisionProtocol::OpenAIDecisions, None) => Ok(openai::write_response(self)),
            (DecisionProtocol::GeminiDecisions, None) => gemini::write_response(self),
            (DecisionProtocol::TypesafeSystemone, Some(blocked)) => refuse(blocked, "System One"),
            (DecisionProtocol::OpenAIDecisions, Some(blocked)) => refuse(blocked, "OpenAI Decisions"),
            (DecisionProtocol::GeminiDecisions, Some(blocked)) => Ok(gemini::write_blocked(self, blocked)),
        }
    }
}
