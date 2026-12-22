//! Stored Responses items in transcripts: their arguments, results and files.
//! Each function mirrors its counterpart in `scripts/golden/repo.mts`.

use floway_gateway_repo::Repo;
use floway_gateway_repo::openai_responses::StoredOpenAIResponsesItem;
use floway_json::{Json, LazyTextChunk, Text, decode_forgiving_base64, encode_base64, string};
use floway_platform::gzip::gunzip_bytes;
use floway_platform::sha256_hex;
use serde_json::{Value, json};

use super::arg;

const LONG_TEXT: usize = 2000;

/// `resolveArgs`.
fn resolve(repo: &Repo, value: &Value) -> Json {
    let entries = match value {
        Value::Array(items) => return Json::array(items.iter().map(|item| resolve(repo, item)).collect()),
        Value::Object(entries) => entries,
        other => return other.clone().into(),
    };
    if let Some(repeat) = entries.get("$repeat") {
        return repeat[0]
            .as_str()
            .unwrap()
            .repeat(arg::<usize>(&[repeat[1].clone()], 0))
            .into();
    }
    if let Some(length) = entries.get("$base64") {
        let length = length.as_u64().unwrap();
        let mut state = length as u32;
        let bytes: Vec<u8> = (0..length)
            .map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (state >> 24) as u8
            })
            .collect();
        return encode_base64(&bytes).into();
    }
    if let Some(stored) = entries.get("$stored") {
        let (api_key_id, id): (String, String) = arg(std::slice::from_ref(stored), 0);
        let found = repo
            .openai_responses_items()
            .lookup_many(&api_key_id, &[id], 0)
            .unwrap();
        return found[0].item.clone();
    }
    if let Some(parts) = entries.get("$concat") {
        let parts: Vec<Json> = parts
            .as_array()
            .unwrap()
            .iter()
            .map(|part| resolve(repo, part))
            .collect();
        return Text::concat(parts.iter().map(|part| part.as_text().unwrap())).into();
    }
    Json::object(entries.iter().map(|(key, entry)| (key.clone(), resolve(repo, entry))))
}

fn items(repo: &Repo, value: &Value) -> Vec<StoredOpenAIResponsesItem> {
    let field = |item: &Value, name: &str| item[name].as_str().unwrap().to_owned();
    let items = value.as_array().unwrap().iter();
    items
        .map(|item| StoredOpenAIResponsesItem {
            id: field(item, "id"),
            api_key_id: field(item, "apiKeyId"),
            item: resolve(repo, &item["payload"]["item"]),
            item_hash: field(item, "itemHash"),
            refreshed_at: item["refreshedAt"].as_i64().unwrap(),
        })
        .collect()
}

fn normalize_text(text: &str) -> Value {
    if string::length(text) > LONG_TEXT {
        json!({ "$sha256": sha256_hex(text.as_bytes()), "length": string::length(text) })
    } else {
        json!(text)
    }
}

/// `normalize`.
fn normalize(value: &Json) -> Value {
    match value {
        Json::Text(Text::Inline(text)) => normalize_text(text),
        Json::Text(Text::Lazy(lazy)) => {
            let chunks: Value = lazy
                .chunks()
                .iter()
                .map(|chunk| match chunk {
                    LazyTextChunk::Inline(text) => json!({ "kind": "inline", "text": normalize_text(text) }),
                    LazyTextChunk::Blob(blob) => json!({ "kind": "blob", "blob": **blob }),
                })
                .collect();
            json!({ "chunks": chunks })
        }
        Json::Array(items) => items.iter().map(normalize).collect(),
        Json::Object(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, entry)| (key.clone(), normalize(entry)))
                .collect(),
        ),
        other => serde_json::from_str(&other.stringify().unwrap()).unwrap(),
    }
}

fn out_items(items: Vec<StoredOpenAIResponsesItem>) -> Value {
    items
        .iter()
        .map(|item| {
            json!({
                "id": item.id,
                "apiKeyId": item.api_key_id,
                "payload": { "item": normalize(&item.item) },
                "itemHash": item.item_hash,
                "refreshedAt": item.refreshed_at,
            })
        })
        .collect()
}

pub fn dispatch(repo: &Repo, call: &str, a: &[Value]) -> Option<anyhow::Result<Value>> {
    let store = repo.openai_responses_items();
    Some(match call {
        "openaiResponsesItems.lookupMany" => store
            .lookup_many(&arg::<String>(a, 0), &arg::<Vec<String>>(a, 1), arg(a, 2))
            .map(out_items),
        "openaiResponsesItems.lookupManyByItemHash" => store
            .lookup_many_by_item_hash(&arg::<String>(a, 0), &arg::<Vec<String>>(a, 1), arg(a, 2))
            .map(out_items),
        "openaiResponsesItems.insertMany" => store.insert_many(&items(repo, &a[0]), arg(a, 1)).map(|()| Value::Null),
        "openaiResponsesItems.refreshMany" => store
            .refresh_many(&items(repo, &a[0]), arg(a, 1), arg(a, 2))
            .map(|()| Value::Null),
        "$files" => Ok(change_files(repo, &arg::<String>(a, 0), &arg::<String>(a, 1))),
        _ => return None,
    })
}

fn file_keys(repo: &Repo) -> Vec<String> {
    let mut keys = Vec::new();
    let mut directories = vec![repo.files().root().to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
            } else {
                let key = path.strip_prefix(repo.files().root()).unwrap().to_str().unwrap();
                keys.push(key.replace('\\', "/"));
            }
        }
    }
    keys
}

/// `$files`.
fn change_files(repo: &Repo, part: &str, change: &str) -> Value {
    let keys: Vec<String> = file_keys(repo).into_iter().filter(|key| key.contains(part)).collect();
    for key in &keys {
        let mut bytes = repo.files().get_blocking(key).unwrap().unwrap();
        match change {
            "delete" => {
                std::fs::remove_file(repo.files().path_for(key).unwrap()).unwrap();
                continue;
            }
            "truncate" => drop(bytes.remove(0)),
            "corrupt" => bytes[20] ^= 1,
            _ => panic!("unknown change {change}"),
        }
        repo.files().put_blocking(key, &bytes).unwrap();
    }
    json!(keys.len())
}

/// `maskKeys`.
pub fn mask_keys(text: &str) -> String {
    const OBJECTS: &str = "/objects/";
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(OBJECTS) {
        // `<api key hash>/<item hash>/`, then the hash of the gzipped bytes.
        let hash = at + OBJECTS.len() + 65 * 2;
        out.push_str(&rest[..hash]);
        out.push_str("<gz>");
        rest = &rest[hash + 64..];
    }
    out + rest
}

/// `unpackPayload`.
pub fn unpack_payload(literal: &str) -> String {
    let unpacked = || {
        let descriptor: Value = serde_json::from_str(literal.strip_prefix('\'')?.strip_suffix('\'')?).ok()?;
        let storage = descriptor["storage"].as_str()?;
        if descriptor["encoding"] != "gzip" || !literal.ends_with("}'") {
            return None;
        }
        if descriptor["byteLength"].as_u64().is_some() {
            return Some(storage.to_owned());
        }
        let bytes =
            decode_forgiving_base64(descriptor["payload"].as_str().filter(|payload| !payload.is_empty())?).ok()?;
        let skeleton = String::from_utf8(gunzip_bytes(&bytes).unwrap()).unwrap();
        Some(format!(
            "{storage} {} {skeleton}",
            descriptor["sha256"] == sha256_hex(&bytes)
        ))
    };
    unpacked().unwrap_or_else(|| literal.to_owned())
}

/// `dumpFiles`.
pub fn dump_files(repo: &Repo) -> Value {
    let mut keys = file_keys(repo);
    keys.sort_by_key(|key| mask_keys(key));
    keys.iter()
        .map(|key| {
            let bytes = repo.files().get_blocking(key).unwrap().unwrap();
            let description = if key.ends_with(".gz") {
                let skeleton = gunzip_bytes(&bytes).unwrap();
                let named = key.contains(&format!("/{}-", sha256_hex(&bytes)));
                format!("{named} {} {}", skeleton.len(), sha256_hex(&skeleton))
            } else {
                format!("{} {}", bytes.len(), sha256_hex(&bytes))
            };
            (mask_keys(key), json!(description))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}
