//! Replays `translate.generated.json`, the vectors
//! `scripts/golden/translate.mts` draws from the TypeScript implementation.
//! `FLOWAY_TRANSLATE_VECTORS` names another file of them.

use std::borrow::Cow;
use std::sync::Arc;

use floway_json::{Json, JsonNumber, JsonObject, json, json_object, parse};
use floway_platform::FileStore;
use floway_protocols::common::Frame;
use floway_translate::{
    Ambient, Protocol, SidecarCodec, SidecarValue, TranslateError, TranslateOptions, Translation, translate,
};

fn vectors() -> Json {
    let text = match std::env::var("FLOWAY_TRANSLATE_VECTORS") {
        Ok(path) => Cow::Owned(std::fs::read_to_string(path).expect("the file named is there")),
        Err(_) => Cow::Borrowed(include_str!("translate.generated.json")),
    };
    parse(&text).expect("the vectors are JSON")
}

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

/// The time and the random bytes the generator has.
const AMBIENT: Ambient = Ambient {
    random: |bytes| {
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = (index * 17 + 1) as u8;
        }
    },
    now: || 1_700_000_000,
};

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

fn text<'j>(value: &'j Json, key: &str) -> &'j str {
    value.get(key).and_then(Json::as_str).unwrap()
}

fn list<'j>(value: &'j Json, key: &str) -> &'j [Json] {
    value.get(key).and_then(Json::as_array).unwrap()
}

fn describe(error: &TranslateError) -> JsonObject {
    match error {
        TranslateError::Input(error) => json_object! { "inputError": json!({
            "message": error.message.as_str(),
            "param"?: error.param.as_deref(),
            "code"?: error.code.as_deref(),
        }) },
        // Each engine has its own words for malformed JSON.
        TranslateError::Json(_) => json_object! { "error": "SyntaxError" },
        error if error.to_string().contains("JSON at") => json_object! { "error": "SyntaxError" },
        // As are its words for a state no stream should lead to.
        error if error.to_string().contains("output IR") => json_object! { "error": "output IR" },
        error => json_object! { "error": error.to_string() },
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
    let mut events = translation.events();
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

/// Any error will do where TypeScript runs into a member of nothing.
fn told_like(mut actual: Json, expected: &Json) -> Json {
    let has_crashed = expected.get("error").and_then(Json::as_str) == Some("crash");
    if let Some(actual) = actual.as_object_mut()
        && has_crashed
        && (actual.shift_remove("error").is_some() || actual.shift_remove("inputError").is_some())
    {
        actual.insert("error".into(), "crash".into());
    }
    actual
}

/// Where two values first differ.
fn difference(actual: &Json, expected: &Json, path: &mut String) -> Option<String> {
    let length = path.len();
    let mut within = |key: String, actual: &Json, expected: &Json| {
        path.push_str(&key);
        let found = difference(actual, expected, path);
        path.truncate(length);
        found
    };
    match (actual, expected) {
        (Json::Object(actual), Json::Object(expected)) if actual.keys().eq(expected.keys()) => expected
            .iter()
            .find_map(|(key, value)| within(format!(".{key}"), &actual[key], value)),
        (Json::Array(actual), Json::Array(expected)) if !actual.is_empty() && !expected.is_empty() => {
            let found = expected.iter().zip(actual.iter()).enumerate();
            let mut found = found.map(|(index, (expected, actual))| within(format!("[{index}]"), actual, expected));
            found.find_map(|found| found).or_else(|| {
                let rest = |items: &[Json]| items.get(actual.len().min(expected.len())).map(spelled);
                (actual.len() != expected.len()).then(|| {
                    format!(
                        "{path}: {} and {} items, then {:?} and {:?}",
                        actual.len(),
                        expected.len(),
                        rest(actual),
                        rest(expected)
                    )
                })
            })
        }
        _ => {
            let (actual, expected) = (spelled(actual), spelled(expected));
            (actual != expected).then(|| format!("{path}:\n  is       {actual}\n  expected {expected}"))
        }
    }
}

fn spelled(value: &Json) -> String {
    value.stringify().unwrap()
}

struct Failures(Vec<String>);

impl Failures {
    fn check(&mut self, name: &str, actual: &Json, expected: &Json) -> bool {
        let difference = difference(actual, expected, &mut String::new());
        let same = difference.is_none();
        self.0
            .extend(difference.map(|difference| format!("{name}{difference}")));
        same
    }

    fn finish(self, checked: usize) {
        assert!(checked > 0, "there are no cases");
        // Those of other vectors than the checked in ones are there to look through.
        let shown = if std::env::var_os("FLOWAY_TRANSLATE_VECTORS").is_some() {
            10_000
        } else {
            12
        };
        let shown: String = self
            .0
            .iter()
            .take(shown)
            .map(|failure| format!("\n{failure}"))
            .collect();
        assert!(self.0.is_empty(), "{} of {checked} differ:{shown}", self.0.len());
    }
}

#[test]
fn translates_conversations() {
    let directory = tempfile::tempdir().unwrap();
    let files = FileStore::open(directory.path()).unwrap();
    let vectors = vectors();
    let mut failures = Failures(Vec::new());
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

#[test]
fn translates_errors() {
    let directory = tempfile::tempdir().unwrap();
    let files = FileStore::open(directory.path()).unwrap();
    let vectors = vectors();
    let mut failures = Failures(Vec::new());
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
