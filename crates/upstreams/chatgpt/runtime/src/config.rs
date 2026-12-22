//! Port of `upstreams/chatgpt/runtime/src/config.ts`.

use std::sync::Arc;

use floway_upstream_shared::record::{UpstreamRecord, UpstreamSnapshot};
use serde_json::{Map, Value, json};

use crate::KIND;
use crate::validation::{Checked, closed_object, is_null, refuse, sole_account, text};

const LABEL: &str = "ChatGPTUpstreamConfig";
const KEYS: [&str; 4] = ["email", "chatgptAccountId", "chatgptUserId", "planType"];

/// `ChatGPTAccountIdentity`: who the account is, as far as the source of the
/// import told. What changes afterwards is in the state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub email: Option<String>,
    pub account_id: Option<String>,
    pub user_id: Option<String>,
    pub plan_type: Option<String>,
}

impl Identity {
    /// The configuration with this account.
    pub fn to_config(&self) -> Value {
        json!({ "accounts": [json!({
            "email": self.email,
            "chatgptAccountId": self.account_id,
            "chatgptUserId": self.user_id,
            "planType": self.plan_type,
        })] })
    }
}

/// `assertStringOrNull`, of the field `key`.
pub fn text_or_null(object: &Map<String, Value>, key: &str, path: &str) -> Checked<Option<String>> {
    match text(object, key) {
        None if !is_null(object, key) => refuse(path, "must be a non-empty string or null"),
        text => Ok(text.map(str::to_owned)),
    }
}

/// `assertChatGPTUpstreamConfig`.
pub fn parse_config(config: &Value) -> Checked<Identity> {
    let account = sole_account(config, LABEL)?;
    let path = format!("{LABEL}.accounts[0]");
    let account = closed_object(Some(account), &path, &KEYS)?;
    let field = |key: &str| text_or_null(account, key, &format!("{path}.{key}"));
    Ok(Identity {
        email: field("email")?,
        account_id: field("chatgptAccountId")?,
        user_id: field("chatgptUserId")?,
        plan_type: field("planType")?,
    })
}

/// `readChatGPTUpstreamSnapshotConfig`.
pub fn identity_of(upstream: &UpstreamSnapshot) -> Checked<Arc<Identity>> {
    upstream.config(KIND, parse_config)
}

/// `assertChatGPTUpstreamRecord`.
pub fn record_identity(record: &UpstreamRecord) -> Checked<Identity> {
    if record.kind != KIND {
        return refuse("Expected upstream kind 'chatgpt',", &format!("got '{}'", record.kind));
    }
    parse_config(&record.config)
}

/// `patchChatGPTIdentityMetadata`: an operator may correct what an import could
/// not tell. The id of the account leads to its credentials, so it stays.
pub fn patch_identity(current: &Identity, patch: Option<&Value>) -> Checked<Identity> {
    const PATCH: &str = "ChatGPT config metadata patch";
    let patch = closed_object(patch, PATCH, &["accounts"])?;
    let Some(accounts) = patch.get("accounts") else {
        return Ok(current.clone());
    };
    let Some([account]) = accounts.as_array().map(Vec::as_slice) else {
        return refuse(PATCH, "accounts must hold exactly one account");
    };
    let account = closed_object(Some(account), &format!("{PATCH} account"), &KEYS)?;
    let field = |key: &str, kept: &Option<String>| match account.contains_key(key) {
        true => text_or_null(account, key, &format!("{PATCH} {key}")),
        false => Ok(kept.clone()),
    };
    let account_id = field("chatgptAccountId", &current.account_id)?;
    if account_id != current.account_id {
        return refuse("ChatGPT account ID", "can only be changed by re-importing credentials");
    }
    Ok(Identity {
        email: field("email", &current.email)?,
        account_id,
        user_id: field("chatgptUserId", &current.user_id)?,
        plan_type: field("planType", &current.plan_type)?,
    })
}
