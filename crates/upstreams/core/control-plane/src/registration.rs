//! What a vendor contributes to the control plane. Port of
//! `upstreams/core/control-plane/src/registration.ts`.

use std::sync::Arc;

use anyhow::Result;
use floway_schema::{Shape, object, one_of};
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::model_config::UpstreamModelConfig;
use floway_upstream_shared::record::UpstreamRecord;
use serde_json::{Map, Value};

use crate::actions::Action;
use crate::schemas::upstream_base_fields;

/// Whether what is shown of an upstream holds its credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Secrets {
    Hidden,
    Shown,
}

/// The parts of an upstream that only its vendor can read, as the dashboard
/// gets them.
#[derive(Debug, Clone, PartialEq)]
pub struct Serialized {
    pub config: Value,
    pub state: Value,
}

pub type ManualModelsValidator = fn(Option<&Value>) -> Result<Vec<UpstreamModelConfig>, ValidationError>;

/// `UpstreamControlPlaneRegistration`.
pub trait UpstreamControlPlane: Send + Sync {
    fn kind(&self) -> &'static str;

    /// `createBodyFields`: what a new upstream states besides what all do.
    fn create_fields(&self) -> Shape;

    /// The configuration as it is stored.
    fn normalize_config(&self, record: &UpstreamRecord) -> Result<Value>;

    /// Likewise of an upstream from a backup.
    fn normalize_import_config(&self, record: &UpstreamRecord) -> Result<Value> {
        self.normalize_config(record)
    }

    fn merge_config_patch(&self, existing: &UpstreamRecord, patch: &Map<String, Value>) -> Result<Value> {
        Ok(merged(&existing.config, patch))
    }

    /// The state a new upstream begins with.
    fn validate_create_state(&self, _state: Option<Value>) -> Result<Value> {
        Ok(Value::Null)
    }

    /// The state of an upstream from a backup.
    fn normalize_import_state(&self, _state: Option<&Value>) -> Result<Value> {
        Ok(Value::Null)
    }

    /// Whether the state still belongs to an upstream whose configuration
    /// becomes `next`.
    fn state_survives_config_change(&self, _previous: &Value, _next: &Value) -> Result<bool> {
        Ok(true)
    }

    /// What of a configuration several upstreams may have in common, without
    /// anything of the account. An edit with it leaves an upstream with just
    /// that. `None` for a vendor whose configuration is the account. Of this
    /// server only.
    fn shared_config(&self, _config: &Map<String, Value>) -> Option<Map<String, Value>> {
        None
    }

    /// `None` for a vendor whose models are not configured by hand.
    fn manual_models_validator(&self) -> Option<ManualModelsValidator> {
        None
    }

    /// Whether the models stated by hand go with the configuration, which is
    /// normalized. Of this server only.
    fn check_manual_models(&self, _config: &Value, _manual_models: &[UpstreamModelConfig]) -> Result<()> {
        Ok(())
    }

    /// `serializeRedacted` and `serializeFull`.
    fn serialize(&self, record: &UpstreamRecord, secrets: Secrets) -> Result<Serialized>;

    /// `serializeBlueprint`: what the form for a new upstream begins with.
    fn blueprint(&self) -> Serialized;

    /// `projectResponse`: fields of the upstream beside its configuration and
    /// state, for those who may see its quota.
    fn project_quota(&self, _record: &UpstreamRecord) -> Result<Map<String, Value>> {
        Ok(Map::new())
    }

    /// The routes under `/api/upstreams/<kind>`.
    fn actions(&self) -> Vec<Action> {
        Vec::new()
    }
}

/// `config` with the fields of `patch` in place of its own.
pub fn merged(config: &Value, patch: &Map<String, Value>) -> Value {
    let mut config = config.as_object().cloned().unwrap_or_default();
    for (key, value) in patch {
        config.insert(key.clone(), value.clone());
    }
    config.into()
}

/// The `fields` of `config`.
pub fn picked(config: &Map<String, Value>, fields: &[&str]) -> Map<String, Value> {
    let known = fields.iter().filter_map(|field| config.get_key_value(*field));
    known.map(|(field, value)| (field.clone(), value.clone())).collect()
}

/// `hasSecret`.
pub fn has_secret(secret: &str) -> bool {
    !secret.is_empty()
}

/// `statelessUpstream`: the state of an upstream that has none.
pub fn stateless(record: &UpstreamRecord) -> Result<Value> {
    if !record.state.is_null() {
        anyhow::bail!("Upstream {} ({}) must not carry runtime state", record.id, record.kind);
    }
    Ok(Value::Null)
}

/// `UpstreamControlPlaneRegistry`.
#[derive(Clone)]
pub struct UpstreamControlPlanes(Arc<[Arc<dyn UpstreamControlPlane>]>);

impl UpstreamControlPlanes {
    pub fn new(vendors: Vec<Arc<dyn UpstreamControlPlane>>) -> Self {
        Self(vendors.into())
    }

    pub fn find(&self, kind: &str) -> Option<&dyn UpstreamControlPlane> {
        self.iter().find(|vendor| vendor.kind() == kind)
    }

    pub fn iter(&self) -> impl Iterator<Item = &dyn UpstreamControlPlane> {
        self.0.iter().map(|vendor| &**vendor)
    }

    /// What is said of a kind that is none of these.
    pub fn unknown_kind(&self) -> String {
        let kinds: Vec<_> = self.iter().map(UpstreamControlPlane::kind).collect();
        format!("kind must be one of: {}", kinds.join(", "))
    }

    /// `validateCreateUpstreamBody`.
    pub fn validate_create_body(&self, body: Value) -> Result<Value, String> {
        if !body.is_object() {
            return Err("Request body must be a JSON object".to_owned());
        }
        let vendor = body
            .get("kind")
            .and_then(Value::as_str)
            .and_then(|kind| self.find(kind));
        let vendor = vendor.ok_or_else(|| self.unknown_kind())?;
        let mut shape = vec![("kind", one_of(&[vendor.kind()]))];
        shape.extend(upstream_base_fields());
        shape.extend(vendor.create_fields());
        let checked = object(shape).parse(Some(body)).map_err(|issue| issue.message)?;
        Ok(checked.unwrap_or_default())
    }
}
