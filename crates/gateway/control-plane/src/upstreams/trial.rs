//! Tries models of upstreams out, which the TypeScript implementation does not
//! do. The dashboard asks for one at a time, however many it is to try.

use std::cmp::Reverse;
use std::sync::Arc;

use axum::extract::State;
use floway_gateway_access_control::UpstreamEditLevel;
use floway_gateway_catalog::{GatewayModelCandidate, TrialKind};
use floway_gateway_repo::Ctx;
use floway_gateway_runtime::Caller;
use floway_json::date::iso_string;
use floway_upstream_shared::endpoints::ModelKind;
use floway_upstream_shared::record::UpstreamSnapshot;
use serde::{Deserialize, Serialize};

use super::{NOT_FOUND, accesses_by_id, conflict, unavailable};
use crate::access_control::resolve_upstream_edit_level;
use crate::http::{Answer, Body, Fault, Params, Service, bad_request, checked, not_found, ok};
use crate::schemas;

/// How long ago an upstream may have been asked for a model for that to count.
const REPRESENTATIVE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TrialModel {
    id: String,
    kind: ModelKind,
    display_name: Option<String>,
    enabled: bool,
    /// `None` where the model cannot be tried.
    trial: Option<TrialKind>,
}

#[derive(Serialize)]
struct TrialUpstream {
    id: String,
    name: String,
    kind: String,
    hue: i64,
    enabled: bool,
    models: Vec<TrialModel>,
    /// The index of the model that stands for the whole upstream: of those
    /// that are enabled and cost little to try, the one that was asked most in
    /// the last days, a chat where none was.
    representative: Option<usize>,
}

fn representative(models: &[TrialModel], requests: impl Fn(&str) -> i64) -> Option<usize> {
    let offered = models.iter().enumerate().filter(|(_, model)| model.enabled);
    let cheap = offered.filter(|(_, model)| model.trial.is_some_and(|trial| trial != TrialKind::Image));
    // The first of equals.
    let best = cheap.min_by_key(|(_, model)| Reverse((requests(&model.id), model.trial == Some(TrialKind::Chat))));
    best.map(|(index, _)| index)
}

/// The upstreams that the caller may edit, if only in part, and their models.
pub async fn trial_models(State(control_plane): Service, caller: Caller) -> Answer {
    let list = move |repo: Ctx<'_>| -> Result<Vec<TrialUpstream>, Fault> {
        let records = repo.upstreams().list()?;
        let ids = records.iter().map(|record| record.id.clone()).collect();
        let accesses = accesses_by_id(repo, &caller, ids)?;
        let since = iso_string(repo.now_ms() - REPRESENTATIVE_MS);
        let requests = repo.usage().requests_by_model(&since[.."2026-01-01T00".len()])?;
        let mut upstreams = Vec::new();
        for (record, access) in records.iter().zip(accesses) {
            if access.edit == UpstreamEditLevel::Off {
                continue;
            }
            let models = repo.upstream_models().list_by_upstream(&record.id, None)?;
            let models = models.into_iter().map(|entry| TrialModel {
                trial: TrialKind::of(&entry.model),
                enabled: !record.disabled_public_model_ids.contains(&entry.model.id),
                kind: entry.model.kind,
                display_name: entry.model.display_name,
                id: entry.model.id,
            });
            let models: Vec<_> = models.collect();
            let asked = |model: &str| {
                let asked = requests.get(&(record.id.clone(), model.to_owned()));
                asked.copied().unwrap_or_default()
            };
            upstreams.push(TrialUpstream {
                representative: representative(&models, asked),
                models,
                id: record.id.clone(),
                name: record.name.clone(),
                kind: record.kind.clone(),
                hue: record.hue,
                enabled: record.enabled,
            });
        }
        Ok(upstreams)
    };
    ok(&control_plane.call(list).await?)
}

#[derive(Deserialize)]
pub struct TryModel {
    model: String,
    kind: ModelKind,
}

checked! { TryModel: schemas::try_model_body() }

/// Asks the upstream for one of its models, enabled or not. That the upstream
/// fails is no failure of this route.
pub async fn try_model(
    State(control_plane): Service,
    caller: Caller,
    params: Params,
    Body(TryModel { model, kind }): Body<TryModel>,
) -> Answer {
    let id = params.get("id").to_owned();
    let user = caller.user.clone();
    let find = move |repo: Ctx<'_>| {
        let record = match resolve_upstream_edit_level(repo, &caller.user, &id)? {
            UpstreamEditLevel::Off => None,
            _ => repo.upstreams().get_by_id(&id)?,
        };
        let record = record.ok_or_else(|| not_found(NOT_FOUND))?;
        let model = repo.upstream_models().get_by_key(&id, &model, kind)?;
        Ok((record, model.ok_or_else(|| not_found("Model not found"))?))
    };
    let (record, model) = control_plane.call(find).await?;
    if control_plane.vendors().find(&record.kind).is_none() {
        return Err(conflict(unavailable(&record.kind)));
    }
    let kind = TrialKind::of(&model).ok_or_else(|| bad_request("This model cannot be tried"))?;
    let candidate = GatewayModelCandidate {
        upstream: Arc::new(UpstreamSnapshot::new(&record.record, record.version)),
        model: Arc::new(model),
        rules: None,
    };
    ok(&(control_plane.try_model)(user, kind, candidate).await?)
}
