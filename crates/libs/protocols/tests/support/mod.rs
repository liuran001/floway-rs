//! What the vector tests share.
#![allow(dead_code)]

use floway_json::{Json, json};
use floway_protocols::common::{Decoded, ProtocolStreamError, SseFrame, SseReadable, StreamDecoder};

pub fn list(value: &Json) -> &[Json] {
    value.as_array().unwrap_or_else(|| panic!("not a list: {value:?}"))
}

pub fn text(value: &Json) -> &str {
    value.as_str().unwrap_or_else(|| panic!("not a text: {value:?}"))
}

pub fn flag(value: &Json) -> bool {
    value.as_bool().unwrap_or_else(|| panic!("not a boolean: {value:?}"))
}

pub fn at<'v>(value: &'v Json, key: &str) -> &'v Json {
    value.get(key).unwrap_or_else(|| panic!("no {key} in {value:?}"))
}

pub fn written(value: &Json) -> String {
    value.stringify().expect("nothing is spilled")
}

/// Runs `check` over every case of the list `name`; it returns what ran and
/// what is expected, which must be written alike.
pub fn check_all(vectors: &Json, name: &str, check: impl Fn(&Json) -> (Json, Json)) {
    let cases = list(at(vectors, name));
    assert!(!cases.is_empty(), "{name} has no cases");
    let failures: Vec<_> = cases
        .iter()
        .filter_map(|case| {
            let (actual, expected) = check(case);
            let (actual, expected) = (written(&actual), written(&expected));
            (actual != expected).then(|| format!("{}\n  actual   {actual}\n  expected {expected}", written(case)))
        })
        .collect();
    let shown = failures.iter().take(5).cloned().collect::<Vec<_>>().join("\n");
    assert!(
        failures.is_empty(),
        "{name}: {} of {} differ\n{shown}",
        failures.len(),
        cases.len()
    );
}

/// `{ value }` or `{ error }`.
pub fn outcome<T: Into<Json>, E: std::fmt::Display>(result: Result<T, E>) -> Json {
    match result {
        Ok(value) => json!({ "value": value.into() }),
        Err(error) => json!({ "error": error.to_string() }),
    }
}

/// The members of `case` that hold an outcome.
pub fn expected_outcome(case: &Json) -> Json {
    json!({ "value"?: case.get("value"), "error"?: case.get("error") })
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn unhex(text: &str) -> Vec<u8> {
    let digit = |at: usize| u8::from_str_radix(&text[at..at + 2], 16).expect("hex");
    (0..text.len()).step_by(2).map(digit).collect()
}

pub fn sse_json(frame: &SseFrame) -> Json {
    json!({ "type": "sse", "data": frame.data.as_str(), "event"?: frame.event.as_deref() })
}

pub fn raw_json(data: &str) -> Json {
    json!({ "type": "sse-raw", "data": data })
}

pub fn read_json(frame: &SseReadable) -> Json {
    match frame {
        SseReadable::Event(frame) => sse_json(frame),
        SseReadable::Raw(data) => raw_json(data),
    }
}

pub fn readable(frame: &Json) -> SseReadable {
    let data = text(at(frame, "data")).to_owned();
    match text(at(frame, "type")) {
        "sse" => SseReadable::Event(SseFrame {
            event: frame.get("event").map(|event| text(event).to_owned()),
            data,
        }),
        "sse-raw" => SseReadable::Raw(data),
        kind => panic!("unknown frame {kind}"),
    }
}

/// What the driver of a decoder does with it.
pub fn decode(decoder: &mut dyn StreamDecoder, frames: &[Json]) -> (Vec<Json>, Option<ProtocolStreamError>) {
    let mut events = Vec::new();
    for frame in frames {
        match decoder.frame(&readable(frame)) {
            Ok(Decoded::Skip) => {}
            Ok(Decoded::Event(event)) => events.push(event),
            Ok(Decoded::Last(event)) => {
                events.push(event);
                return (events, None);
            }
            Ok(Decoded::Rest(rest)) => {
                events.extend(rest);
                return (events, None);
            }
            Ok(Decoded::End) => return (events, None),
            Err(error) => return (events, Some(error)),
        }
    }
    (events, decoder.finish().err())
}

pub fn stream_error_json(error: &ProtocolStreamError) -> Json {
    let (kind, raw) = match error {
        ProtocolStreamError::Parse { raw, .. } => ("parse", Some(raw.as_str())),
        ProtocolStreamError::Incomplete(_) => ("incomplete", None),
    };
    json!({ "kind": kind, "message": error.to_string(), "raw"?: raw })
}
