//! Port of `gateway/control-plane/src/model-aliases`.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use floway_gateway_repo::Ctx;
use floway_gateway_repo::model_aliases::{AliasSelection, ModelAliasRecord};
use floway_json::date::iso_string;
use floway_upstream_shared::endpoints::ModelKind;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::http::{Answer, Body, Fault, Params, Service, checked, created, not_found, ok, refused};
use crate::schemas;
use crate::shared::ids::short_id;

/// An alias as a request gives it. The server issues the id and the times.
#[derive(Deserialize)]
pub struct AliasBody {
    name: String,
    kind: ModelKind,
    selection: AliasSelection,
    display_name: Option<String>,
    visible_in_models_list: bool,
    targets: Value,
    announced_metadata: Option<Value>,
    sort_order: Option<i64>,
}

checked! { AliasBody: schemas::alias_body() }

pub fn alias_wire(record: &ModelAliasRecord) -> Value {
    json!({
        "id": record.id,
        "name": record.name,
        "kind": record.kind,
        "selection": record.selection,
        "display_name": record.display_name,
        "visible_in_models_list": record.visible_in_models_list,
        "targets": record.targets,
        "announced_metadata": record.announced_metadata,
        "sort_order": record.sort_order,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

struct Issued {
    id: String,
    sort_order: i64,
    created_at: String,
    updated_at: String,
}

impl AliasBody {
    fn into_record(self, issued: Issued) -> ModelAliasRecord {
        ModelAliasRecord {
            id: issued.id,
            name: self.name,
            kind: self.kind,
            selection: self.selection,
            display_name: self.display_name,
            visible_in_models_list: self.visible_in_models_list,
            targets: self.targets,
            announced_metadata: self.announced_metadata,
            sort_order: issued.sort_order,
            created_at: issued.created_at,
            updated_at: issued.updated_at,
        }
    }
}

fn collision(name: &str, error: anyhow::Error) -> Fault {
    if format!("{error:#}").contains("UNIQUE constraint failed: model_aliases.name") {
        return refused(StatusCode::CONFLICT, format!("Alias {name} already exists"));
    }
    Fault::Internal(error)
}

fn next_sort_order(repo: Ctx<'_>) -> anyhow::Result<i64> {
    let aliases = repo.model_aliases().list()?;
    Ok(aliases.iter().map(|alias| alias.sort_order).max().unwrap_or(-1).max(-1) + 1)
}

pub async fn list(State(control_plane): Service) -> Answer {
    let aliases = control_plane.call(|repo| Ok(repo.model_aliases().list()?));
    ok(&aliases.await?.iter().map(alias_wire).collect::<Vec<_>>())
}

pub async fn create(State(control_plane): Service, Body(body): Body<AliasBody>) -> Answer {
    let alias = control_plane.call(move |repo| {
        let now = iso_string(repo.now_ms());
        let issued = Issued {
            id: short_id(&repo, "alias"),
            sort_order: match body.sort_order {
                Some(sort_order) => sort_order,
                None => next_sort_order(repo)?,
            },
            created_at: now.clone(),
            updated_at: now,
        };
        let record = body.into_record(issued);
        let inserted = repo.model_aliases().insert(&record);
        inserted.map_err(|error| collision(&record.name, error))?;
        Ok(alias_wire(&record))
    });
    created(&alias.await?)
}

pub async fn update(State(control_plane): Service, params: Params, Body(body): Body<AliasBody>) -> Answer {
    let id = params.get("id").to_owned();
    let alias = control_plane.call(move |repo| {
        let existing = repo.model_aliases().get_by_id(&id)?;
        let existing = existing.ok_or_else(|| not_found("Alias not found"))?;
        let issued = Issued {
            id: existing.id,
            sort_order: body.sort_order.unwrap_or(existing.sort_order),
            created_at: existing.created_at,
            updated_at: iso_string(repo.now_ms()),
        };
        let record = body.into_record(issued);
        let updated = repo.model_aliases().update(&record);
        updated.map_err(|error| collision(&record.name, error))?;
        Ok(alias_wire(&record))
    });
    ok(&alias.await?)
}

/// Succeeds also when there is no such alias.
pub async fn delete(State(control_plane): Service, params: Params) -> Answer {
    let id = params.get("id").to_owned();
    let deleted = control_plane.call(move |repo| Ok(repo.model_aliases().delete(&id)?));
    deleted.await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}
