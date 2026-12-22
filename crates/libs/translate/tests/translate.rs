//! Replays `translate.generated.json`, the vectors
//! `scripts/golden/translate.mts` draws from the TypeScript implementation.
//! `FLOWAY_TRANSLATE_VECTORS` names another file of them.

mod common;

use std::sync::Arc;

use common::{AMBIENT, Failures, describe, list, spelled, text, told_like};
use floway_json::{Json, JsonNumber, json, json_object, parse};
use floway_platform::FileStore;
use floway_protocols::common::Frame;
use floway_translate::{
    Protocol, SidecarCodec, SidecarValue, TranslateError, TranslateOptions, Translation, translate,
};

/// Spells a sidecar as JSON, with marks for what JSON has no value for.
struct JsonCodec;

fn encode(value: SidecarValue) -> Json {
    match value {
        SidecarValue::Null => Json::Null,
        SidecarValue::Bool(value) => value.into(),
        SidecarValue::Number(value) => value.into(),
        SidecarValue::Text(value) => value.into(),
        SidecarValue::Bytes(bytes) => {
            let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            json!({ "$bytes": hex })
        }
        SidecarValue::Array(items) => items.into_iter().map(encode).collect::<Vec<_>>().into(),
        SidecarValue::Map(entries) => Json::object(entries.into_iter().map(|(key, value)| (key, encode(value)))),
        SidecarValue::Tagged(tag, value) => json!({ "$tag": json!([tag, encode(*value)]) }),
    }
}

fn decode(value: &Json) -> SidecarValue {
    match value {
        Json::Null => SidecarValue::Null,
        Json::Bool(value) => SidecarValue::Bool(*value),
        Json::Number(value) => SidecarValue::Number(value.clone()),
        Json::Text(_) => SidecarValue::Text(value.as_str().unwrap_or_default().into()),
        Json::Array(items) => SidecarValue::Array(items.iter().map(decode).collect()),
        Json::Object(entries) => {
            if let Some([tag, value]) = value.get("$tag").and_then(Json::as_array) {
                return SidecarValue::Tagged(tag.as_index().unwrap(), Box::new(decode(value)));
            }
            if let Some(hex) = value.get("$bytes").and_then(Json::as_str) {
                let byte = |at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap();
                return SidecarValue::Bytes((0..hex.len()).step_by(2).map(byte).collect());
            }
            SidecarValue::Map(
                entries
                    .iter()
                    .map(|(key, value)| (key.clone(), decode(value)))
                    .collect(),
            )
        }
    }
}

type CodecError = Box<dyn std::error::Error + Send + Sync>;

impl SidecarCodec for JsonCodec {
    fn encode(&self, sidecar: SidecarValue) -> Result<String, CodecError> {
        Ok(format!("sidecar:{}", encode(sidecar).stringify()?))
    }

    fn decode(&self, text: &str) -> Result<Option<SidecarValue>, CodecError> {
        let sidecar = text.strip_prefix("sidecar:").map(parse).transpose()?;
        Ok(sidecar.as_ref().map(decode))
    }
}

struct Pair<'v> {
    source: Protocol,
    target: Protocol,
    options: TranslateOptions<'v>,
}

impl<'v> Pair<'v> {
    fn new(case: &Json, files: &'v FileStore) -> Self {
        let protocol = |key| Protocol::from_name(text(case, key)).unwrap();
        let option = |key| case.get("options").and_then(|options| options.get(key));
        Self {
            source: protocol("source"),
            target: protocol("target"),
            options: TranslateOptions {
                sidecar_codec: Arc::new(JsonCodec),
                files,
                fallback_max_output_tokens: option("fallbackMaxOutputTokens").and_then(Json::as_index),
                fallback_model: option("fallbackModel").and_then(Json::as_str).map(str::to_owned),
                ambient: AMBIENT,
            },
        }
    }

    fn translate(&self, payload: &Json) -> Result<Translation, TranslateError> {
        translate(self.source, self.target, payload, &self.options)
    }
}

fn frame(event: &Json) -> Frame {
    match event {
        Json::Null => Frame::Done,
        event => Frame::Event(event.clone()),
    }
}

/// What a client is sent for the upstream's events.
fn respond(translation: &Translation, upstream: &[Json]) -> Json {
    let mut events = translation.events(1_700_000_000);
    let mut out = Vec::new();
    let failure = upstream
        .iter()
        .try_for_each(|event| events.accept(&frame(event), &mut out))
        .and_then(|()| events.finish(&mut out));
    let frames = out.into_iter().map(|frame| match frame {
        Frame::Event(event) => event,
        Frame::Done => Json::Null,
    });
    let mut result = json_object! { "frames": frames.collect::<Vec<_>>() };
    if let Err(error) = failure {
        result.extend(describe(&error));
    }
    result.into()
}

#[test]
fn translates_conversations() {
    let directory = tempfile::tempdir().unwrap();
    let files = FileStore::open(directory.path()).unwrap();
    let vectors = common::vectors("FLOWAY_TRANSLATE_VECTORS", include_str!("translate.generated.json"));
    let mut failures = Failures::default();
    let mut checked = 0;
    for (index, case) in list(&vectors, "translations").iter().enumerate() {
        let pair = Pair::new(case, &files);
        for (turn, entry) in list(case, "turns").iter().enumerate() {
            checked += 1;
            let name = format!("{index}/{turn} {} to {}", pair.source.name(), pair.target.name());
            let translation = pair.translate(entry.get("payload").unwrap());
            let result = match &translation {
                Ok(translation) => json_object! { "payload": &translation.payload },
                Err(error) => describe(error),
            };
            let expected = entry.get("result").unwrap();
            let result = told_like(result.into(), expected);
            if !failures.check(&format!("{name} result"), &result, expected) {
                break;
            }
            let Ok(translation) = translation else { break };
            let expected = entry.get("response").unwrap();
            let response = told_like(respond(&translation, list(entry, "upstream")), expected);
            if !failures.check(&format!("{name} response"), &response, expected) {
                break;
            }
        }
    }
    failures.finish(checked);
}

/// Stored Responses items come with their long texts in files.
#[test]
fn translates_spilled_texts() {
    let directory = tempfile::tempdir().unwrap();
    let files = FileStore::open(directory.path()).unwrap();
    let vectors = common::vectors("FLOWAY_TRANSLATE_VECTORS", include_str!("translate.generated.json"));
    let mut failures = Failures::default();
    let mut checked = 0;
    let cases = list(&vectors, "translations").iter().enumerate();
    for (index, case) in cases.filter(|(_, case)| text(case, "source") == "openaiResponses") {
        let pair = Pair::new(case, &files);
        for (turn, entry) in list(case, "turns").iter().enumerate() {
            let payload = common::spill_input(entry.get("payload").unwrap(), &files);
            checked += usize::from(payload.contains_lazy_text());
            let result = match &pair.translate(&payload) {
                Ok(translation) => json_object! { "payload": common::unspill(&translation.payload, &files) },
                Err(error) => describe(error),
            };
            let expected = entry.get("result").unwrap();
            let name = format!("{index}/{turn} openaiResponses to {}", pair.target.name());
            failures.check(&name, &told_like(result.into(), expected), expected);
        }
    }
    assert!(checked > 0, "no text was spilled");
    failures.finish(checked);
}

/// A group of tools may be declared among the stored items.
#[test]
fn spilled_descriptions_of_groups_hold_for_their_tools() {
    let directory = tempfile::tempdir().unwrap();
    let files = FileStore::open(directory.path()).unwrap();
    let options = json!({ "source": "openaiResponses", "target": "openaiChatCompletions" });
    let pair = Pair::new(&options, &files);
    let tool = json!({ "type": "function", "name": "f", "description": "What the tool itself is for." });
    let group =
        json!({ "type": "namespace", "name": "g", "description": "What they are all for.", "tools": json!([tool]) });
    let tools = json!({ "type": "additional_tools", "role": "developer", "tools": json!([group]) });
    let user = json!({ "type": "message", "role": "user", "content": "hi" });
    let payload = json!({ "model": "m", "stream": true, "input": json!([tools, user]) });
    let translation = pair.translate(&common::spill_input(&payload, &files)).unwrap();
    assert!(translation.payload.contains_lazy_text());
    let payload = common::unspill(&translation.payload, &files);
    let function = list(&payload, "tools")[0].get("function").unwrap();
    assert_eq!(
        text(function, "description"),
        "What they are all for.\n\nWhat the tool itself is for."
    );
}

#[test]
fn translates_errors() {
    let directory = tempfile::tempdir().unwrap();
    let files = FileStore::open(directory.path()).unwrap();
    let vectors = common::vectors("FLOWAY_TRANSLATE_VECTORS", include_str!("translate.generated.json"));
    let mut failures = Failures::default();
    let mut checked = 0;
    for case in list(&vectors, "errors") {
        let pair = Pair::new(case, &files);
        let translation = pair.translate(&minimal_payload(pair.source)).unwrap();
        for body in list(case, "bodies") {
            checked += 1;
            let statuses = [400, 429, 503].map(|status| {
                translation.error(status, body.get("body").unwrap()).map_or(
                    Json::Null,
                    |(status, body)| json!({ "status": u64::from(status), "body": body }),
                )
            });
            let name = format!(
                "{} to {} {}",
                pair.source.name(),
                pair.target.name(),
                spelled(body.get("body").unwrap())
            );
            failures.check(&name, &statuses.to_vec().into(), body.get("statuses").unwrap());
        }
    }
    failures.finish(checked);
}

fn minimal_payload(source: Protocol) -> Json {
    let payload = match source {
        Protocol::GeminiGenerateContent => r#"{"contents":[]}"#,
        Protocol::OpenAiResponses => r#"{"stream":true,"input":[]}"#,
        Protocol::AnthropicMessages | Protocol::OpenAiChatCompletions => r#"{"stream":true,"messages":[]}"#,
    };
    parse(payload).unwrap()
}

#[test]
fn numbers_keep_their_tokens() {
    let number = SidecarValue::Number(JsonNumber::Raw("1.0".into()));
    let codec = JsonCodec;
    let text = codec.encode(number.clone()).unwrap();
    assert_eq!(codec.decode(&text).unwrap(), Some(number));
}

/// Some upstreams state every field of a delta, null where there is nothing.
/// The TypeScript implementation fails on some of these.
#[test]
fn null_fields_of_chat_deltas_state_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let files = FileStore::open(directory.path()).unwrap();
    let case = json!({ "source": "anthropicMessages", "target": "openaiChatCompletions" });
    let pair = Pair::new(&case, &files);
    let translation = pair.translate(&minimal_payload(pair.source)).unwrap();
    let chunk = |delta: &str, reason: &str| {
        let choice = format!(r#"{{"index":0,"delta":{delta},"finish_reason":{reason}}}"#);
        parse(&format!(r#"{{"id":"c","created":1,"model":"m","choices":[{choice}]}}"#)).unwrap()
    };
    let nulls = [
        r#"{"content":"hi","refusal":null,"audio":null,"tool_calls":null,"function_call":null}"#,
        r#"{"content":null,"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"f","arguments":null}}]}"#,
        r#"{"tool_calls":[{"index":0,"id":null,"type":null,"function":{"name":null,"arguments":"{\"b\":1}"}}]}"#,
    ];
    let absent = [
        r#"{"content":"hi"}"#,
        r#"{"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"f"}}]}"#,
        r#"{"tool_calls":[{"index":0,"function":{"arguments":"{\"b\":1}"}}]}"#,
    ];
    let [nulls, absent] = [nulls, absent].map(|deltas| {
        let mut upstream: Vec<Json> = deltas.iter().map(|delta| chunk(delta, "null")).collect();
        upstream.push(chunk("{}", "\"tool_calls\""));
        upstream.push(Json::Null);
        respond(&translation, &upstream)
    });
    assert_eq!(nulls.get("error"), None);
    assert_eq!(spelled(&nulls), spelled(&absent));
}

/// The TypeScript implementation fails on arguments of null, which say as much
/// as none.
#[test]
fn null_arguments_of_gemini_calls_are_none() {
    let directory = tempfile::tempdir().unwrap();
    let files = FileStore::open(directory.path()).unwrap();
    let case = json!({ "source": "openaiChatCompletions", "target": "geminiGenerateContent" });
    let pair = Pair::new(&case, &files);
    let translation = pair.translate(&minimal_payload(pair.source)).unwrap();
    let event = r#"{"modelVersion":"m","responseId":"r","candidates":[{"finishReason":"STOP",
        "content":{"parts":[{"functionCall":{"name":"f","args":null}}]}}]}"#;
    let response = spelled(&respond(&translation, &[parse(event).unwrap()]));
    assert!(!response.contains("\"error\""), "{response}");
    assert!(response.contains(r#""arguments":"{}""#), "{response}");
}
