//! Upstreams as the dashboard gets them. Port of `serialize.ts` and
//! `models-cache-projection.ts` in `gateway/control-plane/src/upstreams`.

use std::collections::HashSet;

use floway_gateway_repo::Ctx;
use floway_gateway_repo::upstreams::{StoredUpstreamRecord, UpstreamModelSource, UpstreamModelsCacheState};
use floway_pricing::ModelPricing;
use floway_upstream_control_plane::{Secrets, Serialized, UpstreamControlPlane, UpstreamControlPlanes};
use floway_upstream_runtime::registry::UpstreamRegistry;
use floway_upstream_shared::endpoints::{ModelEndpoints, ModelKind};
use floway_upstream_shared::model::{
    DecisionTarget, GenerationModelInfo, ModelLimits, OpaqueBlobCompatibilityScope, RerankTarget, UpstreamModel,
};
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::options::{UpstreamOptionOverrides, UpstreamOptionValues};
use floway_upstream_shared::proxy_fallback_list::{ProxyFallbackEntry, is_direct_fallback_id};
use floway_upstream_shared::record::{UpstreamCatalogMode, UpstreamRecord};
use serde::Serialize;
use serde_json::{Map, Value, json};

/// The vendors, as the runtime and as the control plane know them.
#[derive(Clone, Copy)]
pub struct Vendors<'v> {
    pub runtime: &'v UpstreamRegistry,
    pub control_planes: &'v UpstreamControlPlanes,
}

/// What is shown of an upstream depends on the caller.
#[derive(Debug, Clone, Copy)]
pub struct Shown {
    pub secrets: Secrets,
    pub quota: bool,
}

/// The ids of the proxies there are.
pub fn known_proxy_ids(repo: Ctx<'_>) -> anyhow::Result<HashSet<String>> {
    Ok(repo.proxies().list()?.into_iter().map(|proxy| proxy.id).collect())
}

pub fn is_known_egress(entry: &ProxyFallbackEntry, proxies: &HashSet<String>) -> bool {
    is_direct_fallback_id(&entry.id) || proxies.contains(&entry.id)
}

fn into_map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(fields) => fields,
        _ => Map::new(),
    }
}

/// `serializeBase`.
fn base(record: &UpstreamRecord, option_defaults: Option<UpstreamOptionValues>) -> Map<String, Value> {
    into_map(json!({
        "id": record.id,
        "name": record.name,
        "enabled": record.enabled,
        "usage_refresh_interval_minutes": record.usage_refresh_interval_minutes,
        "sort_order": record.sort_order,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
        "option_overrides": record.option_overrides,
        "option_defaults": option_defaults,
        "disabled_public_model_ids": record.disabled_public_model_ids,
        "proxy_fallback_list": record.proxy_fallback_list,
        "model_prefix": record.model_prefix,
        "hue": record.hue,
    }))
}

fn cache_status(cache: Option<&UpstreamModelsCacheState>, model_count: Option<i64>) -> Value {
    let error = cache.and_then(|cache| cache.last_error.as_ref());
    json!({
        "fetchedAt": cache.and_then(|cache| cache.fetched_at),
        "lastError": error.map(|error| json!({ "message": error.message, "at": error.at })),
        "modelCount": model_count,
    })
}

impl<'v> Vendors<'v> {
    pub fn find(&self, kind: &str) -> Option<&'v dyn UpstreamControlPlane> {
        self.control_planes.find(kind)
    }

    pub fn has_manual_models(&self, kind: &str) -> bool {
        let vendor = self.find(kind);
        vendor.is_some_and(|vendor| vendor.manual_models_validator().is_some())
    }

    fn default_options(&self, kind: &str) -> anyhow::Result<UpstreamOptionValues> {
        Ok(self.runtime.get(kind)?.default_options())
    }

    fn option_defaults_for_record(&self, record: &UpstreamRecord) -> anyhow::Result<UpstreamOptionValues> {
        Ok(self.runtime.get(&record.kind)?.option_defaults_for_record(record))
    }

    /// `serializeUpstreamRedacted` and `serializeUpstreamFull`. An upstream of
    /// a vendor that is not here can be seen and deleted only.
    pub fn serialize(
        &self,
        record: &UpstreamRecord,
        manual_models: &[UpstreamModelConfig],
        secrets: Secrets,
    ) -> anyhow::Result<Map<String, Value>> {
        let Some(vendor) = self.find(&record.kind) else {
            let mut fields = base(record, None);
            fields.extend(into_map(json!({
                "kind": record.kind,
                "config": match secrets {
                    Secrets::Shown => record.config.clone(),
                    Secrets::Hidden => json!({}),
                },
                "state": null,
                "pluginUnavailable": true,
            })));
            return Ok(fields);
        };
        let mut fields = base(record, Some(self.option_defaults_for_record(record)?));
        let Serialized { config, state } = vendor.serialize(record, secrets)?;
        fields.insert("kind".to_owned(), record.kind.clone().into());
        fields.insert("config".to_owned(), config);
        if self.has_manual_models(&record.kind) {
            fields.insert("manual_models".to_owned(), serde_json::to_value(manual_models)?);
        }
        fields.insert("state".to_owned(), state);
        Ok(fields)
    }

    /// `serializeUpstreamForExport`: with everything that an import needs to
    /// bring it back, also if its vendor is not here.
    pub fn export(
        &self,
        record: &UpstreamRecord,
        manual_models: &[UpstreamModelConfig],
    ) -> anyhow::Result<Map<String, Value>> {
        if self.find(&record.kind).is_some() {
            return self.serialize(record, manual_models, Secrets::Shown);
        }
        let mut fields = base(record, None);
        fields.insert("kind".to_owned(), record.kind.clone().into());
        fields.insert("config".to_owned(), record.config.clone());
        fields.insert("state".to_owned(), record.state.clone());
        if !manual_models.is_empty() {
            fields.insert("manual_models".to_owned(), serde_json::to_value(manual_models)?);
        }
        Ok(fields)
    }

    /// `serializeForResponse`. A proxy that was deleted since is left out.
    pub fn respond(
        &self,
        record: &StoredUpstreamRecord,
        manual_models: &[UpstreamModelConfig],
        model_count: Option<i64>,
        proxies: &HashSet<String>,
        shown: Shown,
    ) -> anyhow::Result<Map<String, Value>> {
        let mut fields = self.serialize(record, manual_models, shown.secrets)?;
        let entries = record.proxy_fallback_list.iter();
        let entries: Vec<_> = entries.filter(|entry| is_known_egress(entry, proxies)).collect();
        fields.insert("proxy_fallback_list".to_owned(), serde_json::to_value(entries)?);
        fields.insert("modelsCache".to_owned(), self.models_cache(record, model_count));
        if let Some(vendor) = self.find(&record.kind).filter(|_| shown.quota) {
            fields.extend(vendor.project_quota(record)?);
        }
        Ok(fields)
    }

    /// `modelsCacheStatus`.
    pub fn models_cache(&self, record: &StoredUpstreamRecord, model_count: Option<i64>) -> Value {
        match self.find(&record.kind) {
            Some(_) => cache_status(Some(&record.models_cache), model_count),
            None => cache_status(None, None),
        }
    }

    /// `serializeUpstreamBlueprint`. It has no hue: the dashboard picks one that
    /// no other upstream has.
    pub fn blueprint(&self, vendor: &dyn UpstreamControlPlane) -> anyhow::Result<Map<String, Value>> {
        let Serialized { config, state } = vendor.blueprint();
        let mut fields = into_map(json!({
            "id": "",
            "name": "",
            "enabled": false,
            "usage_refresh_interval_minutes": 0,
            "sort_order": 0,
            "created_at": "",
            "updated_at": "",
            "option_overrides": {},
            "option_defaults": self.default_options(vendor.kind())?,
            "disabled_public_model_ids": [],
            "proxy_fallback_list": [],
            "model_prefix": null,
            "kind": vendor.kind(),
            "config": config,
        }));
        if vendor.manual_models_validator().is_some() {
            fields.insert("manual_models".to_owned(), json!([]));
        }
        fields.insert("state".to_owned(), state);
        fields.insert("modelsCache".to_owned(), cache_status(None, None));
        Ok(fields)
    }

    /// `loadCachedModelsForDashboard`: the models that were listed, `null` if
    /// they never were.
    pub fn listed_models(&self, repo: Ctx<'_>, record: &StoredUpstreamRecord) -> anyhow::Result<Value> {
        if self.find(&record.kind).is_none() {
            return Ok(json!([]));
        }
        if record.models_cache.fetched_at.is_none() {
            return Ok(Value::Null);
        }
        if self.runtime.get(&record.kind)?.catalog_mode() == UpstreamCatalogMode::LocalManual {
            return Ok(json!([]));
        }
        let entries = repo.upstream_models();
        let entries = entries.list_by_upstream(&record.id, Some(UpstreamModelSource::Auto))?;
        let models: Vec<_> = entries.iter().map(|entry| ListedModel::new(&entry.model)).collect();
        Ok(serde_json::to_value(models)?)
    }
}

/// `ListedUpstreamModel`: a listed model in the shape of a configured one.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedModel<'m> {
    upstream_model_id: &'m str,
    public_model_id: &'m str,
    kind: ModelKind,
    endpoints: &'m ModelEndpoints,
    #[serde(rename = "display_name", skip_serializing_if = "Option::is_none")]
    display_name: Option<&'m str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limits: Option<ModelLimits>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pricing: Option<&'m ModelPricing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation: Option<&'m GenerationModelInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rerank_target: Option<&'m RerankTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision_target: Option<&'m DecisionTarget>,
    opaque_blob_compatibility_scope: &'m OpaqueBlobCompatibilityScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    option_overrides: Option<&'m UpstreamOptionOverrides>,
}

impl<'m> ListedModel<'m> {
    /// `reshapeModelForDashboard`.
    pub fn new(model: &'m UpstreamModel) -> Self {
        Self {
            upstream_model_id: &model.upstream_model_id,
            public_model_id: &model.id,
            kind: model.kind,
            endpoints: &model.endpoints,
            display_name: model.display_name.as_deref(),
            limits: (model.limits != ModelLimits::default()).then_some(model.limits),
            pricing: model.pricing.as_ref(),
            generation: model.generation.as_ref(),
            rerank_target: model.rerank_target.as_ref(),
            decision_target: model.decision_target.as_ref(),
            opaque_blob_compatibility_scope: &model.opaque_blob_compatibility_scope,
            option_overrides: model.option_overrides.as_ref(),
        }
    }
}
