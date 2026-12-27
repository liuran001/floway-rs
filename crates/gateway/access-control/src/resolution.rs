//! Which rules decide a permission. Ported from
//! `gateway/access-control/src/resolution.ts`.
//!
//! Callers supply only the selected principal's personal and membership rules.
//! Scope wins first, a personal assignment wins within that scope, then group
//! assignments combine by maximum while every contributing group rule stays
//! active. A rule scoped to one group never contributes `Permission.View` to
//! the resolution of a user.
//!
//! This server also has rules about groups of upstreams. A rule about one
//! upstream outranks those of its group, also those about models of the group,
//! so that an upstream can be taken out of what its group is allowed.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::types::*;

/// The group of each upstream that is in one.
pub type UpstreamGroups = HashMap<String, String>;

/// What a resolution knows about its target.
#[derive(Debug, Clone, Default)]
pub struct AccessEvaluation {
    /// The groups the target user belongs to.
    pub target_groups: HashSet<i64>,
    /// The user whose rules these are, when their own account may be the target.
    pub subject_user_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PermissionDecision {
    Effective,
    Overridden { by: Arc<AccessRecord> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecordDecisions {
    pub record_id: i64,
    pub permissions: Vec<(AccessPermission, PermissionDecision)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccessResolution {
    pub values: AccessValues,
    pub records: Vec<Arc<AccessRecord>>,
    pub decisions: Vec<RecordDecisions>,
}

/// What a subject may do with models, by upstream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelUsePlan {
    pub global_allowed: bool,
    pub candidate_upstream_ids: HashSet<String>,
    pub denied_upstream_ids: HashSet<String>,
    pub upstreams_with_model_rules: HashSet<String>,
    pub upstreams_with_model_grants: HashSet<String>,
}

impl ModelUsePlan {
    /// Whether some rule can admit a model of the upstream.
    pub fn admits(&self, upstream_id: &str) -> bool {
        match self.global_allowed {
            true => !self.denied_upstream_ids.contains(upstream_id),
            false => self.candidate_upstream_ids.contains(upstream_id),
        }
    }
}

/// The rules of one scope.
struct Bucket {
    regex: Option<regress::Regex>,
    /// Indices into the resolver's records, in their order.
    rows: Vec<usize>,
}

/// The rules of one principal, indexed by scope.
pub struct AccessResolver {
    records: Vec<Arc<AccessRecord>>,
    buckets: Vec<Bucket>,
    own_account: Option<usize>,
    upstreams: Option<usize>,
    upstream: HashMap<String, usize>,
    /// In the operator's order.
    models: HashMap<String, Vec<usize>>,
    groups_of_upstreams: UpstreamGroups,
    upstream_group: HashMap<String, usize>,
    /// In the operator's order.
    upstream_group_models: HashMap<String, Vec<usize>>,
    users: Option<usize>,
    user: HashMap<i64, usize>,
    groups: Option<usize>,
    group: HashMap<i64, usize>,
}

struct Selection {
    winners: Vec<usize>,
    representative: usize,
    value: AccessValue,
}

impl AccessResolver {
    /// `groups_of_upstreams` is needed only where one of the rules is about a
    /// group of upstreams.
    pub fn new(records: Vec<AccessRecord>, groups_of_upstreams: UpstreamGroups) -> Result<Self, InvalidAccessRecord> {
        let mut resolver = Self {
            records: records.into_iter().map(Arc::new).collect(),
            buckets: Vec::new(),
            own_account: None,
            upstreams: None,
            upstream: HashMap::new(),
            models: HashMap::new(),
            groups_of_upstreams,
            upstream_group: HashMap::new(),
            upstream_group_models: HashMap::new(),
            users: None,
            user: HashMap::new(),
            groups: None,
            group: HashMap::new(),
        };
        for row in 0..resolver.records.len() {
            resolver.file(row)?;
        }
        let Self {
            records,
            buckets,
            models,
            upstream_group_models,
            ..
        } = &mut resolver;
        let least = |bucket: usize, key: fn(&AccessRecord) -> i64| {
            let rows = buckets[bucket].rows.iter();
            rows.map(|&row| key(&records[row])).min()
        };
        for buckets in models.values_mut().chain(upstream_group_models.values_mut()) {
            buckets.sort_by_key(|&bucket| {
                (
                    least(bucket, |record| record.sort_order),
                    least(bucket, |record| record.id),
                )
            });
        }
        Ok(resolver)
    }

    fn file(&mut self, row: usize) -> Result<(), InvalidAccessRecord> {
        let record = self.records[row].clone();
        let known = match &record.scope {
            AccessScope::OwnAccount => self.own_account,
            AccessScope::Upstreams => self.upstreams,
            AccessScope::Upstream { upstream_id } => self.upstream.get(upstream_id).copied(),
            AccessScope::UpstreamModel { upstream_id, model } => {
                let mut buckets = self.models.get(upstream_id).into_iter().flatten().copied();
                buckets.find(|&bucket| self.model(bucket) == model)
            }
            AccessScope::UpstreamGroup { upstream_group_id } => self.upstream_group.get(upstream_group_id).copied(),
            AccessScope::UpstreamGroupModel {
                upstream_group_id,
                model,
            } => {
                let buckets = self.upstream_group_models.get(upstream_group_id);
                let mut buckets = buckets.into_iter().flatten().copied();
                buckets.find(|&bucket| self.model(bucket) == model)
            }
            AccessScope::Users => self.users,
            AccessScope::User { user_id } => self.user.get(user_id).copied(),
            AccessScope::Groups => self.groups,
            AccessScope::Group { group_id } => self.group.get(group_id).copied(),
        };
        if let Some(bucket) = known {
            self.buckets[bucket].rows.push(row);
            return Ok(());
        }
        let bucket = self.buckets.len();
        let regex = match record.scope.model() {
            Some(ModelPattern::Regex { value }) => Some(compile_model_regex(value)?),
            _ => None,
        };
        self.buckets.push(Bucket { regex, rows: vec![row] });
        match &record.scope {
            AccessScope::OwnAccount => self.own_account = Some(bucket),
            AccessScope::Upstreams => self.upstreams = Some(bucket),
            AccessScope::Upstream { upstream_id } => {
                self.upstream.insert(upstream_id.clone(), bucket);
            }
            AccessScope::UpstreamModel { upstream_id, .. } => {
                self.models.entry(upstream_id.clone()).or_default().push(bucket);
            }
            AccessScope::UpstreamGroup { upstream_group_id } => {
                self.upstream_group.insert(upstream_group_id.clone(), bucket);
            }
            AccessScope::UpstreamGroupModel { upstream_group_id, .. } => {
                let buckets = self.upstream_group_models.entry(upstream_group_id.clone());
                buckets.or_default().push(bucket);
            }
            AccessScope::Users => self.users = Some(bucket),
            AccessScope::User { user_id } => {
                self.user.insert(*user_id, bucket);
            }
            AccessScope::Groups => self.groups = Some(bucket),
            AccessScope::Group { group_id } => {
                self.group.insert(*group_id, bucket);
            }
        }
        Ok(())
    }

    fn model(&self, bucket: usize) -> &ModelPattern {
        let scope = &self.records[self.buckets[bucket].rows[0]].scope;
        scope.model().expect("a model bucket holds rules about models")
    }

    /// Those of `buckets` whose pattern speaks for `model`.
    fn matching<'b>(
        &'b self,
        buckets: Option<&'b Vec<usize>>,
        model: &'b ModelPattern,
    ) -> impl Iterator<Item = usize> + 'b {
        let buckets = buckets.into_iter().flatten().copied();
        buckets.filter(move |&bucket| match model {
            ModelPattern::Regex { .. } => self.model(bucket) == model,
            ModelPattern::Exact { value } => match &self.buckets[bucket].regex {
                Some(regex) => regex.find(value).is_some(),
                None => self.model(bucket) == model,
            },
        })
    }

    /// The buckets that speak for a target, the strongest first. A concrete
    /// user outranks membership scopes; exact model ids and patterns share one
    /// level the operator orders.
    fn candidates(&self, scope: &AccessScope, evaluation: &AccessEvaluation) -> Vec<usize> {
        match scope {
            AccessScope::OwnAccount => unreachable!("one's own account is resolved as a user"),
            AccessScope::Upstreams => self.upstreams.into_iter().collect(),
            AccessScope::Users => self.users.into_iter().collect(),
            AccessScope::Groups => self.groups.into_iter().collect(),
            AccessScope::Upstream { upstream_id } => {
                let upstream = self.upstream.get(upstream_id).copied();
                let group = self.groups_of_upstreams.get(upstream_id);
                let group = group.and_then(|group| self.upstream_group.get(group).copied());
                upstream.into_iter().chain(group).chain(self.upstreams).collect()
            }
            AccessScope::UpstreamModel { upstream_id, model } => {
                let models = self.matching(self.models.get(upstream_id), model);
                let models = models.chain(self.upstream.get(upstream_id).copied());
                let Some(group) = self.groups_of_upstreams.get(upstream_id) else {
                    return models.chain(self.upstreams).collect();
                };
                let of_group = self.matching(self.upstream_group_models.get(group), model);
                let of_group = of_group.chain(self.upstream_group.get(group).copied());
                models.chain(of_group).chain(self.upstreams).collect()
            }
            AccessScope::UpstreamGroup { upstream_group_id } => {
                let group = self.upstream_group.get(upstream_group_id).copied();
                group.into_iter().chain(self.upstreams).collect()
            }
            AccessScope::UpstreamGroupModel {
                upstream_group_id,
                model,
            } => {
                let models = self.matching(self.upstream_group_models.get(upstream_group_id), model);
                let group = self.upstream_group.get(upstream_group_id).copied();
                models.chain(group).chain(self.upstreams).collect()
            }
            AccessScope::Group { group_id } => {
                let group = self.group.get(group_id).copied();
                group.into_iter().chain(self.groups).collect()
            }
            AccessScope::User { user_id } => {
                let own = (evaluation.subject_user_id == Some(*user_id)).then_some(self.own_account);
                let mut groups: Vec<_> = evaluation.target_groups.iter().collect();
                groups.sort();
                let groups = groups.into_iter().filter_map(|id| self.group.get(id).copied());
                let own = own.flatten().into_iter().chain(self.user.get(user_id).copied());
                own.chain(groups).chain(self.users).collect()
            }
        }
    }

    /// Whether a rule about a group says nothing of this permission of a user.
    fn is_silent(
        scope: &AccessScope,
        record: &AccessRecord,
        permission: AccessPermission,
        evaluation: &AccessEvaluation,
    ) -> bool {
        matches!(scope, AccessScope::User { .. })
            && matches!(record.scope, AccessScope::Group { .. })
            && (!permission.group_rule_applies_to_members() || evaluation.target_groups.is_empty())
    }

    fn select(
        &self,
        buckets: &[usize],
        scope: &AccessScope,
        permission: AccessPermission,
        evaluation: &AccessEvaluation,
    ) -> Option<Selection> {
        buckets.iter().find_map(|&bucket| {
            let rows = self.buckets[bucket].rows.iter().filter_map(|&row| {
                let record = &*self.records[row];
                let value = record.values.get(permission)?;
                (!Self::is_silent(scope, record, permission, evaluation)).then_some((row, value))
            });
            let mut rows: Vec<_> = rows.collect();
            let is_personal =
                |&(row, _): &(usize, _)| matches!(self.records[row].principal, AccessPrincipal::User { .. });
            if rows.iter().any(is_personal) {
                rows.retain(is_personal);
            }
            let best = rows
                .iter()
                .copied()
                .reduce(|best, row| if row.1.rank() > best.1.rank() { row } else { best });
            best.map(|(representative, value)| Selection {
                winners: rows.iter().map(|(row, _)| *row).collect(),
                representative,
                value,
            })
        })
    }

    pub fn resolve(&self, scope: &AccessScope, evaluation: &AccessEvaluation) -> AccessResolution {
        let buckets = self.candidates(scope, evaluation);
        let rows = buckets.iter().flat_map(|&bucket| &self.buckets[bucket].rows);
        let mut applicable: Vec<usize> = rows.copied().collect();
        applicable.sort_unstable();
        let mut values = AccessValues::default();
        let mut decisions: Vec<_> = applicable
            .iter()
            .map(|&row| RecordDecisions {
                record_id: self.records[row].id,
                permissions: Vec::new(),
            })
            .collect();
        for &permission in permissions_for_scope(scope) {
            let Some(selection) = self.select(&buckets, scope, permission, evaluation) else {
                let nothing = match permission {
                    AccessPermission::UpstreamEdit => AccessValue::Edit(UpstreamEditLevel::Off),
                    _ => AccessValue::Flag(false),
                };
                values.set(permission, nothing);
                continue;
            };
            values.set(permission, selection.value);
            for (&row, decisions) in applicable.iter().zip(&mut decisions) {
                let record = &self.records[row];
                if record.values.get(permission).is_none() || Self::is_silent(scope, record, permission, evaluation) {
                    continue;
                }
                let decision = if selection.winners.contains(&row) {
                    PermissionDecision::Effective
                } else {
                    PermissionDecision::Overridden {
                        by: self.records[selection.representative].clone(),
                    }
                };
                decisions.permissions.push((permission, decision));
            }
        }
        AccessResolution {
            values,
            records: applicable.iter().map(|&row| self.records[row].clone()).collect(),
            decisions,
        }
    }

    pub fn satisfies(
        &self,
        scope: &AccessScope,
        requirement: AccessRequirement,
        evaluation: &AccessEvaluation,
    ) -> bool {
        let buckets = self.candidates(scope, evaluation);
        self.select(&buckets, scope, requirement.permission(), evaluation)
            .is_some_and(|selection| access_value_satisfied(Some(selection.value), requirement))
    }

    /// Narrows the upstreams a model request need look at.
    pub fn plan_model_use(&self, evaluation: &AccessEvaluation) -> ModelUsePlan {
        let may_use = |scope: &AccessScope| {
            self.satisfies(scope, AccessRequirement::Flag(AccessPermission::ModelUse), evaluation)
        };
        let mut plan = ModelUsePlan {
            global_allowed: may_use(&AccessScope::Upstreams),
            ..ModelUsePlan::default()
        };
        let mut note_models = |upstream_id: &String, buckets: &[usize]| {
            let rows = buckets.iter().flat_map(|&bucket| &self.buckets[bucket].rows);
            let uses: Vec<bool> = rows.filter_map(|&row| self.records[row].values.model_use).collect();
            if !uses.is_empty() {
                plan.upstreams_with_model_rules.insert(upstream_id.clone());
            }
            if uses.contains(&true) {
                plan.upstreams_with_model_grants.insert(upstream_id.clone());
            }
        };
        for (upstream_id, buckets) in &self.models {
            note_models(upstream_id, buckets);
        }
        // What the rules of a group say holds for each of its upstreams.
        let mut spoken_of: HashSet<&String> = self.upstream.keys().collect();
        for (upstream_id, group) in &self.groups_of_upstreams {
            if let Some(buckets) = self.upstream_group_models.get(group) {
                note_models(upstream_id, buckets);
            }
            if self.upstream_group.contains_key(group) {
                spoken_of.insert(upstream_id);
            }
        }
        for upstream_id in spoken_of {
            let is_allowed = may_use(&AccessScope::Upstream {
                upstream_id: upstream_id.clone(),
            });
            if !plan.global_allowed && is_allowed {
                plan.candidate_upstream_ids.insert(upstream_id.clone());
            }
            if plan.global_allowed && !is_allowed && !plan.upstreams_with_model_grants.contains(upstream_id) {
                plan.denied_upstream_ids.insert(upstream_id.clone());
            }
        }
        if !plan.global_allowed {
            let grants = plan.upstreams_with_model_grants.iter().cloned();
            plan.candidate_upstream_ids.extend(grants);
        }
        plan
    }
}

/// What the control plane shows: administrators may do everything, and
/// everyone sees their own statistics.
pub fn resolve_effective_assignments(
    records: Vec<AccessRecord>,
    groups_of_upstreams: UpstreamGroups,
    scope: &AccessScope,
    evaluation: &AccessEvaluation,
    is_admin: bool,
) -> Result<AccessResolution, InvalidAccessRecord> {
    let resolution = AccessResolver::new(records, groups_of_upstreams)?.resolve(scope, evaluation);
    Ok(shown_assignments(resolution, scope, evaluation, is_admin))
}

pub fn shown_assignments(
    mut resolution: AccessResolution,
    scope: &AccessScope,
    evaluation: &AccessEvaluation,
    is_admin: bool,
) -> AccessResolution {
    if is_admin {
        resolution.values = administrator_access_values(scope);
        resolution.decisions = Vec::new();
        return resolution;
    }
    let is_own = matches!(scope, AccessScope::User { user_id } if evaluation.subject_user_id == Some(*user_id));
    if is_own {
        resolution.values.user_view_stats = Some(true);
        for decisions in &mut resolution.decisions {
            let permissions = &mut decisions.permissions;
            permissions.retain(|(permission, _)| *permission != AccessPermission::UserViewStats);
        }
    }
    resolution
}
