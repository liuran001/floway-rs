//! Lists the models of a saved upstream now. Port of
//! `gateway/control-plane/src/upstreams/models.ts`.

use std::sync::LazyLock;

use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_access_control::UpstreamEditLevel;
use floway_gateway_catalog::{ModelsRefreshError, ModelsRefreshOutcome, Publication};
use floway_gateway_repo::upstreams::{StoredUpstreamRecord, UpstreamModelSource};
use floway_gateway_runtime::Caller;
use floway_upstream_shared::record::UpstreamRecord;
use regress::Regex;
use serde_json::{Value, json};

use super::serialize::ListedModel;
use super::{NOT_FOUND, active_count, conflict, unavailable};
use crate::access_control::resolve_upstream_edit_level;
use crate::http::{Answer, ControlPlane, Fault, Params, Service, answer, not_found, ok};

const MODEL_LISTING_FAILURE_CODE: &str = "upstream_model_listing_failed";
const ATTEMPTS: usize = 3;
const CHANGED: &str = "Upstream changed during models refresh";

/// The upstream if it is still at `version`, with the state of its models.
/// What a listing depends on is the same; the state holds credentials that
/// the listing itself may have renewed.
fn is_unedited(before: &StoredUpstreamRecord, after: &StoredUpstreamRecord) -> bool {
    let after = UpstreamRecord {
        state: before.state.clone(),
        ..after.record.clone()
    };
    before.record == after
}

/// The upstream as it is now, unless `is_same` says that it was changed.
async fn unchanged(
    control_plane: &ControlPlane,
    id: &str,
    is_same: impl FnOnce(&StoredUpstreamRecord) -> bool,
) -> Result<(StoredUpstreamRecord, Value), Fault> {
    let id = id.to_owned();
    let read =
        move |repo: floway_gateway_repo::Ctx<'_>| Ok((repo.upstreams().get_by_id(&id)?, active_count(repo, &id)?));
    let (record, count) = control_plane.call(read).await?;
    let record = record.filter(is_same);
    let record = record.ok_or_else(|| conflict(CHANGED))?;
    let cache = control_plane.vendors().models_cache(&record, count);
    Ok((record, cache))
}

/// `malformedConfigResponse`.
fn is_malformed_config(message: &str) -> bool {
    static MALFORMED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("Malformed .* upstream config").expect("a constant expression"));
    MALFORMED.find(message).is_some()
}

pub async fn list_models(State(control_plane): Service, caller: Caller, params: Params) -> Answer {
    let id = params.get("id").to_owned();
    let read = move |repo: floway_gateway_repo::Ctx<'_>| {
        let record = match resolve_upstream_edit_level(repo, &caller.user, &id)? {
            UpstreamEditLevel::Off => None,
            _ => repo.upstreams().get_by_id(&id)?,
        };
        record.ok_or_else(|| not_found(NOT_FOUND))
    };
    let record = control_plane.call(read).await?;
    if control_plane.vendors().find(&record.kind).is_none() {
        return Err(conflict(unavailable(&record.kind)));
    }
    let (id, mut version) = (&*record.id, record.version);
    let mut attempts = 0;
    let failure = loop {
        attempts += 1;
        let (entries, cache) = match control_plane.models.refresh_now(id, version).await {
            Ok(ModelsRefreshOutcome::Discovered { entries, publication }) => {
                let (_, cache) = unchanged(&control_plane, id, |now| match publication {
                    Publication::Published { version } => now.version == version,
                    // To another listing of the same upstream, such as the one
                    // that starts by itself when an upstream was saved.
                    Publication::LostRace => is_unedited(&record, now),
                })
                .await?;
                (entries, cache)
            }
            Ok(ModelsRefreshOutcome::Superseded) if attempts < ATTEMPTS => {
                let (now, _) = unchanged(&control_plane, id, |now| is_unedited(&record, now)).await?;
                version = now.version;
                continue;
            }
            Ok(_) => return Err(conflict(CHANGED)),
            Err(failure) => break failure,
        };
        let listed = entries.iter().filter(|entry| entry.source == UpstreamModelSource::Auto);
        let data: Vec<_> = listed.map(|entry| ListedModel::new(&entry.model)).collect();
        return ok(&json!({ "kind": record.kind, "data": data, "modelsCache": cache }));
    };
    let message = failure.to_string();
    let (status, error) = match failure {
        ModelsRefreshError::Unavailable { message, response } => {
            let error = json!({
                "message": message,
                "type": "api_error",
                "code": MODEL_LISTING_FAILURE_CODE,
                "upstreamResponse": response,
            });
            (StatusCode::BAD_GATEWAY, error)
        }
        ModelsRefreshError::Other(error) if !is_malformed_config(&message) => return Err(error.into()),
        _ => (StatusCode::BAD_REQUEST, message.into()),
    };
    let (_, cache) = unchanged(&control_plane, id, |now| now.version == version).await?;
    answer(status, &json!({ "error": error, "modelsCache": cache }))
}
