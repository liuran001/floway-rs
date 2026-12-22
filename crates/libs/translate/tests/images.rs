//! Replays `images.generated.json`, the vectors `scripts/golden/images.mts`
//! draws from the TypeScript implementation. `FLOWAY_IMAGES_VECTORS` names
//! another file of them.

mod common;

use common::{Failures, describe, list, text, told_like};
use floway_json::{Json, JsonObject, Text, json, json_object};
use floway_protocols::common::Frame;
use floway_protocols::openai_images::{ImagesEditsRequest, ImagesEditsSource};
use floway_translate::TranslateError;
use floway_translate::images::{
    ImageEvents, ImageOperation, InlineImage, OpenAiImageRequest, gemini_error_to_openai, openai_error_to_gemini,
    parse_edits_for_gemini, parse_gemini_request, parse_generations, result_to_frames, to_gemini_payload,
    to_openai_parameters,
};

fn object(value: &Json, key: &str) -> JsonObject {
    value.get(key).and_then(Json::as_object).unwrap().clone()
}

fn operation(case: &Json) -> ImageOperation {
    match text(case, "operation") {
        "edit" => ImageOperation::Edit,
        _ => ImageOperation::Generate,
    }
}

fn images(case: &Json) -> Vec<InlineImage> {
    let image = |image| InlineImage {
        mime_type: text(image, "mimeType").to_owned(),
        data: text(image, "data").into(),
    };
    list(case, "images").iter().map(image).collect()
}

fn gemini_request(payload: &Json) -> Json {
    let parsed = match parse_gemini_request(payload) {
        Ok(parsed) => parsed,
        Err(error) => return describe(&error).into(),
    };
    let operation = match parsed.request.operation {
        ImageOperation::Generate => "generate",
        ImageOperation::Edit => "edit",
    };
    let images = parsed.input_images.into_iter();
    let images = images.map(|image| json!({ "mimeType": image.mime_type, "data": image.data }));
    let prompt = parsed.prompt_segments.into_iter().map(Text::into);
    json!({
        "operation": operation,
        "prompt": prompt.collect::<Vec<Json>>(),
        "images": images.collect::<Vec<Json>>(),
        "parameters": to_openai_parameters(&parsed.request, "a cat"),
    })
}

fn openai_request(case: &Json) -> Result<(OpenAiImageRequest, Json), TranslateError> {
    let parameters = object(case, "parameters");
    let images = images(case);
    let parsed = match operation(case) {
        ImageOperation::Generate => parse_generations(&parameters)?,
        ImageOperation::Edit => {
            let source = || ImagesEditsSource::Reference(json_object! { "file_id": "f" });
            let has_mask = case.get("mask").and_then(Json::as_bool) == Some(true);
            let parsed = parse_edits_for_gemini(&ImagesEditsRequest {
                images: images.iter().map(|_| source()).collect(),
                mask: has_mask.then(source),
                parameters,
            })?;
            assert_eq!(case.get("stream").and_then(Json::as_bool), Some(parsed.stream));
            parsed
        }
    };
    let payload = to_gemini_payload(&parsed, &images)?;
    Ok((parsed, payload))
}

fn frames(frames: Vec<Frame>) -> Json {
    let frames = frames.into_iter().map(|frame| match frame {
        Frame::Event(event) => event,
        Frame::Done => Json::Null,
    });
    frames.collect::<Vec<_>>().into()
}

fn respond(mut events: ImageEvents, case: &Json) -> Json {
    let mut out = Vec::new();
    let upstream = list(case, "upstream").iter().filter(|event| !event.is_null());
    let mut upstream: Vec<Frame> = upstream.cloned().map(Frame::Event).collect();
    if case.get("isDone").and_then(Json::as_bool) == Some(true) {
        upstream.push(Frame::Done);
    }
    let failure = upstream
        .iter()
        .try_for_each(|frame| events.accept(frame, &mut out))
        .and_then(|()| events.finish(&mut out));
    let mut result = json_object! { "frames": frames(out) };
    if let Err(error) = failure {
        result.extend(describe(&error));
    }
    result.into()
}

#[test]
fn takes_images_between_the_apis() {
    let vectors = common::vectors("FLOWAY_IMAGES_VECTORS", include_str!("images.generated.json"));
    let vectors = vectors.as_array().unwrap();
    let mut failures = Failures::default();
    for (index, case) in vectors.iter().enumerate() {
        let kind = text(case, "kind");
        let name = format!("{index} {kind}");
        let mut check = |what: &str, actual: Json, expected: &Json| {
            failures.check(&format!("{name} {what}"), &told_like(actual, expected), expected)
        };
        match kind {
            "geminiRequest" => {
                let result = gemini_request(case.get("payload").unwrap());
                check("result", result, case.get("result").unwrap());
            }
            "openaiRequest" => {
                let request = openai_request(case);
                let result = match &request {
                    Ok((_, payload)) => json!({ "payload": payload }),
                    Err(error) => describe(error).into(),
                };
                let is_same = check("result", result, case.get("result").unwrap());
                if let (true, Ok((request, _))) = (is_same, request) {
                    let response = respond(ImageEvents::to_openai(&request, 1_700_000_000), case);
                    check("response", response, case.get("response").unwrap());
                }
            }
            "openaiResponse" => {
                if let Some(scalar) = case.get("scalar") {
                    let upstream = result_to_frames(scalar, operation(case)).map_or(Json::Null, frames);
                    check("frames", upstream, case.get("upstream").unwrap());
                }
                if let Some(expected) = case.get("response") {
                    check("response", respond(ImageEvents::to_gemini("m"), case), expected);
                }
            }
            kind => {
                let translate = match kind {
                    "geminiError" => gemini_error_to_openai,
                    _ => openai_error_to_gemini,
                };
                let statuses = [400, 429, 503].map(|status| {
                    let error = translate(status, case.get("body").unwrap());
                    error.map_or(
                        Json::Null,
                        |(status, body)| json!({ "status": u64::from(status), "body": body }),
                    )
                });
                check("statuses", statuses.to_vec().into(), case.get("statuses").unwrap());
            }
        }
    }
    failures.finish(vectors.len());
}
