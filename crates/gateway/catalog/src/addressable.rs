//! Every model id Floway accepts, listed or not. Port of
//! `gateway/catalog/src/listing/addressable.ts`.
//!
//! An upstream's prefix may make a model reachable under an id that listings
//! leave out.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use floway_gateway_access_control::{
    AccessEvaluation, AccessPermission, AccessPrincipal, AccessRecord, AccessRequirement, AccessResolver, AccessScope,
    ModelPattern, ModelUsePlan, UpstreamEditLevel,
};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::model_aliases::ModelAliasRecord;
use floway_gateway_repo::upstreams::{
    CatalogUpstreamRow, ResolvedUpstreamModelMatch, UpstreamCatalog, UpstreamCatalogFilter,
};
use floway_gateway_repo::users::User;
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::model_prefix::AddressableForm;

use crate::alias::targets_of;
use crate::merge::{Catalog, CatalogUpstreamMeta, InternalModel, ModelContribution};

#[derive(Debug, Clone)]
pub struct AddressableIdEntry {
    /// `false` for ids only a prefix makes reachable.
    pub listed: bool,
    /// Its id is the one clients send.
    pub model: InternalModel,
    pub upstreams: Vec<Arc<CatalogUpstreamMeta>>,
    pub contributions: Vec<ModelContribution>,
}

/// What a caller may address, and what anyone may as far as aliases need it:
/// an alias announces the same whoever asks.
#[derive(Debug, Clone, Default)]
pub struct AddressableSurfaces {
    pub caller: Arc<[AddressableIdEntry]>,
    pub gateway: Arc<[AddressableIdEntry]>,
}

/// `listedRealModels`.
pub fn listed_real_models(entries: &[AddressableIdEntry]) -> Vec<InternalModel> {
    let listed = entries.iter().filter(|entry| entry.listed);
    listed.map(|entry| entry.model.clone()).collect()
}

/// The rules of the user and their groups.
pub(crate) fn access_records(repo: Ctx<'_>, subject: &User) -> anyhow::Result<Vec<AccessRecord>> {
    let groups = repo.groups().list_ids_by_user_id(subject.id)?;
    let mut principals = vec![AccessPrincipal::User { id: subject.id }];
    principals.extend(groups.into_iter().map(|id| AccessPrincipal::Group { id }));
    repo.access_records().list_by_principals(&principals)
}

/// What a user may use, by the ids the models are addressed by.
pub(crate) struct ModelUse {
    resolver: AccessResolver,
    evaluation: AccessEvaluation,
}

impl ModelUse {
    pub fn new(records: Vec<AccessRecord>, subject: &User) -> anyhow::Result<Self> {
        Ok(Self {
            resolver: AccessResolver::new(records)?,
            evaluation: AccessEvaluation {
                target_groups: HashSet::new(),
                subject_user_id: Some(subject.id),
            },
        })
    }

    fn plan(&self) -> ModelUsePlan {
        self.resolver.plan_model_use(&self.evaluation)
    }

    /// Whether the user may know which upstream it is.
    fn sees(&self, upstream_id: &str) -> bool {
        let scope = AccessScope::Upstream {
            upstream_id: upstream_id.to_owned(),
        };
        let requirements = [
            AccessRequirement::Flag(AccessPermission::UpstreamView),
            AccessRequirement::Edit(UpstreamEditLevel::Models),
        ];
        let satisfies = |requirement| self.resolver.satisfies(&scope, requirement, &self.evaluation);
        requirements.into_iter().any(satisfies)
    }

    pub fn allows(&self, upstream_id: &str, model_id: &str) -> bool {
        let scope = AccessScope::UpstreamModel {
            upstream_id: upstream_id.to_owned(),
            model: ModelPattern::Exact {
                value: model_id.to_owned(),
            },
        };
        self.resolver.satisfies(
            &scope,
            AccessRequirement::Flag(AccessPermission::ModelUse),
            &self.evaluation,
        )
    }
}

/// `catalogFilterForModelUse`: leaves out the upstreams no rule can admit.
fn filter_for(upstream_ids: Option<&[String]>, plan: &ModelUsePlan) -> UpstreamCatalogFilter {
    let admitted = |id: &&String| match plan.global_allowed {
        true => !plan.denied_upstream_ids.contains(*id),
        false => plan.candidate_upstream_ids.contains(*id),
    };
    match (upstream_ids, plan.global_allowed) {
        (Some(ids), _) => UpstreamCatalogFilter {
            include: Some(ids.iter().filter(admitted).cloned().collect()),
            preserve_include_order: true,
            ..Default::default()
        },
        (None, false) => UpstreamCatalogFilter {
            include: Some(plan.candidate_upstream_ids.iter().cloned().collect()),
            ..Default::default()
        },
        (None, true) if plan.denied_upstream_ids.is_empty() => UpstreamCatalogFilter::default(),
        (None, true) => UpstreamCatalogFilter {
            exclude: Some(plan.denied_upstream_ids.iter().cloned().collect()),
            ..Default::default()
        },
    }
}

/// `createCatalogAccumulator` with the ids listings show.
#[derive(Default)]
struct Assembly {
    catalog: Catalog,
    listed: HashSet<String>,
}

impl Assembly {
    fn add(
        &mut self,
        upstream: &Arc<CatalogUpstreamMeta>,
        mut model: Arc<UpstreamModel>,
        form: AddressableForm,
        public_id: String,
        listed: bool,
    ) {
        let own = model.clone();
        if form == AddressableForm::Prefixed {
            let surfaced = Arc::make_mut(&mut model);
            let name = surfaced.display_name.as_ref().unwrap_or(&surfaced.id);
            surfaced.display_name = Some(match upstream.visible {
                true => format!("{}: {name}", upstream.name),
                // Told apart by the prefix, which the id has too.
                false => format!("{}{name}", public_id.strip_suffix(&*surfaced.id).unwrap_or_default()),
            });
            surfaced.id.clone_from(&public_id);
        }
        if listed && !self.listed.contains(&public_id) {
            self.listed.insert(public_id.clone());
        }
        let upstream = upstream.clone();
        self.catalog.add(public_id, ModelContribution { upstream, model, own });
    }

    fn finish(self) -> Arc<[AddressableIdEntry]> {
        let entries = self.catalog.into_sorted().into_iter();
        entries
            .map(|entry| AddressableIdEntry {
                listed: self.listed.contains(&entry.model.id),
                upstreams: entry.upstreams(),
                model: entry.model,
                contributions: entry.contributions,
            })
            .collect()
    }
}

/// `assembleAddressableEntries`. `rules` are those of a user who is no
/// administrator.
fn assemble(catalog: UpstreamCatalog, rules: Option<(&ModelUse, &ModelUsePlan)>) -> Arc<[AddressableIdEntry]> {
    let mut models: HashMap<_, _> = catalog.models_by_upstream.into_iter().collect();
    let mut assembly = Assembly::default();
    for upstream in catalog.upstreams {
        let CatalogUpstreamRow {
            id,
            kind,
            name,
            hue,
            model_prefix,
        } = upstream;
        let visible = rules.is_none_or(|(model_use, _)| model_use.sees(&id));
        let rules = rules.filter(|(_, plan)| plan.upstreams_with_model_rules.contains(&id));
        let forms = match &model_prefix {
            None => &[AddressableForm::Unprefixed][..],
            Some(prefix) => &prefix.addressable,
        };
        let models = models.remove(&id).unwrap_or_default();
        let upstream = Arc::new(CatalogUpstreamMeta {
            id,
            kind,
            name,
            hue,
            visible,
        });
        // An upstream may have one id in several kinds.
        let mut allowed = HashMap::new();
        for model in models {
            let model = Arc::new(model);
            for &form in forms {
                let public_id = match (&model_prefix, form) {
                    (Some(prefix), AddressableForm::Prefixed) => format!("{}{}", prefix.prefix, model.id),
                    _ => model.id.clone(),
                };
                if let Some((model_use, _)) = rules {
                    let allows = || model_use.allows(&upstream.id, &public_id);
                    if !*allowed.entry(public_id.clone()).or_insert_with(allows) {
                        continue;
                    }
                }
                let listed = model_prefix.as_ref().is_none_or(|prefix| prefix.listed.contains(&form));
                assembly.add(&upstream, model.clone(), form, public_id, listed);
            }
        }
    }
    assembly.finish()
}

/// `assembleResolvedMatches`. Nobody is told of these upstreams.
fn assemble_matches(matches: Vec<ResolvedUpstreamModelMatch>) -> Arc<[AddressableIdEntry]> {
    let mut assembly = Assembly::default();
    for found in matches {
        let record = &found.upstream;
        let upstream = Arc::new(CatalogUpstreamMeta {
            id: record.id.clone(),
            kind: record.kind.clone(),
            name: record.name.clone(),
            hue: record.hue,
            visible: true,
        });
        let prefix = record.model_prefix.as_ref();
        let listed = prefix.is_none_or(|prefix| prefix.listed.contains(&found.matched_form));
        let (form, model) = (found.matched_form, Arc::new(found.model));
        assembly.add(&upstream, model, form, found.matched_input_id, listed);
    }
    assembly.finish()
}

/// What the targets of listed aliases stand for on any upstream.
fn alias_targets(repo: Ctx<'_>, aliases: &[ModelAliasRecord]) -> anyhow::Result<Arc<[AddressableIdEntry]>> {
    let mut ids = Vec::new();
    for alias in aliases.iter().filter(|alias| alias.visible_in_models_list) {
        ids.extend(targets_of(alias)?.into_iter().map(|target| target.target_model_id));
    }
    Ok(assemble_matches(repo.upstream_models().resolve(&ids, None)?))
}

/// `loadAddressableSurfaces`. `upstream_ids` are those an API key is limited
/// to.
pub fn load_addressable_surfaces(
    repo: Ctx<'_>,
    subject: &User,
    upstream_ids: Option<&[String]>,
    aliases: &[ModelAliasRecord],
) -> anyhow::Result<AddressableSurfaces> {
    if upstream_ids.is_some_and(<[_]>::is_empty) {
        return Ok(AddressableSurfaces::default());
    }
    if subject.is_admin {
        let filter = UpstreamCatalogFilter {
            include: upstream_ids.map(<[_]>::to_vec),
            preserve_include_order: upstream_ids.is_some(),
            ..Default::default()
        };
        let caller = assemble(repo.upstream_models().list_catalog(&filter)?, None);
        let gateway = match upstream_ids {
            None => caller.clone(),
            Some(_) => alias_targets(repo, aliases)?,
        };
        return Ok(AddressableSurfaces { caller, gateway });
    }

    let model_use = ModelUse::new(access_records(repo, subject)?, subject)?;
    let plan = model_use.plan();
    let filter = filter_for(upstream_ids, &plan);
    if filter.include.as_ref().is_some_and(Vec::is_empty) {
        return Ok(AddressableSurfaces::default());
    }
    let catalog = repo.upstream_models().list_catalog(&filter)?;
    Ok(AddressableSurfaces {
        caller: assemble(catalog, Some((&model_use, &plan))),
        gateway: alias_targets(repo, aliases)?,
    })
}
