//! Stores upstreams together with what an edit does to their models. Port of
//! `gateway/control-plane/src/shared/save-upstreams.ts`.

use std::collections::HashSet;

use axum::http::StatusCode;
use floway_gateway_catalog::{MODEL_CATALOG_REVISION, ModelsRefresher, is_models_cache_due};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::upstreams::{
    StoredUpstreamRecord, UpstreamInsertInput, UpstreamModelEntry, UpstreamModelSource, UpstreamModelsCacheAction,
    UpstreamModelsWritePayload, UpstreamReplaceInput, stored_alike,
};
use floway_upstream_runtime::registry::{Upstream, UpstreamRegistry};
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};

use crate::http::{Fault, refused};

/// An upstream as it was stored.
pub struct Saved {
    pub record: StoredUpstreamRecord,
    /// The models that the upstream lists may be others now.
    refresh: bool,
}

impl Saved {
    /// Asks for the models again, aside, if they may have changed.
    pub fn refresh_models(self, refresher: &ModelsRefresher) -> anyhow::Result<StoredUpstreamRecord> {
        if self.refresh {
            refresher.schedule(&self.record)?;
        }
        Ok(self.record)
    }

    /// This save of an upstream in place of the one before it.
    pub fn after(self, first: &Self) -> Self {
        Self {
            refresh: self.refresh || first.refresh,
            ..self
        }
    }
}

/// Where a new upstream goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// After the others.
    End,
    /// Where its own `sort_order` says.
    Stated,
}

/// What a save does to the stored models, and whether they are listed again.
#[derive(Default)]
struct ModelsPlan {
    write: Option<UpstreamModelsWritePayload>,
    refresh: bool,
}

impl ModelsPlan {
    fn new(models: Option<Vec<UpstreamModelEntry>>, cache_action: UpstreamModelsCacheAction, refresh: bool) -> Self {
        let write = UpstreamModelsWritePayload { models, cache_action };
        Self {
            write: Some(write),
            refresh,
        }
    }

    fn refresh() -> Self {
        Self {
            write: None,
            refresh: true,
        }
    }
}

struct Planner<'r> {
    repo: Ctx<'r>,
    registry: &'r UpstreamRegistry,
}

impl Planner<'_> {
    /// `supportsManualModelsForKind`.
    fn has_manual_models(&self, kind: &str) -> bool {
        let upstream = self.registry.find(kind);
        upstream.is_some_and(|upstream| upstream.catalog_mode() != UpstreamCatalogMode::Remote)
    }

    /// Models that need no listing are complete with the save, so that no
    /// request finds them missing.
    fn local(&self, models: Vec<UpstreamModelEntry>) -> ModelsPlan {
        let fresh = UpstreamModelsCacheAction::SetFresh {
            revision: MODEL_CATALOG_REVISION,
            fetched_at: self.repo.now_ms(),
        };
        ModelsPlan::new(Some(models), fresh, false)
    }

    fn insert(&self, next: &UpstreamRecord, manual: &[UpstreamModelConfig]) -> anyhow::Result<ModelsPlan> {
        let Some(upstream) = self.registry.find(&next.kind) else {
            return Ok(ModelsPlan::default());
        };
        if !upstream.requires_network_for_models(&next.config)? {
            return Ok(self.local(manual_entries(&**upstream, next, manual)?));
        }
        if manual.is_empty() {
            return Ok(ModelsPlan::refresh());
        }
        let models = manual_entries(&**upstream, next, manual)?;
        let preserve = UpstreamModelsCacheAction::Preserve;
        Ok(ModelsPlan::new(Some(models), preserve, true))
    }

    fn replace(
        &self,
        previous: &StoredUpstreamRecord,
        next: &UpstreamRecord,
        next_manual: Option<&[UpstreamModelConfig]>,
    ) -> anyhow::Result<ModelsPlan> {
        let Some(upstream) = self.registry.find(&next.kind) else {
            return Ok(ModelsPlan::default());
        };
        let upstream = &**upstream;
        let kind_changed = previous.kind != next.kind;
        let config_changed = !stored_alike(&previous.config, &next.config)?;
        let options_changed = !stored_alike(&previous.option_overrides, &next.option_overrides)?;
        let transport_changed = !stored_alike(&previous.proxy_fallback_list, &next.proxy_fallback_list)?;

        let has_previous_manual = self.has_manual_models(&next.kind) && self.has_manual_models(&previous.kind);
        let previous_manual = match has_previous_manual {
            true => self.repo.upstream_models().list_manual_models(&previous.id)?,
            false => Vec::new(),
        };
        let manual_changed = match next_manual {
            Some(next_manual) if self.has_manual_models(&next.kind) => !stored_alike(&*previous_manual, next_manual)?,
            _ => false,
        };
        let manual = next_manual.unwrap_or(&previous_manual);

        let inputs_changed = kind_changed || config_changed || options_changed || manual_changed;
        let had_error = previous.models_cache.last_error.is_some();
        let never_fetched = previous.models_cache.fetched_at.is_none();
        let needs_network = || upstream.requires_network_for_models(&next.config);
        if !inputs_changed && !transport_changed {
            if previous.enabled || !next.enabled {
                return Ok(ModelsPlan::default());
            }
            let needs_network = needs_network()?;
            return Ok(
                match is_models_cache_due(&previous.models_cache, self.repo.now_ms(), needs_network) {
                    false => ModelsPlan::default(),
                    true if needs_network => ModelsPlan::refresh(),
                    true => self.local(manual_entries(upstream, next, manual)?),
                },
            );
        }
        // An error may have been the proxy's.
        let after_transport = match had_error {
            true => UpstreamModelsCacheAction::MarkStale,
            false => UpstreamModelsCacheAction::Preserve,
        };
        if !inputs_changed {
            return Ok(ModelsPlan::new(None, after_transport, had_error || never_fetched));
        }
        if !needs_network()? {
            return Ok(self.local(manual_entries(upstream, next, manual)?));
        }
        if upstream.catalog_mode() == UpstreamCatalogMode::Hybrid {
            let mut models = manual_entries(upstream, next, manual)?;
            if kind_changed || !upstream.same_remote_connection(previous, next)? {
                return Ok(ModelsPlan::new(
                    Some(models),
                    UpstreamModelsCacheAction::ClearCache,
                    true,
                ));
            }
            // The models listed before stay listed, but for those that the
            // operator now describes. One that is no longer described may have
            // hidden a listed one, which only a listing brings back.
            let described: HashSet<&str> = manual.iter().map(|model| &*model.upstream_model_id).collect();
            let next_defaults = upstream.option_defaults_for_record(next);
            let previous_defaults = upstream.option_defaults_for_record(previous);
            let defaults_changed = previous_defaults != next_defaults;
            let options = next_defaults
                .resolve([Some(&next.option_overrides)])
                .map_err(anyhow::Error::from)?;
            let listed = self.repo.upstream_models();
            let listed = listed.list_by_upstream(&next.id, Some(UpstreamModelSource::Auto))?;
            let kept = listed
                .into_iter()
                .filter(|entry| !described.contains(&*entry.model.upstream_model_id));
            models.extend(kept.map(|mut entry| {
                if options_changed || defaults_changed {
                    entry.model.options = options.clone();
                }
                entry
            }));
            let mut previously_described = previous_manual.iter().map(|model| &*model.upstream_model_id);
            let is_stale = previously_described.any(|id| !described.contains(id)) || (transport_changed && had_error);
            let action = match is_stale {
                true => UpstreamModelsCacheAction::MarkStale,
                false => UpstreamModelsCacheAction::Preserve,
            };
            return Ok(ModelsPlan::new(Some(models), action, is_stale || never_fetched));
        }
        // With other options the models are the same ones, so they serve until
        // they are listed again. With other credentials they may not be.
        if !kind_changed && !config_changed && options_changed {
            return Ok(ModelsPlan::new(None, UpstreamModelsCacheAction::MarkStale, true));
        }
        Ok(ModelsPlan::new(
            Some(Vec::new()),
            UpstreamModelsCacheAction::ClearCache,
            true,
        ))
    }
}

/// `projectManualEntries`.
fn manual_entries(
    upstream: &dyn Upstream,
    record: &UpstreamRecord,
    manual: &[UpstreamModelConfig],
) -> anyhow::Result<Vec<UpstreamModelEntry>> {
    let models = upstream.project_manual_models(record, manual)?;
    let entries = models.into_iter().map(|model| UpstreamModelEntry {
        source: UpstreamModelSource::Manual,
        model,
    });
    Ok(entries.collect())
}

fn changed_concurrently(id: &str) -> Fault {
    refused(StatusCode::CONFLICT, format!("Upstream {id} changed concurrently"))
}

/// `insertUpstream`.
pub fn insert_upstream(
    repo: Ctx<'_>,
    registry: &UpstreamRegistry,
    place: Place,
    next: UpstreamRecord,
    manual_models: Option<Vec<UpstreamModelConfig>>,
) -> Result<Saved, Fault> {
    let plan = Planner { repo, registry }.insert(&next, manual_models.as_deref().unwrap_or_default())?;
    let input = UpstreamInsertInput {
        upstream: next,
        manual_models,
        models_write: plan.write,
    };
    let stored = match place {
        Place::End => repo.upstreams().insert_at_end(&input)?,
        Place::Stated => repo.upstreams().insert(&input)?,
    };
    Ok(Saved {
        record: stored.ok_or_else(|| changed_concurrently(&input.upstream.id))?,
        refresh: plan.refresh,
    })
}

/// `saveUpstream` of one that exists: refused if it is no longer `previous`.
pub fn replace_upstream(
    repo: Ctx<'_>,
    registry: &UpstreamRegistry,
    previous: StoredUpstreamRecord,
    next: UpstreamRecord,
    manual_models: Option<Vec<UpstreamModelConfig>>,
) -> Result<Saved, Fault> {
    let planner = Planner { repo, registry };
    let plan = planner.replace(&previous, &next, manual_models.as_deref())?;
    // Another kind may have no use for them.
    let is_obsolete = planner.has_manual_models(&previous.kind) && !planner.has_manual_models(&next.kind);
    let input = UpstreamReplaceInput {
        previous,
        upstream: next,
        replace_state: None,
        manual_models: manual_models.or_else(|| is_obsolete.then(Vec::new)),
        models_write: plan.write,
    };
    let stored = repo.upstreams().replace(&input)?;
    Ok(Saved {
        record: stored.ok_or_else(|| changed_concurrently(&input.upstream.id))?,
        refresh: plan.refresh,
    })
}
