//! What an account may do that is under another one: what its own rules allow
//! and those of everyone above it do too. Of this server only.
//!
//! The rights over upstreams and models are capped so; what a rule says of
//! users and groups counts as it stands.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::resolution::{AccessEvaluation, AccessResolution, AccessResolver, ModelUsePlan};
use crate::types::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelLimitMode {
    Only,
    Except,
}

/// Which models an account may use of those that it otherwise might, by the
/// ids they are addressed by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelLimit {
    pub mode: ModelLimitMode,
    pub models: Vec<String>,
}

impl ModelLimit {
    pub fn admits(&self, model_id: &str) -> bool {
        let is_named = self.models.iter().any(|model| model == model_id);
        is_named == (self.mode == ModelLimitMode::Only)
    }
}

/// One account of the line, by itself.
pub struct AuthorityLevel {
    /// `None` for a group, whose members differ in the rest.
    pub user_id: Option<i64>,
    pub resolver: AccessResolver,
    /// What is within one of them is allowed, `None` being no limit. Empty for
    /// an account that nobody limits.
    pub limits: Vec<Option<ModelLimit>>,
}

impl AuthorityLevel {
    fn admits(&self, scope: &AccessScope) -> bool {
        let AccessScope::UpstreamModel {
            model: ModelPattern::Exact { value },
            ..
        } = scope
        else {
            return true;
        };
        let admits = |limit: &Option<ModelLimit>| limit.as_ref().is_none_or(|limit| limit.admits(value));
        self.limits.is_empty() || self.limits.iter().any(admits)
    }

    fn evaluation(&self) -> AccessEvaluation {
        AccessEvaluation {
            target_groups: HashSet::new(),
            subject_user_id: self.user_id,
        }
    }
}

/// Who keeps an account from what its own rules allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cap {
    /// The limit set for the account itself, or for its group.
    Limit,
    /// The rights of an account above it.
    Sponsor(i64),
}

/// An account, or a group with an owner, and those above it, the nearest first.
/// The line ends below an administrator.
pub struct Authority(pub Vec<AuthorityLevel>);

const fn is_capped(permission: AccessPermission) -> bool {
    matches!(
        permission,
        AccessPermission::ModelUse
            | AccessPermission::UpstreamView
            | AccessPermission::UpstreamEdit
            | AccessPermission::UpstreamCreate
    )
}

impl Authority {
    fn own(&self) -> &AuthorityLevel {
        &self.0[0]
    }

    pub fn satisfies(&self, scope: &AccessScope, requirement: AccessRequirement, target_groups: HashSet<i64>) -> bool {
        let own = self.own();
        let evaluation = AccessEvaluation {
            target_groups,
            ..own.evaluation()
        };
        if !own.resolver.satisfies(scope, requirement, &evaluation) {
            return false;
        }
        let permission = requirement.permission();
        if !is_capped(permission) {
            return true;
        }
        if permission == AccessPermission::ModelUse && !self.0.iter().all(|level| level.admits(scope)) {
            return false;
        }
        let mut above = self.0[1..].iter();
        above.all(|level| level.resolver.satisfies(scope, requirement, &level.evaluation()))
    }

    /// Narrows the upstreams a model request need look at. What it leaves in
    /// may still be denied by those above.
    pub fn plan_model_use(&self) -> ModelUsePlan {
        let own = self.own();
        own.resolver.plan_model_use(&own.evaluation())
    }

    /// Whether the plan says too little and each model has to be asked about.
    pub fn narrows_models(&self) -> bool {
        self.0.len() > 1 || !self.own().limits.is_empty()
    }

    /// What the rules say, and who holds it back.
    pub fn resolve(
        &self,
        scope: &AccessScope,
        evaluation: &AccessEvaluation,
    ) -> (AccessResolution, Vec<(AccessPermission, Cap)>) {
        let mut resolution = self.own().resolver.resolve(scope, evaluation);
        let mut caps = Vec::new();
        for (permission, _) in resolution.values.entries() {
            if !is_capped(permission) {
                continue;
            }
            let mut cap = |value: AccessValue, by: Cap| {
                let known = resolution.values.get(permission).expect("one of the entries");
                if value.rank() < known.rank() {
                    resolution.values.set(permission, value);
                    caps.retain(|(capped, _)| *capped != permission);
                    caps.push((permission, by));
                }
            };
            for (above, level) in self.0.iter().enumerate() {
                let by = |own: Cap| match level.user_id {
                    Some(user_id) if above > 0 => Cap::Sponsor(user_id),
                    _ => own,
                };
                if permission == AccessPermission::ModelUse && !level.admits(scope) {
                    cap(AccessValue::Flag(false), by(Cap::Limit));
                }
                if above > 0 {
                    let values = level.resolver.resolve(scope, &level.evaluation()).values;
                    if let Some(value) = values.get(permission) {
                        cap(value, by(Cap::Limit));
                    }
                }
            }
        }
        (resolution, caps)
    }
}
