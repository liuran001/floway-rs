//! Replays `protocols.generated.json`, the vectors
//! `scripts/golden/protocols.mts` draws from the TypeScript implementation.

mod support;

use std::sync::LazyLock;

use bytes::Bytes;
use floway_json::{ExternalBlobEncoding, ExternalBlobRef, Json, JsonObject, LazyTextChunk, Text, json, parse};
use floway_protocols::common::media_type::MediaType;
use floway_protocols::common::{
    BufferedHttpBody, Extras, FAST_SERVICE_TIER, FileContent, Frame, HttpRequestBody, OpenAIErrorExtra, PartValue,
    SseFrame, SseParser, SseReadable, SseWritable, StreamDecoder, UploadedFile, decode_openai_error,
    google_rpc_http_status_code, google_rpc_status_for_http_status, is_base64_image_data_url, is_fast_service_tier,
    is_openai_error_body, is_openai_usage_only_event_shape, openai_error_body, openai_error_payload_message,
    parse_base64_image_data_url, split_inclusive_input_tokens, split_inclusive_output_tokens,
};
use floway_protocols::decision::DecisionProtocol;
use floway_protocols::openai_images::{ImagesEditsRequest, ImagesEditsSource};
use floway_protocols::rerank::RerankProtocol;
use floway_protocols::{
    gemini_generate_content as gemini, openai_audio as audio, openai_chat_completions as chat,
    openai_completions as completions, openai_images as images,
};

use support::*;

static VECTORS: LazyLock<Json> =
    LazyLock::new(|| parse(include_str!("protocols.generated.json")).expect("the vectors are JSON"));

/// Lengths that differ from call to call, and cover every small one.
struct Pieces(u32);

impl Pieces {
    fn next(&mut self, most: usize) -> usize {
        self.0 = self.0.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        1 + (self.0 >> 16) as usize % most
    }
}

#[test]
fn reads_event_streams_in_any_pieces() {
    let mut pieces = Pieces(3);
    let read = |bytes: &[u8], mut length: Box<dyn FnMut() -> usize + '_>| {
        let mut parser = SseParser::new();
        let mut frames = Vec::new();
        let mut rest = bytes;
        while !rest.is_empty() {
            let (chunk, after) = rest.split_at(length().min(rest.len()));
            parser.feed(chunk, &mut frames);
            rest = after;
        }
        parser.finish(&mut frames);
        written(&Json::array(frames.iter().map(read_json).collect()))
    };
    for case in list(at(&VECTORS, "reads")) {
        let bytes = unhex(text(at(case, "bytes")));
        let expected = written(at(case, "frames"));
        let shown = String::from_utf8_lossy(&bytes).into_owned();
        assert_eq!(read(&bytes, Box::new(|| usize::MAX)), expected, "at once: {shown:?}");
        assert_eq!(read(&bytes, Box::new(|| 1)), expected, "byte by byte: {shown:?}");
        for _ in 0..4 {
            assert_eq!(
                read(&bytes, Box::new(|| pieces.next(9))),
                expected,
                "in pieces: {shown:?}"
            );
        }
    }
}

#[test]
fn yields_frames_as_soon_as_they_end() {
    let mut parser = SseParser::new();
    let mut frames = Vec::new();
    parser.feed(b"data: a\n", &mut frames);
    assert!(frames.is_empty());
    parser.feed(b"\r", &mut frames);
    assert_eq!(frames, [SseReadable::Event(SseFrame::new("a"))]);
    parser.feed(b"\ndata: b\r\r", &mut frames);
    assert_eq!(frames.len(), 2);
}

#[test]
fn writes_event_streams() {
    check_all(&VECTORS, "writes", |case| {
        let frame = at(case, "frame");
        let writable = match text(at(frame, "type")) {
            "sse-comment" => SseWritable::Comment(text(at(frame, "comment")).to_owned()),
            _ => match readable(frame) {
                SseReadable::Event(frame) => SseWritable::Event(frame),
                SseReadable::Raw(data) => SseWritable::Raw(data),
            },
        };
        let mut out = Vec::new();
        let result = writable.write(&mut out);
        let result = result.map(|()| String::from_utf8(out).expect("text"));
        (outcome(result), expected_outcome(case))
    });
}

#[test]
fn media_types() {
    check_all(&VECTORS, "mediaTypes", |case| {
        let value = text(at(case, "text"));
        let media_type = MediaType::parse(value);
        let is = |test: fn(&MediaType) -> bool| media_type.as_ref().is_some_and(test);
        let actual = json!({
            "text": value,
            "essence": media_type.as_ref().map_or(Json::Null, |media_type| media_type.essence().into()),
            "json": is(MediaType::is_json),
            "xml": is(MediaType::is_xml),
            "textual": is(MediaType::is_textual),
            "eventStream": is(MediaType::is_event_stream),
            "image": is(MediaType::is_image),
            "multipart": is(MediaType::is_multipart_form_data),
        });
        (actual, case.clone())
    });
}

#[test]
fn image_data_urls() {
    check_all(&VECTORS, "dataUrls", |case| {
        let url = text(at(case, "url"));
        let parsed = parse_base64_image_data_url(url);
        let actual = json!({
            "url": url,
            "parsed": parsed.map_or(Json::Null, |url| json!({ "mimeType": url.mime_type, "base64": url.base64 })),
            "is": is_base64_image_data_url(&url.into()),
        });
        (actual, case.clone())
    });
}

#[test]
fn spilled_image_data_urls() {
    let url = |media_type: &str| {
        let data = ExternalBlobRef {
            file_key: "f".to_owned(),
            sha256: String::new(),
            text_hash: None,
            text_byte_length: 4,
            raw_byte_length: 3,
            json_escaped_byte_length: 4,
            encoding: ExternalBlobEncoding::Base64Binary,
        };
        Text::from_chunks([
            LazyTextChunk::Inline(format!("data:{media_type};base64,").into()),
            LazyTextChunk::Blob(data.into()),
        ])
    };
    assert!(is_base64_image_data_url(&url("image/png")));
    assert!(!is_base64_image_data_url(&url("text/plain")));
    assert!(!is_base64_image_data_url(&url("image")));
    assert!(!is_base64_image_data_url(&Text::concat([
        &"x".into(),
        &url("image/png")
    ])));

    let edit = |reference: Json| ImagesEditsRequest {
        images: vec![ImagesEditsSource::Inline(
            reference.as_object().expect("an object").clone(),
        )],
        mask: None,
        parameters: JsonObject::new(),
    };
    let HttpRequestBody::Multipart(parts) = edit(json!({ "image_url": url("image/png") })).serialize("m") else {
        panic!("a spilled image is a file");
    };
    let PartValue::File(UploadedFile {
        media_type, content, ..
    }) = &parts[0].value
    else {
        panic!("not a file");
    };
    assert_eq!(media_type, "image/png");
    assert!(matches!(content, FileContent::LazyBase64 { byte_length: 3, .. }));
    for reference in [
        json!({ "image_url": url("text/plain") }),
        json!({ "image_url": Text::concat([&url("image/png"), &"!".into()]) }),
    ] {
        assert!(matches!(edit(reference).serialize("m"), HttpRequestBody::Json(_)));
    }
    let upload = ImagesEditsSource::Upload(UploadedFile {
        name: "a".to_owned(),
        media_type: media_type.clone(),
        content: content.clone(),
    });
    let mut request = edit(json!({ "file_id": "x" }));
    request.images = vec![upload];
    let images = request.serialize_json("m");
    let image = &list(at(&images, "images"))[0];
    assert_eq!(at(image, "image_url").as_text(), Some(&url("image/png")));
}

#[test]
fn gemini_part_positions() {
    let mut parts = gemini::Parts::default();
    assert!(parts.is_empty());
    let positions = [
        json!({ "text": "a" }),
        json!({ "text": "b", "thought": false }),
        json!({ "text": "c", "thought": true }),
        json!({ "text": "d" }),
        json!({ "text": "e" }),
    ]
    .map(|part| parts.append(&part));
    assert_eq!(positions, [0, 0, 1, 2, 2]);
    assert_eq!(parts.len(), 3);
}

#[test]
fn unknown_fields() {
    check_all(&VECTORS, "extras", |case| {
        let mut extras = Extras::default();
        for source in list(at(case, "sources")) {
            extras.capture(source, &["known"]);
        }
        let mut result = JsonObject::new();
        extras.write_to(&mut result);
        (result.into(), at(case, "result").clone())
    });
}

#[test]
fn token_counts() {
    let argument = |case: &Json, index: usize| list(at(case, "args"))[index].as_f64();
    check_all(&VECTORS, "splitInput", |case| {
        let inclusive = argument(case, 0).expect("a number");
        let split = split_inclusive_input_tokens(inclusive, argument(case, 1), argument(case, 2));
        let split = split.map(|split| {
            json!({
                "input": split.input,
                "cacheRead": split.cache_read,
                "cacheWrite": split.cache_write,
            })
        });
        (outcome(split), expected_outcome(case))
    });
    check_all(&VECTORS, "splitOutput", |case| {
        let inclusive = argument(case, 0).expect("a number");
        let split = split_inclusive_output_tokens(inclusive, argument(case, 1));
        let split = split.map(|split| json!({ "output": split.output, "reasoning": split.reasoning }));
        (outcome(split), expected_outcome(case))
    });
}

#[test]
fn error_statuses() {
    check_all(&VECTORS, "statuses", |case| {
        let status = at(case, "status").as_f64().expect("a number");
        let actual = json!({
            "status": status,
            "name": google_rpc_status_for_http_status(status as u16).map_or(Json::Null, Json::from),
            "code": f64::from(google_rpc_http_status_code(status)),
        });
        (actual, case.clone())
    });
    assert_eq!(google_rpc_http_status_code(404.5), 500);
}

#[test]
fn error_bodies() {
    let extra = |param: Option<&str>, code: Option<Option<&str>>| OpenAIErrorExtra {
        param: param.map(str::to_owned),
        code: code.map(|code| code.map(str::to_owned)),
    };
    let actual = Json::array(vec![
        openai_error_body("m", "invalid_request_error", extra(None, None)),
        openai_error_body("m", "k", extra(None, None)),
        openai_error_body("m", "k", extra(Some("p"), None)),
        openai_error_body("m", "k", extra(None, Some(Some("c")))),
        openai_error_body("m", "k", extra(Some("p"), Some(None))),
    ]);
    assert_eq!(written(&actual), written(at(&VECTORS, "errorBodies")));
}

#[test]
fn payloads() {
    check_all(&VECTORS, "payloads", |case| {
        let value = at(case, "value");
        let body = BufferedHttpBody::Json(value.clone());
        let actual = json!({
            "value": value,
            "message": openai_error_payload_message(value).map_or(Json::Null, Json::from),
            "usageOnly": is_openai_usage_only_event_shape(value),
            "openaiBody": is_openai_error_body(value),
            "openaiDecoded": decode_openai_error(&body).is_some(),
            "geminiEvent": gemini::is_error_event(value),
            "geminiDecoded": gemini::decode_error(&body).cloned().unwrap_or(Json::Null),
        });
        (actual, case.clone())
    });
    assert_eq!(decode_openai_error(&BufferedHttpBody::Text("{}".to_owned())), None);
    assert_eq!(gemini::decode_error(&BufferedHttpBody::None), None);
}

fn completions_result(frames: &[Frame]) -> Result<Json, completions::CompletionsStreamError> {
    let mut accumulator = completions::CompletionsAccumulator::default();
    for frame in frames {
        if let Frame::Event(event) = frame {
            accumulator.accept(event)?;
        }
    }
    Ok(accumulator.result())
}

#[test]
fn streams() {
    check_all(&VECTORS, "streams", |case| {
        let choices = at(case, "expectedChoices").as_index().expect("a count");
        let protocol = text(at(case, "protocol"));
        let mut decoder: Box<dyn StreamDecoder> = match protocol {
            "openai-chat-completions" => Box::new(chat::ChatCompletionsDecoder::new(choices)),
            "openai-completions" => Box::new(completions::CompletionsDecoder),
            "openai-images" => Box::new(images::ImagesDecoder),
            "openai-audio" => Box::new(audio::TranscriptionsDecoder),
            "gemini-generate-content" => Box::new(gemini::GenerateContentDecoder),
            _ => panic!("unknown protocol {protocol}"),
        };
        let (events, error) = decode(&mut *decoder, list(at(case, "frames")));
        let error = error.map_or(Json::Null, |error| stream_error_json(&error));

        let include_usage = flag(at(case, "includeUsageChunk"));
        let done = flag(at(case, "done")).then_some(Frame::Done);
        let frames: Vec<_> = events.iter().cloned().map(Frame::Event).chain(done).collect();
        let to_sse = |frame: &Frame| {
            let frame = match protocol {
                "openai-chat-completions" => {
                    chat::to_sse(frame, include_usage).map(|frame| frame.as_ref().map(sse_json))
                }
                "openai-completions" => completions::to_sse(frame).map(|frame| Some(sse_json(&frame))),
                "openai-images" => images::to_sse(frame).map(|frame| frame.as_ref().map(sse_json)),
                _ => gemini::to_sse(frame).map(|frame| {
                    frame.map(|frame| match frame {
                        SseWritable::Event(frame) => sse_json(&frame),
                        SseWritable::Raw(data) => raw_json(&data),
                        SseWritable::Comment(comment) => panic!("a comment: {comment}"),
                    })
                }),
            };
            frame.expect("nothing is spilled").unwrap_or(Json::Null)
        };
        let collected = match protocol {
            "openai-chat-completions" => Some(outcome(chat::collect_to_result(&frames))),
            "openai-completions" => Some(outcome(completions_result(&frames))),
            "openai-images" => Some(outcome(images::collect_to_result(&frames))),
            "openai-audio" => None,
            _ => Some(outcome(gemini::collect_to_result(&frames))),
        };
        let sse = collected
            .is_some()
            .then(|| Json::array(frames.iter().map(to_sse).collect()));
        let actual = json!({ "events": events, "error": error, "sse"?: sse, "collected"?: collected });
        let expected = json!({
            "events": at(case, "events"),
            "error": at(case, "error"),
            "sse"?: case.get("sse"),
            "collected"?: case.get("collected"),
        });
        (actual, expected)
    });
}

#[test]
fn chat_completions_history() {
    check_all(&VECTORS, "messages", |case| {
        let message = at(case, "message").as_object().expect("an object");
        (
            chat::to_input_assistant_message(message).into(),
            at(case, "input").clone(),
        )
    });
}

#[test]
fn gemini_parts() {
    let kind_name = |kind: gemini::PartKind| match kind {
        gemini::PartKind::Text => "text",
        gemini::PartKind::InlineData => "inline_data",
        gemini::PartKind::FunctionCall => "function_call",
        gemini::PartKind::FunctionResponse => "function_response",
        gemini::PartKind::FileData => "file_data",
        gemini::PartKind::ExecutableCode => "executable_code",
        gemini::PartKind::CodeExecutionResult => "code_execution_result",
        gemini::PartKind::ToolCall => "tool_call",
        gemini::PartKind::ToolResponse => "tool_response",
    };
    check_all(&VECTORS, "parts", |case| {
        let part = at(case, "part").as_object().expect("an object");
        let kind = gemini::part_kind(part).map(|kind| kind.map_or(Json::Null, |kind| kind_name(kind).into()));
        let actual = json!({ "has": gemini::has_part_data(part), "kind": outcome(kind) });
        (
            actual,
            json!({ "has": at(case, "has"), "kind": expected_outcome(case) }),
        )
    });
}

#[test]
fn gemini_requests_and_reasons() {
    check_all(&VECTORS, "geminiRequests", |case| {
        let payload = at(case, "payload");
        let actual = json!({
            "payload": payload,
            "wantsImage": gemini::wants_image_output(payload),
            "hasImages": gemini::has_inline_input_images(payload),
        });
        (actual, case.clone())
    });
    check_all(&VECTORS, "blockReasons", |case| {
        let reason = at(case, "reason");
        let actual = json!({
            "reason": reason,
            "blocks": gemini::is_prompt_block_reason(Some(reason)),
            "finishes": gemini::is_terminal_finish_reason(Some(reason)),
        });
        (actual, case.clone())
    });
    check_all(&VECTORS, "mergedLogprobs", |case| {
        let given = |key: &str| case.get(key).filter(|value| !value.is_null());
        let merged = gemini::merge_logprobs_result(given("earlier"), given("later"));
        (merged.unwrap_or(Json::Null), at(case, "merged").clone())
    });
}

fn uploaded(file: &Json) -> UploadedFile {
    UploadedFile {
        name: text(at(file, "name")).to_owned(),
        media_type: text(at(file, "mediaType")).to_owned(),
        content: FileContent::Bytes(Bytes::from(unhex(text(at(file, "bytes"))))),
    }
}

fn body_json(body: &HttpRequestBody) -> Json {
    let file = |file: &UploadedFile| match &file.content {
        FileContent::Bytes(bytes) => json!({
            "name": file.name.as_str(),
            "mediaType": file.media_type.as_str(),
            "bytes": hex(bytes),
        }),
        FileContent::LazyBase64 { .. } => panic!("nothing is spilled"),
    };
    match body {
        HttpRequestBody::Json(value) => json!({ "kind": "json", "value": value }),
        HttpRequestBody::Multipart(parts) => {
            let parts = parts.iter().map(|part| {
                assert_eq!(part.content_type, None);
                let value = match &part.value {
                    PartValue::Text(text) => text.as_str().into(),
                    PartValue::File(uploaded) => file(uploaded),
                };
                json!({ "name": part.name.as_str(), "value": value })
            });
            json!({ "kind": "multipart", "parts": parts.collect::<Vec<_>>() })
        }
        body => panic!("unexpected {body:?}"),
    }
}

#[test]
fn image_edits() {
    check_all(&VECTORS, "edits", |case| {
        let source = |source: &Json| {
            let reference = || at(source, "reference").as_object().expect("an object").clone();
            match text(at(source, "type")) {
                "upload" => ImagesEditsSource::Upload(uploaded(at(source, "file"))),
                "inline" => ImagesEditsSource::Inline(reference()),
                _ => ImagesEditsSource::Reference(reference()),
            }
        };
        let request = at(case, "request");
        let parsed = ImagesEditsRequest {
            images: list(at(request, "images")).iter().map(source).collect(),
            mask: request.get("mask").map(source),
            parameters: at(request, "parameters").as_object().expect("an object").clone(),
        };
        let actual = json!({
            "request": request,
            "json": parsed.serialize_json("served"),
            "body": body_json(&parsed.serialize("served")),
        });
        (actual, case.clone())
    });
}

#[test]
fn transcription_forms() {
    check_all(&VECTORS, "transcription", |case| {
        let entry = |entry: &Json| {
            let value = at(entry, "value");
            let value = match value.as_str() {
                Some(text) => PartValue::Text(text.to_owned()),
                None => PartValue::File(uploaded(value)),
            };
            (text(at(entry, "name")).to_owned(), value)
        };
        let request = audio::TranscriptionRequest {
            entries: list(at(case, "entries")).iter().map(entry).collect(),
        };
        let actual = json!({
            "entries": at(case, "entries"),
            "field": body_json(&request.serialize(Some("served"))),
            "path": body_json(&request.serialize(None)),
        });
        (actual, case.clone())
    });
}

#[test]
fn names() {
    check_all(&VECTORS, "tiers", |case| {
        let tier = at(case, "tier");
        (is_fast_service_tier(tier.as_str()).into(), at(case, "fast").clone())
    });
    assert!(is_fast_service_tier(Some(FAST_SERVICE_TIER)));

    let rerank = json!({
        "DEFAULT_RERANK_PATHS": Json::Object(std::sync::Arc::new(
            RerankProtocol::ALL.iter().map(|protocol| (protocol.as_str().to_owned(), protocol.default_path().into())).collect(),
        )),
        "RERANK_PROTOCOLS": RerankProtocol::ALL.iter().map(|protocol| protocol.as_str().into()).collect::<Vec<Json>>(),
    });
    assert_eq!(written(&rerank), written(at(&VECTORS, "rerank")));
    let decision = json!({
        "DECISION_PROTOCOLS": DecisionProtocol::ALL.iter().map(|protocol| protocol.as_str().into()).collect::<Vec<Json>>(),
        "DEFAULT_DECISION_PATHS": Json::Object(std::sync::Arc::new(
            DecisionProtocol::ALL.iter().map(|protocol| (protocol.as_str().to_owned(), protocol.default_path().into())).collect(),
        )),
    });
    assert_eq!(written(&decision), written(at(&VECTORS, "decision")));
    for protocol in RerankProtocol::ALL {
        assert_eq!(RerankProtocol::from_name(protocol.as_str()), Some(protocol));
        assert_eq!(protocol.is_source(), !protocol.as_str().starts_with("dashscope"));
    }
    for protocol in DecisionProtocol::ALL {
        assert_eq!(DecisionProtocol::from_name(protocol.as_str()), Some(protocol));
    }
    assert_eq!(RerankProtocol::from_name("cohere"), None);
    assert_eq!(DecisionProtocol::from_name(""), None);
}
