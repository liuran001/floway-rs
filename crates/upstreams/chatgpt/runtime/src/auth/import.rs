//! Accounts as they are added. Port of
//! `upstreams/chatgpt/runtime/src/auth/import.ts`.

use anyhow::{Context as _, Result, anyhow, bail};
use floway_http::Fetcher;
use floway_json::date::{self, iso_string};
use floway_json::{js_number, parse_as_js, read_finite, to_number};
use serde_json::{Map, Value, json};

use super::credential::{Credential, Known, normalize, optional, required};
use super::oauth::exchange_authorization_code;
use crate::ids;
use crate::state::{AccessToken, Plan};
use crate::validation::{Checked, refuse, text};

/// `ChatGPTImportResult`: the configuration and the state of an upstream.
pub struct Import {
    pub config: Value,
    pub state: Value,
}

/// `buildChatGPTImportResult`. Codex makes an installation id once per device
/// and keeps it, so each account gets one that stays.
fn import(credential: Credential, now: i64) -> Import {
    let now = iso_string(now);
    let identity = credential.identity;
    let plan = identity.plan_type.clone().map(|kind| Plan {
        kind,
        observed_at: Some(now.clone()),
    });
    let access_token = AccessToken {
        token: credential.access_token,
        expires_at: credential.expires_at,
        refreshed_at: now.clone(),
        plan,
    };
    Import {
        config: identity.to_config(),
        state: json!({ "accounts": [json!({
            "chatgptAccountId": identity.account_id,
            "refresh_token": credential.refresh_token,
            "state": "active",
            "state_updated_at": now,
            "openaiDeviceId": ids::v4(),
            "accessToken": access_token.to_value(),
            "quotaSnapshot": null,
        })] }),
    }
}

/// `importChatGPTFromManual`: of the fields an operator filled in, those of
/// `ChatGPTManualImportInput`.
pub fn import_from_manual(input: &Map<String, Value>, now: i64) -> Result<Import> {
    let field = |key: &str, name: &str| optional(input.get(key), name);
    let expires_at = parse_expiry(input.get("expires_at"), "manual expires_at")?;
    let credential = normalize(Known {
        access_token: required(input, "access_token", "access token")?,
        refresh_token: field("refresh_token", "refresh token")?,
        id_token: field("id_token", "id token")?,
        account_id: field("account_id", "ChatGPT account ID")?,
        email: field("email", "email")?,
        user_id: None,
        plan_type: field("plan_type", "plan type")?,
        expires_at,
    })?;
    Ok(import(credential, now))
}

/// `importChatGPTFromCallback`: what the address that signing in ended at is
/// good for.
pub async fn import_from_callback(
    code: &str,
    code_verifier: &str,
    fetcher: &dyn Fetcher,
    now: impl Fn() -> i64,
) -> Result<Import> {
    let tokens = exchange_authorization_code(code, code_verifier, fetcher).await?;
    let now = now();
    let credential = normalize(Known {
        expires_at: Some(tokens.expires_at(now)),
        access_token: tokens.access_token,
        refresh_token: Some(tokens.refresh_token),
        id_token: tokens.id_token,
        ..Known::default()
    })?;
    Ok(import(credential, now))
}

/// `previewChatGPTJson`: the accounts of a document, to choose by, as
/// `ChatGPTJsonPreviewCandidate`. Nothing of their credentials is told.
/// Accounts with other providers are left out.
pub fn preview_json(document: &str) -> Result<Vec<Value>> {
    let sources = parse_sources(document)?.into_iter().enumerate();
    let candidate = |(index, source): (usize, Source)| {
        let known = source.credential.as_ref().ok();
        let identity = known.map(|known| known.identity.clone()).unwrap_or_default();
        let issues: Vec<_> = source
            .credential
            .as_ref()
            .err()
            .map(ToString::to_string)
            .into_iter()
            .collect();
        json!({
            "sourceIndex": index,
            "name": source.name,
            "email": identity.email,
            "chatgptAccountId": identity.account_id,
            "chatgptUserId": identity.user_id,
            "planType": identity.plan_type,
            "renewable": known.is_some_and(|known| known.refresh_token.is_some()),
            "expiresAt": known.and_then(|known| known.expires_at).map(js_number),
            "issues": issues,
        })
    };
    Ok(sources
        .filter(|(_, source)| source.is_supported)
        .map(candidate)
        .collect())
}

/// `importChatGPTFromJson`: the account of a document at `index`.
pub fn import_from_json(document: &str, index: usize, now: i64) -> Result<Import> {
    let source = parse_sources(document)?.into_iter().nth(index);
    let source = source.with_context(|| format!("ChatGPT JSON source index {index} does not exist"))?;
    if !source.is_supported {
        bail!("ChatGPT JSON source index {index} is not an OpenAI OAuth account");
    }
    Ok(import(source.credential?, now))
}

/// `ChatGPTJsonSource`: an account that a document has.
struct Source {
    name: Option<String>,
    is_supported: bool,
    credential: Result<Credential>,
}

/// `parseChatGPTJsonSources`: by which of the keys the document has. One with
/// two of them was put together by something unknown, so neither is taken.
/// <https://github.com/starmiaoa/chatgpt-register-k12/blob/main/chatgpt_register_k12/export/sub2api.py>
/// <https://github.com/cnlimiter/codex-manager/blob/master/src/core/upload/sub2api_upload.py>
/// <https://github.com/wm1634208243/CPA-SUB2_CONV/blob/main/examples/sub2.sample.json>
fn parse_sources(document: &str) -> Result<Vec<Source>> {
    const LABEL: &str = "ChatGPT credential JSON";
    let parsed = parse_as_js(document).map_err(|error| anyhow!(error).context(format!("{LABEL} is not valid JSON")))?;
    let root = object(Some(&parsed), &format!("{LABEL} root"))?;
    let nested = root.get("data").and_then(|data| data.as_object()?.get("accounts"));
    let kinds = [
        root.contains_key("tokens"),
        root.contains_key("credentials"),
        root.contains_key("accounts"),
        nested.is_some(),
    ];
    match kinds {
        [false, false, false, false] => bail!("{LABEL} does not match a supported structure"),
        [true, false, false, false] => Ok(vec![Source {
            name: None,
            is_supported: true,
            credential: auth_json(root),
        }]),
        [false, true, false, false] => Ok(vec![source(root, "ChatGPT JSON root")]),
        [false, false, true, false] => sources(root.get("accounts"), "ChatGPT JSON accounts"),
        [false, false, false, true] => sources(nested, "ChatGPT JSON data.accounts"),
        _ => bail!("{LABEL} is ambiguous: multiple supported structures are present"),
    }
}

/// `requireObject`.
fn object<'v>(value: Option<&'v Value>, path: &str) -> Checked<&'v Map<String, Value>> {
    let object = value.and_then(Value::as_object);
    object.map_or_else(|| refuse(path, "must be a JSON object"), Ok)
}

/// The first of the fields that is there and not null.
fn either<'v>(first: Option<&'v Value>, second: Option<&'v Value>) -> Option<&'v Value> {
    first.filter(|value| !value.is_null()).or(second)
}

/// `normalizeAuthJsonRoot`: what Codex keeps in `~/.codex/auth.json`.
fn auth_json(root: &Map<String, Value>) -> Result<Credential> {
    let tokens = object(root.get("tokens"), "Codex auth JSON tokens")?;
    let path = |key: &str| format!("Codex auth JSON tokens.{key}");
    let account_id = either(tokens.get("account_id"), root.get("account_id"));
    normalize(Known {
        access_token: required(tokens, "access_token", &path("access_token"))?,
        refresh_token: optional(tokens.get("refresh_token"), &path("refresh_token"))?,
        id_token: optional(tokens.get("id_token"), &path("id_token"))?,
        account_id: optional(account_id, "Codex auth JSON account_id")?,
        expires_at: parse_expiry(tokens.get("expires_at"), &path("expires_at"))?,
        ..Known::default()
    })
}

/// `parseAccountSources`.
fn sources(accounts: Option<&Value>, path: &str) -> Result<Vec<Source>> {
    let Some(accounts) = accounts.and_then(Value::as_array) else {
        bail!("{path} must be an array");
    };
    let accounts = accounts.iter().enumerate().map(|(index, account)| {
        let path = format!("{path}[{index}]");
        Ok(source(object(Some(account), &path)?, &path))
    });
    accounts.collect()
}

/// `makeAccountSource`. Exports of several providers tag their accounts, those
/// of one do not.
fn source(account: &Map<String, Value>, path: &str) -> Source {
    let is = |key: &str, expected: &str| {
        let tag = account.get(key);
        tag.is_none_or(|tag| tag.as_str().is_some_and(|tag| tag.to_lowercase() == expected))
    };
    Source {
        name: text(account, "name").map(str::to_owned),
        is_supported: is("platform", "openai") && is("type", "oauth"),
        credential: account_record(account, path),
    }
}

/// `normalizeAccountRecord`.
fn account_record(account: &Map<String, Value>, path: &str) -> Result<Credential> {
    let path = format!("{path}.credentials");
    let credentials = object(account.get("credentials"), &path)?;
    let field = |key: &str| optional(credentials.get(key), &format!("{path}.{key}"));
    let account_id = either(credentials.get("chatgpt_account_id"), credentials.get("account_id"));
    normalize(Known {
        access_token: required(credentials, "access_token", &format!("{path}.access_token"))?,
        refresh_token: field("refresh_token")?,
        id_token: field("id_token")?,
        account_id: optional(account_id, &format!("{path}.chatgpt_account_id"))?,
        email: field("email")?,
        user_id: field("chatgpt_user_id")?,
        plan_type: field("plan_type")?,
        expires_at: parse_expiry(credentials.get("expires_at"), &format!("{path}.expires_at"))?,
    })
}

/// `parseSourceExpiry`: exports write seconds as a number or as text, or a
/// date. 0 stands for a time that is not known.
pub fn parse_expiry(value: Option<&Value>, path: &str) -> Checked<Option<f64>> {
    const EXPECTED: &str = "must be a unix-seconds number or ISO 8601 string";
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(number @ Value::Number(_)) => match read_finite(number) {
            Some(seconds) if seconds >= 0.0 => Ok((seconds > 0.0).then_some(seconds * 1000.0)),
            _ => refuse(path, EXPECTED),
        },
        Some(Value::String(text)) if text.is_empty() || text == "0" => Ok(None),
        Some(Value::String(text)) if text.bytes().all(|byte| byte.is_ascii_digit()) => {
            let seconds = to_number(text);
            if !seconds.is_finite() {
                return refuse(path, "must be a finite unix-seconds value");
            }
            // As text, any other zero is one too.
            Ok(Some(seconds * 1000.0).filter(|at| *at > 0.0))
        }
        Some(Value::String(text)) => match date::parse(text) {
            Some(at) => Ok(Some(at as f64)),
            None => refuse(path, EXPECTED),
        },
        Some(_) => refuse(path, EXPECTED),
    }
}
