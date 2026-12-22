//! What Floway keeps of a ChatGPT account: its tokens, whether they still work,
//! and the quota it was last told of. Port of `state.ts` in
//! `upstreams/chatgpt/{shared,runtime}/src`.

use anyhow::{Result, bail};
use floway_json::date::iso_string;
use floway_upstream_runtime::services::UpstreamRuntimeRepo;
use serde_json::{Map, Value, json};

use crate::config::text_or_null;
use crate::validation::{Checked, closed_object, finite, is_null, plain_object, refuse, shown, sole_account, text};

const LABEL: &str = "ChatGPTUpstreamState";

/// `ChatGPTPlanObservation`: a plan, and when it was told.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub kind: String,
    pub observed_at: Option<String>,
}

/// `ChatGPTAccessTokenEntry`.
#[derive(Debug, Clone, PartialEq)]
pub struct AccessToken {
    pub token: String,
    /// In ms since 1970. `None` if nobody told: it ends when ChatGPT refuses
    /// it.
    pub expires_at: Option<f64>,
    pub refreshed_at: String,
    /// What the account's plan last was. The import knows it if this does not.
    pub plan: Option<Plan>,
}

impl AccessToken {
    pub fn to_value(&self) -> Value {
        let mut entry = Map::new();
        entry.insert("token".to_owned(), self.token.as_str().into());
        let expires_at = self.expires_at.map(floway_json::js_number);
        entry.insert("expiresAt".to_owned(), expires_at.unwrap_or(Value::Null));
        entry.insert("refreshedAt".to_owned(), self.refreshed_at.as_str().into());
        if let Some(plan) = &self.plan {
            entry.insert("planType".to_owned(), plan.kind.as_str().into());
            if let Some(at) = &plan.observed_at {
                entry.insert("planObservedAt".to_owned(), at.as_str().into());
            }
        }
        entry.into()
    }

    /// `chatgptPlanObservation`.
    pub fn plan_observation(&self) -> Option<Plan> {
        let plan = self.plan.as_ref()?;
        Some(Plan {
            kind: plan.kind.clone(),
            observed_at: plan.observed_at.clone().or_else(|| Some(self.refreshed_at.clone())),
        })
    }
}

/// `ChatGPTAccountCredential`, checked. Its fields stay as they are stored, so
/// writing it back changes only what is meant to.
#[derive(Debug, Clone, PartialEq)]
pub struct Account(Map<String, Value>);

impl Account {
    /// `readChatGPTUpstreamState`, whose pool has one account.
    pub fn read(state: &Value) -> Checked<Self> {
        let account = sole_account(state, LABEL)?;
        assert_account(account, &format!("{LABEL}.accounts[0]"))?;
        let mut account = account.as_object().cloned().unwrap_or_default();
        // Rows from before there were these fields do not have them.
        for key in ["accessToken", "quotaSnapshot"] {
            account.entry(key).or_insert(Value::Null);
        }
        Ok(Self(account))
    }

    /// `findChatGPTAccountIndex`: the account, if it is the one of `id`.
    pub fn read_of(state: &Value, id: Option<&str>) -> Checked<Option<Self>> {
        Ok(Some(Self::read(state)?).filter(|account| account.id() == id))
    }

    /// The state with this account.
    pub fn into_state(self) -> Value {
        json!({ "accounts": [self.0] })
    }

    pub fn id(&self) -> Option<&str> {
        text(&self.0, "chatgptAccountId")
    }

    /// `None` if the access token is all there is, and nothing replaces it.
    pub fn refresh_token(&self) -> Option<&str> {
        text(&self.0, "refresh_token")
    }

    pub fn is_active(&self) -> bool {
        self.health() == "active"
    }

    /// `active`, `session_terminated` or `refresh_failed`.
    pub fn health(&self) -> &str {
        text(&self.0, "state").unwrap_or_default()
    }

    /// The installation of Codex that the account seems to be used from.
    pub fn device_id(&self) -> &str {
        text(&self.0, "openaiDeviceId").unwrap_or_default()
    }

    pub fn access_token(&self) -> Option<AccessToken> {
        let entry = self.0.get("accessToken")?.as_object()?;
        Some(AccessToken {
            token: text(entry, "token")?.to_owned(),
            expires_at: finite(entry, "expiresAt"),
            refreshed_at: text(entry, "refreshedAt")?.to_owned(),
            plan: text(entry, "planType").map(|plan| Plan {
                kind: plan.to_owned(),
                observed_at: text(entry, "planObservedAt").map(str::to_owned),
            }),
        })
    }

    /// By the limit they are of.
    pub fn quota_snapshots(&self) -> Option<&Map<String, Value>> {
        self.0.get("quotaSnapshot")?.as_object()
    }

    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.0.insert(key.to_owned(), value.into());
    }
}

/// What becomes of a write to an account that is not there any more, because
/// another was imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnMissing {
    /// It is left out: that of the control plane and of scheduled tasks.
    Ignore,
    Fail,
}

/// `updateChatGPTAccountState`.
async fn update(
    repo: &dyn UpstreamRuntimeRepo,
    upstream_id: &str,
    account_id: Option<&str>,
    on_missing: OnMissing,
    patch: impl Fn(&mut Account) + Send + 'static,
) -> Result<()> {
    // Stamped once, so that a repeated write is the same.
    let at = iso_string(repo.now_ms());
    let (upstream, account_id) = (upstream_id.to_owned(), account_id.map(str::to_owned));
    let write = move |current: Value, _| {
        let Some(mut account) = Account::read_of(&current, account_id.as_deref())? else {
            if on_missing == OnMissing::Fail {
                bail!(missing_credential(&upstream, account_id.as_deref()));
            }
            return Ok(current);
        };
        patch(&mut account);
        account.set("state_updated_at", at.as_str());
        Ok(account.into_state())
    };
    repo.save_state(upstream_id, Box::new(write)).await
}

pub fn missing_credential(upstream_id: &str, account_id: Option<&str>) -> String {
    let account_id = account_id.unwrap_or("null");
    format!("ChatGPT upstream {upstream_id} state has no credential for account {account_id}")
}

/// `persistChatGPTRefreshTokenRotation`: OpenAI makes a new one with every
/// refresh.
pub async fn persist_refresh_token(
    repo: &dyn UpstreamRuntimeRepo,
    upstream_id: &str,
    account_id: Option<&str>,
    refresh_token: String,
    on_missing: OnMissing,
) -> Result<()> {
    let keep = move |account: &mut Account| account.set("refresh_token", refresh_token.as_str());
    update(repo, upstream_id, account_id, on_missing, keep).await
}

/// How the credentials of an account came to an end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    SessionTerminated,
    RefreshFailed,
}

/// `persistChatGPTTerminalState`: only a new import makes the account work
/// again. Its access token goes too.
pub async fn end_account(
    repo: &dyn UpstreamRuntimeRepo,
    upstream_id: &str,
    account_id: Option<&str>,
    ended: Ended,
    message: &str,
    on_missing: OnMissing,
) -> Result<()> {
    let state = match ended {
        Ended::SessionTerminated => "session_terminated",
        Ended::RefreshFailed => "refresh_failed",
    };
    let message = message.to_owned();
    let end = move |account: &mut Account| {
        account.set("state", state);
        account.set("state_message", message.as_str());
        account.set("accessToken", Value::Null);
    };
    update(repo, upstream_id, account_id, on_missing, end).await
}

/// `isUnsafeObjectKey`: names that objects of JavaScript give a meaning, under
/// which nothing may be kept.
pub fn is_unsafe_key(key: &str) -> bool {
    matches!(key, "__proto__" | "constructor" | "prototype")
}

fn assert_access_token(value: Option<&Value>, path: &str) -> Checked<()> {
    let keys = ["token", "expiresAt", "refreshedAt", "planType", "planObservedAt"];
    let entry = closed_object(value, path, &keys)?;
    let field = |key: &str| format!("{path}.{key}");
    if text(entry, "token").is_none() {
        return refuse(&field("token"), "must be a non-empty string");
    }
    if !is_null(entry, "expiresAt") && finite(entry, "expiresAt").is_none() {
        return refuse(&field("expiresAt"), "must be a finite number or null");
    }
    if text(entry, "refreshedAt").is_none() {
        return refuse(&field("refreshedAt"), "must be a non-empty string");
    }
    for key in ["planType", "planObservedAt"] {
        if entry.contains_key(key) && text(entry, key).is_none() {
            return refuse(&field(key), "must be a non-empty string when present");
        }
    }
    if entry.contains_key("planObservedAt") && !entry.contains_key("planType") {
        return refuse(&field("planObservedAt"), "requires planType");
    }
    Ok(())
}

fn assert_quota(value: Option<&Value>, path: &str) -> Checked<()> {
    for (key, entry) in plain_object(value, path)? {
        if key.is_empty() || is_unsafe_key(key) {
            return refuse(path, &format!("has invalid active limit key '{key}'"));
        }
        let path = format!("{path}.{key}");
        let entry = closed_object(Some(entry), &path, &["fetchedAt", "data"])?;
        if finite(entry, "fetchedAt").is_none() {
            return refuse(&format!("{path}.fetchedAt"), "must be a finite number");
        }
        plain_object(entry.get("data"), &format!("{path}.data"))?;
    }
    Ok(())
}

/// `assertChatGPTAccountCredential`.
fn assert_account(value: &Value, path: &str) -> Checked<()> {
    let keys = [
        "chatgptAccountId",
        "refresh_token",
        "state",
        "state_message",
        "state_updated_at",
        "openaiDeviceId",
        "accessToken",
        "quotaSnapshot",
    ];
    let account = closed_object(Some(value), path, &keys)?;
    let field = |key: &str| format!("{path}.{key}");
    for key in ["chatgptAccountId", "refresh_token"] {
        text_or_null(account, key, &field(key))?;
    }
    if !matches!(
        text(account, "state"),
        Some("active" | "session_terminated" | "refresh_failed")
    ) {
        let got = shown(account.get("state"));
        return refuse(
            &field("state"),
            &format!("must be one of 'active' | 'session_terminated' | 'refresh_failed', got {got}"),
        );
    }
    if account.get("state_message").is_some_and(|message| !message.is_string()) {
        return refuse(&field("state_message"), "must be a string when present");
    }
    if text(account, "state_updated_at").is_none() {
        return refuse(&field("state_updated_at"), "must be a non-empty ISO string");
    }
    if text(account, "openaiDeviceId").is_none() {
        return refuse(&field("openaiDeviceId"), "must be a non-empty string");
    }
    if let Some(token) = account.get("accessToken").filter(|token| !token.is_null()) {
        assert_access_token(Some(token), &field("accessToken"))?;
    }
    if let Some(quota) = account.get("quotaSnapshot").filter(|quota| !quota.is_null()) {
        assert_quota(Some(quota), &field("quotaSnapshot"))?;
    }
    Ok(())
}
