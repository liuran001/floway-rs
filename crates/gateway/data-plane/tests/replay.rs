//! Repeats the requests of `scripts/golden/data-plane.mts` and compares what
//! clients get, what upstreams are sent and what is written down with the
//! TypeScript implementation.

mod support;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::body::Body;
use floway_gateway_contracts::request_log::REFUSED_REQUEST_STATUSES;
use floway_gateway_data_plane::pipelines::chat::affinity::{AffinityCodec, Carried};
use floway_gateway_data_plane::pipelines::chat::sidecar::{SidecarDomain, Sidecars, to_json};
use floway_platform::gzip::{gunzip_bytes, inflate_bytes};
use floway_translate::SidecarCodec;
use futures_util::{SinkExt, StreamExt};
use rusqlite::types::ValueRef;
use serde::Deserialize;
use serde_json::{Value, json};
use support::{Answer, Connection, Sent, Server, is_outside, unbase64, vendors};
use tokio_tungstenite::tungstenite::Message;

#[derive(Deserialize)]
struct Vectors {
    /// Long texts of answers are shown by their digests.
    #[serde(default)]
    digests: bool,
    /// Whether vendor packages serve the upstreams.
    #[serde(default)]
    vendors: bool,
    setup: Vec<String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    at: i64,
    before: Vec<String>,
    request: Request,
    exchanges: Vec<Turn>,
    response: Response,
    recorded: Recorded,
    wire: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Request {
    path: String,
    method: String,
    headers: Vec<(String, String)>,
    body: String,
    /// The WebSocket that it is a message on, if it is one.
    connection: Option<u32>,
    #[serde(default, rename = "isBinary")]
    is_binary: bool,
}

#[derive(Deserialize)]
struct Turn {
    sent: Sent,
    answer: Answer,
}

#[derive(Deserialize)]
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
    failed: Option<String>,
}

/// The rows of each table that has any.
type Recorded = BTreeMap<String, Vec<serde_json::Map<String, Value>>>;

const RECORDED: [&str; 8] = [
    "search_usage",
    "usage",
    "usage_requests",
    "performance_summary",
    "performance_buckets",
    "request_logs",
    "dump_records",
    "upstream_metrics",
];

/// What requests add to and read again.
const KEPT: [(&str, &str); 2] = [
    ("responses_items", "id, api_key_id, payload_json, refreshed_at"),
    ("responses_snapshots", "*"),
];

/// How long is an id that starts at `text`.
fn id_length(text: &[u8]) -> Option<usize> {
    if text.starts_with(b"msg_") || text.starts_with(b"req_") {
        return id_length_of(&text[4..], 24).map(|length| length + 4);
    }
    if text.starts_with(b"cc_replay_") {
        return id_length_of(&text[10..], 24).map(|length| length + 10);
    }
    // The hosted tools of Gemini.
    if [b"gs_", b"gi_", b"uc_"].iter().any(|prefix| text.starts_with(*prefix)) {
        return id_length_of(&text[3..], 16).map(|length| length + 3);
    }
    let is_hex = |byte: &u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    let is_id = |length: usize, is_part: &dyn Fn(usize, &u8) -> bool| {
        let id = text.get(..length)?;
        let ends = text.get(length).is_none_or(|next| !next.is_ascii_alphanumeric());
        (ends && id.iter().enumerate().all(|(at, byte)| is_part(at, byte))).then_some(length)
    };
    is_id(36, &|at, byte| {
        if matches!(at, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            is_hex(byte)
        }
    })
    .or_else(|| is_id(32, &|_, byte| is_hex(byte)))
    .or_else(|| is_id(26, &|_, byte| byte.is_ascii_digit() || byte.is_ascii_uppercase()))
}

/// `length` if so many hexadecimal digits, and no more, are first in `text`.
fn id_length_of(text: &[u8], length: usize) -> Option<usize> {
    let digits = text.iter().take_while(|byte| byte.is_ascii_alphanumeric());
    (digits.clone().count() == length && digits.into_iter().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
        .then_some(length)
}

/// Where in `text`, a JSON text within `quote` texts, the details of an
/// internal error start and end, which has other classes and another stack in
/// each implementation.
fn internals(text: &[u8], quote: usize) -> Option<(usize, usize)> {
    let delimiter = format!("{}\"", "\\".repeat(quote));
    let openings = [r#""provider_specific_fields":{"name":"#, r#""stack":"#];
    let mut openings = openings.iter().map(|opening| opening.replace('"', &delimiter));
    let opening = openings.find(|opening| text.starts_with(opening.as_bytes()))?;
    let (mut at, mut slashes, mut depth, mut in_string) = (opening.len(), 0, 1, false);
    while depth > 0 {
        match text[at] {
            b'"' if slashes == quote => in_string = !in_string,
            b'{' if !in_string => depth += 1,
            b'}' if !in_string => depth -= 1,
            _ => {}
        }
        slashes = if text[at] == b'\\' { slashes + 1 } else { 0 };
        at += 1;
    }
    Some((opening.len(), at - 1))
}

/// The same for the class of an error that is told before its message.
fn class_name(text: &[u8], quote: usize) -> Option<(usize, usize)> {
    let delimiter = format!("{}\"", "\\".repeat(quote));
    let opening = r#""name":""#.replace('"', &delimiter);
    let rest = text.strip_prefix(opening.as_bytes())?;
    let length = rest.iter().take_while(|byte| byte.is_ascii_alphanumeric()).count();
    rest[..length]
        .ends_with(b"Error")
        .then_some((opening.len(), opening.len() + length))
}

/// The same for an error of Google's: its last two details.
fn stack_entries(text: &[u8], quote: usize) -> Option<(usize, usize)> {
    let delimiter = format!("{}\"", "\\".repeat(quote));
    let opening = r#""stackEntries":["#.replace('"', &delimiter);
    let rest = text.strip_prefix(opening.as_bytes())?;
    let end = b"}}]}}";
    let length = rest.windows(end.len()).position(|part| part == end)?;
    Some((opening.len(), opening.len() + length))
}

/// Where the ID of a Gemini response is that Floway made.
fn response_id(text: &[u8], quote: usize) -> Option<(usize, usize)> {
    let delimiter = format!("{}\"", "\\".repeat(quote));
    let opening = r#""responseId":""#.replace('"', &delimiter);
    let rest = text.strip_prefix(opening.as_bytes())?;
    let length = rest
        .windows(delimiter.len())
        .position(|part| part == delimiter.as_bytes())?;
    (length == 22).then_some((opening.len(), opening.len() + length))
}

/// `text`, which is JSON, with the digests of its long strings in their place.
fn digested(text: &str) -> String {
    let (mut out, mut from) = (String::new(), 0);
    let bytes = text.as_bytes();
    while let Some(start) = bytes[from..].iter().position(|byte| *byte == b'"') {
        let start = from + start;
        let mut end = start + 1;
        while bytes[end] != b'"' {
            end += if bytes[end] == b'\\' { 2 } else { 1 };
        }
        out.push_str(&text[from..start]);
        let string = &text[start..=end];
        // As JavaScript counts characters: an escape is one here.
        if escaped_length(&string[1..string.len() - 1]) >= 1000 {
            out.push_str(&format!("\"{}\"", floway_platform::sha256_hex(string.as_bytes())));
        } else {
            out.push_str(string);
        }
        from = end + 1;
    }
    out + &text[from..]
}

/// The characters of the inside of a JSON string, an escape of two being one.
fn escaped_length(text: &str) -> usize {
    let mut units = floway_json::string::code_units(text);
    let mut length = 0;
    while let Some(unit) = units.next() {
        if unit == u16::from(b'\\') {
            units.next();
        }
        length += 1;
    }
    length
}

/// Of the API keys of the vectors.
static CODECS: LazyLock<Vec<AffinityCodec>> = LazyLock::new(|| {
    let secrets = (0..7).map(|key| format!("a{key}").repeat(32));
    secrets.map(|secret| AffinityCodec::new(&secret).unwrap()).collect()
});

const CARRIERS: [&str; 10] = [
    "openai-chat-completions.reasoning_opaque",
    "openai-chat-completions.reasoning_details.reasoning.encrypted.data",
    "anthropic-messages.thinking.signature",
    "anthropic-messages.redacted_thinking.data",
    "gemini-generate-content.part.thoughtSignature",
    "openai-responses.reasoning.encrypted_content",
    "openai-responses.reasoning.fingerprint",
    "openai-responses.compaction.encrypted_content",
    "openai-responses.compaction.fingerprint",
    "openai-responses.program.fingerprint",
];

/// The same for the calls of hosted tools.
static SIDECARS: LazyLock<Vec<Arc<dyn SidecarCodec>>> = LazyLock::new(|| {
    let secrets = (0..7).map(|key| format!("a{key}").repeat(32));
    let codec = |secret: String| {
        let sidecars = Sidecars::new(&secret).unwrap();
        sidecars.codec(SidecarDomain::OpenAIResponsesHostedToolCall)
    };
    secrets.map(codec).collect()
});

const HOSTED_CALL: &str = "call of a hosted tool: ";

/// What a sidecar holds, without the digests at its start and end: they cover
/// the ids that Floway makes. The vectors of `floway-translate` have them.
fn without_digests(sidecar: &str) -> Option<String> {
    let bytes = floway_json::base_encoding::decode_forgiving_base64(sidecar).ok()?;
    if let Some(call) = SIDECARS.iter().find_map(|codec| codec.decode(sidecar).unwrap()) {
        return Some(HOSTED_CALL.to_owned() + &settled(&to_json(call).unwrap().stringify().unwrap()));
    }
    let name = b"sourceTurnDigest";
    let at = bytes.windows(name.len()).position(|part| part == name)?;
    Some(without_drawn_ids(bytes.get(32..at)?))
}

const SETTLED_ID: &str = "bid#";

/// The CBOR of a sidecar without the ids that Floway made for items. An id that
/// could be base64 is written as the bytes it would stand for.
fn without_drawn_ids(cbor: &[u8]) -> String {
    const KEY: &[u8] = b"bid";
    const BASE64URL: u8 = 0xd5;
    let id_at = |rest: &[u8]| -> Option<usize> {
        let is_id = |text: &[u8]| {
            let start = text.iter().position(|byte| *byte == b'_').map_or(0, |at| at + 1);
            id_length(&text[start..]) == Some(text.len() - start)
        };
        match *rest.strip_prefix(KEY)? {
            [0x78, length, ref text @ ..] => {
                let length = usize::from(length);
                is_id(text.get(..length)?).then_some(2 + length)
            }
            [BASE64URL, 0x58, length, ref bytes @ ..] => {
                let length = usize::from(length);
                let text = floway_json::base_encoding::encode_base64url(bytes.get(..length)?);
                is_id(text.as_bytes()).then_some(3 + length)
            }
            _ => None,
        }
    };
    let (mut out, mut at) = (Vec::with_capacity(cbor.len()), 0);
    while at < cbor.len() {
        if let Some(length) = id_at(&cbor[at..]) {
            out.extend_from_slice(SETTLED_ID.as_bytes());
            at += KEY.len() + length;
        } else {
            out.push(cbor[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// How long the base64 is that `text` starts with, if it may be a carrier.
fn sealed_length(text: &[u8]) -> Option<usize> {
    let is_part = |byte: &u8| byte.is_ascii_alphanumeric() || b"+/-_".contains(byte);
    let length = text.iter().take_while(|byte| is_part(byte)).count();
    if length < 100 {
        return None;
    }
    let padding = text[length..].iter().take_while(|byte| **byte == b'=').count();
    Some(length + padding)
}

/// The same for a sidecar that is not sealed, as its upstream gets it back.
fn sidecar(text: &[u8]) -> Option<(usize, String)> {
    let length = sealed_length(text)?;
    let shown = without_digests(std::str::from_utf8(&text[..length]).ok()?)?;
    Some((length, format!("<sidecar: {shown:?}>")))
}

/// How long the carrier is that `text` starts with, and what is in it. The
/// ciphertext is another one each time.
fn carrier(text: &[u8]) -> Option<(usize, String)> {
    let length = sealed_length(text)?;
    let value = std::str::from_utf8(&text[..length]).ok()?;
    let codecs = CODECS.iter().enumerate();
    codecs
        .flat_map(|(key, codec)| CARRIERS.map(|domain| (key, codec, domain)))
        .find_map(|(key, codec, domain)| match codec.unwrap(value, domain).unwrap() {
            Carried::Foreign => None,
            Carried::Owned(mut owned) => {
                if let Some(value) = &mut owned.value
                    && let Some(shown) = without_digests(value)
                {
                    *value = shown;
                }
                Some((length, format!("<{domain} of key {key}: {owned:?}>")))
            }
        })
}

/// How long is what a parser of JSON or base64 said at the start of `text`, which has
/// other words in each implementation.
fn syntax_error(text: &[u8]) -> Option<usize> {
    let of_base64 = ["The base64 input ", "Found a character ", "invalid base64 input"];
    if of_base64.iter().any(|start| text.starts_with(start.as_bytes())) {
        return text.iter().position(|byte| b"\"\\".contains(byte));
    }
    if text.starts_with(b"output IR write targets ") {
        let end = text.windows(5).position(|part| part == b"ended").map(|at| at + 5);
        return end.or_else(|| Some(text.iter().position(|byte| *byte == b']')? + 1));
    }
    if !["Unexpected ", "Expected ", "Unterminated ", "Bad "]
        .iter()
        .any(|word| text.starts_with(word.as_bytes()))
    {
        return None;
    }
    let text = String::from_utf8_lossy(&text[..text.len().min(300)]);
    let ends = ["JSON input", "is not valid JSON", "JSON at position "];
    let (start, end) = ends.iter().find_map(|end| Some((text.find(end)?, *end)))?;
    let rest = &text[start + end.len()..];
    let place = if end.ends_with(' ') {
        rest.find(['"', '\\', '\n']).unwrap_or(rest.len())
    } else {
        0
    };
    Some(start + end.len() + place)
}

/// What only means something to who made it, in the order of `text`: ids and
/// sealed carriers.
fn tokens(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let (mut found, mut at) = (Vec::new(), 0);
    while at < bytes.len() {
        let starts = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let rest = &bytes[at..];
        let length = if starts {
            id_length(rest).or_else(|| Some(carrier(rest)?.0))
        } else {
            None
        };
        found.extend(length.map(|length| String::from_utf8_lossy(&rest[..length]).into_owned()));
        at += length.unwrap_or(1);
    }
    found
}

/// The same request of a client that was answered by this server before.
fn as_answered_here(body: &str, ours: &BTreeMap<String, String>) -> String {
    let mut text = body.to_owned();
    for token in tokens(body) {
        if let Some(own) = ours.get(&token) {
            text = text.replace(&token, own);
        }
    }
    text
}

/// How long the boundary is that `text` starts with, if it follows what
/// introduces one in a multipart body or its `content-type`.
fn boundary_length(before: &[u8], text: &[u8]) -> Option<usize> {
    let is_introduced = before.ends_with(b"boundary=") || before.ends_with(b"--");
    let length = text.iter().take_while(|byte| byte.is_ascii_hexdigit()).count();
    (is_introduced && length == 32).then_some(length)
}

/// Without ids and what only describes the implementation.
fn settled(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let rest = &bytes[at..];
        let starts = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let quote = rest.iter().take_while(|byte| **byte == b'\\').count();
        if starts && let Some(length) = id_length(rest).or_else(|| boundary_length(&bytes[..at], rest)) {
            out.push(b'#');
            at += length;
        } else if starts && let Some((length, opened)) = carrier(rest).or_else(|| sidecar(rest)) {
            out.extend_from_slice(opened.as_bytes());
            at += length;
        } else if starts && let Some(length) = syntax_error(rest) {
            out.extend_from_slice(b"<not JSON>");
            at += length;
        } else if rest.get(quote) == Some(&b'"')
            && let Some((start, end)) = internals(rest, quote)
                .or_else(|| class_name(rest, quote))
                .or_else(|| stack_entries(rest, quote))
                .or_else(|| response_id(rest, quote))
        {
            out.extend_from_slice(&rest[..start]);
            at += end;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// How every UUID starts that the TypeScript server drew, which counted them.
const DRAWN_UUID: &str = "0000";

/// The UUIDs that follow from what was asked, such as the ones an upstream
/// tells sessions apart by. Without the ones of a session that was drawn.
fn derived_uuids(sent: &str) -> Vec<&str> {
    let bytes = sent.as_bytes();
    let uuids = (0..bytes.len()).filter(|at| {
        let starts = *at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        starts && bytes.get(at + 8) == Some(&b'-') && id_length(&bytes[*at..]) == Some(36)
    });
    let uuids: Vec<(usize, &str)> = uuids.map(|at| (at, &sent[at..at + 36])).collect();
    let version = |uuid: &str| uuid.as_bytes()[14];
    let names_session = |at: usize| {
        let before = &bytes[at.saturating_sub(24)..at];
        before.windows(7).any(|part| part == b"session") || before.windows(6).any(|part| part == b"thread")
    };
    let is_drawn = uuids
        .iter()
        .any(|(at, uuid)| version(uuid) == b'7' && names_session(*at));
    let is_derived = |uuid: &&str| match version(uuid) {
        b'4' => !uuid.starts_with(DRAWN_UUID),
        version => version == b'5' && !is_drawn,
    };
    uuids.into_iter().map(|(_, uuid)| uuid).filter(is_derived).collect()
}

/// What depends on how fast the machine is: only whether it is there.
const TIMES: [&str; 8] = [
    "ttft_ms",
    "tpot_us",
    "ttft_ms_sum",
    "tpot_us_sum",
    "lower",
    "upper",
    "ttftMs",
    "tpotUs",
];

/// What a call stack in the response makes longer, and what depends on how far
/// Floway had read when it failed.
const VARYING: [&str; 18] = [
    "responseBytes",
    "payloadBytes",
    "inputTokens",
    "outputTokens",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "cache_write_1h_tokens",
    "cost_nanodollars",
    "cost_usd",
    "usage_detail_json",
    "tpot_us",
    "tpotUs",
    "ttft_ms",
    "ttftMs",
    "model",
    "upstream_id",
];

/// The CBOR of a random id is longer when it happens to be base64.
const SIZES: [&str; 3] = ["requestBytes", "responseBytes", "payloadBytes"];

#[derive(Clone, Copy)]
struct Varies {
    has_stack: bool,
    /// Whether there may be ids of Floway's in what is sealed.
    has_sealed_ids: bool,
}

fn settled_value(value: &mut Value, varies: Varies) {
    match value {
        Value::String(text) => {
            // A body that a client or an upstream was sent.
            if (text.starts_with("eyJ") || text.starts_with("LS"))
                && let Some(body) = floway_json::decode_canonical_base64(text)
                && (body.starts_with(b"{") && std::str::from_utf8(&body).is_ok()
                    || body.windows(2).any(|part| part == b"\r\n"))
            {
                *text = settled(&String::from_utf8_lossy(&body));
                return;
            }
            // The file of an item, which is named after its identifier.
            if let Some((path, name)) = text.rsplit_once('/')
                && path.starts_with("responses-items/")
                && let Some((path, _)) = path.rsplit_once('/')
            {
                // The digest of its content comes first.
                let name = name.get(..64).unwrap_or(name);
                *text = format!("{path}/#/{name}");
                return;
            }
            // An error as JavaScript shows it.
            let message = text.split("\n    at ").next().unwrap_or_default();
            let message = match message.split_once(": ") {
                Some((class, message))
                    if class.ends_with("Error") && class.bytes().all(|byte| byte.is_ascii_alphanumeric()) =>
                {
                    message
                }
                _ => message,
            };
            *text = settled(message);
        }
        Value::Array(items) => items.iter_mut().for_each(|item| settled_value(item, varies)),
        Value::Object(entries) => {
            let is_internal = entries.get("type").and_then(Value::as_str) == Some("internal_error");
            if is_internal || entries.contains_key("stack") || entries.contains_key("stackEntries") {
                entries.clear();
            }
            if let Some(Value::String(id)) = entries.get_mut("responseId")
                && id.len() == 22
            {
                *id = "#".to_owned();
            }
            // How far ahead of a failure the upstream was read.
            if varies.has_stack && entries.contains_key("complete") {
                for name in ["body", "complete", "error"] {
                    entries.remove(name);
                }
            }
            for (name, value) in entries {
                let is_of = |names: &[&str]| names.contains(&name.as_str());
                if value.is_number() && is_of(&TIMES)
                    || varies.has_stack && is_of(&VARYING)
                    || varies.has_sealed_ids && is_of(&SIZES)
                {
                    *value = json!("some");
                }
                settled_value(value, varies);
            }
        }
        _ => {}
    }
}

/// What an envelope of a stored item holds.
fn opened(envelope: Value) -> Value {
    let Some(payload) = envelope.get("payload").and_then(Value::as_str) else {
        return envelope;
    };
    let text = gunzip_bytes(&unbase64(payload)).unwrap();
    serde_json::from_slice(&text).unwrap()
}

fn settled_json(text: &str, varies: Varies) -> Value {
    let mut value = opened(serde_json::from_str(text).unwrap());
    settled_value(&mut value, varies);
    value
}

fn settled_rows(mut rows: Recorded, varies: Varies) -> Value {
    if varies.has_stack {
        let of_failures = ["usage", "performance", "search_usage"];
        rows.retain(|table, _| !of_failures.iter().any(|name| table.starts_with(name)));
    }
    for row in rows.values_mut().flatten() {
        for (name, value) in row.iter_mut() {
            let is_json = |text: &str| name.ends_with("_json") && !text.is_empty();
            if let Some(text) = value.as_str()
                && is_json(text)
            {
                *value = settled_json(text, varies);
            }
        }
    }
    // Which bucket a sample is in depends on how fast the machine is.
    if let Some(buckets) = rows.get_mut("performance_buckets") {
        for mut row in std::mem::take(buckets) {
            row["lower"] = json!("some");
            row["upper"] = json!("some");
            let count = row.insert("count".into(), json!(0)).unwrap().as_u64().unwrap();
            let of_same = |known: &&mut serde_json::Map<String, Value>| {
                known.iter().all(|(name, value)| name == "count" || row[name] == *value)
            };
            match buckets.iter_mut().find(of_same) {
                Some(known) => known["count"] = json!(known["count"].as_u64().unwrap() + count),
                None => {
                    row["count"] = json!(count);
                    buckets.push(row);
                }
            }
        }
    }
    let is_kept = |table: &str| KEPT.iter().any(|(kept, _)| *kept == table);
    let mut settled = serde_json::Map::new();
    for (table, rows) in rows {
        let is_kept = is_kept(&table);
        let mut rows = json!(rows);
        settled_value(&mut rows, varies);
        if !is_kept {
            rows.as_array_mut().unwrap().sort_by_key(Value::to_string);
        }
        settled.insert(table, rows);
    }
    Value::Object(settled)
}

/// Takes the samples of requests that upstreams `refused` out of what the
/// TypeScript recorded, which counts them as errors; here they are none. There
/// is at most one for each such answer among all `answers`, and for each
/// attempt that got none: what an upstream's protocol cannot state, Floway
/// refuses itself.
fn without_refused(theirs: &mut Recorded, ours: &Recorded, refused: usize, answers: usize) {
    const COUNTS: [&str; 2] = ["requests", "errors_no_output"];
    let none = Vec::new();
    let ours = ours.get("performance_summary").unwrap_or(&none);
    let Some(rows) = theirs.get_mut("performance_summary") else {
        return;
    };
    let count = |row: &serde_json::Map<String, Value>, name: &str| row[name].as_i64().unwrap();
    let attempts: i64 = rows.iter().map(|row| count(row, "requests")).sum();
    let unanswered = usize::try_from(attempts).unwrap().saturating_sub(answers);
    let mut left = i64::try_from(refused + unanswered).unwrap();
    rows.retain_mut(|row| {
        let is_same = |known: &&serde_json::Map<String, Value>| {
            ["hour", "key_id", "model", "upstream", "operation", "runtime_location"]
                .iter()
                .all(|name| known[*name] == row[*name])
        };
        let known = ours.iter().find(is_same);
        let [requests, errors] = COUNTS.map(|name| count(row, name) - known.map_or(0, |known| count(known, name)));
        if requests > 0 && requests == errors && requests <= left {
            left -= requests;
            for name in COUNTS {
                row[name] = json!(count(row, name) - requests);
            }
        }
        count(row, "requests") > 0
    });
    if rows.is_empty() {
        theirs.remove("performance_summary");
    }
}

fn rows(repo: floway_gateway_repo::Ctx<'_>, sql: &str) -> anyhow::Result<Vec<serde_json::Map<String, Value>>> {
    let mut statement = repo.conn.prepare(sql)?;
    let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let rows = statement.query_map([], |row| {
        let mut found = serde_json::Map::new();
        for (at, name) in names.iter().enumerate() {
            let value = match row.get_ref(at)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => json!(value),
                ValueRef::Real(value) => floway_json::js_number(value),
                ValueRef::Text(text) => json!(String::from_utf8_lossy(text)),
                ValueRef::Blob(_) => panic!("a blob: {sql}"),
            };
            found.insert(name.clone(), value);
        }
        Ok(found)
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

#[derive(Clone, Default)]
struct Seen {
    /// The last rows of the tables of `KEPT`.
    last: [i64; KEPT.len()],
    /// What vendors keep of their upstreams.
    states: Vec<serde_json::Map<String, Value>>,
}

/// What the last request wrote down, of what stays only what is new to
/// `seen`.
async fn recorded(server: &Server, seen: &mut Seen) -> Recorded {
    let Seen { mut last, states } = seen.clone();
    let read = server.repo.call(move |repo| {
        let mut recorded = Recorded::new();
        for table in RECORDED {
            recorded.insert(
                table.to_owned(),
                rows(repo, &format!("SELECT * FROM {table} ORDER BY rowid"))?,
            );
            repo.conn.execute(&format!("DELETE FROM {table}"), [])?;
        }
        for ((table, columns), last) in KEPT.into_iter().zip(&mut last) {
            let sql = format!("SELECT rowid AS at, {columns} FROM {table} WHERE rowid > {last} ORDER BY rowid");
            let mut added = rows(repo, &sql)?;
            for row in &mut added {
                *last = row.remove("at").and_then(|at| at.as_i64()).unwrap();
            }
            recorded.insert(table.to_owned(), added);
        }
        let now = rows(
            repo,
            "SELECT id, state_json FROM upstreams WHERE state_json IS NOT NULL ORDER BY id",
        )?;
        if now != states {
            recorded.insert("upstream_states".to_owned(), now.clone());
        }
        recorded.retain(|_, rows| !rows.is_empty());
        Ok((recorded, Seen { last, states: now }))
    });
    let (recorded, now) = read.await.unwrap();
    *seen = now;
    recorded
}

/// Deletes what was kept since `last` in the tables where TypeScript kept
/// nothing, so that no later request finds it.
async fn forget(server: &Server, seen: &mut Seen, last: [i64; KEPT.len()], recorded_there: &Recorded) {
    for (at, (table, _)) in KEPT.into_iter().enumerate() {
        if recorded_there.contains_key(table) {
            continue;
        }
        let sql = format!("DELETE FROM {table} WHERE rowid > {}", last[at]);
        let deleted = server.repo.call(move |repo| Ok(repo.conn.execute(&sql, [])?));
        deleted.await.unwrap();
        // The next row may take the place of a deleted one.
        seen.last[at] = last[at];
    }
}

/// The record of the dashboard, read before its row is deleted.
async fn wire(server: &Server) -> Option<String> {
    let find = server.repo.call(|repo| {
        let sql = "SELECT key_id, id FROM dump_records ORDER BY rowid LIMIT 1";
        repo.all(sql, [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
    });
    let (key, id) = find.await.unwrap().pop()?;
    let mut stream = server.dumps.store.open_wire_stream(key, id, None).await.unwrap()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    Some(String::from_utf8(bytes).unwrap())
}

fn compare(what: &str, ours: &Value, theirs: &Value, label: &str) -> bool {
    if ours == theirs {
        return true;
    }
    let show = |value: &Value| match value {
        Value::String(text) => text.clone(),
        value => {
            let mut value = value.clone();
            value.sort_all_objects();
            serde_json::to_string_pretty(&value).unwrap()
        }
    };
    let (ours, theirs) = (show(ours), show(theirs));
    println!("\n=== {label}: {what}");
    if ours.lines().count() < 4 {
        println!("- {theirs}\n+ {ours}");
        return false;
    }
    let (ours, theirs): (Vec<_>, Vec<_>) = (ours.lines().collect(), theirs.lines().collect());
    let parts = ours.iter().zip(&theirs).position(|(ours, theirs)| ours != theirs);
    let from = parts.unwrap_or(ours.len().min(theirs.len()));
    println!("from line {from}");
    for line in ours.iter().skip(from.saturating_sub(12)).take(24) {
        println!("  | {line}");
    }
    println!("instead of");
    for line in theirs.iter().skip(from.saturating_sub(2)).take(8) {
        println!("  | {line}");
    }
    for line in theirs.iter().filter(|line| !ours.contains(line)).take(12) {
        println!("- {line}");
    }
    for line in ours.iter().filter(|line| !theirs.contains(line)).take(12) {
        println!("+ {line}");
    }
    false
}

struct Answered {
    status: u16,
    headers: Vec<(String, String)>,
    received: Vec<u8>,
    failed: Option<String>,
}

/// Sends a request and waits for what it started.
async fn ask(server: &Server, request: http::Request<Body>) -> Answered {
    let response = server.request(request).await;
    let status = response.status().as_u16();
    let mut headers = floway_http::HttpHeaders::from_response(response.headers()).to_wire();
    let length = headers.iter().position(|(name, _)| name == "content-length");
    // The host of the TypeScript server adds it later.
    let length = length.map(|at| headers.remove(at).1);
    let mut chunks = response.into_body().into_data_stream();
    let (mut received, mut failed) = (Vec::new(), None);
    while let Some(chunk) = chunks.next().await {
        match chunk {
            Ok(chunk) => received.extend_from_slice(&chunk),
            Err(error) => failed = Some(error.to_string()),
        }
    }
    server.settle().await;
    assert!(length.is_none_or(|length| length == received.len().to_string()));
    Answered {
        status,
        headers,
        received,
        failed,
    }
}

/// The same for a message on a WebSocket, which `opens` opens. Its answer is
/// shown as a stream of events.
async fn say(
    server: &Server,
    connections: &mut BTreeMap<String, (u32, Connection)>,
    connection: u32,
    opens: Option<http::Request<Body>>,
    message: Message,
) -> Answered {
    let mut headers = Vec::new();
    if let Some(request) = opens {
        // A client has one connection. The one it had is closed.
        let auth = ["authorization", "x-api-key", "x-goog-api-key"];
        let client = format!("{:?}", auth.map(|name| request.headers().get(name)));
        connections.remove(&client);
        let (response, socket) = server.connect(request).await;
        headers = floway_http::HttpHeaders::from_response(response.headers()).to_wire();
        let of_transport = [
            "connection",
            "upgrade",
            "sec-websocket-accept",
            "date",
            "content-length",
        ];
        headers.retain(|(name, _)| !of_transport.contains(&name.as_str()));
        let Some(socket) = socket else {
            let status = response.status().as_u16();
            let mut chunks = Body::new(response.into_body()).into_data_stream();
            let mut received = Vec::new();
            while let Some(chunk) = chunks.next().await {
                received.extend_from_slice(&chunk.unwrap());
            }
            server.settle_but(connections.len()).await;
            return Answered {
                status,
                headers,
                received,
                failed: None,
            };
        };
        connections.insert(client, (connection, socket));
    }
    let mut open = connections.values_mut();
    let (_, socket) = open.find(|(id, _)| *id == connection).unwrap();
    socket.send(message).await.unwrap();
    let mut received = String::new();
    let mut is_failing = false;
    loop {
        let wait = Duration::from_millis(if is_failing { 100 } else { 10_000 });
        let event = match tokio::time::timeout(wait, socket.next()).await {
            Ok(event) => event.unwrap().unwrap().into_text().unwrap(),
            Err(_) if is_failing => break,
            Err(_) => panic!("no end of {received}"),
        };
        received += &format!("data: {event}\n\n");
        let event = floway_json::parse(&event).unwrap();
        match event.get("type").and_then(|kind| kind.as_str()).unwrap() {
            // After it there may be more, or nothing.
            "error" if event.get("status").is_none() => is_failing = true,
            "error" | "response.completed" | "response.incomplete" | "response.failed" => break,
            _ => {}
        }
    }
    server.settle_but(connections.len()).await;
    Answered {
        status: 101,
        headers,
        received: received.into_bytes(),
        failed: None,
    }
}

/// Whether a request repeats a call that an upstream made without naming it.
fn has_nameless_call(label: &str) -> bool {
    label
        .split(r#"{"type":"function_call","#)
        .skip(1)
        .any(|call| !call.split('}').next().unwrap().contains(r#""name":"#))
}

async fn replay(vectors: &str) {
    replay_beside(vectors, false).await;
}

/// Whether a Cloudflare upstream answers here what TypeScript refuses or
/// translates: Messages, and what `/ai/run` serves besides transcriptions.
fn is_beyond_there(path: &str, asked: &[Sent]) -> bool {
    let own = ["/images/", "/rerank", "/systemone", "/decisions"];
    own.iter().any(|own| path.contains(own)) || asked.iter().any(|sent| sent.url.ends_with("/ai/v1/messages"))
}

/// Models that Cloudflare does not host stream Responses here.
fn unstreamed(text: String) -> String {
    text.replace(r#""stream":true"#, r#""stream":false"#)
        .replace(r#"\"stream\":true"#, r#"\"stream\":false"#)
        .replace(r#"\\\"stream\\\":true"#, r#"\\\"stream\\\":false"#)
}

/// [`replay`], where `is_cloudflare` tells that the upstreams do more here.
async fn replay_beside(vectors: &str, is_cloudflare: bool) {
    let as_there = |text: String| if is_cloudflare { unstreamed(text) } else { text };
    let mut connections = BTreeMap::new();
    let vectors: Vectors = serde_json::from_str(vectors).unwrap();
    let mut setup = vectors.setup.join(";\n");
    // Here the limit of a key counts only for an owner who sees upstreams, which
    // the user of the vectors does not.
    setup.push_str(
        r#";
UPDATE access_records SET values_json = '{"Model.Use":true,"Upstream.View":true}' WHERE principal_id = 2"#,
    );
    let server = match vectors.vendors {
        true => Server::with(vendors(), setup).await,
        false => Server::new(setup).await,
    };
    let (mut failures, mut seen, mut ours) = (0, Seen::default(), BTreeMap::new());
    for (at, case) in vectors.cases.into_iter().enumerate() {
        server.env.now.store(case.at, Ordering::Relaxed);
        server.sql(case.before.join(";")).await;
        let turns = case.exchanges.into_iter().map(|turn| (turn.sent, turn.answer));
        let (outside, upstream): (Vec<_>, Vec<_>) = turns.partition(|(sent, _)| is_outside(&sent.url));
        let mut sent: Vec<_> = upstream
            .iter()
            .map(|(sent, _)| as_there(settled(&format!("{sent:?}"))))
            .collect();
        let mut derived: Vec<_> = upstream
            .iter()
            .flat_map(|(sent, _)| {
                derived_uuids(&format!("{sent:?}"))
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .collect();
        let is_refusal = |status: u16| REFUSED_REQUEST_STATUSES.contains(&status);
        let refused = upstream
            .iter()
            .filter(|(_, answer)| answer.status.is_some_and(is_refusal));
        let is_attempt = |sent: &Sent| !sent.url.ends_with("/copilot_internal/v2/token");
        let answered_there = upstream.iter().filter(|(sent, _)| is_attempt(sent)).count();
        let refused = refused.count();
        let mut outside_sent: Vec<_> = outside.iter().map(|(sent, _)| format!("{sent:?}")).collect();
        outside_sent.sort();
        *server.script.answers.lock().unwrap() = upstream.into();
        *server.script.outside.lock().unwrap() = outside;
        let mut body = unbase64(&case.request.body);
        if case.request.path.contains("/responses")
            && let Ok(text) = std::str::from_utf8(&body)
        {
            body = as_answered_here(text, &ours).into();
        }
        let label = format!(
            "request {at}: {} {}",
            case.request.path,
            settled(&String::from_utf8_lossy(&body))
        );
        let mut request = http::Request::builder()
            .method(case.request.method.as_str())
            .uri(&case.request.path);
        for (name, value) in &case.request.headers {
            request = request.header(name, value.trim());
        }
        let answered = match case.request.connection {
            None => ask(&server, request.body(Body::from(body)).unwrap()).await,
            Some(connection) => {
                let opens = case.request.method == "GET";
                let opens = opens.then(|| request.body(Body::empty()).unwrap());
                let message = match std::str::from_utf8(&body) {
                    Ok(text) if !case.request.is_binary => Message::text(text),
                    _ => Message::binary(body),
                };
                say(&server, &mut connections, connection, opens, message).await
            }
        };
        let Answered {
            status,
            headers,
            received,
            failed,
        } = answered;

        // Every encoder writes bytes of its own.
        let coding = headers.iter().find(|(name, _)| name == "content-encoding");
        let received = match coding.map(|(_, coding)| coding.as_str()) {
            None => received,
            Some("br") => {
                let mut plain = Vec::new();
                brotli::BrotliDecompress(&mut &received[..], &mut plain).unwrap();
                plain
            }
            Some("deflate") => inflate_bytes(&received).unwrap(),
            Some("gzip") => gunzip_bytes(&received).unwrap(),
            Some("zstd") => zstd::decode_all(&received[..]).unwrap(),
            Some(coding) => panic!("an answer in {coding}"),
        };
        let received = match vectors.digests {
            true => digested(std::str::from_utf8(&received).unwrap()).into_bytes(),
            false => received,
        };
        let text = |bytes: &[u8]| settled(&String::from_utf8_lossy(bytes));
        let shown = |bytes: &[u8]| match vectors.digests {
            // A listed model's members come in the order its upstream wrote
            // them, which says nothing.
            true => serde_json::from_str(&text(bytes)).unwrap_or_else(|_| json!(text(bytes))),
            false => json!(text(bytes)),
        };
        let wire = wire(&server).await;
        let asked = std::mem::take(&mut *server.script.sent.lock().unwrap());
        let is_beyond = is_cloudflare && is_beyond_there(&case.request.path, &asked);
        let told = asked.iter().map(|sent| format!("{sent:?}")).collect::<String>();
        derived.retain(|uuid| !told.contains(uuid.as_str()));
        let mut asked: Vec<_> = asked
            .iter()
            .map(|sent| as_there(settled(&format!("{sent:?}"))))
            .collect();
        // Hosted tools call upstreams side by side, in an order of their own.
        if case.request.path.contains("/responses") {
            asked.sort();
            sent.sort();
        }
        let outside = std::mem::take(&mut *server.script.sent_outside.lock().unwrap());
        let mut outside: Vec<_> = outside.iter().map(|sent| format!("{sent:?}")).collect();
        outside.sort();
        let last = seen.last;
        let recorded = recorded(&server, &mut seen).await;
        let mut recorded_there = case.recorded;
        without_refused(&mut recorded_there, &recorded, refused, answered_there);
        let theirs = &case.response;
        let expected = unbase64(&theirs.body);
        let expected_text = String::from_utf8_lossy(&expected);
        let received_text = String::from_utf8_lossy(&received);
        let (made, known) = (tokens(&received_text), tokens(&expected_text));
        if made.len() == known.len() {
            ours.extend(known.into_iter().zip(made));
        }
        let has_stack = expected_text.contains("\"stack\":") || expected_text.contains("\"stackEntries\":");
        // Usage without its counts and a misspelled index fail the answer there
        // and not here, and a call without a name has an empty one here.
        if expected_text.contains("must be a finite number: undefined")
            || expected_text.contains("must be a non-negative safe integer: ")
            || has_nameless_call(&label)
            || is_beyond
        {
            forget(&server, &mut seen, last, &recorded_there).await;
            continue;
        }
        // A search ends with the response, maybe before it was sent.
        if has_stack {
            outside_sent.retain(|sent| outside.contains(sent));
        }
        let shown_there = text(&expected);
        let varies = Varies {
            has_stack,
            has_sealed_ids: [HOSTED_CALL, SETTLED_ID]
                .iter()
                .any(|sign| label.contains(sign) || shown_there.contains(sign)),
        };
        let same = [
            compare("status", &json!(status), &json!(theirs.status), &label),
            compare("headers", &json!(headers), &json!(theirs.headers), &label),
            compare("body", &shown(&received), &shown(&expected), &label),
            compare("failure", &json!(failed), &json!(theirs.failed), &label),
            compare("sent", &json!(asked), &json!(sent), &label),
            compare("missing derived ids", &json!([]), &json!(derived), &label),
            compare("sent to the web", &json!(outside), &json!(outside_sent), &label),
            compare(
                "rows",
                &settled_rows(recorded, varies),
                &settled_rows(recorded_there, varies),
                &label,
            ),
            compare(
                "dump",
                &json!(wire.map(|it| settled_json(&as_there(it), varies))),
                &json!(case.wire.map(|it| settled_json(&as_there(it), varies))),
                &label,
            ),
        ];
        failures += usize::from(same.contains(&false));
    }
    assert_eq!(failures, 0, "requests are answered differently");
}

#[tokio::test]
async fn embeddings_and_completions_are_served_alike() {
    replay(include_str!("text.generated.json")).await;
}

#[tokio::test]
async fn models_are_listed_alike() {
    replay(include_str!("models.generated.json")).await;
}

#[tokio::test]
async fn chat_completions_are_served_alike() {
    replay(include_str!("chat.generated.json")).await;
}

#[tokio::test]
async fn messages_are_served_alike() {
    replay(include_str!("messages.generated.json")).await;
}

#[tokio::test]
async fn gemini_generate_content_is_served_alike() {
    replay(include_str!("gemini.generated.json")).await;
}

#[tokio::test]
async fn images_are_served_alike() {
    replay(include_str!("images.generated.json")).await;
}

#[tokio::test]
async fn responses_are_served_alike() {
    replay(include_str!("responses.generated.json")).await;
}

#[tokio::test]
async fn responses_over_web_sockets_are_served_alike() {
    replay(include_str!("websocket.generated.json")).await;
}

#[tokio::test]
async fn codex_searches_are_served_alike() {
    replay(include_str!("search.generated.json")).await;
}

#[tokio::test]
async fn transcriptions_are_served_alike() {
    replay(include_str!("audio.generated.json")).await;
}

#[tokio::test]
async fn reranks_are_served_alike() {
    replay(include_str!("rerank.generated.json")).await;
}

#[tokio::test]
async fn decisions_are_served_alike() {
    replay(include_str!("decision.generated.json")).await;
}

#[tokio::test]
async fn custom_upstreams_serve_alike() {
    replay(include_str!("custom.generated.json")).await;
}

#[tokio::test]
async fn custom_upstreams_serve_web_sockets_alike() {
    replay(include_str!("custom-websocket.generated.json")).await;
}

#[tokio::test]
async fn azure_upstreams_serve_alike() {
    replay(include_str!("azure.generated.json")).await;
}

#[tokio::test]
async fn azure_upstreams_serve_web_sockets_alike() {
    replay(include_str!("azure-websocket.generated.json")).await;
}

#[tokio::test]
async fn cloudflare_upstreams_serve_alike() {
    replay_beside(include_str!("cloudflare.generated.json"), true).await;
}

#[tokio::test]
async fn ollama_upstreams_serve_alike() {
    replay(include_str!("ollama.generated.json")).await;
}

#[tokio::test]
async fn vertex_upstreams_serve_alike() {
    replay(include_str!("vertex.generated.json")).await;
}

#[tokio::test]
async fn kimi_code_upstreams_serve_alike() {
    replay(include_str!("kimi-code.generated.json")).await;
}

#[tokio::test]
async fn chatgpt_upstreams_serve_alike() {
    replay(include_str!("chatgpt.generated.json")).await;
}

#[tokio::test]
async fn copilot_upstreams_serve_alike() {
    replay(include_str!("copilot.generated.json")).await;
}

/// Vectors of another seed or size, for a check by hand.
#[tokio::test]
async fn other_vectors_are_served_alike() {
    if let Ok(path) = std::env::var("FLOWAY_DATA_PLANE_VECTORS") {
        replay(&std::fs::read_to_string(path).unwrap()).await;
    }
}
