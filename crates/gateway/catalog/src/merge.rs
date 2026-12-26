//! One model from all upstreams that serve it. Port of
//! `gateway/catalog/src/upstreams/catalog.ts`.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use floway_gateway_contracts::public_models::AliasedFrom;
use floway_json::string::compare_code_units;
use floway_pricing::ModelPricing;
use floway_upstream_shared::endpoints::{ModelEndpoints, ModelKind};
use floway_upstream_shared::model::{
    GenerationModelInfo, Modalities, Modality, ModelLimits, OUTPUT_MODALITY_ORDER, OpaqueBlobCompatibilityScope,
    UpstreamModel, default_output_modalities,
};

/// A model as every listing starts from it. `endpoints` and `kind` are those of
/// all upstreams together.
#[derive(Debug, Clone, PartialEq)]
pub struct InternalModel {
    pub id: String,
    pub display_name: Option<String>,
    pub owned_by: Option<String>,
    pub created: Option<f64>,
    pub limits: ModelLimits,
    pub kind: ModelKind,
    pub endpoints: ModelEndpoints,
    pub pricing: Option<ModelPricing>,
    pub generation: Option<GenerationModelInfo>,
    pub opaque_blob_compatibility_scope: OpaqueBlobCompatibilityScope,
    /// Set on what an alias was made into.
    pub aliased_from: Option<AliasedFrom>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogUpstreamMeta {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub hue: i64,
    /// Whether whom the catalog is for may know which upstream it is.
    pub visible: bool,
}

/// What one upstream has under a model id.
#[derive(Debug, Clone)]
pub struct ModelContribution {
    pub upstream: Arc<CatalogUpstreamMeta>,
    pub model: Arc<UpstreamModel>,
    /// The model as the upstream itself has it, without a prefix. Usage and
    /// performance are recorded under its id.
    pub own: Arc<UpstreamModel>,
}

pub(crate) struct CatalogEntry {
    pub model: InternalModel,
    pub contributions: Vec<ModelContribution>,
    has_generation: bool,
    declares_modalities: bool,
    output: Vec<Modality>,
}

fn accepts_original_images(model: &UpstreamModel) -> bool {
    let generation = model.generation.as_ref();
    generation.is_some_and(|generation| generation.image_detail_original == Some(true))
}

fn declared_modalities(model: &UpstreamModel) -> Option<&Modalities> {
    model.generation.as_ref()?.modalities.as_ref()
}

impl CatalogEntry {
    fn new(id: &str, contribution: ModelContribution) -> Self {
        let model = &*contribution.model;
        let is_generation = model.kind == ModelKind::Generation;
        let mut generation = model.generation.clone();
        if is_generation {
            generation.get_or_insert_default().image_detail_original = Some(accepts_original_images(model));
        }
        Self {
            model: InternalModel {
                id: id.to_owned(),
                display_name: model.display_name.clone(),
                owned_by: model.owned_by.clone(),
                created: model.created,
                limits: model.limits,
                kind: model.kind,
                endpoints: model.endpoints,
                pricing: model.pricing.clone(),
                generation,
                opaque_blob_compatibility_scope: model.opaque_blob_compatibility_scope.clone(),
                aliased_from: None,
            },
            has_generation: is_generation,
            declares_modalities: is_generation && declared_modalities(model).is_some(),
            output: model.output_modalities(),
            contributions: vec![contribution],
        }
    }

    /// Another upstream, or another kind of the same one. The first keeps the
    /// say about the metadata; endpoints and output modalities add up. Original
    /// image detail is promised only where every upstream accepts it.
    fn merge(&mut self, contribution: ModelContribution) {
        let incoming = &*contribution.model;
        let model = &mut self.model;
        model.endpoints = model.endpoints.union(incoming.endpoints);
        model.kind = model.endpoints.kind();
        if model.generation.is_none() {
            model.generation.clone_from(&incoming.generation);
        }
        if incoming.kind == ModelKind::Generation {
            let generation = model.generation.get_or_insert_default();
            let accepts = accepts_original_images(incoming);
            if !self.has_generation {
                self.has_generation = true;
                generation.image_detail_original = Some(accepts);
            } else if !accepts {
                generation.image_detail_original = Some(false);
            }

            self.output.extend(incoming.output_modalities());
            self.declares_modalities |= declared_modalities(incoming).is_some();
            let output = OUTPUT_MODALITY_ORDER.into_iter();
            let output: Vec<_> = output.filter(|modality| self.output.contains(modality)).collect();
            if self.declares_modalities || output != default_output_modalities(model.endpoints) {
                let declared = generation.modalities.as_ref().or_else(|| declared_modalities(incoming));
                let input = declared.map_or_else(|| vec![Modality::Text], |modalities| modalities.input.clone());
                generation.modalities = Some(Modalities { input, output });
            }
        }
        let scope = &self.contributions[0].model.opaque_blob_compatibility_scope;
        if incoming.opaque_blob_compatibility_scope != *scope {
            model.opaque_blob_compatibility_scope = OpaqueBlobCompatibilityScope {
                bind_to_upstream: true,
                key: None,
            };
        }
        self.contributions.push(contribution);
    }

    /// `distinctUpstreamsFromContributions`.
    pub fn upstreams(&self) -> Vec<Arc<CatalogUpstreamMeta>> {
        let mut upstreams: Vec<Arc<CatalogUpstreamMeta>> = Vec::with_capacity(self.contributions.len());
        for ModelContribution { upstream, .. } in &self.contributions {
            if !upstreams.iter().any(|known| known.id == upstream.id) {
                upstreams.push(upstream.clone());
            }
        }
        upstreams
    }
}

/// `CatalogAccumulator`.
#[derive(Default)]
pub(crate) struct Catalog(HashMap<String, CatalogEntry>);

impl Catalog {
    pub fn add(&mut self, id: String, contribution: ModelContribution) {
        match self.0.get_mut(&id) {
            Some(entry) => entry.merge(contribution),
            None => {
                let entry = CatalogEntry::new(&id, contribution);
                self.0.insert(id, entry);
            }
        }
    }

    /// `sortByModelId`: plain ids before those with a slash, by leading word,
    /// then newer version numbers first.
    pub fn into_sorted(self) -> Vec<CatalogEntry> {
        let entries = self.0.into_values();
        let mut entries: Vec<_> = entries.map(|entry| (SortKey::new(&entry.model.id), entry)).collect();
        entries.sort_by(|(left, _), (right, _)| left.compare(right));
        entries.into_iter().map(|(_, entry)| entry).collect()
    }
}

struct SortKey {
    id: String,
    has_slash: bool,
    prefix: String,
    digits: Vec<u8>,
    lower: String,
}

impl SortKey {
    fn new(id: &str) -> Self {
        let bytes = id.as_bytes();
        let letters = bytes.iter().take_while(|byte| byte.is_ascii_alphabetic()).count();
        let is_digit = |at: Option<usize>| at.and_then(|at| bytes.get(at)).is_some_and(u8::is_ascii_digit);
        let standalone = |at: &usize| is_digit(Some(*at)) && !is_digit(at.checked_sub(1)) && !is_digit(Some(at + 1));
        Self {
            id: id.to_owned(),
            has_slash: id.contains('/'),
            prefix: id[..letters].to_ascii_lowercase(),
            digits: (0..bytes.len()).filter(standalone).map(|at| bytes[at]).collect(),
            lower: id.to_lowercase(),
        }
    }

    fn compare(&self, other: &Self) -> Ordering {
        // A longer list of numbers goes first when it starts with the other.
        let slash = self.has_slash.cmp(&other.has_slash);
        slash
            .then_with(|| self.prefix.cmp(&other.prefix))
            .then_with(|| other.digits.cmp(&self.digits))
            .then_with(|| compare_code_units(&other.lower, &self.lower))
            .then_with(|| compare_code_units(&other.id, &self.id))
    }
}
