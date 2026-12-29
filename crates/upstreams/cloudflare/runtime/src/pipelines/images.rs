//! OpenAI's images by `/ai/run/{model}`. Of this server only.
//!
//! FLUX.2 takes a form, also without images to look at; the others take JSON.
//! Most answer `{ image }` in base64, some the picture itself. None streams,
//! draws several pictures at once or answers with a URL.
//! <https://developers.cloudflare.com/changelog/post/2025-11-25-flux-2-dev-workers-ai/>
//! <https://developers.cloudflare.com/workers-ai/models/flux-1-schnell/>
//! <https://developers.cloudflare.com/workers-ai/models/lucid-origin/>
//! <https://developers.cloudflare.com/workers-ai/models/phoenix-1.0/>

use anyhow::{Context as _, Result};
use floway_http::HttpHeaders;
use floway_json::{Json, JsonObject, ObjectExt as _, encode_base64, json, json_object};
use floway_protocols::common::{BufferedHttpBody, HttpMultipartPart, HttpRequestBody, PartValue, UploadedFile};
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::error::OperationError;
use floway_upstream_runtime::http::ResponseHead;
use floway_upstream_runtime::ops::{
    FramedEvent, OpenAIImagesEdits, OpenAIImagesGenerations, OperationOk, OperationResult, ProtocolOp, Reply,
    UpstreamCall,
};
use floway_upstream_runtime::send::Exchange;
use futures_util::future::join_all;

use super::run::{ask, parsed, run_model_path};

type ImagesReply = Reply<Json, FramedEvent>;
type Answer = Exchange<OperationOk<ImagesReply>>;

/// How many pictures OpenAI draws at most for a request.
const MAX_COUNT: u64 = 10;

/// `input_image_0` to `input_image_3`.
const MAX_INPUT_IMAGES: usize = 4;

/// What models take under names of their own, if a client states it.
const NATIVE_PARAMETERS: [&str; 7] = [
    "width",
    "height",
    "steps",
    "num_steps",
    "guidance",
    "seed",
    "negative_prompt",
];

/// Whether a model draws by pictures too.
pub fn takes_images(model: &str) -> bool {
    model.contains("/flux-2-")
}

/// FLUX.1 schnell always draws 1024 by 1024.
fn has_one_size(model: &str) -> bool {
    model.ends_with("/flux-1-schnell")
}

/// Refuses a request that Workers AI has no words for.
fn refusal(message: &str, param: &str) -> OperationError {
    let mut headers = HttpHeaders::new();
    headers.set("content-type", "application/json");
    OperationError::Protocol {
        head: ResponseHead { status: 400, headers },
        error: json!({
            "error": json!({
                "message": message,
                "type": "invalid_request_error",
                "param": param,
                "code": Json::Null,
            }),
        }),
    }
}

/// `1024x1536`, or `None` if the model is to choose.
fn size(parameters: &JsonObject) -> Result<Option<(u32, u32)>, OperationError> {
    let size = parameters.get("size").filter(|size| !size.is_null());
    let Some(size) = size.filter(|size| size.as_str() != Some("auto")) else {
        return Ok(None);
    };
    let sides = size.as_str().and_then(|size| size.split_once('x'));
    let sides = sides.and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)));
    match sides {
        Some(sides) => Ok(Some(sides)),
        None => Err(refusal("size must be \"auto\" or such as \"1024x1024\"", "size")),
    }
}

/// Numbers in forms are texts.
fn count(parameters: &JsonObject) -> Result<u64, OperationError> {
    let Some(count) = parameters.get("n").filter(|count| !count.is_null()) else {
        return Ok(1);
    };
    let count = match count.as_str() {
        Some(count) => count.parse().ok(),
        None => count.as_index(),
    };
    let count = count.filter(|count| (1..=MAX_COUNT).contains(count));
    count.ok_or_else(|| refusal(&format!("n must be an integer from 1 to {MAX_COUNT}"), "n"))
}

/// The input of a model, but for pictures.
fn input(model: &str, parameters: &JsonObject) -> Result<JsonObject, OperationError> {
    let mut input = json_object! { "prompt"?: parameters.get("prompt") };
    if let Some((width, height)) = size(parameters)?.filter(|_| !has_one_size(model)) {
        input.set("width", f64::from(width));
        input.set("height", f64::from(height));
    }
    for name in NATIVE_PARAMETERS {
        if let Some(value) = parameters.get(name).filter(|value| !value.is_null()) {
            input.set(name, value.clone());
        }
    }
    Ok(input)
}

fn form(input: &JsonObject, images: &[UploadedFile]) -> Result<HttpRequestBody> {
    let part = |name: &str, value| HttpMultipartPart {
        name: name.to_owned(),
        value,
        content_type: None,
    };
    let mut parts = Vec::new();
    for (name, value) in input {
        let text = match value.as_str() {
            Some(text) => text.to_owned(),
            None => value
                .stringify()
                .with_context(|| format!("Write the image parameter {name}"))?,
        };
        parts.push(part(name, PartValue::Text(text)));
    }
    for (index, image) in images.iter().enumerate() {
        parts.push(part(&format!("input_image_{index}"), PartValue::File(image.clone())));
    }
    Ok(HttpRequestBody::Multipart(parts))
}

fn request<Op: ProtocolOp>(
    call: &UpstreamCall<Op>,
    input: &JsonObject,
    images: &[UploadedFile],
) -> Result<OutboundHttpRequest> {
    let model = &call.model.upstream_model_id;
    let path = run_model_path(model)?;
    if takes_images(model) {
        // The boundary goes into the type of the content when it is written.
        return Ok(super::request(&call.upstream, &path, "", form(input, images)?)?);
    }
    let body = HttpRequestBody::Json(input.clone().into());
    Ok(super::json_request(&call.upstream, &path, body)?)
}

/// The picture of an answer in base64.
fn picture(body: &BufferedHttpBody) -> Option<Json> {
    if let BufferedHttpBody::Bytes(bytes) = body {
        return Some(encode_base64(bytes).into());
    }
    let answer = parsed(body)?;
    let result = answer.get("result").unwrap_or(&answer);
    result.get("image").filter(|image| image.as_text().is_some()).cloned()
}

/// Draws as many pictures as asked for, each by a request of its own. If one
/// fails, so does all of it.
async fn draw<Op: ProtocolOp<Response = ImagesReply>>(
    call: &UpstreamCall<Op>,
    parameters: &JsonObject,
    images: &[UploadedFile],
) -> Answer {
    let asked = input(&call.model.upstream_model_id, parameters).and_then(|input| Ok((input, count(parameters)?)));
    let (input, count) = match asked {
        Ok(asked) => asked,
        Err(refusal) => return Exchange::undialed(refusal),
    };
    let created = call.services.repo.now_ms().div_euclid(1000);
    let as_openai = |body: &BufferedHttpBody| {
        let data = vec![json!({ "b64_json": picture(body)? })];
        Some(json!({ "created": created, "data": data }))
    };
    let drawn = (0..count).map(|_| ask(call, request(call, &input, images), as_openai));
    let drawn = join_all(drawn).await;
    Exchange {
        dial_started_at: drawn.iter().find_map(|drawn| drawn.dial_started_at),
        outcome: together(drawn.into_iter().map(|drawn| drawn.outcome)),
    }
}

/// The pictures of all answers in the first one.
fn together(answers: impl Iterator<Item = OperationResult<ImagesReply>>) -> OperationResult<ImagesReply> {
    let mut all: Option<OperationOk<ImagesReply>> = None;
    for answer in answers {
        let answer = answer?;
        let Some(first) = &mut all else {
            all = Some(answer);
            continue;
        };
        if let (Reply::Body(first), Reply::Body(next)) = (&mut first.body, &answer.body)
            && let Some(data) = first.as_object_mut().and_then(|first| first.get_mut("data"))
            && let (Some(data), Some(more)) = (data.as_array_mut(), next.get("data").and_then(Json::as_array))
        {
            data.extend_from_slice(more);
        }
    }
    Ok(all.expect("at least one picture is asked for"))
}

pub async fn generate(call: &UpstreamCall<OpenAIImagesGenerations>) -> Answer {
    match call.request.as_object() {
        Some(parameters) => draw(call, parameters, &[]).await,
        None => Exchange::undialed(refusal("The request body must be an object", "body")),
    }
}

pub async fn edit(call: &UpstreamCall<OpenAIImagesEdits>) -> Answer {
    let edits = &call.request;
    let refuse = |message: &str, param: &str| Exchange::undialed(refusal(message, param));
    if !takes_images(&call.model.upstream_model_id) {
        return refuse("This Cloudflare Workers AI model does not take images", "model");
    }
    if edits.mask.is_some() {
        return refuse("Cloudflare Workers AI does not take a mask", "mask");
    }
    if edits.images.len() > MAX_INPUT_IMAGES {
        return refuse("Cloudflare Workers AI takes at most 4 images", "image");
    }
    let files = edits.images.iter().enumerate();
    let files: Option<Vec<_>> = files.map(|(index, image)| image.to_uploaded_file(index)).collect();
    match files {
        Some(files) => draw(call, &edits.parameters, &files).await,
        None => refuse(
            "Cloudflare Workers AI takes images as uploads or data URLs only",
            "image",
        ),
    }
}
