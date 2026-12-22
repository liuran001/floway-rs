//! OpenAI Decisions: messages as evidence, questions and answers in lists.
//! <https://developers.openai.com/api/docs/guides/decisions>

use floway_json::{Json, JsonNumber, JsonObject, json, json_object};

use super::{
    Answer, CHOICE_OPTIONS, ChoiceOption, Content, Criteria, DecisionRequest, DecisionResponse, DecisionUsage,
    LevelProbability, Media, MediaKind, MediaSource, Part, Question, Result, SCORE_LEVELS, ScoreLevel, Verdict,
    check_count, fail, finite_number, from_entries, is_structure, is_text, level_key, optional_text, quoted,
    required_text, unsupported_fields,
};
use crate::shared::present;

/// A Base64 data URL, which may have parameters before `;base64`, or a URL.
/// <https://www.rfc-editor.org/rfc/rfc2397>
fn read_image_url(url: &str, field: &str) -> Result<MediaSource> {
    let Some(data_url) = url.strip_prefix("data:") else {
        return Ok(MediaSource::Uri(url.to_owned()));
    };
    let source = data_url.split_once(',').and_then(|(header, data)| {
        let (media_type, encoding) = header.rsplit_once(';')?;
        let is_base64 = encoding.eq_ignore_ascii_case("base64") && media_type.split(';').all(|part| !part.is_empty());
        let mime_type = media_type.split(';').next()?.to_owned();
        let data = data.into();
        is_base64.then_some(MediaSource::Data { data, mime_type })
    });
    match source {
        Some(source) => Ok(source),
        None => fail(format!("{field} must be a base64 data URL")),
    }
}

fn read_part(part: &Json, field: &str) -> Result<Part> {
    if part.as_object().is_none() {
        return fail(format!("{field} must be an object"));
    }
    match part.get("type").and_then(Json::as_str) {
        Some("input_text") => {
            let text = required_text(part.get("text"), &format!("{field}.text"))?;
            Ok(Part::Text(text.to_owned()))
        }
        Some("input_image") => {
            let is_detail = |detail: &Json| matches!(detail.as_str(), Some("low" | "high" | "auto" | "original"));
            if !present(part.get("detail")).is_none_or(is_detail) {
                return fail(format!("{field}.detail must be one of low, high, auto, original"));
            }
            let field = format!("{field}.image_url");
            let source = read_image_url(required_text(part.get("image_url"), &field)?, &field)?;
            let kind = MediaKind::Image;
            Ok(Part::Media(Media { kind, source }))
        }
        Some("input_json") => match part.get("data").filter(|data| is_structure(data)) {
            Some(data) => Ok(Part::Json(data.clone())),
            None => fail(format!("{field}.data must be an object or an array")),
        },
        _ => fail(format!("{field}.type {} is not supported", quoted(part.get("type")))),
    }
}

fn read_content(content: Option<&Json>, field: &str) -> Result<Content> {
    if let Some(text) = content.filter(|content| is_text(content)) {
        return Ok(Content::Text(text.clone()));
    }
    let parts = content.and_then(Json::as_array).filter(|parts| !parts.is_empty());
    let Some(parts) = parts else {
        return fail(format!("{field} must be a string or a non-empty array of parts"));
    };
    let parts = parts.iter().enumerate();
    let parts = parts.map(|(index, part)| read_part(part, &format!("{field}[{index}]")));
    Ok(Content::Parts(parts.collect::<Result<_>>()?))
}

/// The messages become one list of evidence, since System One has no turns.
fn read_input(input: &Json) -> Result<Content> {
    if is_text(input) {
        return Ok(Content::Text(input.clone()));
    }
    let Some(messages) = input.as_array().filter(|messages| !messages.is_empty()) else {
        return fail("input must be a string or a non-empty array");
    };
    let mut parts = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if message.as_object().is_none() {
            return fail(format!("input[{index}] must be an object"));
        }
        let role = message.get("role").and_then(Json::as_str);
        if !matches!(role, Some("user" | "developer" | "system" | "assistant")) {
            return fail(format!("input[{index}].role is not supported"));
        }
        match read_content(message.get("content"), &format!("input[{index}].content"))? {
            Content::Parts(more) => parts.extend(more),
            Content::Text(text) | Content::Json { value: text, .. } => {
                parts.push(Part::Text(text.as_str().unwrap_or_default().to_owned()));
            }
        }
    }
    // JSON alone keeps its structure.
    Ok(match parts.as_slice() {
        [Part::Json(value)] => Content::Json {
            value: value.clone(),
            images: Vec::new(),
        },
        _ => Content::Parts(parts),
    })
}

fn read_description(value: &Json, field: &str) -> Result<Option<Json>> {
    let description = optional_text(value.get("description"), &format!("{field}.description"))?;
    Ok(description.cloned())
}

/// `true` and `"true"` are two options.
fn read_option(value: &Json, field: &str) -> Result<ChoiceOption> {
    if value.as_object().is_none() {
        return fail(format!("{field} must be an object"));
    }
    Ok(ChoiceOption {
        value: read_option_value(value.get("value"), &format!("{field}.value"))?,
        description: read_description(value, field)?,
    })
}

fn read_option_value(value: Option<&Json>, field: &str) -> Result<Json> {
    match value.filter(|value| is_text(value) || value.as_bool().is_some()) {
        Some(value) => Ok(value.clone()),
        None => fail(format!("{field} must be a string or boolean")),
    }
}

fn read_level(value: &Json, field: &str) -> Result<ScoreLevel> {
    if value.as_object().is_none() {
        return fail(format!("{field} must be an object"));
    }
    Ok(ScoreLevel {
        label: required_text(value.get("label"), &format!("{field}.label"))?.into(),
        description: read_description(value, field)?,
    })
}

/// The items of the array under `field`.
fn read_items<T>(value: Option<&Json>, field: &str, read: impl Fn(&Json, &str) -> Result<T>) -> Result<Vec<T>> {
    let Some(items) = value.and_then(Json::as_array) else {
        return fail(format!("{field} must be an array"));
    };
    let items = items.iter().enumerate();
    items
        .map(|(index, item)| read(item, &format!("{field}[{index}]")))
        .collect()
}

fn read_question(value: &Json, field: &str) -> Result<Question> {
    if value.as_object().is_none() {
        return fail(format!("{field} must be an object"));
    }
    let name = required_text(value.get("name"), &format!("{field}.name"))?.to_owned();
    let instructions = read_content(value.get("instructions"), &format!("{field}.instructions"))?;
    let criteria = match value.get("type").and_then(Json::as_str) {
        Some("predicate") => Criteria::Noul(None),
        Some("choice") => {
            let field = format!("{field}.choices");
            let options = read_items(value.get("choices"), &field, read_option)?;
            check_count(options.len(), CHOICE_OPTIONS, &field, "entries")?;
            Criteria::Choice(options)
        }
        Some("score") => {
            let field = format!("{field}.levels");
            let levels = read_items(value.get("levels"), &field, read_level)?;
            check_count(levels.len(), SCORE_LEVELS, &field, "entries")?;
            Criteria::Score(levels)
        }
        _ => return fail(format!("{field}.type must be one of predicate, choice, score")),
    };
    Ok(Question {
        name,
        instructions: Some(instructions),
        criteria,
    })
}

pub(super) fn read_request(body: &JsonObject) -> Result<(Content, Vec<Question>)> {
    let supported = [
        "model",
        "input",
        "questions",
        // These reach an OpenAI upstream only.
        "prompt_cache_key",
        "prompt_cache_options",
        "safety_identifier",
    ];
    unsupported_fields(body, &supported, "OpenAI Decisions")?;
    let Some(input) = body.get("input") else {
        return fail("input is required");
    };
    let state = read_input(input)?;
    let questions = read_items(body.get("questions"), "questions", read_question)?;
    match questions.is_empty() {
        true => fail("questions must contain at least one question"),
        false => Ok((state, questions)),
    }
}

/// Whether a URL is one that OpenAI and Gemini fetch.
pub(super) fn is_http_url(url: &str) -> bool {
    let has_scheme = |scheme: &str| {
        let start = url.as_bytes().get(..scheme.len());
        start.is_some_and(|start| start.eq_ignore_ascii_case(scheme.as_bytes()))
    };
    has_scheme("http://") || has_scheme("https://")
}

pub(super) fn check_request(request: &DecisionRequest) -> Result<()> {
    for Question { name, criteria, .. } in &request.questions {
        match criteria {
            Criteria::Noul(Some(_)) => {
                return fail(format!(
                    "question {name} defines noul criteria, which OpenAI Decisions cannot express"
                ));
            }
            Criteria::Score(levels) if levels.len() > SCORE_LEVELS.1 => {
                let (count, max) = (levels.len(), SCORE_LEVELS.1);
                return fail(format!(
                    "score question {name} has {count} levels, and OpenAI Decisions allows at most {max}"
                ));
            }
            _ => {}
        }
    }
    for (index, media) in request.state.media() {
        if media.kind != MediaKind::Image {
            let kind = media.kind.as_str();
            return fail(format!("{kind} evidence cannot reach an OpenAI Decisions target"));
        }
        if matches!(&media.source, MediaSource::Uri(uri) if !is_http_url(uri)) {
            return fail(format!(
                "image {index} must be a base64 data URL or an HTTP(S) URL to reach an OpenAI Decisions target"
            ));
        }
    }
    Ok(())
}

fn write_image(media: &Media) -> Json {
    let url = match &media.source {
        MediaSource::Uri(uri) => uri.clone(),
        MediaSource::Data { data, mime_type } => {
            format!("data:{mime_type};base64,{}", data.as_str().unwrap_or_default())
        }
    };
    json!({ "type": "input_image", "image_url": url })
}

fn write_part(part: &Part) -> Json {
    match part {
        Part::Text(text) => json!({ "type": "input_text", "text": text.as_str() }),
        Part::Json(value) => json!({ "type": "input_json", "data": value }),
        Part::Media(media) => write_image(media),
    }
}

fn write_state(state: &Content) -> Json {
    let content = match state {
        Content::Text(text) => return text.clone(),
        Content::Json { value, images } if images.is_empty() => return value.clone(),
        Content::Json { value, images } => {
            let mut content: Vec<Json> = images.iter().map(write_image).collect();
            content.push(json!({ "type": "input_json", "data": value }));
            content
        }
        Content::Parts(parts) => parts.iter().map(write_part).collect(),
    };
    json!([json!({ "role": "user", "content": content })])
}

pub(super) fn write_request(request: &DecisionRequest, model: &str) -> Result<JsonObject> {
    let questions = request.questions.iter().map(|question| {
        let instructions = question.instructions.as_ref().map(|instructions| {
            Ok::<Json, super::DecisionError>(match instructions {
                Content::Text(text) => text.clone(),
                // OpenAI has no structured instructions.
                Content::Json { value, .. } => value.stringify()?.into(),
                Content::Parts(parts) => parts.iter().map(write_part).collect::<Vec<_>>().into(),
            })
        });
        let (kind, choices, levels) = match &question.criteria {
            Criteria::Noul(_) => ("predicate", None, None),
            Criteria::Choice(options) => {
                let options = options.iter();
                let options = options
                    .map(|option| json!({ "value": &option.value, "description"?: option.description.as_ref() }));
                ("choice", Some(options.collect::<Vec<_>>()), None)
            }
            Criteria::Score(levels) => {
                let levels = levels.iter();
                let levels =
                    levels.map(|level| json!({ "label": &level.label, "description"?: level.description.as_ref() }));
                ("score", None, Some(levels.collect::<Vec<_>>()))
            }
        };
        Ok(json!({
            "type": kind,
            "name": question.name.as_str(),
            "instructions"?: instructions.transpose()?,
            "choices"?: choices,
            "levels"?: levels,
        }))
    });
    Ok(json_object! {
        "model": model,
        "input": write_state(&request.state),
        "questions": questions.collect::<Result<Vec<_>>>()?,
    })
}

fn read_level_probability(entry: &Json, field: &str) -> Result<LevelProbability> {
    if entry.as_object().is_none() {
        return fail(format!("{field} must be an object"));
    }
    let level = entry.get("value").and_then(Json::as_number);
    let Some(level) = level.and_then(JsonNumber::as_finite) else {
        return fail(format!("{field}.value must be a number"));
    };
    let label = optional_text(entry.get("label"), &format!("{field}.label"))?;
    Ok(LevelProbability {
        level,
        label: label.cloned(),
        probability: finite_number(entry.get("probability"), &format!("{field}.probability"))?,
    })
}

fn read_option_probability(entry: &Json, field: &str) -> Result<(Json, JsonNumber)> {
    if entry.as_object().is_none() {
        return fail(format!("{field} must be an object"));
    }
    let option = read_option_value(entry.get("value"), &format!("{field}.value"))?;
    let probability = finite_number(entry.get("probability"), &format!("{field}.probability"))?;
    Ok((option, probability))
}

fn read_answer(entry: &Json, at: &str) -> Result<Answer> {
    if entry.as_object().is_none() {
        return fail(format!("{at} must be an object"));
    }
    let name = required_text(entry.get("name"), "answers[].name")?.to_owned();
    let field = |key: &str| format!("answers.{name}.{key}");
    let number = |key: &str| finite_number(entry.get(key), &field(key));
    let kind = entry.get("type").and_then(Json::as_str);
    let verdict = match kind {
        Some("refusal") => Verdict::Refusal,
        Some("predicate") => Verdict::Noul(number("probability")?),
        _ => {
            let confidence = number("confidence")?;
            let probabilities = entry.get("probabilities");
            match kind {
                Some("choice") => Verdict::Choice {
                    choice: read_option_value(entry.get("choice"), &field("choice"))?,
                    confidence,
                    probabilities: read_items(probabilities, &field("probabilities"), read_option_probability)?,
                },
                Some("score") => {
                    let probabilities = read_items(probabilities, &field("probabilities"), read_level_probability)?;
                    let legend = probabilities.iter();
                    let legend = legend.filter_map(|entry| Some((level_key(entry.level), entry.label.clone()?)));
                    let legend = from_entries(legend);
                    Verdict::Score {
                        score: number("score")?,
                        confidence,
                        legend: Some(legend).filter(|legend| !legend.is_empty()),
                        probabilities,
                    }
                }
                _ => return fail(format!("{at}.type {} is not supported", quoted(entry.get("type")))),
            }
        }
    };
    Ok(Answer { name, verdict })
}

pub(super) fn read_answers(body: &JsonObject) -> Result<Vec<Answer>> {
    read_items(body.get("answers"), "answers", read_answer)
}

/// The usage of an answer of OpenAI or System One.
pub(super) fn read_usage(usage: &Json) -> DecisionUsage {
    let count = |of: &Json, key: &str| of.get(key)?.as_number()?.as_finite();
    let detail = |key: &str| count(usage.get("input_tokens_details")?, key);
    DecisionUsage {
        input_tokens: count(usage, "input_tokens"),
        cached_tokens: detail("cached_tokens"),
        cache_write_tokens: detail("cache_write_tokens"),
        output_tokens: count(usage, "output_tokens"),
    }
}

/// Without the details for System One, which has none.
pub(super) fn write_usage(usage: &DecisionUsage, with_details: bool) -> Option<JsonObject> {
    let details = json_object! {
        "cached_tokens"?: usage.cached_tokens,
        "cache_write_tokens"?: usage.cache_write_tokens,
    };
    let usage = json_object! {
        "input_tokens"?: usage.input_tokens,
        "input_tokens_details"?: Some(details).filter(|details| with_details && !details.is_empty()),
        "output_tokens"?: usage.output_tokens,
    };
    Some(usage).filter(|usage| !usage.is_empty())
}

pub(super) fn write_response(response: &DecisionResponse) -> JsonObject {
    let answers = response.answers.iter().map(|Answer { name, verdict }| {
        let name = name.as_str();
        match verdict {
            Verdict::Refusal => json!({ "type": "refusal", "name": name }),
            Verdict::Noul(noul) => json!({ "type": "predicate", "name": name, "probability": noul.clone() }),
            Verdict::Choice {
                choice,
                confidence,
                probabilities,
            } => {
                let probabilities = probabilities.iter();
                let probabilities = probabilities
                    .map(|(option, probability)| json!({ "value": option, "probability": probability.clone() }));
                json!({
                    "type": "choice",
                    "name": name,
                    "choice": choice,
                    "confidence": confidence.clone(),
                    "probabilities": probabilities.collect::<Vec<_>>(),
                })
            }
            Verdict::Score {
                score,
                confidence,
                probabilities,
                ..
            } => {
                let probabilities = probabilities.iter().map(|entry| {
                    json!({
                        "value": entry.level,
                        "label"?: entry.label.as_ref(),
                        "probability": entry.probability.clone(),
                    })
                });
                json!({
                    "type": "score",
                    "name": name,
                    "score": score.clone(),
                    "confidence": confidence.clone(),
                    "probabilities": probabilities.collect::<Vec<_>>(),
                })
            }
        }
    });
    json_object! {
        "model"?: response.model.as_deref(),
        "answers": answers.collect::<Vec<_>>(),
        "usage"?: write_usage(&response.usage, true),
    }
}
