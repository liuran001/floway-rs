//! Access records and their scopes. Port of
//! `gateway/access-control/src/types.ts`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AccessPrincipal {
    User { id: i64 },
    Group { id: i64 },
}

impl AccessPrincipal {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::User { .. } => "user",
            Self::Group { .. } => "group",
        }
    }

    pub fn id(&self) -> i64 {
        match self {
            Self::User { id } | Self::Group { id } => *id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ModelPattern {
    Exact { value: String },
    Regex { value: String },
}

impl ModelPattern {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Exact { .. } => "exact",
            Self::Regex { .. } => "regex",
        }
    }

    pub fn value(&self) -> &str {
        match self {
            Self::Exact { value } | Self::Regex { value } => value,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum AccessScope {
    #[serde(rename = "self")]
    OwnAccount,
    #[serde(rename = "upstreams")]
    Upstreams,
    #[serde(rename = "upstream", rename_all = "camelCase")]
    Upstream { upstream_id: String },
    #[serde(rename = "upstreamModel", rename_all = "camelCase")]
    UpstreamModel { upstream_id: String, model: ModelPattern },
    /// The upstreams of a group. Of this server only, like the next: the
    /// TypeScript one refuses a subject's rules if one of them says this.
    #[serde(rename = "upstreamGroup", rename_all = "camelCase")]
    UpstreamGroup { upstream_group_id: String },
    #[serde(rename = "upstreamGroupModel", rename_all = "camelCase")]
    UpstreamGroupModel {
        upstream_group_id: String,
        model: ModelPattern,
    },
    #[serde(rename = "users")]
    Users,
    #[serde(rename = "user", rename_all = "camelCase")]
    User { user_id: i64 },
    #[serde(rename = "groups")]
    Groups,
    #[serde(rename = "group", rename_all = "camelCase")]
    Group { group_id: i64 },
}

impl AccessScope {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::OwnAccount => "self",
            Self::Upstreams => "upstreams",
            Self::Upstream { .. } => "upstream",
            Self::UpstreamModel { .. } => "upstreamModel",
            Self::UpstreamGroup { .. } => "upstreamGroup",
            Self::UpstreamGroupModel { .. } => "upstreamGroupModel",
            Self::Users => "users",
            Self::User { .. } => "user",
            Self::Groups => "groups",
            Self::Group { .. } => "group",
        }
    }

    /// The models of an upstream or of a group that a rule is about.
    pub fn model(&self) -> Option<&ModelPattern> {
        match self {
            Self::UpstreamModel { model, .. } | Self::UpstreamGroupModel { model, .. } => Some(model),
            _ => None,
        }
    }

    /// The upstream group a rule is about.
    pub fn upstream_group_id(&self) -> Option<&str> {
        match self {
            Self::UpstreamGroup { upstream_group_id } | Self::UpstreamGroupModel { upstream_group_id, .. } => {
                Some(upstream_group_id)
            }
            _ => None,
        }
    }

    /// Whether both are about models of the same upstream or of the same group,
    /// whose rules are tried in the order that an operator gives them.
    pub fn is_ordered_with(&self, other: &Self) -> bool {
        self.model().is_some()
            && other.model().is_some()
            && access_scope_order_group(self) == access_scope_order_group(other)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpstreamEditLevel {
    Off,
    Models,
    Full,
}

impl UpstreamEditLevel {
    /// `upstreamEditLevelRank`.
    pub fn rank(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Models => 1,
            Self::Full => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccessPermission {
    ModelUse,
    UpstreamView,
    UpstreamEdit,
    /// To add upstreams to a group. Apart from `UpstreamEdit`: neither comes
    /// with the other. Of this server only, as the scope it is for.
    UpstreamCreate,
    UserViewStats,
    PermissionView,
}

/// `ACCESS_PERMISSIONS`, in declaration order.
pub const ACCESS_PERMISSIONS: [AccessPermission; 6] = [
    AccessPermission::ModelUse,
    AccessPermission::UpstreamView,
    AccessPermission::UpstreamEdit,
    AccessPermission::UpstreamCreate,
    AccessPermission::UserViewStats,
    AccessPermission::PermissionView,
];

impl AccessPermission {
    pub fn name(self) -> &'static str {
        match self {
            Self::ModelUse => "Model.Use",
            Self::UpstreamView => "Upstream.View",
            Self::UpstreamEdit => "Upstream.Edit",
            Self::UpstreamCreate => "Upstream.Create",
            Self::UserViewStats => "User.ViewStats",
            Self::PermissionView => "Permission.View",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        ACCESS_PERMISSIONS.into_iter().find(|p| p.name() == name)
    }

    /// `groupRuleAppliesToMembers`: membership scopes describe their members
    /// as users; only user stats visibility follows that relation.
    pub fn group_rule_applies_to_members(self) -> bool {
        self == Self::UserViewStats
    }
}

/// One permission's value: a flag, or the `Upstream.Edit` level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessValue {
    Flag(bool),
    Edit(UpstreamEditLevel),
}

impl AccessValue {
    pub fn rank(self) -> u8 {
        match self {
            Self::Flag(flag) => u8::from(flag),
            Self::Edit(level) => level.rank(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessValues {
    #[serde(rename = "Model.Use", default, skip_serializing_if = "Option::is_none")]
    pub model_use: Option<bool>,
    #[serde(rename = "Upstream.View", default, skip_serializing_if = "Option::is_none")]
    pub upstream_view: Option<bool>,
    #[serde(rename = "Upstream.Edit", default, skip_serializing_if = "Option::is_none")]
    pub upstream_edit: Option<UpstreamEditLevel>,
    #[serde(rename = "Upstream.Create", default, skip_serializing_if = "Option::is_none")]
    pub upstream_create: Option<bool>,
    #[serde(rename = "User.ViewStats", default, skip_serializing_if = "Option::is_none")]
    pub user_view_stats: Option<bool>,
    #[serde(rename = "Permission.View", default, skip_serializing_if = "Option::is_none")]
    pub permission_view: Option<bool>,
}

impl AccessValues {
    pub fn get(&self, permission: AccessPermission) -> Option<AccessValue> {
        match permission {
            AccessPermission::ModelUse => self.model_use.map(AccessValue::Flag),
            AccessPermission::UpstreamView => self.upstream_view.map(AccessValue::Flag),
            AccessPermission::UpstreamEdit => self.upstream_edit.map(AccessValue::Edit),
            AccessPermission::UpstreamCreate => self.upstream_create.map(AccessValue::Flag),
            AccessPermission::UserViewStats => self.user_view_stats.map(AccessValue::Flag),
            AccessPermission::PermissionView => self.permission_view.map(AccessValue::Flag),
        }
    }

    pub fn set(&mut self, permission: AccessPermission, value: AccessValue) {
        match (permission, value) {
            (AccessPermission::ModelUse, AccessValue::Flag(v)) => self.model_use = Some(v),
            (AccessPermission::UpstreamView, AccessValue::Flag(v)) => self.upstream_view = Some(v),
            (AccessPermission::UpstreamEdit, AccessValue::Edit(v)) => self.upstream_edit = Some(v),
            (AccessPermission::UpstreamCreate, AccessValue::Flag(v)) => self.upstream_create = Some(v),
            (AccessPermission::UserViewStats, AccessValue::Flag(v)) => self.user_view_stats = Some(v),
            (AccessPermission::PermissionView, AccessValue::Flag(v)) => self.permission_view = Some(v),
            (permission, value) => panic!("{} cannot hold {value:?}", permission.name()),
        }
    }

    /// The set permissions in declaration order, as `Object.entries` walks an
    /// object built in schema order.
    pub fn entries(&self) -> Vec<(AccessPermission, AccessValue)> {
        ACCESS_PERMISSIONS
            .into_iter()
            .filter_map(|p| self.get(p).map(|v| (p, v)))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessRecord {
    pub id: i64,
    pub principal: AccessPrincipal,
    pub scope: AccessScope,
    pub sort_order: i64,
    pub values: AccessValues,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessRecordInput {
    pub principal: AccessPrincipal,
    pub scope: AccessScope,
    pub sort_order: i64,
    pub values: AccessValues,
}

impl AccessRecord {
    pub fn input(&self) -> AccessRecordInput {
        AccessRecordInput {
            principal: self.principal.clone(),
            scope: self.scope.clone(),
            sort_order: self.sort_order,
            values: self.values.clone(),
        }
    }
}

/// `AccessRecordConflictError`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct AccessRecordConflictError(pub String);

/// A `validateAccessRecordInput` failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidAccessRecord(pub String);

pub fn same_model_order_boundary(left: &AccessRecordInput, right: &AccessRecordInput) -> bool {
    left.principal == right.principal && left.scope.is_ordered_with(&right.scope)
}

fn json_key(parts: &[Value]) -> String {
    serde_json::to_string(parts).expect("JSON key serializes")
}

pub fn access_scope_key(scope: &AccessScope) -> String {
    match scope {
        AccessScope::Upstream { upstream_id } => json_key(&[scope.kind().into(), upstream_id.as_str().into()]),
        AccessScope::UpstreamModel { upstream_id, model } => json_key(&[
            scope.kind().into(),
            upstream_id.as_str().into(),
            model.kind().into(),
            model.value().into(),
        ]),
        AccessScope::UpstreamGroup { upstream_group_id } => {
            json_key(&[scope.kind().into(), upstream_group_id.as_str().into()])
        }
        AccessScope::UpstreamGroupModel {
            upstream_group_id,
            model,
        } => json_key(&[
            scope.kind().into(),
            upstream_group_id.as_str().into(),
            model.kind().into(),
            model.value().into(),
        ]),
        AccessScope::User { user_id } => json_key(&[scope.kind().into(), (*user_id).into()]),
        AccessScope::Group { group_id } => json_key(&[scope.kind().into(), (*group_id).into()]),
        AccessScope::OwnAccount | AccessScope::Upstreams | AccessScope::Users | AccessScope::Groups => {
            scope.kind().to_owned()
        }
    }
}

/// `canonicalAccessScope`: the typed scope carries no extra fields, so this is
/// the identity; kept for call-site parity.
pub fn canonical_access_scope(scope: &AccessScope) -> AccessScope {
    scope.clone()
}

pub fn access_scope_depth(scope: &AccessScope) -> u8 {
    match scope {
        AccessScope::OwnAccount => 4,
        AccessScope::Upstreams | AccessScope::Users | AccessScope::Groups => 1,
        AccessScope::Upstream { .. }
        | AccessScope::UpstreamGroup { .. }
        | AccessScope::User { .. }
        | AccessScope::Group { .. } => 2,
        AccessScope::UpstreamModel { .. } | AccessScope::UpstreamGroupModel { .. } => 3,
    }
}

pub fn access_scope_order_group(scope: &AccessScope) -> String {
    match scope {
        AccessScope::OwnAccount => "self".to_owned(),
        AccessScope::Upstreams | AccessScope::Upstream { .. } | AccessScope::UpstreamGroup { .. } => {
            "upstream".to_owned()
        }
        AccessScope::UpstreamGroupModel { upstream_group_id, .. } => format!("upstreamGroup:{upstream_group_id}"),
        AccessScope::UpstreamModel { upstream_id, .. } => format!("upstream:{upstream_id}"),
        AccessScope::Users | AccessScope::User { .. } => "user".to_owned(),
        AccessScope::Groups | AccessScope::Group { .. } => "group".to_owned(),
    }
}

pub fn permissions_for_scope(scope: &AccessScope) -> &'static [AccessPermission] {
    use AccessPermission::*;
    match scope {
        AccessScope::OwnAccount => &[PermissionView],
        AccessScope::Upstreams | AccessScope::Upstream { .. } => &[ModelUse, UpstreamView, UpstreamEdit],
        AccessScope::UpstreamGroup { .. } => &[ModelUse, UpstreamView, UpstreamEdit, UpstreamCreate],
        AccessScope::UpstreamModel { .. } | AccessScope::UpstreamGroupModel { .. } => &[ModelUse],
        AccessScope::Users | AccessScope::User { .. } | AccessScope::Group { .. } => &[UserViewStats, PermissionView],
        AccessScope::Groups => &[PermissionView],
    }
}

pub fn administrator_access_values(scope: &AccessScope) -> AccessValues {
    let mut values = AccessValues::default();
    for &permission in permissions_for_scope(scope) {
        let value = if permission == AccessPermission::UpstreamEdit {
            AccessValue::Edit(UpstreamEditLevel::Full)
        } else {
            AccessValue::Flag(true)
        };
        values.set(permission, value);
    }
    values
}

/// `AccessRequirement`: a permission, with the minimum level for `Upstream.Edit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessRequirement {
    Flag(AccessPermission),
    Edit(UpstreamEditLevel),
}

impl AccessRequirement {
    pub fn permission(self) -> AccessPermission {
        match self {
            Self::Flag(p) => p,
            Self::Edit(_) => AccessPermission::UpstreamEdit,
        }
    }
}

pub fn access_value_satisfied(value: Option<AccessValue>, requirement: AccessRequirement) -> bool {
    match (value, requirement) {
        (None, _) => false,
        (Some(AccessValue::Edit(level)), AccessRequirement::Edit(min)) => level.rank() >= min.rank(),
        (Some(AccessValue::Flag(flag)), AccessRequirement::Flag(_)) => flag,
        _ => false,
    }
}

/// `new RegExp(pattern)` with no flags.
pub fn compile_model_regex(pattern: &str) -> Result<regress::Regex, InvalidAccessRecord> {
    regress::Regex::new(pattern)
        .map_err(|e| InvalidAccessRecord(format!("Invalid regular expression: /{pattern}/: {e}")))
}

fn validate_common(
    scope: &AccessScope,
    sort_order: f64,
    entries: &[(String, Value)],
) -> Result<(), InvalidAccessRecord> {
    let fail = |message: String| Err(InvalidAccessRecord(message));
    if sort_order.fract() != 0.0 || !sort_order.is_finite() || sort_order < 0.0 {
        return fail("Access record sortOrder must be a nonnegative integer".to_owned());
    }
    let allowed = permissions_for_scope(scope);
    if entries.is_empty() {
        return fail("Access record must set at least one permission".to_owned());
    }
    for (name, value) in entries {
        let permission = AccessPermission::from_name(name).filter(|p| allowed.contains(p));
        let Some(permission) = permission else {
            return fail(format!("{name} is not valid for {}", scope.kind()));
        };
        if permission == AccessPermission::UpstreamEdit {
            if !matches!(value.as_str(), Some("off" | "models" | "full")) {
                return fail("Upstream.Edit must be off, models, or full".to_owned());
            }
        } else if !value.is_boolean() {
            return fail(format!("{name} must be a boolean"));
        }
    }
    if let Some(model) = scope.model() {
        if model.value().is_empty() {
            return fail("Model pattern must not be empty".to_owned());
        }
        if let ModelPattern::Regex { value } = model {
            compile_model_regex(value)?;
        }
    }
    Ok(())
}

/// `validateAccessRecordInput` for a typed input.
pub fn validate_access_record_input(input: &AccessRecordInput) -> Result<(), InvalidAccessRecord> {
    let Value::Object(values) = serde_json::to_value(&input.values).expect("values serialize") else {
        unreachable!("AccessValues serializes to an object");
    };
    let entries: Vec<(String, Value)> = values.into_iter().collect();
    validate_common(&input.scope, input.sort_order as f64, &entries)
}

/// Parses and validates a stored record's values object, as
/// `validateAccessRecordInput` sees a `JSON.parse` result.
pub fn parse_access_values(
    scope: &AccessScope,
    sort_order: i64,
    values: &Map<String, Value>,
) -> Result<AccessValues, InvalidAccessRecord> {
    let entries: Vec<(String, Value)> = values.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    validate_common(scope, sort_order as f64, &entries)?;
    Ok(serde_json::from_value(Value::Object(values.clone())).expect("validated values deserialize"))
}
