//! Port of `upstreams/chatgpt/runtime/src/auth/credential.ts`.

use anyhow::{Result, bail};
use serde_json::{Map, Value};

use super::jwt::{Claims, parse_claims};
use crate::config::Identity;
use crate::validation::{Checked, refuse, text};

/// `ChatGPTCredentialInput`: what a source knows of an account.
#[derive(Clone, Default)]
pub struct Known {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub id_token: Option<String>,
    /// In ms since 1970.
    pub expires_at: Option<f64>,
    pub account_id: Option<String>,
    pub email: Option<String>,
    pub user_id: Option<String>,
    pub plan_type: Option<String>,
}

/// `NormalizedChatGPTCredential`.
pub struct Credential {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<f64>,
    pub identity: Identity,
}

/// `requireString`.
pub fn required(object: &Map<String, Value>, key: &str, path: &str) -> Checked<String> {
    text(object, key).map_or_else(
        || refuse(path, "must be a non-empty string"),
        |text| Ok(text.to_owned()),
    )
}

/// `optionalString`. Exports state what they do not know as `""`.
pub fn optional(value: Option<&Value>, path: &str) -> Checked<Option<String>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone()).filter(|text| !text.is_empty())),
        Some(_) => refuse(path, "must be a string when present"),
    }
}

/// `normalizeChatGPTCredential`. What the source states comes before the claims
/// of the `id_token`, and those before the claims of the access token, which
/// only knows better when it ends itself.
pub fn normalize(known: Known) -> Result<Credential> {
    let stated = known.id_token.as_deref().map(|token| parse_claims(token, "id_token"));
    let stated = stated.transpose()?.unwrap_or_default();
    // It need not be a JWT.
    let own: Claims = parse_claims(&known.access_token, "access_token").unwrap_or_default();
    if known.account_id.is_none()
        && let (Some(stated), Some(own)) = (&stated.account_id, &own.account_id)
        && stated != own
    {
        bail!(
            "id_token and access_token identify different ChatGPT accounts; provide the intended account ID explicitly"
        );
    }
    Ok(Credential {
        access_token: known.access_token,
        refresh_token: known.refresh_token,
        expires_at: own.expires_at.or(known.expires_at),
        identity: Identity {
            email: known.email.or(stated.email).or(own.email),
            account_id: known.account_id.or(stated.account_id).or(own.account_id),
            user_id: known.user_id.or(stated.user_id).or(own.user_id),
            plan_type: known.plan_type.or(stated.plan_type).or(own.plan_type),
        },
    })
}
