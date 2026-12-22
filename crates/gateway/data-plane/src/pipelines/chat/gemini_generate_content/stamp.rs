//! Port of the `stamp-affinity-egress` stage.
//!
//! A signature may come after the part it is of. Clients keep the one that a
//! part started with, so an event waits for the one after it, and the
//! signature moves back where it belongs. Within an event an element has one
//! signature, on the first of its parts with content.
//!
//! Saying it twice, first Floway's and then the upstream's, is no way out:
//! Vercel and Google ADK keep what a streamed function call started with, and
//! LangChain concatenates both.
//!
//! - <https://github.com/vercel/ai/blob/2c080eae3da9294d992cae5df22c2d7e1d38b571/packages/google/src/google-language-model.ts#L638-L668>
//! - <https://github.com/google/adk-js/blob/ca2209b68c2fee3c84ea7d90e050ca2fe9951193/core/src/utils/streaming_utils.ts#L201-L215>
//! - <https://github.com/langchain-ai/langchain/blob/7bf8fe22163e5dadce365169e2df6b91233de9c4/libs/core/langchain_core/utils/_merge.py#L6-L70>
//! - <https://github.com/googleapis/go-genai/blob/dc282483e1a68eaeb64faa9fa9877dd4a7ad1887/chats.go#L49-L75>

use std::collections::BTreeSet;

use anyhow::Result;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_json::{Json, JsonObject, ObjectExt};
use floway_protocols::common::Extras;
use floway_protocols::gemini_generate_content::{CANDIDATE_KEYS, RESULT_KEYS, is_error_event, merge_logprobs_result};
use floway_upstream_runtime::StreamFailure;

use super::affinity::{SIGNATURE, has_content};
use crate::pipelines::chat::affinity::AffinityIdentity;
use crate::pipelines::common::{Services, Transform};

const FIELD: &str = "thoughtSignature";

struct Candidate {
    /// With an empty place for the parts.
    fields: JsonObject,
    index: u64,
    parts: Option<Vec<JsonObject>>,
    /// All it had moved to its neighbour.
    is_removed: bool,
}

struct Event {
    /// With an empty place for the candidates.
    fields: JsonObject,
    candidates: Option<Vec<Candidate>>,
    /// All it said moved to its neighbour.
    is_suppressed: bool,
}

fn is_signed(part: &JsonObject) -> bool {
    part.contains_key(FIELD)
}

impl Candidate {
    fn read(candidate: &Json) -> Self {
        let mut fields = candidate.as_object().cloned().unwrap_or_default();
        let index = fields.get("index").and_then(Json::as_index).unwrap_or_default();
        if fields.get("index").is_none_or(Json::is_null) {
            fields.set("index", 0_u64);
        }
        let content = fields.get_mut("content").and_then(Json::as_object_mut);
        let parts = content.and_then(|content| {
            let parts = content.get_mut("parts")?.as_array_mut().map(std::mem::take)?;
            Some(
                parts
                    .into_iter()
                    .map(|part| part.as_object().cloned().unwrap_or_default()),
            )
        });
        Self {
            index,
            parts: parts.map(Iterator::collect),
            fields,
            is_removed: false,
        }
    }

    fn content(&mut self) -> Option<&mut JsonObject> {
        self.fields.get_mut("content")?.as_object_mut()
    }

    fn is_finished(&self) -> bool {
        self.fields.contains_key("finishReason")
    }

    fn write(mut self) -> Json {
        if let Some(parts) = self.parts.take()
            && let Some(content) = self.content()
        {
            content.set("parts", parts.into_iter().map(Json::from).collect::<Vec<_>>());
        }
        self.fields.into()
    }
}

impl Event {
    /// `cloneGeminiGenerateContentEvent`.
    fn read(mut event: Json) -> Self {
        let mut fields = event.as_object_mut().map(std::mem::take).unwrap_or_default();
        let candidates = fields.shift_remove("candidates");
        let candidates = candidates.as_ref().and_then(Json::as_array).map(|candidates| {
            fields.set("candidates", Vec::new());
            candidates.iter().map(Candidate::read).collect()
        });
        Self {
            fields,
            candidates,
            is_suppressed: false,
        }
    }

    fn write(mut self) -> Json {
        if let Some(candidates) = self.candidates {
            let candidates = candidates.into_iter().map(Candidate::write);
            self.fields.set("candidates", candidates.collect::<Vec<_>>());
        }
        self.fields.into()
    }

    fn has_candidates(&self) -> bool {
        self.candidates
            .as_ref()
            .is_some_and(|candidates| !candidates.is_empty())
    }

    /// `clearEventMetadata`.
    fn clear(&mut self) {
        self.fields.retain(|name, _| name == "candidates");
    }

    fn drop_removed(&mut self) {
        if let Some(candidates) = &mut self.candidates {
            candidates.retain(|candidate| !candidate.is_removed);
        }
    }
}

/// `sameLogicalElement`: whether one part goes on where the other stopped.
fn is_same_element(left: &JsonObject, right: &JsonObject) -> bool {
    let is_thought = |part: &JsonObject| part.get("thought").and_then(Json::as_bool) == Some(true);
    if left.contains_key("text") || right.contains_key("text") {
        return left.contains_key("text") && right.contains_key("text") && is_thought(left) == is_thought(right);
    }
    let id = |part: &JsonObject| part.get("functionCall").and_then(|call| call.get("id")).cloned();
    let left = id(left);
    left.is_some() && left == id(right)
}

/// `logicalElementGroups`: the places of the parts of each element. Bare
/// signatures belong to the element before them, or the first one.
fn elements(parts: &[JsonObject]) -> Vec<Vec<usize>> {
    let mut elements = Vec::new();
    let mut element = Vec::new();
    let mut previous: Option<&JsonObject> = None;
    for (at, part) in parts.iter().enumerate() {
        if has_content(part) {
            if previous.is_some_and(|previous| !is_same_element(previous, part)) {
                elements.push(std::mem::take(&mut element));
            }
            element.push(at);
            previous = Some(part);
        } else if is_signed(part) {
            element.push(at);
        }
    }
    if !element.is_empty() {
        elements.push(element);
    }
    elements
}

fn first_filled(parts: &[JsonObject], element: &[usize]) -> Option<usize> {
    element.iter().copied().find(|at| has_content(&parts[*at]))
}

/// `firstElementIndexes`.
fn first_element(parts: &[JsonObject]) -> Vec<usize> {
    let mut elements = elements(parts).into_iter();
    elements
        .find(|element| first_filled(parts, element).is_some())
        .unwrap_or_default()
}

/// `firstContentIndexOfLastElement`.
fn start_of_last_element(parts: &[JsonObject]) -> Option<usize> {
    let elements = elements(parts);
    elements.iter().rev().find_map(|element| first_filled(parts, element))
}

fn is_filled(parts: &[JsonObject]) -> bool {
    parts.iter().any(has_content)
}

/// `normalizeElementSignatures`: one signature for each element, the last of
/// them.
fn normalize(parts: &mut Vec<JsonObject>) {
    let was_signed: Vec<_> = parts.iter().map(is_signed).collect();
    for element in elements(parts) {
        let target = first_filled(parts, &element).or(element.last().copied());
        let signatures = element.iter().filter_map(|at| parts[*at].shift_remove(FIELD));
        if let (Some(signature), Some(target)) = (signatures.last(), target) {
            parts[target].set(FIELD, signature);
        }
    }
    let mut was_signed = was_signed.into_iter();
    parts.retain(|part| !was_signed.next().unwrap_or_default() || has_content(part) || is_signed(part));
}

/// `mergeCandidateExtras`. `into_later` tells which of both gets them.
fn merge_extras(earlier: &mut Candidate, later: &mut Candidate, into_later: bool) {
    let mut extras = Extras::default();
    for candidate in [&*earlier, &*later] {
        extras.capture(&candidate.fields.clone().into(), CANDIDATE_KEYS);
    }
    let logprobs = merge_logprobs_result(earlier.fields.get("logprobsResult"), later.fields.get("logprobsResult"));
    let target = &mut if into_later { later } else { earlier }.fields;
    target.retain(|name, _| CANDIDATE_KEYS.contains(&name.as_str()));
    extras.write_to(target);
    if let Some(logprobs) = logprobs {
        target.set("logprobsResult", logprobs);
    }
}

fn role(candidate: &mut Candidate) -> Option<Json> {
    candidate.content()?.get("role").cloned()
}

/// `relocateSignatureOnlyForward`: signatures that came before their part.
fn relocate_forward(current: &mut Candidate, next: &mut Candidate) {
    if current.is_finished() {
        return;
    }
    let (Some(parts), Some(next_parts)) = (&mut current.parts, &mut next.parts) else {
        return;
    };
    let signature = parts.iter().find_map(|part| part.get(FIELD).cloned());
    let target = first_filled(next_parts, &first_element(next_parts));
    let (Some(signature), Some(target)) = (signature.filter(|_| !is_filled(parts)), target) else {
        return;
    };
    let target = &mut next_parts[target];
    if target.get(FIELD).is_none_or(Json::is_null) {
        target.set(FIELD, signature);
    }
    parts.retain(|part| !is_signed(part));
    if parts.is_empty() {
        current.is_removed = true;
        merge_extras(current, next, true);
        if let (None, Some(role)) = (role(next), role(current))
            && let Some(content) = next.content()
        {
            content.set("role", role);
        }
    }
}

/// `relocateSignatureOnlyBackward`: a signature that came after its part.
fn relocate_backward(current: &mut Candidate, next: &mut Candidate) {
    if current.is_finished() {
        return;
    }
    let (Some(parts), Some(next_parts)) = (&mut current.parts, &mut next.parts) else {
        return;
    };
    if is_filled(next_parts) {
        return;
    }
    let Some(target) = start_of_last_element(parts) else {
        return;
    };
    let Some(at) = next_parts.iter().position(is_signed) else {
        return;
    };
    let signature = next_parts.remove(at).shift_remove(FIELD).unwrap_or_default();
    parts[target].set(FIELD, signature);
    if next_parts.is_empty() {
        next.is_removed = true;
        merge_extras(current, next, false);
        if let Some(role) = role(next)
            && let Some(content) = current.content()
        {
            content.set("role", role);
        }
        if let Some(reason) = next.fields.shift_remove("finishReason") {
            current.fields.set("finishReason", reason);
        }
    }
}

/// `relocateContinuationSignature`: the signature of an element that goes on
/// in the next event.
fn relocate_continued(current: &mut Candidate, next: &mut Candidate) {
    if current.is_finished() {
        return;
    }
    let (Some(parts), Some(next_parts)) = (&mut current.parts, &mut next.parts) else {
        return;
    };
    let next_part = next_parts.iter_mut().find(|part| has_content(part));
    if let (Some(target), Some(next_part)) = (start_of_last_element(parts), next_part)
        && is_same_element(&parts[target], next_part)
        && let Some(signature) = next_part.shift_remove(FIELD)
    {
        parts[target].set(FIELD, signature);
    }
}

/// `mergeEventMetadata`: what two events said of the response becomes what one
/// of them says. `into_later` tells which one.
fn merge_events(earlier: &mut Event, later: &mut Event, into_later: bool) {
    let mut extras = Extras::default();
    for event in [&*earlier, &*later] {
        extras.capture(&event.fields.clone().into(), RESULT_KEYS);
    }
    let known = RESULT_KEYS.iter().filter(|name| **name != "candidates");
    let known = known.filter_map(|name| {
        let latest = later.fields.get(*name).filter(|value| !value.is_null());
        Some((*name, latest.or(earlier.fields.get(*name))?.clone()))
    });
    let known: Vec<_> = known.collect();
    let target = if into_later { &mut *later } else { &mut *earlier };
    target.clear();
    for (name, value) in known {
        target.fields.set(name, value);
    }
    extras.write_to(&mut target.fields);
    let emptied = if into_later { earlier } else { later };
    emptied.clear();
    emptied.is_suppressed = true;
}

/// `wrapGeminiGenerateContentAffinityEgress`.
pub struct Stamp {
    services: Services,
    identity: AffinityIdentity,
    /// The candidates that already carry where they came from.
    anchored: BTreeSet<u64>,
    pending: Option<Event>,
    is_over: bool,
}

impl Stamp {
    pub fn new(services: &Services, candidate: &GatewayModelCandidate) -> Self {
        Self {
            services: services.clone(),
            identity: AffinityIdentity::of(candidate),
            anchored: BTreeSet::new(),
            pending: None,
            is_over: false,
        }
    }

    fn wrap(&self, value: Option<&str>) -> Result<String> {
        self.services.chat().affinity.wrap(value, &self.identity, SIGNATURE)
    }

    fn candidate(&mut self, candidate: &mut Candidate, next: Option<&mut Event>, is_last: bool) -> Result<()> {
        let Some(parts) = &mut candidate.parts else {
            return Ok(());
        };
        normalize(parts);
        let has_next = next.is_some();
        let index = candidate.index;
        let mut next = next.and_then(|next| {
            let mut candidates = next.candidates.iter_mut().flatten();
            candidates.find(|next| next.index == index && next.parts.is_some())
        });
        if let Some(next) = next.as_deref_mut() {
            next.parts.as_mut().map(normalize);
            relocate_forward(candidate, next);
            relocate_backward(candidate, next);
            relocate_continued(candidate, next);
        }
        let is_finished = candidate.is_finished();
        let Some(parts) = &mut candidate.parts else {
            return Ok(());
        };

        let first = first_element(parts);
        let filled = |at: &&usize| has_content(&parts[**at]);
        let (start, end) = (first.iter().find(filled).copied(), first.iter().rfind(filled).copied());
        let has_signature = if first.is_empty() {
            parts.iter().any(is_signed)
        } else {
            first.iter().any(|at| is_signed(&parts[*at]))
        };
        let is_closed = end.is_some_and(|end| is_filled(&parts[end + 1..]))
            || is_finished
            || match &next {
                None => has_next || is_last,
                Some(next) => {
                    let next_part = next.parts.iter().flatten().find(|part| has_content(part));
                    match next_part {
                        None => !next.is_removed,
                        Some(next_part) => !end.is_some_and(|end| is_same_element(&parts[end], next_part)),
                    }
                }
            };

        for part in parts.iter_mut().filter(|part| is_signed(part)) {
            let signature = self.wrap(part.get(FIELD).and_then(Json::as_str))?;
            part.set(FIELD, signature);
        }
        if self.anchored.contains(&index) {
            return Ok(());
        }
        if !has_signature {
            match start {
                Some(start) if is_closed => parts[start].set(FIELD, self.wrap(None)?),
                _ if is_finished => {
                    let mut part = JsonObject::new();
                    part.set(FIELD, self.wrap(None)?);
                    parts.push(part);
                }
                _ => return Ok(()),
            }
        }
        self.anchored.insert(index);
        Ok(())
    }

    /// `wrapGeminiGenerateContentEventAffinity`. `is_last` events end a stream
    /// that did not break off.
    fn event(
        &mut self,
        mut current: Event,
        mut next: Option<&mut Event>,
        is_last: bool,
        out: &mut Vec<Json>,
    ) -> Result<()> {
        let had_candidates = current.has_candidates();
        let next_had_candidates = next.as_ref().is_some_and(|next| next.has_candidates());
        for candidate in current.candidates.iter_mut().flatten() {
            self.candidate(candidate, next.as_deref_mut(), is_last)?;
        }
        current.drop_removed();
        if let Some(next) = next {
            next.drop_removed();
            let is_emptied = had_candidates && !current.has_candidates();
            let is_next_emptied = next_had_candidates && !next.has_candidates();
            if is_emptied != is_next_emptied {
                merge_events(&mut current, next, is_emptied);
            }
        }
        if !current.is_suppressed {
            out.push(current.write());
        }
        Ok(())
    }

    fn flush(&mut self, is_last: bool, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        match self.pending.take() {
            Some(pending) => self.event(pending, None, is_last, out).map_err(StreamFailure::Internal),
            None => Ok(()),
        }
    }
}

impl Transform for Stamp {
    fn event(&mut self, event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        if is_error_event(&event) {
            self.flush(false, out)?;
            self.is_over = true;
            out.push(event);
            return Ok(());
        }
        let mut next = Event::read(event);
        if let Some(pending) = self.pending.take() {
            self.event(pending, Some(&mut next), false, out)
                .map_err(StreamFailure::Internal)?;
        }
        self.pending = Some(next);
        Ok(())
    }

    fn end(&mut self, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        self.flush(true, out)
    }

    fn broke_off(&mut self, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        self.flush(false, out)
    }

    fn is_finished(&self) -> bool {
        self.is_over
    }
}
