//! Port of Floway's `upstreams/chatgpt/control-plane`.

mod routes;

use std::sync::Arc;

use anyhow::{Result, bail};
use floway_schema::{Shape, unknown};
use floway_upstream_chatgpt::{Account, ChatGPTUpstream, KIND, patch_identity, quota, record_identity};
use floway_upstream_control_plane::actions::Action;
use floway_upstream_control_plane::{Secrets, Serialized, UpstreamControlPlane, has_secret};
use floway_upstream_shared::record::UpstreamRecord;
use serde_json::{Map, Value, json};

pub struct ChatGPTControlPlane {
    /// Whose tokens requests use as well, so that no two refresh one at once.
    pub upstream: Arc<ChatGPTUpstream>,
}

impl UpstreamControlPlane for ChatGPTControlPlane {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn create_fields(&self) -> Shape {
        vec![("config", unknown()), ("state", unknown().optional())]
    }

    fn normalize_config(&self, record: &UpstreamRecord) -> Result<Value> {
        record_identity(record)?;
        Ok(record.config.clone())
    }

    fn merge_config_patch(&self, existing: &UpstreamRecord, patch: &Map<String, Value>) -> Result<Value> {
        let current = record_identity(existing)?;
        Ok(patch_identity(&current, Some(&Value::Object(patch.clone())))?.to_config())
    }

    fn validate_create_state(&self, state: Option<Value>) -> Result<Value> {
        let state = state.unwrap_or_default();
        Account::read(&state)?;
        Ok(state)
    }

    fn normalize_import_state(&self, state: Option<&Value>) -> Result<Value> {
        let Some(state) = state.filter(|state| !state.is_null()) else {
            bail!("chatgpt upstream is missing state — re-export with current code");
        };
        Account::read(state)?;
        Ok(state.clone())
    }

    fn serialize(&self, record: &UpstreamRecord, secrets: Secrets) -> Result<Serialized> {
        record_identity(record)?;
        let account = Account::read(&record.state)?;
        let config = record.config.clone();
        if secrets == Secrets::Shown {
            let state = record.state.clone();
            return Ok(Serialized { config, state });
        }
        let kept = &record.state["accounts"][0];
        let mut shown = json!({ "chatgptAccountId": account.id(), "state": account.health() });
        if let Some(message) = kept.get("state_message") {
            shown["state_message"] = message.clone();
        }
        shown["state_updated_at"] = kept["state_updated_at"].clone();
        shown["refresh_token_set"] = account.refresh_token().is_some_and(has_secret).into();
        // When a token ends is no secret, and tells why an account does not
        // work.
        let token = kept.get("accessToken").filter(|token| !token.is_null());
        shown["accessToken"] = token
            .map(|token| json!({ "expiresAt": token.get("expiresAt"), "refreshedAt": token.get("refreshedAt") }))
            .unwrap_or_default();
        Ok(Serialized {
            config,
            state: json!({ "accounts": [shown] }),
        })
    }

    fn blueprint(&self) -> Serialized {
        Serialized {
            config: json!({ "accounts": [] }),
            state: json!({ "accounts": [] }),
        }
    }

    fn project_quota(&self, record: &UpstreamRecord) -> Result<Map<String, Value>> {
        let identity = record_identity(record)?;
        let quota = quota(&record.state, identity.account_id.as_deref())?;
        let quota = quota.map(Value::Object).unwrap_or_default();
        Ok(Map::from_iter([("chatgpt_quota".to_owned(), quota)]))
    }

    fn actions(&self) -> Vec<Action> {
        routes::actions(&self.upstream)
    }
}
