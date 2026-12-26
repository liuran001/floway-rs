//! The models Floway serves: what upstreams list, joined with the operator's
//! aliases and cut to what a user may use. Port of `gateway/catalog`.
//!
//! What reads the repository takes one call's [`floway_gateway_repo::Ctx`], so
//! a listing or a resolution sees one state of the database.

mod addressable;
mod alias;
mod merge;
mod redaction;
mod refresh;
mod resolution;
mod runtime_repo;
mod trial;

use floway_gateway_contracts::public_models::{PublicModel, PublicModelsResponse};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::model_aliases::ModelAliasRecord;
use floway_gateway_repo::users::User;
use floway_json::date::iso_string;

pub use addressable::{AddressableIdEntry, AddressableSurfaces, listed_real_models, load_addressable_surfaces};
pub use alias::{AliasListing, merge_aliases_into_models};
pub use merge::{CatalogUpstreamMeta, InternalModel, ModelContribution};
pub use refresh::{
    MODEL_CATALOG_REVISION, ModelsRefreshError, ModelsRefreshOutcome, ModelsRefresher, Publication, is_models_cache_due,
};
pub use resolution::{GatewayModelCandidate, ModelCandidates, ModelQuery, enumerate_model_candidates};
pub use runtime_repo::UpstreamState;
pub use trial::TrialKind;

/// `toPublicModel`.
pub fn to_public_model(model: InternalModel) -> PublicModel {
    PublicModel {
        display_name: model.display_name.unwrap_or_else(|| model.id.clone()),
        id: model.id,
        object: "model",
        kind_of_object: "model",
        limits: model.limits,
        kind: model.kind,
        endpoints: model.endpoints,
        opaque_blob_compatibility_scope: model.opaque_blob_compatibility_scope,
        owned_by: model.owned_by,
        #[expect(
            clippy::cast_possible_truncation,
            reason = "as the time value of a JavaScript Date is"
        )]
        created_at: model.created.map(|seconds| iso_string((seconds * 1000.0) as i64)),
        created: model.created,
        pricing: model.pricing,
        generation: model.generation,
        aliased_from: model.aliased_from,
    }
}

/// `loadModelListingCatalog`: the surfaces and the aliases to join them with.
pub fn load_model_listing(
    repo: Ctx<'_>,
    subject: &User,
    upstream_ids: Option<&[String]>,
) -> anyhow::Result<(AddressableSurfaces, Vec<ModelAliasRecord>)> {
    let aliases = repo.model_aliases().list()?;
    let surfaces = load_addressable_surfaces(repo, subject, upstream_ids, &aliases)?;
    Ok((surfaces, aliases))
}

/// `loadModels`: `GET /v1/models`.
pub fn load_models(
    repo: Ctx<'_>,
    subject: &User,
    upstream_ids: Option<&[String]>,
) -> anyhow::Result<PublicModelsResponse> {
    let (surfaces, aliases) = load_model_listing(repo, subject, upstream_ids)?;
    let models = merge_aliases_into_models(
        listed_real_models(&surfaces.caller),
        &AliasListing {
            aliases: &aliases,
            gateway: &surfaces.gateway,
            caller: &surfaces.caller,
            narrow_targets: true,
        },
    )?;
    Ok(PublicModelsResponse::new(
        models.into_iter().map(to_public_model).collect(),
    ))
}
