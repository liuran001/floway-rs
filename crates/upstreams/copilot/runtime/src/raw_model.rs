//! Copilot's models as it lists them: `/models` states one for every lane, such
//! as the fast one, where clients see one model. Port of `types.ts`,
//! `model-name.ts`, `model-variants.ts`, `model-selection.ts` and
//! `known-models.ts` in `upstreams/copilot/runtime/src`.
//!
//! What a request asks for is told to Copilot by the model's id alone:
//! `/responses` refuses any `service_tier`, and `/chat/completions` takes one
//! and then reports `default`.
//!
//! - `-fast` is Anthropic's `speed: "fast"` and OpenAI's `service_tier:
//!   "priority"`. Answers of `gpt-5.6-sol-fast` name `gpt-5.6-sol`, which makes
//!   it a lane of that rather than a model.
//! - `-1m` and, before a release, `-1m-internal` take long contexts.
//! - `-high` and `-xhigh` are efforts of reasoning.

use std::cmp::Reverse;
use std::collections::HashSet;

use anyhow::{Context as _, Result};
use floway_json::read_finite;
use floway_upstream_shared::endpoints::ModelEndpoint;
use floway_upstream_shared::model::UpstreamModel;
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

/// `CopilotRawModel`: one of the models of `/models`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawModel<'v>(pub &'v Value);

fn given<'v>(object: &'v Value, key: &str) -> Option<&'v Value> {
    object.get(key).filter(|value| !value.is_null())
}

fn texts(list: &Value) -> Vec<&str> {
    let items = list.as_array().into_iter().flatten();
    items.filter_map(Value::as_str).collect()
}

impl<'v> RawModel<'v> {
    pub fn id(self) -> &'v str {
        self.text("id").unwrap_or_default()
    }

    pub fn text(self, key: &str) -> Option<&'v str> {
        self.0.get(key)?.as_str()
    }

    pub fn capability(self, key: &str) -> Option<&'v Value> {
        given(given(self.0, "capabilities")?, key)
    }

    pub fn limit(self, key: &str) -> Option<f64> {
        read_finite(self.capability("limits")?.get(key)?)
    }

    pub fn supported(self, key: &str) -> Option<&'v Value> {
        given(self.capability("supports")?, key)
    }

    pub fn efforts(self) -> Option<Vec<&'v str>> {
        self.supported("reasoning_effort").map(texts)
    }

    /// The paths that serve the model. `None` if Copilot does not tell.
    pub fn paths(self) -> Option<Vec<&'v str>> {
        self.0.get("supported_endpoints").map(texts)
    }

    fn has_type(self, kind: &str) -> bool {
        self.capability("type").and_then(Value::as_str) == Some(kind)
    }

    /// `rawModelSupportsEndpoint`.
    pub fn serves(self, endpoint: ModelEndpoint) -> bool {
        let paths = self.paths();
        if paths.iter().flatten().any(|path| endpoint_of(path) == Some(endpoint)) {
            return true;
        }
        match endpoint {
            // Copilot has left out the path of Claude's own protocol before.
            ModelEndpoint::AnthropicMessages => self.id().starts_with("claude-"),
            ModelEndpoint::OpenaiChatCompletions => paths.is_none() && self.has_type("chat"),
            ModelEndpoint::OpenaiEmbeddings => paths.is_none() && self.has_type("embeddings"),
            // These have a type of their own, and would be taken for models to
            // chat with where Copilot tells no path, or a new one.
            ModelEndpoint::Decision => self.has_type("decisions"),
            _ => false,
        }
    }

    /// `supportsOneMillionContext`. The id counts first, as Copilot has stated
    /// 200,000 for `claude-opus-4.7-1m-internal`.
    fn takes_a_million_tokens(self) -> bool {
        let id = self.id();
        if id.ends_with("-1m") || id.contains("-1m-") {
            return true;
        }
        let limit = |key: &str| self.limit(key).unwrap_or_default();
        let window = self.limit("max_context_window_tokens");
        window.unwrap_or_else(|| limit("max_prompt_tokens") + limit("max_output_tokens")) >= 1_000_000.0
    }

    fn takes_effort(self, effort: Option<&str>) -> bool {
        effort.is_none_or(|effort| self.efforts().is_some_and(|efforts| efforts.contains(&effort)))
    }
}

/// `copilotPathToModelEndpoint`.
fn endpoint_of(path: &str) -> Option<ModelEndpoint> {
    Some(match path.strip_prefix("/v1").unwrap_or(path) {
        "/chat/completions" => ModelEndpoint::OpenaiChatCompletions,
        "/responses" => ModelEndpoint::OpenaiResponses,
        "/messages" => ModelEndpoint::AnthropicMessages,
        "/embeddings" => ModelEndpoint::OpenaiEmbeddings,
        "/images/generations" => ModelEndpoint::OpenaiImagesGenerations,
        "/images/edits" => ModelEndpoint::OpenaiImagesEdits,
        "/systemone" | "/decisions" => ModelEndpoint::Decision,
        _ => return None,
    })
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// `stripClaudeDateSuffix`: Copilot also has ids of Claude's with the day of
/// their release.
pub fn without_date(id: &str) -> &str {
    let dated = id
        .rsplit_once('-')
        .filter(|(_, date)| date.len() == 8 && is_digits(date));
    match dated {
        Some((name, _)) if id.starts_with("claude-") => name,
        _ => id,
    }
}

/// `copilotRawModelId`: Copilot spells the versions of Claude with a dot,
/// `claude-opus-4.7`, where clients are told `claude-opus-4-7`.
fn raw_id(id: &str) -> String {
    if !id.starts_with("claude-") {
        return id.to_owned();
    }
    let mut raw = String::with_capacity(id.len());
    let mut parts = id.split('-').peekable();
    raw.extend(parts.next());
    while let Some(part) = parts.next() {
        raw.push('-');
        raw.push_str(part);
        if is_digits(part)
            && let Some(minor) = parts.next_if(|next| is_digits(next))
        {
            raw.push('.');
            raw.push_str(minor);
        }
    }
    raw
}

/// `copilotPublicModelId`.
pub fn public_id(id: &str) -> String {
    if !id.starts_with("claude-") {
        return id.to_owned();
    }
    let raw = raw_id(id);
    let raw = without_date(&raw).as_bytes();
    let mut public = Vec::with_capacity(raw.len());
    // What a dot stands behind must not be what the last one stood before.
    let mut taken = None;
    for (at, byte) in raw.iter().enumerate() {
        let is_digit = |at: Option<usize>| at.and_then(|at| raw.get(at)).is_some_and(u8::is_ascii_digit);
        let before = at.checked_sub(1).filter(|before| taken != Some(*before));
        if *byte == b'.' && is_digit(before) && is_digit(Some(at + 1)) {
            taken = Some(at + 1);
            public.push(b'-');
        } else {
            public.push(*byte);
        }
    }
    String::from_utf8(public).expect("only ASCII was replaced")
}

/// `VARIANT_SUFFIXES`.
const LANES: [&str; 5] = ["1m-internal", "xhigh", "high", "1m", "fast"];

/// Whether an id is that of a Claude model, without a lane. Copilot has listed
/// `claude-opus-4.7-1m-internal` without `claude-opus-4.7`.
fn is_claude_base(id: &str) -> bool {
    let named = id.strip_prefix("claude-").and_then(|name| name.rsplit_once('-'));
    let is_version = |version: &str| match version.split_once('.') {
        Some((major, minor)) => is_digits(major) && is_digits(minor),
        None => is_digits(version),
    };
    named.is_some_and(|(family, version)| {
        let is_name = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-';
        !family.is_empty() && family.bytes().all(is_name) && is_version(version)
    })
}

/// `CopilotVariantIndex`: which of the listed models are lanes of one.
///
/// A suffix is that of a lane only if a model is left without it, so
/// `grok-code-fast` is one of its own as long as there is no `grok-code`.
pub struct Lanes<'v> {
    ids: HashSet<&'v str>,
    /// By the id that clients see, in the order of the list.
    pub families: IndexMap<String, Vec<RawModel<'v>>>,
}

impl<'v> Lanes<'v> {
    /// `copilotVariantIndex`.
    pub fn of(models: &[RawModel<'v>]) -> Self {
        let mut lanes = Self {
            ids: models.iter().map(|model| without_date(model.id())).collect(),
            families: IndexMap::new(),
        };
        for model in models {
            let family = lanes.public_id(model.id());
            lanes.families.entry(family).or_default().push(*model);
        }
        lanes
    }

    /// `splitVariantSuffix`.
    fn split<'i>(&self, id: &'i str) -> Option<(&'i str, &'static str)> {
        LANES.into_iter().find_map(|lane| {
            let base = id.strip_suffix(lane)?.strip_suffix('-')?;
            (self.ids.contains(base) || is_claude_base(base)).then_some((base, lane))
        })
    }

    fn public_id(&self, id: &str) -> String {
        let id = without_date(id);
        public_id(self.split(id).map_or(id, |(base, _)| base))
    }

    /// `suffixOf`: the lane that an id is of, if it is of one.
    fn lane(&self, id: &str) -> Option<&'static str> {
        self.split(without_date(id)).map(|(_, lane)| lane)
    }
}

/// `ModelSelectionHints`: what a request asks of a model.
#[derive(Debug, Clone, Copy, Default)]
pub struct Wish<'w> {
    pub long_context: bool,
    pub effort: Option<&'w str>,
    pub fast: bool,
}

/// `firstPreferred`: the one with the shortest name, by its parts. The ids have
/// no characters that `localeCompare` would sort in another way.
fn preferred<'v>(models: impl IntoIterator<Item = RawModel<'v>>) -> Option<RawModel<'v>> {
    let parts = |model: &RawModel<'v>| (model.id().split('-').count(), model.id());
    models.into_iter().min_by(|a, b| parts(a).cmp(&parts(b)))
}

/// `resolveCopilotRawModel`.
fn resolve<'v>(models: &[RawModel<'v>], id: &str, wish: Wish<'_>) -> Option<RawModel<'v>> {
    let lanes = Lanes::of(models);
    let id = raw_id(without_date(id));
    let exact = models.iter().find(|model| model.id() == id).copied();
    // Whoever names a lane gets it.
    if exact.is_some_and(|model| lanes.lane(model.id()).is_some()) {
        return exact;
    }
    let Some(family) = lanes.families.get(&lanes.public_id(&id)) else {
        return exact;
    };
    let family = || family.iter().copied();
    let fast: Vec<_> = family()
        .filter(|model| wish.fast && lanes.lane(model.id()) == Some("fast"))
        .collect();
    let effort = wish.effort.filter(|effort| !effort.is_empty());
    if !wish.long_context && effort.is_none() && fast.is_empty() {
        return exact.or_else(|| preferred(family()));
    }
    // Without a fast lane it is as if it was not asked for.
    let pool = if fast.is_empty() { family().collect() } else { fast };
    let with_effort = || pool.iter().copied().filter(|model| model.takes_effort(effort));
    let long = |models: Vec<RawModel<'v>>| preferred(models.into_iter().filter(|model| model.takes_a_million_tokens()));
    let chosen = long(with_effort().collect());
    let next = if wish.long_context {
        long(pool.clone())
    } else {
        preferred(with_effort())
    };
    chosen.or(next).or_else(|| preferred(pool.iter().copied()))
}

/// `CopilotUpstreamData.rawModels`, of those that `endpoint` serves.
fn raw_models(model: &UpstreamModel, endpoint: ModelEndpoint) -> Vec<RawModel<'_>> {
    let data = model.upstream_data.as_ref();
    let models = data.and_then(|data| data.get("rawModels")).and_then(Value::as_array);
    let models = models.into_iter().flatten().map(RawModel);
    models.filter(|raw| raw.serves(endpoint)).collect()
}

/// `rawModelFor`: the id of the one of a model's lanes that does what a request
/// asks for.
pub fn raw_model_id<'m>(model: &'m UpstreamModel, endpoint: ModelEndpoint, wish: Wish<'_>) -> Result<&'m str> {
    let models = raw_models(model, endpoint);
    let first = models.first().copied().with_context(|| {
        format!(
            "Copilot upstream exposed {} for {}, but no raw variant supports that endpoint",
            endpoint.as_str(),
            model.id
        )
    })?;
    Ok(resolve(&models, &model.upstream_model_id, wish).unwrap_or(first).id())
}

/// `copilotModelSupportsFastVariant`.
pub fn has_fast_lane(model: &UpstreamModel, endpoint: ModelEndpoint) -> bool {
    let models = raw_models(model, endpoint);
    let lanes = Lanes::of(&models);
    models.iter().any(|model| lanes.lane(model.id()) == Some("fast"))
}

/// How long a model stays that Copilot no longer lists. Not every one of its
/// servers lists the same.
const KNOWN_FOR_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;

/// How old an entry is. JavaScript takes `null` for 0, and compares nothing
/// with what is no number.
fn age(entry: &Value, now: i64) -> f64 {
    let seen_at = match entry.get("lastSeenAt") {
        Some(Value::Null) => Some(0.0),
        seen_at => seen_at.and_then(read_finite),
    };
    now as f64 - seen_at.unwrap_or(f64::NAN)
}

/// `mergeKnownModels`: the entry `knownModels` of the state, with what was just
/// listed.
pub fn merge_known(mut known: Map<String, Value>, listed: &[Value], now: i64) -> Value {
    for model in listed {
        let id = RawModel(model).id().to_owned();
        known.insert(id, json!({ "snapshot": model, "lastSeenAt": now }));
    }
    // One that has no time is kept.
    known.retain(|_, entry| {
        let age = age(entry, now);
        age < KNOWN_FOR_MS || age.is_nan()
    });
    json!({ "fetchedAt": now, "models": known })
}

/// `projectKnownModels`.
pub fn known_models(known: &Value, now: i64) -> Vec<RawModel<'_>> {
    let entries = known.get("models").and_then(Value::as_object);
    let entries = entries.into_iter().flat_map(Map::values);
    let current = entries.filter(|entry| age(entry, now) < KNOWN_FOR_MS);
    current
        .filter_map(|entry| entry.get("snapshot").map(RawModel))
        .collect()
}

/// `pickBase`: the lane that states what they have in common.
pub fn base<'v>(public_id: &str, family: &[RawModel<'v>]) -> Option<RawModel<'v>> {
    let exact = family.iter().find(|model| model.id() == public_id);
    let shortest = || {
        family
            .iter()
            .rev()
            .max_by_key(|model| Reverse(model.id().encode_utf16().count()))
    };
    exact.or_else(shortest).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spells_ids_both_ways() {
        for (id, raw, public) in [
            ("claude-opus-4-7", "claude-opus-4.7", "claude-opus-4-7"),
            ("claude-opus-4.7", "claude-opus-4.7", "claude-opus-4-7"),
            (
                "claude-sonnet-4-20250514",
                "claude-sonnet-4.20250514",
                "claude-sonnet-4-20250514",
            ),
            (
                "claude-sonnet-4-5-20250929",
                "claude-sonnet-4.5-20250929",
                "claude-sonnet-4-5",
            ),
            ("claude-1-2-3-4", "claude-1.2-3.4", "claude-1-2-3-4"),
            ("claude-1.2.3", "claude-1.2.3", "claude-1-2.3"),
            ("gpt-5-4", "gpt-5-4", "gpt-5-4"),
        ] {
            assert_eq!((raw_id(id).as_str(), public_id(id).as_str()), (raw, public), "{id}");
        }
    }

    #[test]
    fn finds_lanes_of_models_that_are_there() {
        let listed = json!([
            { "id": "gpt-5" }, { "id": "gpt-5-fast" }, { "id": "grok-code-fast" }, { "id": "claude-opus-4.7-1m-internal" },
            { "id": "claude-opus-4.7-high-20260101" },
        ]);
        let models: Vec<_> = listed.as_array().unwrap().iter().map(RawModel).collect();
        let lanes = Lanes::of(&models);
        let families: Vec<_> = lanes.families.keys().map(String::as_str).collect();
        assert_eq!(families, ["gpt-5", "grok-code-fast", "claude-opus-4-7"]);
        assert_eq!(lanes.lane("claude-opus-4.7-high-20260101"), Some("high"));
        assert_eq!(lanes.lane("grok-code-fast"), None);
    }
}
