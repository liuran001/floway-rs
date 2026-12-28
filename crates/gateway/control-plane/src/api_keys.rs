//! Port of `gateway/control-plane/src/api-keys/routes.ts`.

use std::collections::{HashMap, HashSet};

use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_contracts::api_key::CUSTOM_API_KEY_MAX_LENGTH;
use floway_gateway_contracts::client_settings::{ClientSettingsOverrideScope, ClientSettingsOverrides};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::api_keys::{ApiKey, ApiKeyUpdate};
use floway_gateway_repo::key_limits::limits_count;
use floway_gateway_repo::server_secret::generate_server_secret;
use floway_gateway_repo::users::User;
use floway_gateway_runtime::Caller;
use floway_json::date::iso_string;
use floway_json::string::{length, trim};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::http::{
    Answer, Body, Fault, Params, Service, bad_request, checked, created, done, not_found, ok, present, refused,
};
use crate::schemas;
use crate::shared::ids::{generate_api_key_token, random_uuid};
use crate::shared::upstream_ids::{load_known_upstream_ids, prune_unknown_upstream_ids, unknown_upstream_ids_error};

const GENERATED_KEY_RETRIES: usize = 5;
const NOT_FOUND: &str = "Key not found";

/// Where the raw key comes from.
#[derive(Deserialize)]
pub struct KeyChoice {
    key_source: Option<String>,
    custom_key: Option<String>,
}

#[derive(Deserialize)]
pub struct CreateKey {
    name: String,
    enabled: Option<bool>,
    upstream_ids: Option<Vec<String>>,
    dump_retention_seconds: Option<i64>,
    client_settings: Option<ClientSettingsOverrides>,
    #[serde(flatten)]
    key: KeyChoice,
}

#[derive(Deserialize)]
pub struct RotateKey {
    #[serde(flatten)]
    key: KeyChoice,
}

#[derive(Deserialize)]
pub struct UpdateKey {
    name: Option<String>,
    enabled: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    upstream_ids: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "present")]
    dump_retention_seconds: Option<Option<i64>>,
    client_settings: Option<ClientSettingsOverrides>,
}

checked! {
    CreateKey: schemas::create_key_body(),
    RotateKey: schemas::rotate_key_body(),
    UpdateKey: schemas::update_key_body(),
}

/// What the limits of an account's keys are told by.
struct Limits<'r> {
    repo: Ctx<'r>,
    known: HashSet<String>,
    count: bool,
}

impl<'r> Limits<'r> {
    fn of(repo: Ctx<'r>, owner: &User) -> anyhow::Result<Self> {
        Ok(Self {
            repo,
            known: load_known_upstream_ids(repo)?,
            count: limits_count(repo, owner)?,
        })
    }

    fn wire(&self, key: ApiKey, client_settings: &ClientSettingsOverrides) -> anyhow::Result<Value> {
        // A limit that counts for nothing is none to its owner either.
        let limit = key.upstream_ids.filter(|_| self.count);
        let limit = prune_unknown_upstream_ids(limit, &self.known);
        let resolved = limit.as_deref().map(|ids| self.repo.upstream_groups().expand(ids));
        let resolved = resolved.transpose()?.filter(|ids| Some(ids) != limit.as_ref());
        let mut wire = json!({
            "id": key.id,
            "name": key.name,
            "key": key.key,
            "enabled": key.enabled,
            "created_at": key.created_at,
            "last_used_at": key.last_used_at,
            "upstream_ids": limit,
            "dump_retention_seconds": key.dump_retention_seconds,
            "client_settings": client_settings,
        });
        // The upstreams themselves, where the limit names groups.
        if let Some(resolved) = resolved {
            wire["resolved_upstream_ids"] = resolved.into();
        }
        Ok(wire)
    }
}

/// The key if it is the caller's. One that is someone else's is as absent as
/// one that is not there, so that nobody learns of it.
pub fn owned_key(repo: Ctx<'_>, user_id: i64, id: &str) -> Result<ApiKey, Fault> {
    let key = repo.api_keys().get_by_id(id)?;
    key.filter(|key| key.user_id == user_id)
        .ok_or_else(|| not_found(NOT_FOUND))
}

fn normalize_custom_key(given: Option<&str>) -> Result<String, Fault> {
    let key = trim(given.unwrap_or_default());
    if key.is_empty() {
        return Err(bad_request("custom_key is required when key_source is custom"));
    }
    if length(key) > CUSTOM_API_KEY_MAX_LENGTH {
        return Err(bad_request(format!(
            "custom_key must be at most {CUSTOM_API_KEY_MAX_LENGTH} characters"
        )));
    }
    Ok(key.to_owned())
}

/// Saves `key` under the raw key that the request chose. A deleted key keeps
/// its raw key, which nobody else may have.
fn save_with_chosen_key(repo: Ctx<'_>, mut key: ApiKey, choice: &KeyChoice) -> Result<ApiKey, Fault> {
    let is_custom = choice.key_source.as_deref() == Some("custom");
    // Refused, so that nobody brings a key past the choice they made.
    if !is_custom && choice.custom_key.is_some() {
        return Err(bad_request("custom_key is only valid when key_source is custom"));
    }
    if is_custom {
        key.key = normalize_custom_key(choice.custom_key.as_deref())?;
        let holder = repo.api_keys().id_of_raw_key(&key.key)?;
        if holder.is_some_and(|holder| holder != key.id) {
            return Err(refused(
                StatusCode::CONFLICT,
                "An API key with that raw key already exists.",
            ));
        }
        repo.api_keys().save(&key)?;
        return Ok(key);
    }
    for _ in 0..GENERATED_KEY_RETRIES {
        key.key = generate_api_key_token(&repo);
        if repo.api_keys().id_of_raw_key(&key.key)?.is_none() {
            repo.api_keys().save(&key)?;
            return Ok(key);
        }
    }
    Err(refused(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Could not generate a unique API key; try again.",
    ))
}

fn check_upstream_ids(ids: Option<&[String]>, known: &HashSet<String>) -> Result<(), Fault> {
    unknown_upstream_ids_error(ids, known).map_or(Ok(()), |error| Err(bad_request(error)))
}

pub async fn list(State(control_plane): Service, caller: Caller) -> Answer {
    let keys = control_plane.call(move |repo| {
        let keys = repo.api_keys().list_by_user_id(caller.user.id)?;
        let limits = Limits::of(repo, &caller.user)?;
        let ids: Vec<String> = keys.iter().map(|key| key.id.clone()).collect();
        let settings = repo
            .client_settings()
            .list_by_scope(ClientSettingsOverrideScope::Key, &ids)?;
        let settings: HashMap<String, ClientSettingsOverrides> = settings.into_iter().collect();
        let none = ClientSettingsOverrides::default();
        let wire = |key: ApiKey| {
            let settings = settings.get(&key.id).unwrap_or(&none);
            limits.wire(key, settings)
        };
        Ok(keys.into_iter().map(wire).collect::<anyhow::Result<Vec<_>>>()?)
    });
    ok(&keys.await?)
}

pub async fn create(State(control_plane): Service, caller: Caller, Body(body): Body<CreateKey>) -> Answer {
    let key = control_plane.call(move |repo| {
        let limits = Limits::of(repo, &caller.user)?;
        check_upstream_ids(body.upstream_ids.as_deref(), &limits.known)?;
        let key = ApiKey {
            id: random_uuid(&repo),
            user_id: caller.user.id,
            name: body.name,
            key: String::new(),
            server_secret: generate_server_secret(&repo),
            created_at: iso_string(repo.now_ms()),
            last_used_at: None,
            enabled: body.enabled.unwrap_or(true),
            upstream_ids: body.upstream_ids,
            deleted_at: None,
            dump_retention_seconds: body.dump_retention_seconds,
        };
        let key = save_with_chosen_key(repo, key, &body.key)?;
        if let Some(settings) = &body.client_settings {
            repo.client_settings()
                .save(ClientSettingsOverrideScope::Key, &key.id, settings)?;
        }
        Ok(limits.wire(key, &body.client_settings.unwrap_or_default())?)
    });
    created(&key.await?)
}

pub async fn delete(State(control_plane): Service, caller: Caller, params: Params) -> Answer {
    let id = params.get("id").to_owned();
    let deleted = control_plane.call(move |repo| {
        let key = owned_key(repo, caller.user.id, &id)?;
        repo.api_keys().soft_delete(&key.id)?;
        Ok(key.id)
    });
    // Whoever watches the requests of the key sees that they end.
    control_plane.dumps.broker.close(&deleted.await?);
    done()
}

pub async fn rotate(
    State(control_plane): Service,
    caller: Caller,
    params: Params,
    Body(body): Body<RotateKey>,
) -> Answer {
    let id = params.get("id").to_owned();
    let key = control_plane.call(move |repo| {
        let key = owned_key(repo, caller.user.id, &id)?;
        let key = save_with_chosen_key(repo, key, &body.key)?;
        let settings = repo.client_settings().get(ClientSettingsOverrideScope::Key, &id)?;
        Ok(Limits::of(repo, &caller.user)?.wire(key, &settings)?)
    });
    ok(&key.await?)
}

pub async fn update(
    State(control_plane): Service,
    caller: Caller,
    params: Params,
    Body(body): Body<UpdateKey>,
) -> Answer {
    let mut update = ApiKeyUpdate {
        name: body.name,
        key: None,
        enabled: body.enabled,
        upstream_ids: body.upstream_ids,
        dump_retention_seconds: body.dump_retention_seconds,
    };
    if update == ApiKeyUpdate::default() && body.client_settings.is_none() {
        return Err(bad_request(
            "Provide a new name, enabled state, upstream selection, request retention, or client settings to update.",
        ));
    }
    let id = params.get("id").to_owned();
    let updated = control_plane.call(move |repo| {
        let owned = owned_key(repo, caller.user.id, &id)?;
        let limits = Limits::of(repo, &caller.user)?;
        check_upstream_ids(update.upstream_ids.as_ref().and_then(Option::as_deref), &limits.known)?;
        // Who is told that there is no limit gives none back with every edit, which
        // is not to say that the one kept from them shall go.
        if !limits.count && update.upstream_ids == Some(None) {
            update.upstream_ids = None;
        }
        let stops_dumps = update.dump_retention_seconds == Some(None) && owned.dump_retention_seconds.is_some();
        let key = if update != ApiKeyUpdate::default() {
            let updated = repo.api_keys().update(&id, &update)?;
            updated.ok_or_else(|| anyhow::anyhow!("API key was deleted during update: {id}"))?
        } else {
            owned
        };
        let scope = ClientSettingsOverrideScope::Key;
        let settings = match body.client_settings {
            Some(settings) => {
                repo.client_settings().save(scope, &id, &settings)?;
                settings
            }
            None => repo.client_settings().get(scope, &id)?,
        };
        Ok((limits.wire(key, &settings)?, stops_dumps.then_some(id)))
    });
    let (key, stopped) = updated.await?;
    if let Some(id) = stopped {
        control_plane.dumps.broker.close(&id);
    }
    ok(&key)
}
