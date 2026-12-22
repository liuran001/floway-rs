//! TypeSafe's System One. Questions, options and answers are keyed by name,
//! and a text anywhere may refer to an image of the top-level `assets`.
//! <https://docs.typesafe.ai/images>

use std::borrow::Cow;
use std::collections::HashSet;

use floway_json::string::{is_js_whitespace, trim};
use floway_json::{Json, JsonNumber, JsonObject, encode_base64, json, json_object, parse};
use floway_protocols::common::media_type::MediaType;
use floway_protocols::common::{FileContent, HttpMultipartPart, PartValue};
use floway_protocols::decision::DecisionProtocol;
use indexmap::IndexMap;

use super::{
    Answer, CHOICE_OPTIONS, ChoiceOption, Content, Criteria, DecisionRequest, DecisionResponse, LevelProbability,
    Media, MediaKind, MediaSource, NoulCriteria, Part, Question, Result, SCORE_LEVELS, ScoreLevel, Verdict, by_name,
    check_count, check_option_keys, entries, fail, finite_number, from_entries, is_structure, is_text, level_key,
    openai, option_key, parse_decision_request, quote, required_text, unsupported_fields,
};
use crate::shared::present;

/// The images by the texts that refer to them.
struct Assets<'j>(Vec<(&'j str, Media)>);

/// A piece of a text with references in it.
enum Piece<'t> {
    Text(&'t str),
    Image(&'t str, &'t Media),
}

impl<'j> Assets<'j> {
    fn read(assets: Option<&'j Json>) -> Result<Self> {
        let Some(assets) = assets else {
            return Ok(Self(Vec::new()));
        };
        let mut images = Vec::new();
        for entry in asset_entries(assets)? {
            let (reference, asset) = entry?;
            if asset.contains_key("part") {
                return fail(format!(
                    "assets.{reference}.part requires a multipart/form-data request"
                ));
            }
            let format = match asset.get("format").and_then(Json::as_str) {
                Some("jpg") => "jpeg",
                Some(format) => format,
                None => "png",
            };
            let data = asset.get("data_base64").filter(|data| is_text(data));
            let source = MediaSource::Data {
                data: data.cloned().unwrap_or_else(|| "".into()),
                mime_type: format!("image/{format}"),
            };
            let kind = MediaKind::Image;
            images.push((reference.as_str(), Media { kind, source }));
        }
        Ok(Self(images))
    }

    /// `scanSystemOneString`: the references in a text from left to right, the
    /// longest of those that start at the same place, and the texts between
    /// them. Empty if there are none.
    /// <https://docs.typesafe.ai/images#references>
    fn split<'t>(&'t self, text: &'t str) -> Vec<Piece<'t>> {
        let mut pieces = Vec::new();
        let mut cursor = 0;
        let mut next: Vec<Option<usize>> = self.0.iter().map(|(reference, _)| text.find(reference)).collect();
        loop {
            for (hit, (reference, _)) in next.iter_mut().zip(&self.0) {
                if hit.is_some_and(|hit| hit < cursor) {
                    *hit = text[cursor..].find(reference).map(|hit| cursor + hit);
                }
            }
            let hits = next.iter().zip(&self.0);
            let hits = hits.filter_map(|(hit, (reference, image))| Some(((*hit)?, *reference, image)));
            let Some((start, reference, image)) =
                hits.min_by_key(|(hit, reference, _)| (*hit, std::cmp::Reverse(reference.len())))
            else {
                break;
            };
            if start > cursor {
                pieces.push(Piece::Text(&text[cursor..start]));
            }
            pieces.push(Piece::Image(reference, image));
            cursor = start + reference.len();
        }
        if cursor > 0 && cursor < text.len() {
            pieces.push(Piece::Text(&text[cursor..]));
        }
        pieces
    }

    /// `walkAssetImages`: the references anywhere in a value.
    fn collect<'t>(&'t self, value: &'t Json, found: &mut IndexMap<&'t str, &'t Media>) {
        if self.0.is_empty() {
            return;
        }
        if let Some(text) = value.as_str() {
            for piece in self.split(text) {
                if let Piece::Image(reference, image) = piece {
                    found.entry(reference).or_insert(image);
                }
            }
        } else if let Some(items) = value.as_array() {
            items.iter().for_each(|item| self.collect(item, found));
        } else if let Some(object) = value.as_object() {
            entries(object)
                .into_iter()
                .for_each(|(_, item)| self.collect(item, found));
        }
    }

    /// A text, in parts if it refers to images.
    fn content(&self, text: &Json) -> Content {
        let pieces = self.split(text.as_str().unwrap_or_default());
        if pieces.is_empty() {
            return Content::Text(text.clone());
        }
        let parts = pieces.into_iter().map(|piece| match piece {
            Piece::Text(text) => Part::Text(text.to_owned()),
            Piece::Image(_, image) => Part::Media(image.clone()),
        });
        Content::Parts(parts.collect())
    }

    /// The first reference where only System One can have one: in the criteria
    /// or in structured instructions.
    fn uncarried(&self, question: &Question) -> Option<String> {
        let mut values = Vec::new();
        if let Some(Content::Json { value, .. }) = &question.instructions {
            values.push(value);
        }
        match &question.criteria {
            Criteria::Noul(criteria) => values.extend(
                criteria
                    .iter()
                    .flat_map(|criteria| [&criteria.yes, &criteria.no])
                    .flatten(),
            ),
            Criteria::Choice(options) => values.extend(options.iter().filter_map(|option| option.description.as_ref())),
            Criteria::Score(levels) => values.extend(levels.iter().map(|level| &level.label)),
        }
        let mut found = IndexMap::new();
        values.into_iter().for_each(|value| self.collect(value, &mut found));
        found.keys().next().map(|reference| (*reference).to_owned())
    }
}

/// Each asset, checked when its turn comes.
fn asset_entries(assets: &Json) -> Result<impl Iterator<Item = Result<(&String, &JsonObject)>>> {
    let Some(assets) = assets.as_object() else {
        return fail("assets must be an object keyed by reference");
    };
    Ok(entries(assets).into_iter().map(|(reference, asset)| {
        if trim(reference).is_empty() {
            return fail("assets reference key must be a non-empty string");
        }
        let Some(asset) = asset.as_object() else {
            return fail(format!("assets.{reference} must be an object"));
        };
        if asset.get("type").is_some_and(|kind| kind.as_str() != Some("image")) {
            return fail(format!("assets.{reference}.type must be \"image\""));
        }
        Ok((reference, asset))
    }))
}

fn read_instructions(value: Option<&Json>, field: &str, assets: &Assets) -> Result<Option<Content>> {
    match present(value) {
        None => Ok(None),
        Some(value) if is_text(value) => Ok(Some(assets.content(value))),
        Some(value) if is_structure(value) => Ok(Some(Content::Json {
            value: value.clone(),
            images: Vec::new(),
        })),
        Some(_) => fail(format!("{field} must be a string, an object, an array, or null")),
    }
}

/// A structured state keeps its shape and carries the images it refers to.
fn read_state(state: &Json, assets: &Assets) -> Result<Content> {
    if is_text(state) {
        return Ok(assets.content(state));
    }
    if !is_structure(state) {
        return fail("state must be a string, an object, or an array");
    }
    let mut images = IndexMap::new();
    assets.collect(state, &mut images);
    Ok(Content::Json {
        value: state.clone(),
        images: images.into_values().cloned().collect(),
    })
}

fn read_description(value: &Json, field: impl FnOnce() -> String, expected: &str) -> Result<Json> {
    match is_text(value) || is_structure(value) {
        true => Ok(value.clone()),
        false => fail(format!("{} must be {expected}", field())),
    }
}

fn read_criteria(name: &str, kind: &str, criteria: Option<&Json>) -> Result<Criteria> {
    const EXPECTED: &str = "a string, an object, or an array";
    let field = format!("questions.{name}.criteria");
    let object = || match criteria.and_then(Json::as_object) {
        Some(criteria) => Ok(criteria),
        None => fail(format!("{field} must be an object")),
    };
    Ok(match kind {
        "noul" => {
            if present(criteria).is_none() {
                return Ok(Criteria::Noul(None));
            }
            let criteria = object()?;
            let read = |key: &str| {
                let value = criteria.get(key);
                value.map(|value| read_description(value, || format!("{field}.{key}"), EXPECTED))
            };
            Criteria::Noul(Some(NoulCriteria {
                yes: read("true").transpose()?,
                no: read("false").transpose()?,
            }))
        }
        "choice" => {
            let options = entries(object()?).into_iter().map(|(option, description)| {
                let field = || format!("{field}.{option}");
                let description = present(Some(description))
                    .map(|description| read_description(description, field, "a string, an object, an array, or null"));
                let value = option.as_str().into();
                Ok(ChoiceOption {
                    value,
                    description: description.transpose()?,
                })
            });
            let options = options.collect::<Result<Vec<_>>>()?;
            check_count(options.len(), CHOICE_OPTIONS, &field, "options")?;
            Criteria::Choice(options)
        }
        _ => {
            let Some(levels) = criteria.and_then(Json::as_array) else {
                return fail(format!("{field} must be an array of level descriptions"));
            };
            check_count(levels.len(), SCORE_LEVELS, &field, "levels")?;
            let levels = levels.iter().enumerate().map(|(index, level)| {
                Ok(ScoreLevel {
                    label: read_description(level, || format!("{field}[{index}]"), EXPECTED)?,
                    description: None,
                })
            });
            Criteria::Score(levels.collect::<Result<_>>()?)
        }
    })
}

fn read_question(name: &str, value: &Json, assets: &Assets) -> Result<Question> {
    if value.as_object().is_none() {
        return fail(format!("questions.{name} must be an object"));
    }
    let kind = value.get("type").and_then(Json::as_str).unwrap_or_default();
    if !matches!(kind, "noul" | "choice" | "score") {
        return fail(format!("questions.{name}.type must be one of noul, choice, score"));
    }
    let instructions = value.get("instructions");
    Ok(Question {
        name: name.to_owned(),
        instructions: read_instructions(instructions, &format!("questions.{name}.instructions"), assets)?,
        criteria: read_criteria(name, kind, value.get("criteria"))?,
    })
}

type Read = (Content, Vec<Question>, Option<(String, String)>);

pub(super) fn read_request(body: &JsonObject) -> Result<Read> {
    unsupported_fields(body, &["model", "state", "questions", "assets"], "System One")?;
    let assets = Assets::read(body.get("assets"))?;
    let Some(state) = body.get("state") else {
        return fail("state is required");
    };
    let state = read_state(state, &assets)?;
    let questions = by_name(body.get("questions"), "questions")?.into_iter();
    let questions = questions.map(|(name, question)| read_question(name, question, &assets));
    let questions = questions.collect::<Result<Vec<_>>>()?;
    if questions.is_empty() {
        return fail("questions must contain at least one question");
    }
    let uncarried = |question: &Question| Some((question.name.clone(), assets.uncarried(question)?));
    let uncarried = questions.iter().find_map(uncarried);
    Ok((state, questions, uncarried))
}

fn read_multipart_json(part: &HttpMultipartPart) -> Result<JsonObject> {
    let is_json = |media_type: &String| MediaType::parse(media_type).is_some_and(|media_type| media_type.is_json());
    if !part.content_type.as_ref().is_none_or(is_json) {
        return fail("System One multipart \"request\" part must have content type application/json");
    }
    let text = match &part.value {
        PartValue::Text(text) => text.as_str(),
        PartValue::File(file) => {
            let FileContent::Bytes(bytes) = &file.content else {
                return fail("System One multipart \"request\" part must carry eager bytes");
            };
            let Ok(text) = std::str::from_utf8(bytes) else {
                return fail("System One multipart \"request\" part must be valid UTF-8 JSON");
            };
            text.strip_prefix('\u{feff}').unwrap_or(text)
        }
    };
    match parse(text) {
        Err(_) => fail("System One multipart \"request\" part must be valid JSON"),
        Ok(body) => match body.as_object() {
            Some(body) => Ok(body.clone()),
            None => fail("Decision request body must be an object"),
        },
    }
}

/// <https://docs.typesafe.ai/images#over-http>
fn read_multipart_image(part: &HttpMultipartPart) -> Result<Cow<'_, [u8]>> {
    if let Some(content_type) = &part.content_type {
        let media_type = MediaType::parse(content_type);
        let essence = media_type.as_ref().map(MediaType::essence);
        let allowed = ["image/png", "image/jpeg", "image/jpg", "application/octet-stream"];
        if !essence.is_some_and(|essence| allowed.contains(&essence)) {
            return fail(format!(
                "System One multipart part {} has unsupported content type {}",
                quote(&part.name),
                quote(content_type)
            ));
        }
    }
    match &part.value {
        PartValue::Text(text) => Ok(text.as_bytes().into()),
        PartValue::File(file) => match &file.content {
            FileContent::Bytes(bytes) => Ok(bytes.as_ref().into()),
            FileContent::LazyBase64 { .. } => fail(format!(
                "System One multipart part {} must carry eager bytes",
                quote(&part.name)
            )),
        },
    }
}

/// The format by the bytes, which is how TypeSafe tells it too.
/// <https://api.typesafe.ai/openapi.json>
fn image_format(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    bytes.starts_with(&[0xFF, 0xD8, 0xFF]).then_some("jpeg")
}

/// `parseSystemOneMultipartRequest`: a `multipart/form-data` request, whose
/// first part `request` is the JSON and whose others are the images its assets
/// name in `part`. The images go into the assets, so that the request reads
/// like one sent as JSON.
/// <https://docs.typesafe.ai/images#over-http>
pub fn parse_system_one_multipart_request(parts: &[HttpMultipartPart]) -> Result<DecisionRequest> {
    let Some((request, parts)) = parts.split_first() else {
        return fail("System One multipart request must include a first part named \"request\"");
    };
    if request.name != "request" {
        return fail("System One multipart request first part must be named \"request\"");
    }
    let mut body = read_multipart_json(request)?;
    let mut images = IndexMap::new();
    for (index, part) in parts.iter().enumerate() {
        let name = part.name.as_str();
        if name.is_empty() {
            let index = index + 1;
            return fail(format!(
                "System One multipart image part {index} must have a non-empty name"
            ));
        }
        if name == "request" {
            return fail("System One multipart part name \"request\" is reserved for the first part");
        }
        if images.contains_key(name) {
            return fail(format!("System One multipart part name {} is duplicated", quote(name)));
        }
        images.insert(name, read_multipart_image(part)?);
    }

    let mut claimed = HashSet::new();
    let assets = body.get("assets").map(|assets| {
        let assets = asset_entries(assets)?.map(|entry| {
            let (reference, asset) = entry?;
            let Some(part) = asset.get("part") else {
                return Ok((reference.clone(), Json::from(asset.clone())));
            };
            let part = required_text(Some(part), &format!("assets.{reference}.part"))?;
            let format = asset.get("format");
            if format.is_some_and(|format| !matches!(format.as_str(), Some("png" | "jpg" | "jpeg"))) {
                return fail(format!("assets.{reference}.format must be one of png, jpg, jpeg"));
            }
            let Some(bytes) = images.get(part) else {
                let part = quote(part);
                return fail(format!("assets.{reference} references missing multipart part {part}"));
            };
            if !claimed.insert(part.to_owned()) {
                let part = quote(part);
                return fail(format!(
                    "System One multipart part {part} is referenced by more than one asset"
                ));
            }
            let Some(format) = image_format(bytes) else {
                let part = quote(part);
                return fail(format!("System One multipart part {part} must be a PNG or JPEG image"));
            };
            let asset = json!({ "type": "image", "format": format, "data_base64": encode_base64(bytes) });
            Ok((reference.clone(), asset))
        });
        assets.collect::<Result<Vec<_>>>().map(from_entries)
    });
    let assets = assets.transpose()?;
    if let Some(unused) = images.keys().find(|name| !claimed.contains(**name)) {
        let unused = quote(unused);
        return fail(format!(
            "System One multipart part {unused} is not referenced by any asset"
        ));
    }
    if let Some(assets) = assets {
        body.insert("assets".to_owned(), assets.into());
    }
    parse_decision_request(DecisionProtocol::TypesafeSystemone, &body.into())
}

/// `systemOneAsset`: the format and the Base64 of an image System One takes,
/// which is an inline PNG or JPEG. "jpeg" suits both TypeSafe and Microsoft
/// Foundry.
/// <https://api.typesafe.ai/openapi.json>
/// <https://techcommunity.microsoft.com/blog/azure-ai-foundry-blog/introducing-microsoft-decision-1-1-build-faster-more-efficient-ai-applications-w/4573877>
fn image_asset(media: &Media, index: usize) -> Result<(&'static str, &Json)> {
    if media.kind != MediaKind::Image {
        let kind = media.kind.as_str();
        return fail(format!("{kind} evidence cannot reach a System One target"));
    }
    let MediaSource::Data { data, mime_type } = &media.source else {
        return fail(format!(
            "image {index} must be a base64 data URL to reach a System One target"
        ));
    };
    match mime_type.to_ascii_lowercase().as_str() {
        "image/png" => Ok(("png", data)),
        "image/jpeg" | "image/jpg" => Ok(("jpeg", data)),
        _ => fail(format!("image {index} must be png or jpg to reach a System One target")),
    }
}

pub(super) fn check_request(request: &DecisionRequest) -> Result<()> {
    let check_media = |content: &Content| {
        content
            .media()
            .try_for_each(|(index, media)| image_asset(media, index).map(drop))
    };
    for question in &request.questions {
        if let Criteria::Choice(options) = &question.criteria {
            check_option_keys(&question.name, options, "System One label")?;
        }
        if let Some(instructions) = &question.instructions {
            check_media(instructions)?;
        }
    }
    check_media(&request.state)
}

/// Puts an image into the assets for the reference to it.
fn write_image(media: &Media, index: usize, assets: &mut JsonObject) -> Result<Json> {
    let (format, data) = image_asset(media, index)?;
    let data = match data.as_str() {
        Some(text) if text.contains(is_js_whitespace) => text.replace(is_js_whitespace, "").into(),
        _ => data.clone(),
    };
    let reference = format!("image-{}", assets.len());
    let asset = json!({ "type": "image", "format": format, "data_base64": data });
    assets.insert(reference.clone(), asset);
    Ok(reference.into())
}

fn write_content(content: &Content, assets: &mut JsonObject) -> Result<Json> {
    let mut written = Vec::new();
    match content {
        Content::Text(text) => return Ok(text.clone()),
        Content::Json { value, images } if images.is_empty() => return Ok(value.clone()),
        Content::Json { value, images } => {
            for (index, image) in images.iter().enumerate() {
                written.push(write_image(image, index, assets)?);
            }
            written.push(value.clone());
        }
        Content::Parts(parts) => {
            for (index, part) in parts.iter().enumerate() {
                written.push(match part {
                    Part::Text(text) => text.as_str().into(),
                    Part::Json(value) => value.clone(),
                    Part::Media(media) => write_image(media, index, assets)?,
                });
            }
        }
    }
    Ok(written.into())
}

pub(super) fn write_request(request: &DecisionRequest, model: &str) -> Result<JsonObject> {
    let mut assets = JsonObject::new();
    let mut questions = Vec::new();
    for question in &request.questions {
        let instructions = question.instructions.as_ref();
        let instructions = instructions.map(|instructions| write_content(instructions, &mut assets));
        let (kind, criteria) = match &question.criteria {
            Criteria::Noul(criteria) => {
                let criteria = criteria.as_ref();
                let criteria = criteria.map(|criteria| json!({ "true"?: &criteria.yes, "false"?: &criteria.no }));
                ("noul", criteria)
            }
            Criteria::Choice(options) => {
                let options = options.iter();
                let options = options.map(|option| {
                    (
                        option_key(&option.value),
                        option.description.clone().unwrap_or_default(),
                    )
                });
                ("choice", Some(from_entries(options).into()))
            }
            Criteria::Score(levels) => {
                let levels: Vec<Json> = levels.iter().map(ScoreLevel::entry).collect();
                ("score", Some(levels.into()))
            }
        };
        let written = json!({ "type": kind, "instructions"?: instructions.transpose()?, "criteria"?: criteria });
        questions.push((question.name.clone(), written));
    }
    // One part is the state itself.
    let state = write_content(&request.state, &mut assets)?;
    let state = match (&request.state, state.as_array()) {
        (Content::Parts(_), Some([only])) => only.clone(),
        _ => state,
    };
    Ok(json_object! {
        "model": model,
        "state": state,
        "questions": from_entries(questions),
        "assets"?: Some(assets).filter(|assets| !assets.is_empty()),
    })
}

fn read_probabilities<'j>(value: Option<&'j Json>, field: &str) -> Result<Vec<(&'j String, JsonNumber)>> {
    let Some(probabilities) = value.and_then(Json::as_object) else {
        return fail(format!("{field} must be an object"));
    };
    let probabilities = entries(probabilities).into_iter();
    let read = |(key, value): (&'j String, _)| Ok((key, finite_number(Some(value), &format!("{field}.{key}"))?));
    probabilities.map(read).collect()
}

/// `mapAnswer`, for Gemini too, which requires a legend and a confidence in a
/// yes or no as well.
/// <https://aistudio.google.com/api-reference/decisions#Resource:Answer>
pub(super) fn read_answer(name: &str, value: &Json, is_gemini: bool) -> Result<Answer> {
    let field = |key: &str| format!("answers.{name}.{key}");
    let number = |key: &str| finite_number(value.get(key), &field(key));
    if value.as_object().is_none() {
        return fail(format!("answers.{name} must be an object"));
    }
    let kind = value.get("type").and_then(Json::as_str);
    let is_noul = kind == Some("noul");
    let confidence = (is_gemini || !is_noul).then(|| number("confidence")).transpose()?;
    let verdict = match (kind, confidence) {
        (Some("noul"), _) => Verdict::Noul(number("noul")?),
        (Some("choice"), Some(confidence)) => Verdict::Choice {
            choice: required_text(value.get("choice"), &field("choice"))?.into(),
            confidence,
            probabilities: {
                let read = read_probabilities(value.get("probabilities"), &field("probabilities"))?;
                let read = read.into_iter().map(|(option, value)| (option.as_str().into(), value));
                read.collect()
            },
        },
        (Some("score"), Some(confidence)) => {
            let score = number("score")?;
            let legend = value.get("legend").and_then(Json::as_object);
            if is_gemini && legend.is_none() {
                return fail(format!("{} must be an object", field("legend")));
            }
            let probabilities = read_probabilities(value.get("probabilities"), &field("probabilities"))?;
            let probabilities = probabilities.into_iter().map(|(level, probability)| {
                let label = legend.and_then(|legend| legend.get(level));
                LevelProbability {
                    level: level_number(level),
                    label: label.filter(|label| is_text(label)).cloned(),
                    probability,
                }
            });
            Verdict::Score {
                score,
                confidence,
                probabilities: probabilities.collect(),
                legend: legend.cloned(),
            }
        }
        _ => return fail(format!("answers.{name}.type must be one of noul, choice, score")),
    };
    let name = name.to_owned();
    Ok(Answer { name, verdict })
}

/// `Number(level)`, for levels in decimal.
fn level_number(level: &str) -> f64 {
    let level = trim(level);
    if level.is_empty() {
        return 0.0;
    }
    let is_decimal = level
        .bytes()
        .all(|byte| byte.is_ascii_digit() || b"+-.eE".contains(&byte));
    let number = level.parse().ok().filter(|_| is_decimal);
    number.unwrap_or(f64::NAN)
}

pub(super) fn read_answers(body: &JsonObject) -> Result<Vec<Answer>> {
    let answers = by_name(body.get("answers"), "answers")?.into_iter();
    answers.map(|(name, answer)| read_answer(name, answer, false)).collect()
}

pub(super) fn write_response(response: &DecisionResponse) -> Result<JsonObject> {
    let answers = response.answers.iter().map(|Answer { name, verdict }| {
        let answer = match verdict {
            Verdict::Refusal => {
                return fail(format!("answers.{name} is a refusal, which System One cannot express"));
            }
            Verdict::Noul(noul) => json!({ "type": "noul", "noul": noul.clone() }),
            Verdict::Choice {
                choice,
                confidence,
                probabilities,
            } => write_choice(choice, confidence, probabilities),
            Verdict::Score {
                score,
                confidence,
                legend,
                probabilities,
            } => {
                let probabilities = probabilities.iter();
                let probabilities =
                    probabilities.map(|entry| (level_key(entry.level), entry.probability.clone().into()));
                json!({
                    "type": "score",
                    "score": score.clone(),
                    "confidence": confidence.clone(),
                    "probabilities": from_entries(probabilities),
                    "legend"?: legend.clone(),
                })
            }
        };
        Ok((name.clone(), answer))
    });
    let answers = from_entries(answers.collect::<Result<Vec<_>>>()?);
    let usage = openai::write_usage(&response.usage, false);
    Ok(json_object! { "model"?: response.model.as_deref(), "answers": answers, "usage"?: usage })
}

/// A choice as System One and Gemini state it, both keying options by text.
pub(super) fn write_choice(choice: &Json, confidence: &JsonNumber, probabilities: &[(Json, JsonNumber)]) -> Json {
    let probabilities = probabilities.iter();
    let probabilities = probabilities.map(|(option, probability)| (option_key(option), probability.clone().into()));
    json!({
        "type": "choice",
        "choice": option_key(choice),
        "confidence": confidence.clone(),
        "probabilities": from_entries(probabilities),
    })
}
