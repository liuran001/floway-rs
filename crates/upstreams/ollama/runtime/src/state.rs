//! What Floway keeps of an Ollama Cloud account. Port of
//! `upstreams/ollama/runtime/src/state.ts`.

use anyhow::{Result, bail};
use floway_json::{js_number, read_finite};
use serde::{Serialize, Serializer};
use serde_json::{Map, Value};

use crate::account_usage::read_account_usage;

fn number<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    js_number(*value).serialize(serializer)
}

/// `OllamaUsageProbeEntry`: how the usage was last asked for.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageProbe {
    /// Failures count too, so that they are not repeated on every request.
    #[serde(serialize_with = "number")]
    pub attempted_at: f64,
    /// The last success, whatever failed since.
    pub observation: Option<UsageObservation>,
    /// The last failure, unless a success followed.
    pub error: Option<String>,
}

/// `OllamaUsageObservation`: the bodies of both answers as they came. The
/// dashboard takes from them what the plan has.
/// <https://github.com/ollama/ollama/blob/eab97e9f92b9a25c2d52d2cc6c1b1c99bd9fae21/docs/api/balance.mdx>
/// <https://github.com/ollama/ollama/blob/eab97e9f92b9a25c2d52d2cc6c1b1c99bd9fae21/docs/api/cloud-usage.mdx>
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageObservation {
    #[serde(serialize_with = "number")]
    pub fetched_at: f64,
    pub data: Value,
}

/// `OllamaAccountEntry`: whose key it is. Kept apart from the usage, as it
/// changes with a subscription at most.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    #[serde(serialize_with = "number")]
    pub fetched_at: f64,
    /// `None` if the account stated none, which is not the free plan.
    pub plan: Option<String>,
    pub name: Option<String>,
    pub email: Option<String>,
}

/// `OllamaUpstreamState`.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OllamaUpstreamState {
    pub usage_probe: Option<UsageProbe>,
    pub account: Option<Account>,
}

/// `assertClosedObject`. Whatever is in the state is written back, so nothing
/// unknown may be.
fn closed<'v>(value: &'v Value, path: &str, keys: &[&str]) -> Result<&'v Map<String, Value>> {
    let Some(object) = value.as_object() else {
        bail!("{path} must be a plain object");
    };
    if let Some(key) = object.keys().find(|key| !keys.contains(&key.as_str())) {
        bail!("{path} has unexpected key '{key}'");
    }
    Ok(object)
}

fn time(object: &Map<String, Value>, path: &str, key: &str) -> Result<f64> {
    match object.get(key).and_then(read_finite) {
        Some(time) => Ok(time),
        None => bail!("{path}.{key} must be a finite number"),
    }
}

fn optional_string(object: &Map<String, Value>, path: &str, key: &str) -> Result<Option<String>> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => bail!("{path}.{key} must be a string"),
    }
}

fn stated<'v>(object: &'v Map<String, Value>, key: &str) -> Option<&'v Value> {
    object.get(key).filter(|value| !value.is_null())
}

fn usage_probe(value: &Value) -> Result<UsageProbe> {
    const PATH: &str = "OllamaUpstreamState.usageProbe";
    const OBSERVATION: &str = "OllamaUpstreamState.usageProbe.observation";
    let probe = closed(value, PATH, &["attemptedAt", "observation", "error"])?;
    let attempted_at = time(probe, PATH, "attemptedAt")?;
    let observation = stated(probe, "observation").map(|value| {
        let observation = closed(value, OBSERVATION, &["fetchedAt", "data"])?;
        let fetched_at = time(observation, OBSERVATION, "fetchedAt")?;
        let data = observation.get("data");
        read_account_usage(data)?;
        anyhow::Ok(UsageObservation {
            fetched_at,
            data: data.cloned().unwrap_or_default(),
        })
    });
    Ok(UsageProbe {
        attempted_at,
        observation: observation.transpose()?,
        error: optional_string(probe, PATH, "error")?,
    })
}

fn account(value: &Value) -> Result<Account> {
    const PATH: &str = "OllamaUpstreamState.account";
    let account = closed(value, PATH, &["fetchedAt", "plan", "name", "email"])?;
    Ok(Account {
        fetched_at: time(account, PATH, "fetchedAt")?,
        plan: optional_string(account, PATH, "plan")?,
        name: optional_string(account, PATH, "name")?,
        email: optional_string(account, PATH, "email")?,
    })
}

impl OllamaUpstreamState {
    /// `readOllamaUpstreamState`.
    pub fn read(raw: &Value) -> Result<Self> {
        if raw.is_null() {
            return Ok(Self::default());
        }
        let state = closed(raw, "OllamaUpstreamState", &["usageProbe", "account"])?;
        Ok(Self {
            usage_probe: stated(state, "usageProbe").map(usage_probe).transpose()?,
            account: stated(state, "account").map(account).transpose()?,
        })
    }
}
