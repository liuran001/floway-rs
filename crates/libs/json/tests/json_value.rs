//! JSON parsing and writing, and LazyText, against the TypeScript
//! implementation (`scripts/golden/json-value.mts`).

use std::sync::Arc;

use floway_json::{
    ExternalBlobRef, InlineDataUrlMatch, Json, JsonObject, LazyTextChunk, Text, Unspiller, decode_hex,
    escaped_byte_length, match_inline_data_url_prefix, parse, parse_partial, write_string,
};
use floway_platform::FileStore;
use serde_json::{Value, json};

fn golden() -> Value {
    serde_json::from_str(include_str!("json-value.generated.json")).unwrap()
}

fn cases<'g>(golden: &'g Value, name: &str) -> &'g [Value] {
    let cases = golden[name].as_array().unwrap();
    assert!(!cases.is_empty());
    cases
}

#[test]
fn parses_and_writes_what_typescript_does() {
    for case in cases(&golden(), "parsed") {
        let text = case["text"].as_str().unwrap();
        match (parse(text), case["written"].as_str()) {
            (Ok(value), Some(written)) => assert_eq!(value.stringify().unwrap(), written, "{text}"),
            (Err(_), None) => {}
            (Ok(_), None) => panic!("{text:?} should not parse"),
            (Err(error), Some(_)) => panic!("{text:?}: {error}"),
        }
    }
}

#[test]
fn parses_what_there_is_of_a_text() {
    for case in cases(&golden(), "partial") {
        let text = case["text"].as_str().unwrap();
        let written = parse_partial(text).map(|value| value.stringify().unwrap());
        assert_eq!(written.as_deref().ok(), case["written"].as_str(), "{text}");
    }
}

#[test]
fn writes_strings() {
    for case in cases(&golden(), "strings") {
        let value = parse(case["written"].as_str().unwrap()).unwrap();
        let text = value.as_str().unwrap();
        let mut written = String::new();
        write_string(text, &mut written);
        assert_eq!(written, case["written"].as_str().unwrap());
        assert_eq!(
            escaped_byte_length(text),
            case["escapedByteLength"].as_u64().unwrap() as usize
        );
    }
}

fn chunk(value: &Value) -> LazyTextChunk {
    match value.as_str() {
        Some(text) => LazyTextChunk::Inline(text.into()),
        None => LazyTextChunk::Blob(Arc::new(
            serde_json::from_value::<ExternalBlobRef>(value.clone()).unwrap(),
        )),
    }
}

fn rope(chunks: &Value) -> Text {
    Text::from_chunks(chunks.as_array().unwrap().iter().map(chunk))
}

/// Inline text as a string, spilled text as its chunks.
fn chunks_of(text: &Text) -> Value {
    match text {
        Text::Inline(text) => json!(&**text),
        Text::Lazy(lazy) => lazy
            .chunks()
            .iter()
            .map(|chunk| match chunk {
                LazyTextChunk::Inline(text) => json!(&**text),
                LazyTextChunk::Blob(blob) => json!(**blob),
            })
            .collect(),
    }
}

fn data_url(found: Option<InlineDataUrlMatch<Value>>) -> Value {
    found.map_or(
        Value::Null,
        |found| json!({ "header": found.header, "mimeType": found.mime_type, "rest": found.rest }),
    )
}

#[test]
fn ropes_match_typescript() {
    for case in cases(&golden(), "lazy") {
        let text = rope(&case["chunks"]);
        assert_eq!(chunks_of(&text), case["created"]);
        assert_eq!(text.is_empty(), case["empty"], "{case}");
        let length = match &text {
            Text::Inline(_) => None,
            Text::Lazy(lazy) => lazy.strict_binary_base64_decoded_byte_length(),
        };
        assert_eq!(length, case["base64Length"].as_u64(), "{case}");
        let found = text.match_inline_data_url_prefix().map(|found| InlineDataUrlMatch {
            rest: chunks_of(&found.rest),
            header: found.header,
            mime_type: found.mime_type,
        });
        assert_eq!(data_url(found), case["dataUrl"], "{case}");
        let wrapped = Text::concat([&Text::from("<a>"), &text, &Text::from(""), &text]);
        assert_eq!(chunks_of(&wrapped), case["wrapped"]);
    }
    for case in cases(&golden(), "dataUrls") {
        let found = match_inline_data_url_prefix(case["text"].as_str().unwrap()).map(|found| InlineDataUrlMatch {
            rest: json!(found.rest),
            header: found.header,
            mime_type: found.mime_type,
        });
        assert_eq!(data_url(found), case["dataUrl"], "{case}");
    }
}

/// `{ "$lazy": chunks }` stands for spilled text.
fn build(value: &Value) -> Json {
    match value {
        Value::Array(items) => Json::array(items.iter().map(build).collect()),
        Value::Object(entries) => match entries.get("$lazy") {
            Some(chunks) => rope(chunks).into(),
            None => Json::object(entries.iter().map(|(key, entry)| (key.clone(), build(entry)))),
        },
        other => other.clone().into(),
    }
}

fn unbuild(value: &Json) -> Value {
    match value {
        Json::Text(text @ Text::Lazy(_)) => json!({ "$lazy": chunks_of(text) }),
        Json::Array(items) => items.iter().map(unbuild).collect(),
        Json::Object(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, entry)| (key.clone(), unbuild(entry)))
                .collect(),
        ),
        other => serde_json::from_str(&other.stringify().unwrap()).unwrap(),
    }
}

#[test]
fn unspills_what_typescript_does() {
    let golden = golden();
    let root = tempfile::tempdir().unwrap();
    let files = FileStore::open(root.path()).unwrap();
    for (key, hex) in golden["files"].as_object().unwrap() {
        files
            .put_blocking(key, &decode_hex(hex.as_str().unwrap()).unwrap())
            .unwrap();
    }
    let matches = |parent: &JsonObject, key: &str| key == "text" && !parent.contains_key("skip");
    for case in cases(&golden, "unspilled") {
        let value = build(&case["value"]);
        assert_eq!(value.contains_lazy_text(), case["contains"], "{case}");
        for (outcome, expected) in [
            (Unspiller::new(&files).all(&value), &case["all"]),
            (Unspiller::new(&files).fields(&value, &matches), &case["fields"]),
        ] {
            let outcome = match outcome {
                Ok(value) => json!({ "value": unbuild(&value) }),
                Err(error) => json!({ "error": error.to_string() }),
            };
            assert_eq!(outcome.to_string(), expected.to_string(), "{case}");
        }
    }
}

#[test]
fn clones_share_structure_until_changed() {
    let original = parse(r#"{"a":[1,2],"b":{"c":"text"}}"#).unwrap();
    let mut copy = original.clone();
    copy.as_object_mut().unwrap().insert("d".into(), Json::Null);
    assert_eq!(original.stringify().unwrap(), r#"{"a":[1,2],"b":{"c":"text"}}"#);
    assert_eq!(copy.stringify().unwrap(), r#"{"a":[1,2],"b":{"c":"text"},"d":null}"#);
    let (Some(Json::Array(left)), Some(Json::Array(right))) = (original.get("a"), copy.get("a")) else {
        panic!("a is an array")
    };
    assert!(Arc::ptr_eq(left, right));
}

#[test]
fn refuses_what_it_could_not_drop_or_write() {
    let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
    assert!(parse(&nested(1000)).unwrap().stringify().is_ok());
    assert_eq!(
        parse(&nested(1001)).unwrap_err().to_string(),
        "Too deeply nested value in JSON at position 1000"
    );
}
