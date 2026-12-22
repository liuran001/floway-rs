//! What Floway keeps of a seat: its token, the models it was told of, its quota
//! and its plan. Port of `upstreams/copilot/runtime/src/state.ts`.
//!
//! Each of these is written on its own, so whoever writes one starts from the
//! state as it is then and leaves the others.

use anyhow::{Result, bail};
use floway_json::{js_number, read_finite};
use floway_upstream_runtime::state::closed_object;
use serde_json::{Map, Value, json};

const KEYS: [&str; 4] = ["knownModels", "copilotToken", "quotaSnapshot", "seat"];

/// `CopilotTokenEntry`: what a GitHub token was exchanged for. Where requests
/// go belongs to it, as a seat of another plan has another host.
#[derive(Debug, Clone, PartialEq)]
pub struct CopilotToken {
    pub token: String,
    /// In seconds since 1970.
    pub expires_at: f64,
    pub base_url: String,
}

impl CopilotToken {
    pub fn to_value(&self) -> Value {
        json!({ "token": self.token, "expiresAt": js_number(self.expires_at), "baseUrl": self.base_url })
    }
}

/// `CopilotUpstreamState`, checked, with every key.
#[derive(Debug, Clone, PartialEq)]
pub struct CopilotState(Map<String, Value>);

impl CopilotState {
    /// `readCopilotUpstreamState`.
    pub fn read(state: &Value) -> Result<Self> {
        const LABEL: &str = "CopilotUpstreamState";
        let empty = Map::new();
        let state = match state {
            Value::Null => &empty,
            state => closed_object(state, LABEL, &KEYS)?,
        };
        let checks = [check_known_models, check_token, check_quota, check_seat];
        let mut checked = Map::new();
        for (key, check) in KEYS.into_iter().zip(checks) {
            let value = state.get(key).unwrap_or(&Value::Null);
            if !value.is_null() {
                check(value, &format!("{LABEL}.{key}"))?;
            }
            checked.insert(key.to_owned(), value.clone());
        }
        Ok(Self(checked))
    }

    pub fn token(&self) -> Option<CopilotToken> {
        let entry = self.0["copilotToken"].as_object()?;
        Some(CopilotToken {
            token: entry.get("token")?.as_str()?.to_owned(),
            expires_at: entry.get("expiresAt").and_then(read_finite)?,
            base_url: entry.get("baseUrl")?.as_str()?.to_owned(),
        })
    }

    /// The models that Copilot listed lately, by their ids.
    pub fn known_models(&self) -> Map<String, Value> {
        let models = self.0["knownModels"].get("models").and_then(Value::as_object);
        models.cloned().unwrap_or_default()
    }

    /// When the quota was last told, in ms since 1970.
    pub fn quota_fetched_at(&self) -> Option<f64> {
        self.0["quotaSnapshot"].get("fetchedAt").and_then(read_finite)
    }

    /// The state with `value` under `key`.
    pub fn with(mut self, key: &str, value: Value) -> Value {
        self.0.insert(key.to_owned(), value);
        self.0.into()
    }
}

fn plain_object<'v>(value: Option<&'v Value>, path: &str) -> Result<&'v Map<String, Value>> {
    match value.and_then(Value::as_object) {
        Some(object) => Ok(object),
        None => bail!("{path} must be a plain object"),
    }
}

fn check_finite(object: &Map<String, Value>, path: &str, key: &str) -> Result<()> {
    if object.get(key).and_then(read_finite).is_none() {
        bail!("{path}.{key} must be a finite number");
    }
    Ok(())
}

fn check_known_models(value: &Value, path: &str) -> Result<()> {
    let known = plain_object(Some(value), path)?;
    check_finite(known, path, "fetchedAt")?;
    plain_object(known.get("models"), &format!("{path}.models"))?;
    Ok(())
}

fn check_token(value: &Value, path: &str) -> Result<()> {
    let entry = closed_object(value, path, &["token", "expiresAt", "baseUrl"])?;
    let check_text = |key: &str| {
        let text = entry.get(key).and_then(Value::as_str);
        if text.is_none_or(str::is_empty) {
            bail!("{path}.{key} must be a non-empty string");
        }
        Ok(())
    };
    check_text("token")?;
    check_finite(entry, path, "expiresAt")?;
    check_text("baseUrl")
}

fn check_quota(value: &Value, path: &str) -> Result<()> {
    let entry = closed_object(value, path, &["fetchedAt", "data"])?;
    check_finite(entry, path, "fetchedAt")?;
    let data = plain_object(entry.get("data"), &format!("{path}.data"))?;
    let path = format!("{path}.data.quotas");
    for (id, detail) in plain_object(data.get("quotas"), &path)? {
        let detail = plain_object(Some(detail), &format!("{path}.{id}"))?;
        let entitlement = detail.get("entitlement").and_then(read_finite);
        let is_unlimited = detail.get("unlimited").and_then(Value::as_bool);
        let (Some(entitlement), Some(is_unlimited)) = (entitlement, is_unlimited) else {
            bail!("{path}.{id} must include numeric entitlement and boolean unlimited");
        };
        if resolve_unlimited(entitlement, is_unlimited)? != is_unlimited {
            bail!("Copilot quota unlimited flag is not canonical");
        }
    }
    Ok(())
}

fn check_seat(value: &Value, path: &str) -> Result<()> {
    let entry = closed_object(value, path, &["fetchedAt", "data"])?;
    check_finite(entry, path, "fetchedAt")?;
    plain_object(entry.get("data"), &format!("{path}.data"))?;
    Ok(())
}

/// `resolveCopilotQuotaUnlimited`: an entitlement of -1 has no limit either.
/// <https://github.com/github/copilot-sdk/blob/6be623b01b194a61466385e3f708639ec98ce8ac/nodejs/src/generated/rpc.ts#L6598-L6600>
pub fn resolve_unlimited(entitlement: f64, is_unlimited: bool) -> Result<bool> {
    let resolved = is_unlimited || entitlement == -1.0;
    if entitlement < 0.0 && !resolved {
        bail!("Invalid Copilot quota entitlement");
    }
    Ok(resolved)
}
