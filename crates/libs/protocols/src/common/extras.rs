//! Port of `common/reassemble-extras.ts`: how a reassembler carries the
//! fields it has no accumulator for, so that a future upstream extension
//! survives without a code change.

use std::collections::BTreeMap;

use floway_json::{Json, JsonObject, ObjectExt as _};
use indexmap::IndexMap;

/// Unknown fields, accumulated over the events that carry them:
///
/// - Text after text: concatenated, as a streaming text field needs.
/// - Lists of objects: entries with a non-negative integer `index` merge with
///   their namesakes, in ascending order; the others follow as they arrived.
///   This is how `tool_calls` stream.
/// - Object after object: a shallow merge, the later winning.
/// - Anything else: the last value that is not null.
///
/// Text fields an upstream repeats unchanged on every chunk (e.g. OpenAI's
/// `system_fingerprint`) must therefore be among the caller's known keys.
#[derive(Debug, Clone, Default)]
pub struct Extras(IndexMap<String, Extra>);

#[derive(Debug, Clone)]
enum Extra {
    Text(String),
    Value(Json),
}

impl Extras {
    /// Adds the members of `source` that are not among `known`.
    pub fn capture(&mut self, source: &Json, known: &[&str]) {
        for (key, value) in source.as_object().into_iter().flatten() {
            if !value.is_null() && !known.contains(&key.as_str()) {
                self.accumulate(key, value);
            }
        }
    }

    fn accumulate(&mut self, key: &str, value: &Json) {
        let incoming = || match value.as_str() {
            Some(text) => Extra::Text(text.to_owned()),
            None => Extra::Value(value.clone()),
        };
        let Some(existing) = self.0.get_mut(key) else {
            self.0.insert(key.to_owned(), incoming());
            return;
        };
        match (&mut *existing, value) {
            (Extra::Text(existing), value) if value.as_str().is_some() => {
                existing.push_str(value.as_str().unwrap_or_default());
            }
            (Extra::Value(Json::Object(existing)), Json::Object(value)) => {
                std::sync::Arc::make_mut(existing).spread(value);
            }
            (Extra::Value(Json::Array(items)), Json::Array(value)) if all_objects(items) && all_objects(value) => {
                if !value.is_empty() {
                    *items = merge_lists(items, value).into();
                }
            }
            _ => *existing = incoming(),
        }
    }

    /// `{ ...out, ...extras }`.
    pub fn write_to(&self, out: &mut JsonObject) {
        for (key, extra) in &self.0 {
            match extra {
                Extra::Text(text) => out.set(key, text.as_str()),
                Extra::Value(value) => out.set(key, value),
            }
        }
    }
}

fn all_objects(items: &[Json]) -> bool {
    items.iter().all(|item| item.as_object().is_some())
}

fn merge_lists(existing: &[Json], incoming: &[Json]) -> Vec<Json> {
    let mut indexed: BTreeMap<u64, Json> = BTreeMap::new();
    let mut rest = Vec::new();
    for item in existing.iter().chain(incoming) {
        match super::index_of(item) {
            None => rest.push(item.clone()),
            Some(index) => match indexed.get_mut(&index).and_then(Json::as_object_mut) {
                Some(current) => merge_entry(current, item),
                None => {
                    indexed.insert(index, item.clone());
                }
            },
        }
    }
    indexed.into_values().chain(rest).collect()
}

fn merge_entry(target: &mut JsonObject, incoming: &Json) {
    for (key, value) in incoming.as_object().into_iter().flatten() {
        if key == "index" || value.is_null() {
            continue;
        }
        match (target.get_mut(key), value) {
            (Some(Json::Object(current)), Json::Object(value)) => {
                std::sync::Arc::make_mut(current).spread(value);
            }
            (Some(current), value) if current.as_str().is_some() && value.as_str().is_some() => {
                let joined = [current.as_str(), value.as_str()]
                    .into_iter()
                    .flatten()
                    .collect::<String>();
                *current = joined.into();
            }
            _ => target.set(key, value),
        }
    }
}
