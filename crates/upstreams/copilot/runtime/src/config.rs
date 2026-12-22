//! Port of `upstreams/copilot/runtime/src/config.ts`.

use std::sync::Arc;

use floway_json::read_finite;
use floway_json::string::trim;
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::record::{UpstreamRecord, UpstreamSnapshot};
use serde_json::{Value, json};

use crate::KIND;
use crate::github::normalize_github_host;

/// `CopilotUpstreamUser`: whose GitHub account it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotUser {
    pub login: String,
    pub avatar_url: String,
    pub name: Option<String>,
    pub id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotUpstreamConfig {
    pub github_host: String,
    /// What Copilot's own short-lived tokens are exchanged for.
    pub github_token: String,
    pub user: CopilotUser,
}

impl CopilotUpstreamConfig {
    /// The configuration as it is stored.
    pub fn to_config(&self) -> Value {
        json!({ "githubHost": self.github_host, "githubToken": self.github_token, "user": self.user.to_value() })
    }
}

impl CopilotUser {
    pub fn to_value(&self) -> Value {
        json!({ "login": self.login, "avatar_url": self.avatar_url, "name": self.name, "id": self.id })
    }
}

type Checked<T> = Result<T, ValidationError>;

/// `parseCopilotUpstreamConfig`. `refusal` words what is wrong with a field, as
/// not every place that takes a configuration says it alike.
pub fn parse_copilot_config(
    config: &Value,
    refusal: impl Fn(&str, &str) -> ValidationError,
) -> Checked<CopilotUpstreamConfig> {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    let object = |value: Option<&Value>, field: &str| match value.and_then(Value::as_object) {
        Some(object) => Ok(object.clone()),
        None => Err(refusal(field, "an object")),
    };
    let text = |value: Option<&Value>, field: &str| match value.and_then(Value::as_str) {
        Some(text) => Ok(text.to_owned()),
        None => Err(refusal(field, "a string")),
    };
    let config = object(Some(config), "config")?;
    let github_host = normalize_github_host(&text(config.get("githubHost"), "githubHost")?);
    let hosts = "github.com or a tenant hostname ending in .ghe.com";
    let github_host = github_host.ok_or_else(|| refusal("githubHost", hosts))?;
    let github_token = trim(&text(config.get("githubToken"), "githubToken")?).to_owned();
    if github_token.is_empty() {
        return Err(refusal("githubToken", "a non-empty string"));
    }
    let user = object(config.get("user"), "user")?;
    Ok(CopilotUpstreamConfig {
        github_host,
        github_token,
        user: CopilotUser {
            login: text(user.get("login"), "user.login")?,
            avatar_url: text(user.get("avatar_url"), "user.avatar_url")?,
            name: match user.get("name") {
                Some(Value::Null) => None,
                Some(Value::String(name)) => Some(name.clone()),
                _ => return Err(refusal("user.name", "a string or null")),
            },
            id: match user.get("id").and_then(read_finite) {
                Some(id) if id.fract() == 0.0 && id.abs() <= MAX_SAFE_INTEGER => id as i64,
                _ => return Err(refusal("user.id", "an integer")),
            },
        },
    })
}

fn parse_stored(config: &Value) -> Checked<CopilotUpstreamConfig> {
    parse_copilot_config(config, |field, expected| {
        ValidationError(format!("Malformed copilot upstream config: {field} must be {expected}"))
    })
}

/// `parseCopilotConfigFromSnapshot`.
pub fn config_of(upstream: &UpstreamSnapshot) -> Checked<Arc<CopilotUpstreamConfig>> {
    upstream.config(KIND, parse_stored)
}

/// `assertCopilotUpstreamRecord`.
pub fn copilot_config(record: &UpstreamRecord) -> Checked<CopilotUpstreamConfig> {
    if record.kind != KIND {
        let kind = &record.kind;
        return Err(ValidationError(format!("Expected copilot upstream record, got {kind}")));
    }
    parse_stored(&record.config)
}
