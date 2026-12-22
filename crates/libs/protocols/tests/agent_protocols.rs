//! Replays `agent-protocols.generated.json`, the vectors
//! `scripts/golden/agent-protocols.mts` draws from the TypeScript
//! implementation.

mod support;

use std::convert::Infallible;
use std::sync::LazyLock;

use floway_json::{ExternalBlobRef, Json, JsonObject, json, parse};
use floway_protocols::anthropic_messages as messages;
use floway_protocols::common::{BufferedHttpBody, Frame, StreamDecoder};
use floway_protocols::openai_responses as responses;
use responses::canonical_history::{CanonicalHistory, CanonicalHistoryCursor};
use responses::hash_framing::{HashByteSink, HashStream, StreamHasher};
use support::*;

static VECTORS: LazyLock<Json> =
    LazyLock::new(|| parse(include_str!("agent-protocols.generated.json")).expect("the vectors are JSON"));

fn object<'v>(value: &'v Json, key: &str) -> &'v JsonObject {
    at(value, key)
        .as_object()
        .unwrap_or_else(|| panic!("{key} is not an object"))
}

#[test]
fn anthropic_constants() {
    check_all(&VECTORS, "betaHeaders", |case| {
        let names = messages::parse_beta_header(text(at(case, "header"))).map(Json::from);
        (names.collect::<Vec<_>>().into(), at(case, "names").clone())
    });
    assert_eq!(
        written(&messages::prompt_too_long_body()),
        text(at(&VECTORS, "promptTooLong"))
    );
    assert_eq!(
        Json::from(u64::from(messages::FALLBACK_MAX_TOKENS)),
        *at(&VECTORS, "fallbackMaxTokens")
    );
    let codes = messages::WEB_SEARCH_ERROR_CODES.map(Json::from).to_vec();
    assert_eq!(Json::from(codes), *at(&VECTORS, "webSearchErrorCodes"));
    assert_eq!(
        messages::AnthropicId::Message.id([0xab; 12]),
        format!("msg_{}", "ab".repeat(12))
    );
    assert_eq!(
        messages::AnthropicId::Request.id([0; 12]),
        format!("req_{}", "00".repeat(12))
    );
}

#[test]
fn errors() {
    check_all(&VECTORS, "errorValues", |case| {
        let value = at(case, "value");
        let body = BufferedHttpBody::Json(value.clone());
        let actual = json!({
            "value": value,
            "anthropic": messages::is_error(value),
            "anthropicDecoded": messages::decode_error(&body).is_some(),
            "responses": responses::is_error_body(value),
            "responsesDecoded": responses::decode_error(&body).is_some(),
            "responsesEvent": responses::is_error_event(value),
            "streamEvent": responses::is_stream_event(value),
            "terminal": responses::is_terminal_event(value),
        });
        (actual, case.clone())
    });
    let body = BufferedHttpBody::Text(String::new());
    assert_eq!(
        (messages::decode_error(&body), responses::decode_error(&body)),
        (None, None)
    );
}

#[test]
fn anthropic_usage() {
    let created = messages::create_usage(1_u64, 2_u64);
    assert_eq!(written(&created.into()), written(at(&VECTORS, "createdUsage")));
    check_all(&VECTORS, "usages", |case| {
        let (current, delta) = (object(case, "current"), object(case, "delta"));
        let snapshot = messages::usage_snapshot(Some(current));
        let actual = json!({
            "current": current.clone(),
            "delta": delta.clone(),
            "toDelta": messages::to_usage_delta(current),
            "toDeltaEx": messages::to_usage_delta_ex(current),
            "snapshot": snapshot.clone(),
            "merged": messages::merge_usage_snapshot(&snapshot, delta),
        });
        (actual, case.clone())
    });
    assert_eq!(
        written(&messages::usage_snapshot(None).into()),
        r#"{"output_tokens":0}"#
    );
    check_all(&VECTORS, "splits", |case| {
        let argument = |index: usize| list(at(case, "args"))[index].as_f64();
        let split = messages::split_cache_creation_tokens(argument(0), argument(1), argument(2));
        let split = split.map(|split| json!({ "cacheWrite": split.five_minutes, "cacheWrite1h": split.one_hour }));
        (outcome(split), expected_outcome(case))
    });
}

#[test]
fn responses_items() {
    check_all(&VECTORS, "items", |case| {
        let item = at(case, "item");
        let lifecycle =
            |lifecycle: responses::CallLifecycle| json!({ "startFrames": lifecycle.start, "endFrames": lifecycle.end });
        let actual = json!({
            "item": item,
            "input": responses::to_input_item(item).unwrap_or(Json::Null),
            "assistant": responses::is_assistant_input_item(item),
            "boundary": responses::is_output_boundary_item(item),
            "webSearch": lifecycle(responses::web_search_call_lifecycle(item, 3)),
            "image": lifecycle(responses::image_generation_call_lifecycle(item, 3)),
        });
        (actual, case.clone())
    });
    check_all(&VECTORS, "itemTypes", |case| {
        let item = at(case, "item");
        let actual = json!({
            "item": item,
            "assistant": responses::is_assistant_input_item(item),
            "boundary": responses::is_output_boundary_item(item),
        });
        (actual, case.clone())
    });
    use responses::GeneratedItem::*;
    let prefixes = [
        (Message, "msg"),
        (Reasoning, "rs"),
        (WebSearchCall, "ws"),
        (FunctionCall, "fc"),
        (CustomToolCall, "ctc"),
        (Compaction, "cmp"),
        (ImageGenerationCall, "ig"),
    ];
    for (item, prefix) in prefixes {
        assert_eq!(item.id([1; 16]), format!("{prefix}_{}", "01".repeat(16)));
    }
}

#[test]
fn responses_expansion() {
    check_all(&VECTORS, "expansions", |case| {
        let response = at(case, "response");
        let actual = json!({
            "events": outcome(responses::result_to_events(response)),
            "compaction": responses::compaction_to_events(response),
        });
        (
            actual,
            json!({ "events": expected_outcome(case), "compaction": at(case, "compaction") }),
        )
    });
}

#[test]
fn responses_requests() {
    check_all(&VECTORS, "canonicalized", |case| {
        let actual = match responses::canonicalize_payload(at(case, "value")) {
            Ok((model, payload)) => json!({
                "result": json!({ "model": model, "payload": payload.clone() }),
                "compact": responses::to_compact_payload(&payload),
                "websocket": responses::websocket_body(&payload, "served"),
            }),
            Err(error) => json!({
                "result": json!({
                    "error": json!({ "message": error.message, "param"?: error.param, "code"?: error.code }),
                }),
            }),
        };
        let expected = json!({
            "result": at(case, "result"),
            "compact"?: case.get("compact"),
            "websocket"?: case.get("websocket"),
        });
        (actual, expected)
    });
}

#[test]
fn responses_tools() {
    check_all(&VECTORS, "toolPayloads", |case| {
        let mut payload = object(case, "payload").clone();
        let entries = responses::tool_entries(&payload)
            .map(|(path, tool)| json!({ "tool": tool, "path": path.to_string() }))
            .collect::<Vec<_>>();
        responses::fill_empty_namespace_descriptions(&mut payload);
        let expected = json!({ "entries": at(case, "entries"), "filled": at(case, "filled") });
        (json!({ "entries": entries, "filled": payload }), expected)
    });
    let names = responses::WEB_SEARCH_HOSTED_TYPE_NAMES.map(Json::from).to_vec();
    assert_eq!(Json::from(names), *at(&VECTORS, "webSearchTypes"));
}

#[test]
fn streams() {
    check_all(&VECTORS, "streams", |case| {
        let protocol = text(at(case, "protocol"));
        let is_messages = protocol == "anthropic-messages";
        let mut decoder: Box<dyn StreamDecoder> = if is_messages {
            Box::new(messages::MessagesDecoder)
        } else {
            Box::new(responses::ResponsesDecoder::default())
        };
        let (events, error) = decode(&mut *decoder, list(at(case, "frames")));
        let frames: Vec<_> = events.iter().cloned().map(Frame::Event).chain([Frame::Done]).collect();
        let sse = frames.iter().map(|frame| {
            let frame = if is_messages {
                messages::to_sse(frame)
            } else {
                responses::to_sse(frame).map(Some)
            };
            let frame = frame.expect("nothing is spilled");
            frame.as_ref().map_or(Json::Null, sse_json)
        });
        let sse: Vec<_> = sse.collect();
        let collected = if is_messages {
            match messages::collect_to_result(&frames) {
                Err(messages::MessagesStreamError::ToolInput(_)) => json!({ "error": "SyntaxError" }),
                result => outcome(result.map(|result| written(&result))),
            }
        } else {
            outcome(responses::collect_to_result(&frames).map(|result| written(&result)))
        };
        let actual = json!({
            "events": events,
            "error": error.map_or(Json::Null, |error| stream_error_json(&error)),
            "sse": sse,
            "collected": collected,
        });
        let expected = json!({
            "events": at(case, "events"),
            "error": at(case, "error"),
            "sse": at(case, "sse"),
            "collected": at(case, "collected"),
        });
        (actual, expected)
    });
}

#[test]
fn accumulators_show_what_has_come_so_far() {
    let mut accumulator = messages::MessagesAccumulator::default();
    let mut accept = |event: Json| {
        accumulator.accept(&event).expect("a good event");
        accumulator.content_block(1).map(|block| written(&block))
    };
    assert_eq!(accept(json!({ "type": "ping" })), None);
    let started = accept(json!({
        "type": "content_block_start",
        "index": 1_u64,
        "content_block": json!({ "type": "tool_use", "input": json!({}) }),
    }));
    assert_eq!(started.as_deref(), Some(r#"{"type":"tool_use","input":{}}"#));
    let delta = accept(json!({
        "type": "content_block_delta",
        "index": 1_u64,
        "delta": json!({ "type": "input_json_delta", "partial_json": "{\"a\":[1.0,2" }),
    }));
    assert_eq!(delta, started);
    let stopped = accept(json!({ "type": "content_block_stop", "index": 1_u64 }));
    assert_eq!(stopped.as_deref(), Some(r#"{"type":"tool_use","input":{"a":[1.0]}}"#));

    let mut accumulator = responses::ResponsesAccumulator::default();
    assert_eq!(accumulator.outcome(), responses::Outcome::MissingTerminal);
    for (index, item) in [(2_u64, "c"), (0, "a"), (2, "b")] {
        accumulator.accept(&json!({ "type": "response.output_item.done", "output_index": index, "item": item }));
    }
    assert_eq!(accumulator.output_item(2), Some(&"b".into()));
    assert_eq!(accumulator.output_item(1), None);
    assert_eq!(
        accumulator.output_items().cloned().collect::<Vec<_>>(),
        ["a".into(), "b".into()]
    );
    let error = json!({ "type": "error", "message": "boom" });
    accumulator.accept(&error);
    assert_eq!(accumulator.outcome(), responses::Outcome::Error(&error));
    let response = json!({ "status": "completed" });
    let completed = json!({ "type": "response.completed", "response": &response });
    accumulator.accept(&completed);
    accumulator.accept(&json!({ "type": "response.failed", "response": json!({}) }));
    assert_eq!(
        accumulator.outcome(),
        responses::Outcome::Response {
            event: &completed,
            response: &response
        }
    );

    let mut accumulator = responses::ResponsesAccumulator::default();
    accumulator.accept(&json!({ "type": "response.failed", "response": Json::Null }));
    assert_eq!(accumulator.outcome(), responses::Outcome::MissingResponse);
}

/// A hash whose checkpoints are the bytes themselves.
struct Bytes;

#[derive(Default)]
struct ByteStream(Vec<u8>);

impl HashByteSink for ByteStream {
    type Error = Infallible;

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), Infallible> {
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn write_blob(&mut self, blob: &ExternalBlobRef) -> Result<(), Infallible> {
        panic!("nothing is spilled: {blob:?}")
    }
}

impl HashStream for ByteStream {
    type Checkpoint = Vec<u8>;

    fn write_checkpoint(&mut self, checkpoint: &Vec<u8>) -> Result<(), Infallible> {
        self.write_bytes(checkpoint)
    }

    fn checkpoint(&mut self) -> Vec<u8> {
        self.0.clone()
    }
}

impl StreamHasher for Bytes {
    type Checkpoint = Vec<u8>;
    type Error = Infallible;
    type Stream<'h> = ByteStream;

    fn stream(&self) -> ByteStream {
        ByteStream::default()
    }

    fn resume(&self, checkpoint: &Vec<u8>) -> Result<ByteStream, Infallible> {
        Ok(ByteStream(checkpoint.clone()))
    }

    /// FNV-1a.
    fn finalize(&self, checkpoint: &Vec<u8>) -> Result<String, Infallible> {
        let hash = checkpoint.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
        Ok(format!("{hash:x}"))
    }
}

#[test]
fn histories() {
    check_all(&VECTORS, "histories", |case| {
        let history = list(at(case, "history"));
        let seed = CanonicalHistory::new(b"seed".to_vec());
        let Ok(mut cursor) = CanonicalHistoryCursor::new(&Bytes, &seed);
        let hashes = history.iter().map(|item| {
            let Ok(()) = cursor.feed(item);
            let Ok(hash) = cursor.state().finalize(&Bytes);
            hash.into()
        });
        let hashes: Vec<Json> = hashes.collect();

        // A history advanced in two turns is the one read at once.
        for split in 0..=history.len() {
            let (first, second) = history.split_at(split);
            let Ok(turn) = seed.advance(&Bytes, first);
            let Ok(turn) = turn.advance(&Bytes, second);
            let Ok(hash) = turn.finalize(&Bytes);
            assert_eq!(hashes.last(), Some(&hash.into()));
        }
        let Ok(hash) = cursor.flush_and_finalize();
        assert_eq!(hashes.last(), Some(&hash.into()));
        (hashes.into(), at(case, "hashes").clone())
    });
}
