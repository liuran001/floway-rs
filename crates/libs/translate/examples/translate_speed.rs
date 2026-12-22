//! Measures what `bench/micro/translate.mts` does, on the inputs it wrote.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use floway_json::{Json, json, parse};
use floway_platform::FileStore;
use floway_protocols::common::Frame;
use floway_translate::{Ambient, Protocol, SidecarCodec, SidecarValue, TranslateOptions, translate};

/// The server's allocator on Linux.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Spells enough of a sidecar to cost what the other side's does.
struct Codec;

type CodecError = Box<dyn std::error::Error + Send + Sync>;

fn encode(value: SidecarValue) -> Json {
    match value {
        SidecarValue::Null => Json::Null,
        SidecarValue::Bool(value) => value.into(),
        SidecarValue::Number(value) => value.into(),
        SidecarValue::Text(value) => value.into(),
        SidecarValue::Bytes(bytes) => floway_json::encode_hex(&bytes).into(),
        SidecarValue::Array(items) => items.into_iter().map(encode).collect::<Vec<_>>().into(),
        SidecarValue::Map(entries) => Json::object(entries.into_iter().map(|(key, value)| (key, encode(value)))),
        SidecarValue::Tagged(_, value) => encode(*value),
    }
}

impl SidecarCodec for Codec {
    fn encode(&self, sidecar: SidecarValue) -> Result<String, CodecError> {
        Ok(format!("sidecar:{}", encode(sidecar).stringify()?))
    }

    fn decode(&self, _text: &str) -> Result<Option<SidecarValue>, CodecError> {
        Ok(None)
    }
}

const ROUNDS: usize = 40;

/// The median, in milliseconds.
fn measure(mut run: impl FnMut() -> usize) -> (f64, usize) {
    let mut size = 0;
    let mut times: Vec<f64> = (0..ROUNDS)
        .map(|_| {
            let start = Instant::now();
            size = run();
            start.elapsed().as_secs_f64() * 1e3
        })
        .skip(ROUNDS / 4)
        .collect();
    times.sort_by(f64::total_cmp);
    (times[times.len() / 2], size)
}

fn main() {
    let directory = std::env::args().nth(1).expect("a directory of inputs");
    let directory = Path::new(&directory);
    let read = |name: String| std::fs::read_to_string(directory.join(name)).expect("an input");
    let files = FileStore::open(directory).expect("a file store");
    let options = TranslateOptions {
        sidecar_codec: Arc::new(Codec),
        files: &files,
        fallback_max_output_tokens: None,
        fallback_model: None,
        ambient: Ambient {
            random: |bytes| bytes.fill(7),
            now: || 1,
        },
    };
    use Protocol::{AnthropicMessages, GeminiGenerateContent, OpenAiChatCompletions, OpenAiResponses};
    for (source, target) in [
        (AnthropicMessages, OpenAiChatCompletions),
        (OpenAiResponses, OpenAiChatCompletions),
        (OpenAiChatCompletions, AnthropicMessages),
        (OpenAiResponses, AnthropicMessages),
        (AnthropicMessages, GeminiGenerateContent),
    ] {
        let request = read(format!("request-{}.json", source.name()));
        let (request_ms, request_size) = measure(|| {
            let payload = parse(&request).unwrap();
            let translation = translate(source, target, &payload, &options).unwrap();
            translation.payload.stringify().unwrap().len()
        });
        let small = json!({ "stream": true, "input": Json::Array(Vec::new().into()), "messages": json!([json!({ "role": "user", "content": "hi" })]) });
        let translation = translate(source, target, &small, &options).unwrap();
        let stream = read(format!("stream-{}.jsonl", target.name()));
        let (response_ms, response_size) = measure(|| {
            let mut events = translation.events();
            let mut written = 0;
            let mut write = |out: &mut Vec<Frame>| {
                for frame in out.drain(..) {
                    if let Frame::Event(event) = frame {
                        written += event.stringify().unwrap().len();
                    }
                }
            };
            let mut out = Vec::new();
            for line in stream.lines() {
                let frame = match line {
                    "null" => Frame::Done,
                    line => Frame::Event(parse(line).unwrap()),
                };
                events.accept(&frame, &mut out).unwrap();
                write(&mut out);
            }
            events.finish(&mut out).unwrap();
            write(&mut out);
            written
        });
        let (parse_ms, _) = measure(|| {
            stream
                .lines()
                .fold(0, |count, line| count + usize::from(parse(line).is_ok()))
        });
        let frames: Vec<Json> = stream.lines().map(|line| parse(line).unwrap()).collect();
        let run = || {
            let mut events = translation.events();
            let mut out = Vec::new();
            for frame in &frames {
                let frame = match frame {
                    Json::Null => Frame::Done,
                    frame => Frame::Event(frame.clone()),
                };
                events.accept(&frame, &mut out).unwrap();
            }
            events.finish(&mut out).unwrap();
            out
        };
        let (translate_ms, _) = measure(|| run().len());
        let out = run();
        let (write_ms, _) = measure(|| {
            let events = out.iter().filter_map(|frame| match frame {
                Frame::Event(event) => Some(event.stringify().unwrap().len()),
                Frame::Done => None,
            });
            events.sum()
        });
        println!("  parse {parse_ms:.2}, translate {translate_ms:.2}, write {write_ms:.2}");
        println!(
            "{} <- {}: request {request_ms:.2} ms ({request_size}), response {response_ms:.2} ms ({response_size})",
            source.name(),
            target.name()
        );
    }
}
