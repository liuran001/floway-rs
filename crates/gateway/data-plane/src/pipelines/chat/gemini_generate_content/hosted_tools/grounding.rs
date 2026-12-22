//! What the client learns of the sources of an answer. Port of the second half
//! of `run-hosted-tools/shared.ts`.

use std::collections::HashMap;

use floway_json::{Json, ObjectExt, json, write_string};

/// One of the pages that a model reads about: `PerQueryResultEntry`.
pub struct Entry {
    pub index: String,
    pub publication_time: Option<String>,
    pub snippet: String,
    pub source_title: String,
    pub url: String,
}

fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    write_string(text, &mut out);
    out
}

/// How `google:search` and `google:browse` show Google's models what they
/// found.
///
/// - <https://github.com/elder-plinius/CL4R1T4S/blob/93a584765460c2fb0ad58380bba476f2149df138/GOOGLE/Gemini-2.5-Pro-04-18-2025.md#L156-L175>
/// - <https://github.com/asgeirtj/system_prompts_leaks/blob/a0abff29b629311822fc2b2cfd47cb3434ed2096/Google/gemini-3.1-pro-api.md#L64>
pub fn format_search_results<'g>(groups: impl IntoIterator<Item = (Option<&'g str>, &'g [Entry])>) -> String {
    let groups = groups.into_iter().map(|(query, results)| {
        let results = results.iter().map(|entry| {
            let time = entry.publication_time.as_deref();
            format!(
                "PerQueryResult(index={}, {}snippet={}, source_title={}, url={})",
                quoted(&entry.index),
                time.map(|time| format!("publication_time={}, ", quoted(time)))
                    .unwrap_or_default(),
                quoted(&entry.snippet),
                quoted(&entry.source_title),
                quoted(&entry.url),
            )
        });
        let results = results.collect::<Vec<_>>().join(", ");
        let query = query
            .map(|query| format!("query={}, ", quoted(query)))
            .unwrap_or_default();
        format!("SearchResults({query}results=[{results}])")
    });
    format!("[{}]", groups.collect::<Vec<_>>().join(", "))
}

/// What searches and pages add to the `groundingMetadata` of an answer.
#[derive(Default)]
pub struct Grounding {
    /// `webSearchQueries` or `imageSearchQueries`, and which.
    pub queries: Vec<Json>,
    pub query_field: &'static str,
    pub chunks: Vec<Json>,
}

/// What chunks of one kind are about, and what else may be known of it.
const KINDS: [(&str, &str, &[&str]); 2] = [
    ("web", "uri", &["title", "domain"]),
    ("image", "imageUri", &["sourceUri", "domain", "title"]),
];

fn source(chunk: &Json) -> Option<(usize, String)> {
    KINDS.iter().enumerate().find_map(|(at, (kind, uri, _))| {
        let uri = chunk.get(kind)?.get(uri)?.as_str().filter(|uri| !uri.is_empty())?;
        Some((at, uri.to_owned()))
    })
}

/// `appendGroundingChunk`: a source that is known gets what is new about it.
fn append(chunks: &mut Vec<Json>, known: &mut HashMap<(usize, String), usize>, chunk: &Json) {
    let Some(source) = source(chunk) else {
        chunks.push(chunk.clone());
        return;
    };
    let Some(at) = known.get(&source).copied() else {
        known.insert(source, chunks.len());
        chunks.push(chunk.clone());
        return;
    };
    let (kind, uri, fields) = KINDS[source.0];
    let (old, new) = (chunks[at].get(kind), chunk.get(kind));
    let mut merged = json!({});
    let Some(all) = merged.as_object_mut() else { return };
    all.set(uri, source.1);
    let mut has_changed = false;
    for name in fields {
        let stated = old.and_then(|old| old.get(name));
        let value = stated.filter(|it| !it.is_null()).or_else(|| new?.get(name));
        has_changed |= value != stated;
        if let Some(value) = value {
            all.set(name, value);
        }
    }
    if has_changed {
        let mut chunk = json!({});
        if let Some(chunk) = chunk.as_object_mut() {
            chunk.set(kind, merged);
        }
        chunks[at] = chunk;
    }
}

impl Grounding {
    /// `mergeGroundingMetadata`. The chunks of the upstream stay where they
    /// are, since `groundingSupports` refers to them by their places.
    pub fn merge_into(&self, candidate: &mut Json) {
        if self.queries.is_empty() && self.chunks.is_empty() {
            return;
        }
        let Some(candidate) = candidate.as_object_mut() else {
            return;
        };
        let mut metadata = candidate
            .get("groundingMetadata")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        let items = |name: &str| metadata.get(name).and_then(Json::as_array).unwrap_or_default().to_vec();

        let mut chunks = Vec::new();
        let mut known = HashMap::new();
        for chunk in items("groundingChunks") {
            if let Some(source) = source(&chunk) {
                known.entry(source).or_insert(chunks.len());
            }
            chunks.push(chunk);
        }
        for chunk in &self.chunks {
            append(&mut chunks, &mut known, chunk);
        }
        let mut stated = Vec::new();
        for name in ["webSearchQueries", "imageSearchQueries"] {
            let mut queries = items(name);
            if name == self.query_field {
                queries.extend_from_slice(&self.queries);
            }
            stated.push((name, queries));
        }
        stated.push(("groundingChunks", chunks));
        for (name, items) in stated {
            if !items.is_empty() {
                metadata.set(name, items);
            }
        }
        candidate.set("groundingMetadata", metadata);
    }
}
