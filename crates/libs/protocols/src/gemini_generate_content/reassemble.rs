//! Port of `gemini-generate-content/reassemble.ts`.

use std::collections::BTreeMap;

use floway_json::{Json, JsonObject, ObjectExt as _, json};

use super::is_terminal_finish_reason;
use super::{CANDIDATE_KEYS, MISSING_TERMINAL_MESSAGE, RESULT_KEYS, candidates_of, is_error_event};
use crate::common::{Extras, interpolate};

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum GenerateContentStreamError {
    #[error("{message}")]
    Upstream { message: String, event: Json },
    #[error("{MISSING_TERMINAL_MESSAGE}")]
    MissingTerminal,
}

/// The parts of a content, where consecutive plain texts become one part.
#[derive(Debug, Default)]
pub struct Parts(Vec<Part>);

#[derive(Debug)]
struct Part {
    fields: JsonObject,
    /// The text of a mergeable part; `fields` holds its place.
    text: Option<String>,
}

impl Parts {
    /// Adds `part`, or its text to the last part, and returns that part's
    /// position.
    pub fn append(&mut self, part: &Json) -> usize {
        let fields = part.as_object().cloned().unwrap_or_default();
        let mergeable = fields
            .iter()
            .all(|(key, value)| key == "text" || key == "thought" && value.as_bool() == Some(false));
        let text = fields.get("text").and_then(Json::as_str).filter(|_| mergeable);
        match (self.0.last_mut().and_then(|last| last.text.as_mut()), text) {
            (Some(joined), Some(text)) => joined.push_str(text),
            (_, text) => {
                let text = text.map(str::to_owned);
                self.0.push(Part { fields, text });
            }
        }
        self.0.len() - 1
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn to_json(&self) -> Json {
        let part = |part: &Part| {
            let mut fields = part.fields.clone();
            if let Some(text) = &part.text {
                fields.set("text", text.as_str());
            }
            Json::from(fields)
        };
        Json::array(self.0.iter().map(part).collect())
    }
}

/// Streaming `logprobsResult` chunks carry per-chunk token deltas and partial
/// sums.
/// <https://github.com/googleapis/python-genai/blob/bbdca2a0d4aff88e4643ee431d7a01bed6e333b6/google/genai/tests/models/test_gc_continuation_token.py#L737-L864>
pub fn merge_logprobs_result(earlier: Option<&Json>, later: Option<&Json>) -> Option<Json> {
    let Some(later) = later else { return earlier.cloned() };
    let both = |key: &str| [earlier.and_then(|earlier| earlier.get(key)), later.get(key)];
    let list = |key: &str| {
        let lists = both(key);
        lists.iter().any(Option::is_some).then(|| {
            let items = lists.into_iter().flatten().filter_map(Json::as_array).flatten();
            Json::array(items.cloned().collect())
        })
    };
    let sums = both("logProbabilitySum");
    let sum = sums
        .iter()
        .any(Option::is_some)
        .then(|| sums.into_iter().flatten().filter_map(Json::as_f64).sum::<f64>());
    Some(json!({
        "chosenCandidates"?: list("chosenCandidates"),
        "topCandidates"?: list("topCandidates"),
        "logProbabilitySum"?: sum,
    }))
}

#[derive(Debug)]
struct Candidate {
    /// `content` holds the place of `role` and `parts`.
    fields: JsonObject,
    /// `role`, once there is a content.
    content: Option<JsonObject>,
    parts: Parts,
    extras: Extras,
}

impl Candidate {
    fn new(index: u64) -> Self {
        Self {
            fields: floway_json::json_object! { "index": index },
            content: None,
            parts: Parts::default(),
            extras: Extras::default(),
        }
    }

    fn accept(&mut self, incoming: &Json) {
        if let Some(content) = incoming.get("content") {
            let current = self
                .content
                .get_or_insert_with(|| floway_json::json_object! { "parts": Json::Null });
            if let Some(role) = content.get("role") {
                current.set("role", role);
            }
            for part in content.get("parts").and_then(Json::as_array).unwrap_or_default() {
                self.parts.append(part);
            }
            self.fields.set("content", Json::Null);
        }
        for (key, value) in incoming.as_object().into_iter().flatten() {
            if !matches!(key.as_str(), "content" | "finishReason" | "logprobsResult") {
                self.fields.set(key, value);
            }
        }
        let logprobs = merge_logprobs_result(self.fields.get("logprobsResult"), incoming.get("logprobsResult"));
        if let Some(logprobs) = logprobs {
            self.fields.set("logprobsResult", logprobs);
        }
        if let Some(reason) = incoming.get("finishReason")
            && (is_terminal_finish_reason(Some(reason)) || !is_terminal_finish_reason(self.fields.get("finishReason")))
        {
            self.fields.set("finishReason", reason);
        }
        self.extras.capture(incoming, CANDIDATE_KEYS);
    }

    fn result(&self) -> Json {
        let mut candidate = self.fields.clone();
        if let Some(content) = &self.content {
            let mut content = content.clone();
            content.set("parts", self.parts.to_json());
            candidate.set("content", content);
        }
        self.extras.write_to(&mut candidate);
        candidate.into()
    }
}

#[derive(Debug, Default)]
pub struct GenerateContentAccumulator {
    candidates: BTreeMap<u64, Candidate>,
    fields: JsonObject,
    extras: Extras,
}

impl GenerateContentAccumulator {
    pub fn accept(&mut self, event: &Json) -> Result<(), GenerateContentStreamError> {
        if let Some(error) = event.get("error").filter(|_| is_error_event(event)) {
            return Err(GenerateContentStreamError::Upstream {
                message: format!(
                    "{}: {}",
                    interpolate(error.get("status")),
                    interpolate(error.get("message"))
                ),
                event: event.clone(),
            });
        }
        for (index, candidate) in candidates_of(event) {
            self.candidates
                .entry(index)
                .or_insert_with(|| Candidate::new(index))
                .accept(candidate);
        }
        for (key, value) in event.as_object().into_iter().flatten() {
            if key != "candidates" {
                self.fields.set(key, value);
            }
        }
        self.extras.capture(event, RESULT_KEYS);
        Ok(())
    }

    pub fn candidate(&self, index: u64) -> Option<Json> {
        self.candidates.get(&index).map(Candidate::result)
    }

    pub fn result(&self) -> Json {
        let mut result = self.fields.clone();
        if !self.candidates.is_empty() {
            let candidates: Vec<_> = self.candidates.values().map(Candidate::result).collect();
            result.set("candidates", candidates);
        }
        self.extras.write_to(&mut result);
        result.into()
    }
}
