//! What Kimi's models are called here. Port of
//! `upstreams/kimi-code/runtime/src/public-model-id.ts`.
//!
//! The ids `kimi-for-coding*` name a channel and not a model, so those models
//! are named after what the catalog shows; the others get the prefix `kimi-`.
//! `highspeed` is a lane that requests choose, so public ids are without it.
//! Kimi itself is always sent the id of its catalog. It documents that ids with
//! typos are served by K2.8 Preview without thinking. A made-up `kimi-` id did
//! answer a chat, echoing the id, while a made-up `k3-` id was refused; both
//! could have tokens counted.
//! <https://www.kimi.com/code/docs/en/kimi-code/models.html>

use std::sync::LazyLock;

use anyhow::{Result, bail};
use floway_json::string::trim;
use regress::Regex;

fn regex(pattern: &str) -> Regex {
    Regex::with_flags(pattern, "i").expect("the pattern is well formed")
}

/// Words after `highspeed` are advertising, as in "K3.1 Pro Highspeed 2x Usage
/// Cost". Those before it are the family.
/// <https://www.kimi.com/code/docs/en/kimi-code/models.html>
static NAME: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^(k\d+(?:\.\d+)?)(?:\s+(preview|code|pro))?(?:\s+(highspeed)(?:\s+.*)?)?$"));
static BRAND: LazyLock<Regex> = LazyLock::new(|| regex(r"^kimi(?:\s+|$)"));
static LANE: LazyLock<Regex> = LazyLock::new(|| regex(r"(?:^|[\s(-]+)highspeed\b[\s\S]*$"));
static LABEL: LazyLock<Regex> = LazyLock::new(|| regex(r"^(k\d+(?:\.\d+)?)(?:[\s-]+(preview|code|pro))?$"));

/// What makes two names those of one model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelName {
    version: String,
    family: Option<String>,
}

impl ModelName {
    /// `parseKimiCodeModelName`.
    pub fn parse(display_name: &str) -> Option<Self> {
        let name = trim(display_name);
        let found = NAME.find(name)?;
        let part = |at: usize| Some(name[found.group(at)?].to_lowercase());
        let family = part(2);
        if family.as_deref() == Some("preview") && part(3).is_some() {
            return None;
        }
        Some(Self {
            version: part(1)?,
            family,
        })
    }
}

/// `publicKimiCodeModelId`; `None` if the name says nothing.
pub fn public_model_id(upstream_model_id: &str, display_name: &str) -> Option<String> {
    let is_channel = upstream_model_id
        .strip_prefix("kimi-for-coding")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'));
    if !is_channel {
        let id = upstream_model_id
            .strip_suffix("-highspeed")
            .unwrap_or(upstream_model_id);
        return Some(format!("kimi-{id}"));
    }
    let ModelName { version, family } = ModelName::parse(display_name)?;
    Some(match family {
        Some(family) => format!("kimi-{version}-{family}"),
        None => format!("kimi-{version}"),
    })
}

fn without(text: &str, part: &Regex) -> String {
    match part.find(text) {
        Some(found) => [&text[..found.start()], &text[found.end()..]].concat(),
        None => text.to_owned(),
    }
}

/// `kimiCodeModelLabel`: the name to show, of names that [`ModelName`] does not
/// know too.
pub fn label(display_name: &str) -> Result<String> {
    let name = without(&without(trim(display_name), &BRAND), &LANE);
    let name = trim(&name);
    if name.is_empty() {
        bail!("Kimi Code model display name must contain a model name");
    }
    let version = |text: &str| match text.strip_prefix(['k', 'K']) {
        Some(rest) if rest.starts_with(|next: char| next.is_ascii_digit()) => format!("K{rest}"),
        _ => text.to_owned(),
    };
    let Some(found) = LABEL.find(name) else {
        return Ok(format!("Kimi {}", version(name)));
    };
    let mut label = format!(
        "Kimi {}",
        version(&name[found.group(1).expect("the version is not optional")])
    );
    if let Some(family) = found.group(2) {
        let family = name[family].to_lowercase();
        label.push(' ');
        label.push_str(&family[..1].to_uppercase());
        label.push_str(&family[1..]);
    }
    Ok(label)
}
