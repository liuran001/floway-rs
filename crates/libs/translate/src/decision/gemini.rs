//! Gemini Decisions: content blocks as evidence, the rest keyed by name as in
//! System One, and structured data only as its JSON text.
//! <https://aistudio.google.com/docs/decisions-api>

use floway_json::string::wtf8;
use floway_json::{Json, JsonNumber, JsonObject, json, json_object};

use super::{
    Answer, Blocked, CHOICE_OPTIONS, ChoiceOption, Content, Criteria, DecisionRequest, DecisionResponse, DecisionUsage,
    Media, MediaKind, MediaSource, NoulCriteria, Part, Question, Result, ScoreLevel, Verdict, by_name, check_count,
    check_option_keys, entries, fail, from_entries, is_text, level_key, openai, option_key, optional_text, quote,
    quoted, required_text, systemone, unsupported_fields,
};
use crate::shared::present;

/// <https://aistudio.google.com/docs/decisions-api#limits>
const SCORE_LEVELS: (usize, usize) = (2, 255);
const MAX_QUESTIONS: usize = 1000;

/// <https://aistudio.google.com/docs/decisions-api#request>
fn is_question_key(key: &str) -> bool {
    let is_allowed = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-';
    (1..=64).contains(&key.len()) && key.bytes().all(is_allowed)
}

/// 1 to 128 characters, at most 512 bytes, without control characters and
/// spaces other than ASCII ones inside.
/// <https://aistudio.google.com/docs/decisions-api#limits>
fn is_option_key(key: &str) -> bool {
    let is_space = |character: char| {
        let code = character as u32;
        matches!(code, 0xA0 | 0x1680 | 0x2000..=0x200A | 0x202F | 0x205F | 0x3000)
    };
    (1..=128).contains(&key.chars().count())
        && wtf8(key).len() <= 512
        && !key.starts_with(' ')
        && !key.ends_with(' ')
        && !key.contains(|character: char| character.is_control() || is_space(character))
}

fn read_text_block<'j>(block: &'j Json, field: &str) -> Result<&'j str> {
    let is_text = block.get("type").and_then(Json::as_str) == Some("text");
    match block.get("text").and_then(Json::as_str).filter(|_| is_text) {
        Some(text) => Ok(text),
        None => fail(format!("{field} must be a text content block")),
    }
}

fn read_media(block: &Json, field: &str) -> Result<Media> {
    let kind = block.get("type").and_then(Json::as_str);
    let kind = MediaKind::ALL.into_iter().find(|media| Some(media.as_str()) == kind);
    let Some(kind) = kind else {
        let kind = quoted(block.get("type"));
        return fail(format!("{field}.type {kind} is not supported"));
    };
    let text = |key: &str| required_text(block.get(key), &format!("{field}.{key}")).map(str::to_owned);
    let source = match (block.get("data"), block.get("uri")) {
        (None, Some(_)) => MediaSource::Uri(text("uri")?),
        (Some(data), None) => {
            required_text(Some(data), &format!("{field}.data"))?;
            MediaSource::Data {
                data: data.clone(),
                mime_type: text("mime_type")?,
            }
        }
        _ => return fail(format!("{field} must carry exactly one of data or uri")),
    };
    Ok(Media { kind, source })
}

/// Adjacent text blocks are one text to the API.
/// <https://aistudio.google.com/docs/decisions-api#input>
fn read_input(input: &Json) -> Result<Content> {
    const EMPTY: &str = "input must not be empty";
    if let Some(text) = input.as_str() {
        return match text.is_empty() {
            true => fail(EMPTY),
            false => Ok(Content::Text(input.clone())),
        };
    }
    let blocks = match input.as_array() {
        Some(blocks) => blocks,
        None if input.as_object().is_some() => std::slice::from_ref(input),
        None => return fail("input must be a string, a content block, or an array of content blocks"),
    };
    let mut parts = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        let field = format!("input[{index}]");
        if block.as_object().is_none() {
            return fail(format!("{field} must be a content block"));
        }
        if block.get("type").and_then(Json::as_str) != Some("text") {
            parts.push(Part::Media(read_media(block, &field)?));
            continue;
        }
        let text = read_text_block(block, &field)?;
        match parts.last_mut() {
            Some(Part::Text(previous)) => previous.push_str(text),
            _ => parts.push(Part::Text(text.to_owned())),
        }
    }
    match parts.as_slice() {
        [] => fail(EMPTY),
        [Part::Text(text)] if text.is_empty() => fail(EMPTY),
        [Part::Text(text)] => Ok(Content::Text(text.as_str().into())),
        _ => Ok(Content::Parts(parts)),
    }
}

/// <https://aistudio.google.com/api-reference/decisions#Resource:Question>
fn read_instructions(value: Option<&Json>, field: &str) -> Result<Json> {
    let Some(value) = present(value) else {
        return fail(format!("{field} is required"));
    };
    if is_text(value) {
        return Ok(value.clone());
    }
    let Some(blocks) = value.as_array() else {
        return Ok(read_text_block(value, field)?.into());
    };
    if blocks.is_empty() {
        return fail(format!("{field} must contain at least one text block"));
    }
    let blocks = blocks.iter().enumerate();
    let texts = blocks.map(|(index, block)| read_text_block(block, &format!("{field}[{index}]")));
    Ok(texts.collect::<Result<String>>()?.into())
}

fn read_criteria(kind: &str, criteria: Option<&Json>, field: &str) -> Result<Criteria> {
    if kind == "score" {
        let Some(levels) = criteria.and_then(Json::as_array) else {
            return fail(format!("{field} must be an array of level descriptions"));
        };
        let levels = levels.iter().enumerate().map(|(index, label)| {
            let label = required_text(Some(label), &format!("{field}[{index}]"))?.into();
            Ok(ScoreLevel {
                label,
                description: None,
            })
        });
        let levels = levels.collect::<Result<Vec<_>>>()?;
        check_count(levels.len(), SCORE_LEVELS, field, "entries")?;
        return Ok(Criteria::Score(levels));
    }
    if kind == "noul" && criteria.is_none() {
        return Ok(Criteria::Noul(None));
    }
    let Some(criteria) = criteria.and_then(Json::as_object) else {
        return fail(format!("{field} must be an object"));
    };
    if kind == "noul" {
        let read = |key: &str| optional_text(criteria.get(key), &format!("{field}.{key}"));
        let criteria = NoulCriteria {
            yes: read("true_description")?.cloned(),
            no: read("false_description")?.cloned(),
        };
        let has_any = criteria.yes.is_some() || criteria.no.is_some();
        return Ok(Criteria::Noul(has_any.then_some(criteria)));
    }
    let options = entries(criteria).into_iter().map(|(key, description)| {
        if !is_option_key(key) {
            return fail(format!("{field} key {} is not a Gemini option ID", quote(key)));
        }
        let Some(text) = description.as_str() else {
            return fail(format!("{field}.{key} must be a string"));
        };
        Ok(ChoiceOption {
            value: key.as_str().into(),
            // An empty one leaves it to the key.
            // https://aistudio.google.com/docs/decisions-api#choice
            description: (!text.is_empty()).then(|| description.clone()),
        })
    });
    let options = options.collect::<Result<Vec<_>>>()?;
    check_count(options.len(), CHOICE_OPTIONS, field, "entries")?;
    Ok(Criteria::Choice(options))
}

fn read_question(name: &str, value: &Json) -> Result<Question> {
    if !is_question_key(name) {
        return fail(format!(
            "questions key {} must be 1-64 characters of A-Z, a-z, 0-9, _ or -",
            quote(name)
        ));
    }
    if value.as_object().is_none() {
        return fail(format!("questions.{name} must be an object"));
    }
    let instructions = read_instructions(value.get("instructions"), &format!("questions.{name}.instructions"))?;
    let kind = value.get("type").and_then(Json::as_str).unwrap_or_default();
    if !matches!(kind, "noul" | "choice" | "score") {
        return fail(format!("questions.{name}.type must be one of noul, choice, score"));
    }
    Ok(Question {
        name: name.to_owned(),
        instructions: Some(Content::Text(instructions)),
        criteria: read_criteria(kind, value.get("criteria"), &format!("questions.{name}.criteria"))?,
    })
}

pub(super) fn read_request(body: &JsonObject) -> Result<(Content, Vec<Question>)> {
    unsupported_fields(body, &["model", "input", "questions"], "Gemini Decisions")?;
    let Some(input) = body.get("input") else {
        return fail("input is required");
    };
    let state = read_input(input)?;
    let questions = by_name(body.get("questions"), "questions")?.into_iter();
    let questions = questions.map(|(name, question)| read_question(name, question));
    let questions = questions.collect::<Result<Vec<_>>>()?;
    if questions.is_empty() {
        return fail("questions must contain at least one question");
    }
    if questions.len() > MAX_QUESTIONS {
        return fail(format!("questions must contain at most {MAX_QUESTIONS} questions"));
    }
    Ok((state, questions))
}

/// Structured data goes to the API as its JSON text.
/// <https://aistudio.google.com/docs/decisions-api#structured-data>
fn text_of(value: &Json) -> Result<Json> {
    match is_text(value) {
        true => Ok(value.clone()),
        false => Ok(value.stringify()?.into()),
    }
}

fn missing_instructions<T>(question: &str) -> Result<T> {
    fail(format!(
        "question {question} has no instructions, which Gemini Decisions requires"
    ))
}

pub(super) fn check_request(request: &DecisionRequest) -> Result<()> {
    let count = request.questions.len();
    if count > MAX_QUESTIONS {
        return fail(format!(
            "the request has {count} questions, and Gemini Decisions allows at most {MAX_QUESTIONS}"
        ));
    }
    if matches!(&request.state, Content::Text(text) if text.as_str() == Some("")) {
        return fail("empty text input cannot reach a Gemini Decisions target");
    }
    for (_, media) in request.state.media() {
        if let MediaSource::Uri(uri) = &media.source
            && !openai::is_http_url(uri)
        {
            let (kind, uri) = (media.kind.as_str(), quote(uri));
            return fail(format!("{kind} URI {uri} cannot reach a Gemini Decisions target"));
        }
    }
    for question in &request.questions {
        let name = question.name.as_str();
        if !is_question_key(name) {
            return fail(format!("question name {} is not a Gemini question key", quote(name)));
        }
        let Some(instructions) = &question.instructions else {
            return missing_instructions(name);
        };
        if let Some((_, media)) = instructions.media().next() {
            let kind = media.kind.as_str();
            return fail(format!(
                "question {name} has {kind} instructions, which Gemini Decisions cannot express"
            ));
        }
        match &question.criteria {
            Criteria::Noul(_) => {}
            Criteria::Choice(options) => {
                check_option_keys(name, options, "Gemini option ID")?;
                let mut keys = options.iter().map(|option| option_key(&option.value));
                if let Some(invalid) = keys.find(|key| !is_option_key(key)) {
                    let invalid = quote(&invalid);
                    return fail(format!(
                        "choice question {name} has option {invalid}, which is not a Gemini option ID"
                    ));
                }
            }
            Criteria::Score(levels) => {
                let is_empty = |level: &ScoreLevel| level.entry().as_str() == Some("");
                if levels.iter().any(is_empty) {
                    return fail(format!(
                        "score question {name} has an empty level, which Gemini Decisions rejects"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn write_text(text: impl Into<Json>) -> Json {
    json!({ "type": "text", "text": text.into() })
}

fn write_media(media: &Media) -> Json {
    let kind = media.kind.as_str();
    match &media.source {
        MediaSource::Data { data, mime_type } => {
            json!({ "type": kind, "data": data, "mime_type": mime_type.as_str() })
        }
        MediaSource::Uri(uri) => json!({ "type": kind, "uri": uri.as_str() }),
    }
}

fn write_parts(parts: &[Part]) -> Result<Json> {
    let blocks = parts.iter().map(|part| {
        Ok(match part {
            Part::Text(text) => write_text(text.as_str()),
            Part::Json(value) => write_text(text_of(value)?),
            Part::Media(media) => write_media(media),
        })
    });
    Ok(blocks.collect::<Result<Vec<_>>>()?.into())
}

fn write_state(state: &Content) -> Result<Json> {
    match state {
        Content::Text(text) => Ok(text.clone()),
        Content::Json { value, images } => {
            let text = write_text(text_of(value)?);
            if images.is_empty() {
                return Ok(text);
            }
            let mut blocks: Vec<Json> = images.iter().map(write_media).collect();
            blocks.push(text);
            Ok(blocks.into())
        }
        Content::Parts(parts) => write_parts(parts),
    }
}

pub(super) fn write_request(request: &DecisionRequest, model: &str) -> Result<JsonObject> {
    let questions = request.questions.iter().map(|question| {
        let instructions = match &question.instructions {
            None => return missing_instructions(&question.name),
            Some(Content::Text(text)) => text.clone(),
            Some(Content::Json { value, .. }) => text_of(value)?,
            Some(Content::Parts(parts)) => write_parts(parts)?,
        };
        let text = |value: &Option<Json>| value.as_ref().map(text_of).transpose();
        let (kind, criteria): (_, Option<Json>) = match &question.criteria {
            Criteria::Noul(None) => ("noul", None),
            Criteria::Noul(Some(NoulCriteria { yes, no })) => {
                let criteria = json_object! { "true_description"?: text(yes)?, "false_description"?: text(no)? };
                (
                    "noul",
                    Some(criteria).filter(|criteria| !criteria.is_empty()).map(Json::from),
                )
            }
            Criteria::Choice(options) => {
                let options = options.iter().map(|option| {
                    let description = text(&option.description)?;
                    Ok((option_key(&option.value), description.unwrap_or_else(|| "".into())))
                });
                let options = from_entries(options.collect::<Result<Vec<_>>>()?);
                ("choice", Some(options.into()))
            }
            Criteria::Score(levels) => {
                let levels = levels.iter().map(|level| text_of(&level.entry()));
                ("score", Some(levels.collect::<Result<Vec<_>>>()?.into()))
            }
        };
        let written = json!({ "type": kind, "instructions": instructions, "criteria"?: criteria });
        Ok((question.name.clone(), written))
    });
    Ok(json_object! {
        "model": model,
        "input": write_state(&request.state)?,
        "questions": from_entries(questions.collect::<Result<Vec<_>>>()?),
    })
}

/// A blocked prompt has `prompt_feedback.block_reason` and no answers.
/// <https://aistudio.google.com/api-reference/decisions#Resource:PromptFeedback>
pub(super) fn read_blocked(body: &JsonObject) -> Result<Option<Blocked>> {
    let feedback = body.get("prompt_feedback");
    let read = |key: &str| {
        let value = feedback.and_then(|feedback| feedback.get(key));
        let text = optional_text(value, &format!("prompt_feedback.{key}"));
        text.map(|text| text.and_then(Json::as_str).map(str::to_owned))
    };
    let Some(reason) = read("block_reason")? else {
        return Ok(None);
    };
    let is_empty = |answers: &Json| answers.as_object().is_some_and(JsonObject::is_empty);
    if !body.get("answers").is_none_or(is_empty) {
        return fail("answers must be empty when prompt_feedback.block_reason is set");
    }
    let message = read("block_reason_message")?;
    Ok(Some(Blocked { reason, message }))
}

pub(super) fn read_answers(body: &JsonObject) -> Result<Vec<Answer>> {
    let answers = by_name(body.get("answers"), "answers")?.into_iter();
    let read = |(name, answer): (&String, &Json)| systemone::read_answer(name, answer, true);
    answers.map(read).collect()
}

/// <https://aistudio.google.com/api-reference/decisions#Resource:CreateDecisionResponse>
pub(super) fn read_usage(usage: &Json) -> DecisionUsage {
    let count = |key: &str| usage.get(key)?.as_number()?.as_finite();
    DecisionUsage {
        input_tokens: count("total_input_tokens"),
        cached_tokens: count("total_cached_tokens"),
        cache_write_tokens: None,
        output_tokens: count("total_output_tokens"),
    }
}

fn write_usage(usage: &DecisionUsage) -> Option<JsonObject> {
    let usage = json_object! {
        "total_input_tokens"?: usage.input_tokens,
        "total_cached_tokens"?: usage.cached_tokens,
        "total_output_tokens"?: usage.output_tokens,
    };
    Some(usage).filter(|usage| !usage.is_empty())
}

/// The confidence in a yes or no is the probability of the likelier of them.
/// <https://aistudio.google.com/docs/decisions-api#confidence>
fn noul_confidence(yes: f64) -> f64 {
    if yes >= 0.5 {
        return yes;
    }
    if yes <= 0.0 {
        return 1.0;
    }
    // The complement in decimal, since 1 - 0.07 is 0.9299999999999999 in
    // binary: 9 minus each digit after the point, and 10 minus the last.
    let shortest = format!("{yes:e}");
    let (mantissa, exponent) = shortest.split_once('e').unwrap_or((&shortest, "0"));
    let zeros = exponent.trim_start_matches('-').parse::<usize>().unwrap_or(1) - 1;
    let digits = mantissa.bytes().filter(u8::is_ascii_digit).map(|digit| digit - b'0');
    let mut digits: Vec<u8> = std::iter::repeat_n(0, zeros).chain(digits).collect();
    let last = digits.pop().unwrap_or(0);
    let mut complement = String::from("0.");
    complement.extend(digits.iter().map(|digit| char::from(b'0' + 9 - digit)));
    complement.push_str(&(10 - last).to_string());
    complement.parse().unwrap_or(1.0 - yes)
}

pub(super) fn write_blocked(response: &DecisionResponse, blocked: &Blocked) -> JsonObject {
    json_object! {
        "answers": JsonObject::new(),
        "prompt_feedback": json!({
            "block_reason": blocked.reason.as_str(),
            "block_reason_message"?: blocked.message.as_deref(),
        }),
        "usage"?: write_usage(&response.usage),
    }
}

pub(super) fn write_response(response: &DecisionResponse) -> Result<JsonObject> {
    let answers = response.answers.iter().map(|Answer { name, verdict }| {
        let answer = match verdict {
            Verdict::Refusal => {
                return fail(format!(
                    "answers.{name} is a refusal, which Gemini Decisions cannot express"
                ));
            }
            Verdict::Noul(noul) => {
                let confidence = noul_confidence(JsonNumber::as_f64(noul));
                json!({ "type": "noul", "noul": noul.clone(), "confidence": confidence })
            }
            Verdict::Choice {
                choice,
                confidence,
                probabilities,
            } => systemone::write_choice(choice, confidence, probabilities),
            Verdict::Score {
                score,
                confidence,
                legend,
                probabilities,
            } => {
                let described = probabilities.iter().filter_map(|entry| {
                    let key = level_key(entry.level);
                    let of_legend = legend.as_ref().and_then(|legend| legend.get(&key));
                    let label = present(of_legend).or(entry.label.as_ref())?;
                    Some(text_of(label).map(|label| (key, label)))
                });
                let described = described.collect::<Result<Vec<_>>>()?;
                let probabilities = probabilities.iter();
                let probabilities =
                    probabilities.map(|entry| (level_key(entry.level), entry.probability.clone().into()));
                json!({
                    "type": "score",
                    "score": score.clone(),
                    "confidence": confidence.clone(),
                    "probabilities": from_entries(probabilities),
                    "legend": from_entries(described),
                })
            }
        };
        Ok((name.clone(), answer))
    });
    let answers = from_entries(answers.collect::<Result<Vec<_>>>()?);
    Ok(json_object! { "answers": answers, "usage"?: write_usage(&response.usage) })
}

#[cfg(test)]
mod tests {
    use super::noul_confidence;

    #[test]
    fn complements_a_probability_in_decimal() {
        let cases = [
            (0.07, 0.93),
            (0.0, 1.0),
            (0.1, 0.9),
            (0.25, 0.75),
            (0.019, 0.981),
            (0.5, 0.5),
            (0.8, 0.8),
        ];
        for (yes, confidence) in cases {
            assert_eq!(noul_confidence(yes), confidence, "{yes}");
        }
        assert_eq!(noul_confidence(1e-7), 0.9999999);
        assert_eq!(noul_confidence(5e-324), 1.0);
    }
}
