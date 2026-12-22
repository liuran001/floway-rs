//! What Floway keeps of a Vertex AI upstream, so that access tokens survive a
//! restart. Port of `upstreams/vertex/runtime/src/state.ts`.

use anyhow::{Context as _, Result};
use floway_json::{js_number, read_finite};
use floway_upstream_runtime::state::closed_object;
use serde_json::{Value, json};

/// `VertexAccessTokenEntry`.
#[derive(Clone, PartialEq)]
pub struct AccessToken {
    pub token: String,
    pub expires_at: f64,
}

/// `VertexUpstreamState`.
#[derive(Clone, Default, PartialEq)]
pub struct VertexUpstreamState {
    pub access_token: Option<AccessToken>,
}

impl VertexUpstreamState {
    /// `readVertexUpstreamState`.
    pub fn read(raw: &Value) -> Result<Self> {
        const TOKEN: &str = "VertexUpstreamState.accessToken";
        if raw.is_null() {
            return Ok(Self::default());
        }
        let state = closed_object(raw, "VertexUpstreamState", &["accessToken"])?;
        let entry = match state.get("accessToken") {
            Some(Value::Null) => return Ok(Self::default()),
            entry => closed_object(entry.unwrap_or(&Value::Null), TOKEN, &["token", "expiresAt"])?,
        };
        let token = entry.get("token").and_then(Value::as_str);
        let token = token.filter(|token| !token.is_empty());
        let token = token.with_context(|| format!("{TOKEN}.token must be a non-empty string"))?;
        let expires_at = entry.get("expiresAt").and_then(read_finite);
        Ok(Self {
            access_token: Some(AccessToken {
                token: token.to_owned(),
                expires_at: expires_at.with_context(|| format!("{TOKEN}.expiresAt must be a finite number"))?,
            }),
        })
    }

    pub fn to_value(&self) -> Value {
        let entry = self.access_token.as_ref();
        json!({
            "accessToken": entry.map(|entry| json!({
                "token": entry.token,
                "expiresAt": js_number(entry.expires_at),
            })),
        })
    }
}
