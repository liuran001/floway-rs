//! Port of Floway's `upstreams/claude-code/control-plane`.

mod routes;

use std::sync::Arc;

use anyhow::{Result, bail};
use floway_schema::{Shape, unknown};
use floway_upstream_claude_code::{
    ClaudeCodeUpstream, KIND, assert_claude_code_upstream_record, read_claude_code_upstream_state,
};
use floway_upstream_control_plane::actions::Action;
use floway_upstream_control_plane::{Secrets, Serialized, UpstreamControlPlane, has_secret};
use floway_upstream_shared::record::UpstreamRecord;
use serde_json::{Map, Value, json};

pub struct ClaudeCodeControlPlane {
    /// Shared with the data plane so concurrent refreshes join one flight.
    pub upstream: Arc<ClaudeCodeUpstream>,
}

impl UpstreamControlPlane for ClaudeCodeControlPlane {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn create_fields(&self) -> Shape {
        vec![("config", unknown()), ("state", unknown().optional())]
    }

    fn normalize_config(&self, record: &UpstreamRecord) -> Result<Value> {
        assert_claude_code_upstream_record(record)?;
        Ok(record.config.clone())
    }

    fn merge_config_patch(&self, _existing: &UpstreamRecord, _patch: &Map<String, Value>) -> Result<Value> {
        bail!("Use POST /api/upstreams/claude-code/oauth/exchange to update claude-code credentials")
    }

    fn validate_create_state(&self, state: Option<Value>) -> Result<Value> {
        let state = state.unwrap_or(Value::Null);
        read_claude_code_upstream_state(&state)?;
        Ok(state)
    }

    fn normalize_import_state(&self, state: Option<&Value>) -> Result<Value> {
        let Some(state) = state.filter(|state| !state.is_null()) else {
            bail!("claude-code upstream is missing state — re-export with current code");
        };
        read_claude_code_upstream_state(state)?;
        Ok(state.clone())
    }

    fn serialize(&self, record: &UpstreamRecord, secrets: Secrets) -> Result<Serialized> {
        assert_claude_code_upstream_record(record)?;
        let parsed_state = read_claude_code_upstream_state(&record.state)?;
        let config = record.config.clone();
        if secrets == Secrets::Shown {
            return Ok(Serialized {
                config,
                state: record.state.clone(),
            });
        }
        let accounts: Vec<Value> = parsed_state
            .accounts
            .iter()
            .map(|account| {
                let mut entry = json!({
                    "accountUuid": account.account_uuid,
                    "tokenKind": account.token_kind,
                    "state": account.state,
                });
                if let Some(message) = &account.state_message {
                    entry["stateMessage"] = Value::String(message.clone());
                }
                entry["stateUpdatedAt"] = Value::String(account.state_updated_at.clone());
                entry["refreshTokenSet"] = account.refresh_token.as_deref().is_some_and(has_secret).into();
                entry["accessToken"] = match &account.access_token {
                    None => Value::Null,
                    Some(token) => json!({
                        "expiresAt": token.expires_at,
                        "refreshedAt": token.refreshed_at,
                    }),
                };
                entry["quotaSnapshot"] = serde_json::to_value(&account.quota_snapshot).unwrap_or(Value::Null);
                entry["usageProbeSnapshot"] =
                    serde_json::to_value(&account.usage_probe_snapshot).unwrap_or(Value::Null);
                if let Some(fp) = &account.device_fingerprint {
                    entry["deviceFingerprint"] = serde_json::to_value(fp).unwrap_or(Value::Null);
                }
                entry
            })
            .collect();
        Ok(Serialized {
            config,
            state: json!({ "accounts": accounts }),
        })
    }

    fn blueprint(&self) -> Serialized {
        Serialized {
            config: json!({ "accounts": [] }),
            state: json!({ "accounts": [] }),
        }
    }

    fn actions(&self) -> Vec<Action> {
        routes::actions(&self.upstream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record() -> UpstreamRecord {
        UpstreamRecord {
            id: "up-cc".to_owned(),
            name: "Claude".to_owned(),
            kind: KIND.to_owned(),
            enabled: true,
            usage_refresh_interval_minutes: 60,
            sort_order: 0,
            created_at: "2026-12-23T00:00:00.000Z".to_owned(),
            updated_at: "2026-12-23T00:00:00.000Z".to_owned(),
            config: json!({
                "accounts": [{
                    "email": "u@example.com",
                    "accountUuid": "acc-1",
                    "organizationUuid": "org-1",
                    "subscriptionType": "max",
                    "rateLimitTier": "default_claude_max_5x"
                }]
            }),
            state: json!({
                "accounts": [{
                    "accountUuid": "acc-1",
                    "tokenKind": "oauth",
                    "refreshToken": "rt-secret",
                    "state": "active",
                    "stateUpdatedAt": "2026-12-23T00:00:00.000Z",
                    "accessToken": {
                        "token": "at-secret",
                        "expiresAt": 1800000000000.0,
                        "refreshedAt": "2026-12-23T00:00:00.000Z"
                    },
                    "quotaSnapshot": null,
                    "usageProbeSnapshot": null
                }]
            }),
            option_overrides: Default::default(),
            disabled_public_model_ids: Vec::new(),
            proxy_fallback_list: Vec::new(),
            model_prefix: None,
            hue: 64,
        }
    }

    #[test]
    fn serializes_redacted_and_full_and_exposes_all_actions() {
        let cp = ClaudeCodeControlPlane {
            upstream: Arc::new(ClaudeCodeUpstream::default()),
        };
        let record = sample_record();

        let redacted = cp.serialize(&record, Secrets::Hidden).unwrap();
        let acc = &redacted.state["accounts"][0];
        assert_eq!(acc["refreshTokenSet"], Value::Bool(true));
        assert!(acc.get("refreshToken").is_none());
        assert!(acc["accessToken"].get("token").is_none());
        assert_eq!(acc["accessToken"]["refreshedAt"], "2026-12-23T00:00:00.000Z");

        let full = cp.serialize(&record, Secrets::Shown).unwrap();
        assert_eq!(full.state["accounts"][0]["refreshToken"], "rt-secret");
        assert_eq!(full.state["accounts"][0]["accessToken"]["token"], "at-secret");

        assert!(cp.merge_config_patch(&record, &Map::new()).is_err());

        let paths: Vec<&str> = cp.actions().into_iter().map(|a| a.path).collect();
        assert_eq!(
            paths,
            vec![
                "/oauth/authorize-url",
                "/oauth/exchange",
                "/oauth/session-key",
                "/oauth/refresh",
                "/setup-token/authorize-url",
                "/setup-token/exchange",
                "/probe",
            ]
        );
    }
}
