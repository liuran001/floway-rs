//! The model catalog of a Codex client's version. Port of
//! `gateway/data-plane/src/codex/catalog.ts`.
//!
//! A released version's catalog is fetched from its tag once and kept. When
//! that fails, because the version was not released or GitHub is out of reach,
//! the bundled one stands in: the `models.json` that the Floway tree carries,
//! which is
//! <https://github.com/openai/codex/blob/58a34cdec07973026e933ce8ee6d436df11d22b9/codex-rs/models-manager/models.json>
//! (`rust-v0.177.3`, Apache-2.0).

use std::collections::HashMap;
use std::io::Read as _;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use anyhow::{Context as _, Result};
use floway_http::{FetchRequest, Fetcher};
use floway_json::{Json, JsonObject};

/// `VERSION_FROM_USER_AGENT`: a client's `<originator>/<version>`. The TUI
/// says `codex-tui`; Desktop, the IDE, `codex_cli_rs` and `codex_exec` say it
/// in the same way.
/// <https://github.com/openai/codex/blob/fd51e505401b7b2da958edc269e4d7280be86bd5/codex-rs/login/src/auth/default_client.rs#L159-L183>
/// <https://github.com/openai/codex/blob/fd51e505401b7b2da958edc269e4d7280be86bd5/codex-rs/tui/src/lib.rs#L553-L574>
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CodexVersion(String);

fn digits(text: &str) -> usize {
    text.bytes().take_while(u8::is_ascii_digit).count()
}

/// `Number(part)` of a part of a version.
fn number(part: Option<&str>) -> f64 {
    match part {
        Some("") => 0.0,
        Some(part) if digits(part) == part.len() => part.parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

impl CodexVersion {
    /// `parseCodexVersion`.
    pub fn from_user_agent(user_agent: &str) -> Option<Self> {
        let is_codex = user_agent.get(..5)?.eq_ignore_ascii_case("codex");
        let (_, version) = user_agent.split_once('/').filter(|_| is_codex)?;
        let mut end = 0;
        for part in 0..3 {
            if part > 0 {
                version[end..].strip_prefix('.')?;
                end += 1;
            }
            let length = digits(&version[end..]);
            if length == 0 {
                return None;
            }
            end += length;
        }
        if let Some(rest) = version[end..].strip_prefix('-') {
            let is_part = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'.';
            let length = rest.bytes().take_while(|byte| is_part(byte)).count();
            end += if length > 0 { 1 + length } else { 0 };
        }
        Some(Self(version[..end].to_owned()))
    }

    /// `meetsCodexMinimum`. Minimums name stable releases. A prerelease comes
    /// before the release of its version, and after earlier ones.
    pub fn meets(&self, minimum: &str) -> bool {
        let mut ours = self.0.split(['.', '-']);
        let mut theirs = minimum.split('.');
        for _ in 0..2 {
            let (ours, theirs) = (number(ours.next()), number(theirs.next()));
            if ours != theirs {
                return ours > theirs;
            }
        }
        let (ours, theirs) = (number(ours.next()), number(theirs.next()));
        ours > theirs || ours == theirs && !self.0.contains('-')
    }

    /// `supportsBundledPersistent`. Local builds of Codex say `0.0.0`.
    /// <https://github.com/openai/codex/blob/58a34cdec07973026e933ce8ee6d436df11d22b9/codex-rs/models-manager/models.json#L49-L76>
    fn supports_persistent(&self, minimum: &str) -> bool {
        self.0 == "0.0.0" || self.0.starts_with("0.0.0-") || self.meets(minimum)
    }
}

/// Codex's `ModelsResponse`. The models keep every field they came with.
pub struct CodexCatalog {
    pub models: Vec<Json>,
    /// By lowercase slug.
    by_slug: HashMap<String, usize>,
    /// The first service tier of each id.
    tiers: HashMap<String, Json>,
}

/// An array of a model, empty when it has none.
pub fn items<'m>(model: &'m JsonObject, field: &str) -> &'m [Json] {
    model.get(field).and_then(Json::as_array).unwrap_or_default()
}

/// The reasoning level or service tier that says `name` in `field`.
pub fn named<'l>(mut levels: impl DoubleEndedIterator<Item = &'l Json>, field: &str, name: &str) -> Option<&'l Json> {
    levels.find(|level| level.get(field).and_then(Json::as_str) == Some(name))
}

impl CodexCatalog {
    fn new(catalog: &Json) -> Result<Self> {
        let models = catalog.get("models").and_then(Json::as_array);
        let models = models.context("the Codex catalog has no models")?.to_vec();
        let (mut by_slug, mut tiers) = (HashMap::new(), HashMap::new());
        for (at, model) in models.iter().enumerate() {
            let slug = model.get("slug").and_then(Json::as_str);
            by_slug.insert(
                slug.context("a model of the Codex catalog has no slug")?.to_lowercase(),
                at,
            );
            for tier in model.as_object().map_or(&[][..], |model| items(model, "service_tiers")) {
                if let Some(id) = tier.get("id").and_then(Json::as_str) {
                    tiers.entry(id.to_owned()).or_insert_with(|| tier.clone());
                }
            }
        }
        Ok(Self { models, by_slug, tiers })
    }

    fn objects(&self) -> impl Iterator<Item = &JsonObject> {
        self.models.iter().filter_map(Json::as_object)
    }

    pub fn model(&self, slug: &str) -> Option<&JsonObject> {
        self.models[*self.by_slug.get(slug)?].as_object()
    }

    pub fn tier(&self, id: &str) -> Option<&Json> {
        self.tiers.get(id)
    }
}

/// What a catalog says of Codex's Persistent.
#[derive(Debug, Clone)]
pub struct PersistentProfile {
    pub reasoning_level: Json,
    pub instructions: Option<Json>,
    pub turn_budget: Option<Json>,
}

/// `persistentProfileFromCatalog`, with the version of Codex it takes.
fn persistent_profile(catalog: &CodexCatalog) -> Option<(PersistentProfile, Option<&str>)> {
    let is_filled = |value: &&Json| value.as_str().is_some_and(|text| !text.is_empty());
    catalog.objects().find_map(|model| {
        let levels = items(model, "supported_reasoning_levels").iter();
        let level = named(levels, "effort", "persistent")?;
        let message = |name| model.get("model_messages")?.get(name);
        let is_budget = |budget: &&Json| matches!(budget, Json::Object(_) | Json::Array(_));
        let profile = PersistentProfile {
            reasoning_level: level.clone(),
            instructions: message("persistent_instructions").filter(is_filled).cloned(),
            turn_budget: message("persistent_turn_budget").filter(is_budget).cloned(),
        };
        let minimum = model.get("minimal_client_version").filter(is_filled);
        Some((profile, minimum.and_then(Json::as_str)))
    })
}

/// The snapshot of the Floway tree. A released client's catalog may be older
/// than a model that an upstream has.
/// <https://github.com/openai/codex/blob/rust-v0.177.0/codex-rs/models-manager/models.json>
pub static BUNDLED: LazyLock<Arc<CodexCatalog>> = LazyLock::new(|| {
    let packed: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/codex_catalog.br"));
    let mut text = String::new();
    brotli::Decompressor::new(packed, 64 * 1024)
        .read_to_string(&mut text)
        .expect("the bundled catalog unpacks");
    let catalog = floway_json::parse(&text).expect("the bundled catalog is JSON");
    Arc::new(CodexCatalog::new(&catalog).expect("the bundled catalog has models"))
});

/// What is known of a client's version.
pub struct CodexClient {
    pub version: CodexVersion,
    pub catalog: Arc<CodexCatalog>,
    /// Older releases refuse a whole catalog for an input they do not know.
    /// <https://github.com/openai/codex/compare/rust-v0.144.0...rust-v0.145.0>
    pub accepts_audio: bool,
    /// The level Ultra, if the version's own catalog has it for a model of the
    /// second multi-agent version. The bundled one does not tell.
    /// <https://github.com/openai/codex/blob/2deed3fb9c00c74dac3d177ea700d6fb7a94539d/codex-rs/models-manager/models.json#L19-L58>
    /// <https://github.com/openai/codex/blob/2deed3fb9c00c74dac3d177ea700d6fb7a94539d/codex-rs/core/src/session/multi_agents.rs#L39-L54>
    /// <https://github.com/openai/codex/blob/2deed3fb9c00c74dac3d177ea700d6fb7a94539d/codex-rs/core/src/client.rs#L175-L180>
    pub ultra: Option<Json>,
    /// What the version knows of Persistent, by its own catalog or else by the
    /// bundled one.
    pub persistent: Option<PersistentProfile>,
}

impl CodexClient {
    fn new(version: CodexVersion, fetched: Option<CodexCatalog>) -> Self {
        let (mut ultra, mut persistent, mut has_audio) = (None, None, false);
        if let Some(catalog) = &fetched {
            let is_second = |model: &&JsonObject| model.get("multi_agent_version").and_then(Json::as_str) == Some("v2");
            let mut levels = catalog.objects().filter(is_second);
            ultra = levels
                .find_map(|model| named(items(model, "supported_reasoning_levels").iter(), "effort", "ultra").cloned());
            persistent = persistent_profile(catalog).map(|(profile, _)| profile);
            has_audio = catalog.objects().any(|model| {
                let mut inputs = items(model, "input_modalities").iter();
                inputs.any(|input| input.as_str() == Some("audio"))
            });
        }
        if persistent.is_none()
            && let Some((profile, minimum)) = persistent_profile(&BUNDLED)
            && version.supports_persistent(minimum.unwrap_or("0.177.0"))
        {
            persistent = Some(profile);
        }
        Self {
            accepts_audio: has_audio || version.meets("0.145.0"),
            version,
            catalog: fetched.map_or_else(|| BUNDLED.clone(), Arc::new),
            ultra,
            persistent,
        }
    }
}

/// `fetchCodexCatalog`; `None` when there is nothing to be had.
async fn fetch(fetcher: &dyn Fetcher, version: &CodexVersion) -> Option<Json> {
    let url = format!(
        "https://raw.githubusercontent.com/openai/codex/rust-v{}/codex-rs/models-manager/models.json",
        version.0
    );
    let request = FetchRequest {
        url,
        method: "GET".to_owned(),
        headers: Vec::new(),
        body: None,
    };
    let response = fetcher.fetch(request).await.ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    let bytes = response.body.collect().await.ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let catalog = floway_json::parse(text.strip_prefix('\u{feff}').unwrap_or(&text)).ok()?;
    (!catalog.is_null()).then_some(catalog)
}

/// The versions that asked so far.
#[derive(Default)]
pub struct CodexCatalogs(Mutex<HashMap<CodexVersion, Arc<CodexClient>>>);

impl CodexCatalogs {
    /// `resolveCodexCatalog`.
    pub async fn resolve(&self, fetcher: &dyn Fetcher, version: CodexVersion) -> Result<Arc<CodexClient>> {
        let known = |found: &HashMap<_, _>| found.get(&version).cloned();
        if let Some(client) = known(&self.0.lock().unwrap_or_else(PoisonError::into_inner)) {
            return Ok(client);
        }
        let fetched = fetch(fetcher, &version).await;
        let fetched = fetched.as_ref().map(CodexCatalog::new).transpose()?;
        let client = Arc::new(CodexClient::new(version.clone(), fetched));
        let mut found = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        found.insert(version, client.clone());
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_versions() {
        let version = |user_agent| CodexVersion::from_user_agent(user_agent).map(|version| version.0);
        for (user_agent, expected) in [
            ("codex-tui/0.177.3 (Windows)", Some("0.177.3")),
            ("Codex Desktop/0.150.0-alpha.2 x", Some("0.150.0-alpha.2")),
            ("codex_exec/1.2.3-", Some("1.2.3")),
            ("codex/12.0.10rc", Some("12.0.10")),
            ("codex/1.2", None),
            ("codex/1.2.x", None),
            ("codex a/b/1.2.3", None),
            ("x codex/1.2.3", None),
            ("code", None),
            ("codé/1.2.3", None),
        ] {
            assert_eq!(version(user_agent).as_deref(), expected, "{user_agent}");
        }
    }

    #[test]
    fn compares_versions() {
        let meets = |version: &str, minimum| CodexVersion(version.to_owned()).meets(minimum);
        assert!(meets("0.145.0", "0.145.0") && meets("0.145.1-alpha.1", "0.145.0") && meets("1.0.0", "0.145.0"));
        assert!(!meets("0.145.0-alpha.1", "0.145.0") && !meets("0.99.0", "0.145.0"));
        assert!(!meets("0.145.0", "0.145") && !meets("0.145.0", "0.145.x"));
        assert!(CodexVersion("0.0.0-dev".into()).supports_persistent("0.177.0"));
    }
}
