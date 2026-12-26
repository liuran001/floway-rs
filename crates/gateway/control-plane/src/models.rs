//! The model list of the dashboard. Port of
//! `gateway/control-plane/src/models/routes.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use anyhow::Context as _;
use axum::extract::State;
use axum::http::StatusCode;
use floway_gateway_catalog::{
    AddressableSurfaces, AliasListing, CatalogUpstreamMeta, InternalModel, listed_real_models,
    load_addressable_surfaces, merge_aliases_into_models, to_public_model,
};
use floway_gateway_contracts::public_models::PublicModel;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::model_aliases::ModelAliasRecord;
use floway_gateway_runtime::Caller;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::http::{Answer, Query, Service, answer, checked, ok};
use crate::schemas;

#[derive(Deserialize)]
pub struct ListQuery {
    aliases: Option<String>,
    include_unlisted: Option<String>,
}

checked! {
    ListQuery: schemas::models_query(),
}

#[derive(Serialize)]
struct UpstreamOfModel {
    kind: String,
    id: String,
    name: String,
    hue: i64,
}

#[derive(Serialize)]
struct Model {
    #[serde(flatten)]
    model: PublicModel,
    upstreams: Vec<UpstreamOfModel>,
    /// Those the caller may not see. The ids tell which models a key that is
    /// limited to them reaches.
    #[serde(rename = "hiddenUpstreamIds", skip_serializing_if = "Vec::is_empty")]
    hidden_upstream_ids: Vec<String>,
    /// The id is accepted but not listed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unlisted: bool,
}

#[derive(Serialize)]
struct Models {
    object: &'static str,
    has_more: bool,
    first_id: Option<String>,
    last_id: Option<String>,
    data: Vec<Model>,
}

fn row(model: InternalModel, upstreams: &[Arc<CatalogUpstreamMeta>], unlisted: bool) -> Model {
    let (visible, hidden): (Vec<_>, Vec<_>) = upstreams.iter().partition(|upstream| upstream.visible);
    let visible = visible.into_iter().map(|upstream| UpstreamOfModel {
        kind: upstream.kind.clone(),
        id: upstream.id.clone(),
        name: upstream.name.clone(),
        hue: upstream.hue,
    });
    Model {
        model: to_public_model(model),
        upstreams: visible.collect(),
        hidden_upstream_ids: hidden.into_iter().map(|upstream| upstream.id.clone()).collect(),
        unlisted,
    }
}

/// What the caller may address, and the models of it that are listed, those of
/// the aliases among them.
pub(crate) fn load_listed(
    repo: Ctx<'_>,
    caller: &Caller,
    aliases: &[ModelAliasRecord],
) -> anyhow::Result<(AddressableSurfaces, Vec<InternalModel>)> {
    let is_admin = caller.user.is_admin;
    let scope = if is_admin { None } else { caller.upstream_ids() };
    let surfaces = load_addressable_surfaces(repo, &caller.user, scope, aliases)?;
    let listing = AliasListing {
        aliases,
        gateway: &surfaces.gateway,
        caller: &surfaces.caller,
        narrow_targets: !is_admin,
    };
    let listed = merge_aliases_into_models(listed_real_models(&surfaces.caller), &listing)?;
    Ok((surfaces, listed))
}

fn load(repo: Ctx<'_>, caller: &Caller, query: &ListQuery) -> anyhow::Result<Models> {
    let aliases = match query.aliases.as_deref() {
        Some("false") => Vec::new(),
        _ => repo.model_aliases().list()?,
    };
    let (surfaces, listed) = load_listed(repo, caller, &aliases)?;
    let entries = surfaces.caller.iter();
    let upstreams: HashMap<&str, _> = entries.map(|entry| (&*entry.model.id, &*entry.upstreams)).collect();
    let rows = listed.into_iter().map(|model| {
        let upstreams = match model.aliased_from {
            Some(_) => &[],
            None => *upstreams
                .get(&*model.id)
                .with_context(|| format!("Missing upstream index for listed model {}", model.id))?,
        };
        Ok(row(model, upstreams, false))
    });
    let mut data: Vec<Model> = rows.collect::<anyhow::Result<_>>()?;
    if query.include_unlisted.as_deref() == Some("true") {
        let listed: HashSet<&str> = data.iter().map(|row| &*row.model.id).collect();
        let entries = surfaces.caller.iter();
        let unlisted = entries.filter(|entry| !entry.listed && !listed.contains(&*entry.model.id));
        let unlisted: Vec<Model> = unlisted
            .map(|entry| row(entry.model.clone(), &entry.upstreams, true))
            .collect();
        data.extend(unlisted);
    }
    Ok(Models {
        object: "list",
        has_more: false,
        first_id: data.first().map(|row| row.model.id.clone()),
        last_id: data.last().map(|row| row.model.id.clone()),
        data,
    })
}

pub async fn list(State(control_plane): Service, caller: Caller, Query(query): Query<ListQuery>) -> Answer {
    let models = control_plane.repo.call(move |repo| load(repo, &caller, &query)).await;
    match models {
        Ok(models) => ok(&models),
        Err(error) => {
            let error = json!({ "error": { "message": error.to_string(), "type": "api_error" } });
            answer(StatusCode::BAD_GATEWAY, &error)
        }
    }
}
