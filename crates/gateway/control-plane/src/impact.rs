//! What a change of rules, groups or accounts does to who may use what, told to
//! the administrator before it is made. Of this server only.
//!
//! A request with the header `x-floway-impact: preview` runs, is answered with
//! what it changed and leaves nothing behind. One with the `digest` of such an
//! answer goes through only if it still does the same.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::request::Parts;
use floway_gateway_access_control::{
    AccessEvaluation, AccessPermission, AccessRequirement, AccessScope, Authority, ModelPattern,
};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::users::User;
use floway_gateway_runtime::header_text;
use floway_platform::sha256_hex;
use serde::Serialize;
use serde_json::json;

use crate::delegation::is_offered;
use crate::http::{Fault, atomically};

const HEADER: &str = "x-floway-impact";
const PREVIEW: &str = "preview";

/// Whether a request asks about the impact of what it does.
pub struct Impact(Option<String>);

impl<S: Send + Sync> FromRequestParts<S> for Impact {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(header_text(&parts.headers, HEADER)))
    }
}

impl Impact {
    /// Runs `f`, which must do nothing outside the database.
    pub fn watch<T>(&self, repo: Ctx<'_>, f: impl FnOnce() -> Result<T, Fault>) -> Result<T, Fault> {
        let Some(asked) = &self.0 else {
            return atomically(repo, f);
        };
        atomically(repo, || {
            let catalog = Catalog::load(repo)?;
            let before = Picture::take(repo, &catalog)?;
            let done = f()?;
            let after = Picture::take(repo, &catalog)?;
            let changes = compare(repo, &catalog, &before, &after)?;
            let digest = sha256_hex(&serde_json::to_vec(&changes)?);
            if *asked == digest {
                return Ok(done);
            }
            let mut told = json!({ "impact": changes });
            told["impact"]["digest"] = digest.into();
            if asked == PREVIEW {
                return Err(Fault::Refused(StatusCode::OK, told));
            }
            told["code"] = "impact_changed".into();
            told["error"] = "What this would change is no longer what was shown. Look at it again.".into();
            Err(Fault::Refused(StatusCode::CONFLICT, told))
        })
    }
}

/// The upstreams that are enabled, and the ids that their models have in
/// requests. Both pictures speak of the same ones, so that an edit of models is
/// not taken for one of rights.
struct Catalog(Vec<CatalogUpstream>);

struct CatalogUpstream {
    id: String,
    name: String,
    /// Empty where the models are not known.
    models: Vec<String>,
}

impl Catalog {
    fn load(repo: Ctx<'_>) -> anyhow::Result<Self> {
        let mut upstreams = repo.upstreams().list_meta()?;
        upstreams.retain(|upstream| upstream.enabled);
        let ids: Vec<String> = upstreams.iter().map(|upstream| upstream.id.clone()).collect();
        let mut models: HashMap<String, BTreeSet<String>> = HashMap::new();
        for entry in repo.upstream_models().list_addressable_ids_for_upstreams(&ids)? {
            models
                .entry(entry.upstream_id)
                .or_default()
                .insert(entry.addressable_id);
        }
        let upstreams = upstreams.into_iter().map(|upstream| CatalogUpstream {
            models: models.remove(&upstream.id).unwrap_or_default().into_iter().collect(),
            id: upstream.id,
            name: upstream.name,
        });
        Ok(Self(upstreams.collect()))
    }
}

/// What someone may do with an upstream.
#[derive(Clone, Default, PartialEq, Eq)]
struct Reach {
    /// The places of the models in `CatalogUpstream::models`. The first stands
    /// for the whole upstream where its models are not known.
    models: BTreeSet<usize>,
    can_view: bool,
    edit_level: u8,
}

impl Reach {
    fn all(upstream: &CatalogUpstream) -> Self {
        Self {
            models: (0..upstream.models.len().max(1)).collect(),
            can_view: true,
            edit_level: 2,
        }
    }
}

/// For each upstream of the catalog.
type Reaches = Vec<Reach>;

fn reaches(catalog: &Catalog, authority: &Authority) -> Reaches {
    let plan = authority.plan_model_use();
    let evaluation = AccessEvaluation {
        target_groups: HashSet::new(),
        subject_user_id: authority.0[0].user_id,
    };
    let reach = |upstream: &CatalogUpstream| {
        let scope = AccessScope::Upstream {
            upstream_id: upstream.id.clone(),
        };
        let values = authority.resolve(&scope, &evaluation).0.values;
        let differ = authority.narrows_models() || plan.upstreams_with_model_rules.contains(&upstream.id);
        let may_use = |model: &String| {
            let scope = AccessScope::UpstreamModel {
                upstream_id: upstream.id.clone(),
                model: ModelPattern::Exact { value: model.clone() },
            };
            let requirement = AccessRequirement::Flag(AccessPermission::ModelUse);
            authority.satisfies(&scope, requirement, HashSet::new())
        };
        let models = upstream.models.iter().enumerate();
        let models = match values.model_use == Some(true) {
            _ if differ && !upstream.models.is_empty() => {
                models.filter(|(_, model)| may_use(model)).map(|(at, _)| at).collect()
            }
            true => Reach::all(upstream).models,
            false => BTreeSet::new(),
        };
        Reach {
            models,
            can_view: values.upstream_view == Some(true),
            edit_level: values.upstream_edit.map_or(0, |level| level.rank()),
        }
    };
    catalog.0.iter().map(reach).collect()
}

/// The ids of all models that `user` may use, for a choice among them.
pub fn usable_models(repo: Ctx<'_>, user: &User) -> anyhow::Result<BTreeSet<String>> {
    let catalog = Catalog::load(repo)?;
    let reaches = match user.is_admin {
        true => catalog.0.iter().map(Reach::all).collect(),
        false => reaches(&catalog, &repo.delegation().authority(user.id)?),
    };
    let models = catalog.0.iter().zip(&reaches).flat_map(|(upstream, reach)| {
        let models = reach.models.iter();
        models.filter_map(|at| upstream.models.get(*at).cloned())
    });
    Ok(models.collect())
}

struct PicturedUser {
    username: String,
    is_enabled: bool,
    reaches: Reaches,
}

struct PicturedGroup {
    name: String,
    owner_id: i64,
    reaches: Reaches,
}

/// Who may do what at one time.
struct Picture {
    users: BTreeMap<i64, PicturedUser>,
    /// Those that accounts keep.
    groups: BTreeMap<i64, PicturedGroup>,
    /// The codes of accounts that someone can register with, and whose they are.
    codes: BTreeMap<String, i64>,
}

impl Picture {
    fn take(repo: Ctx<'_>, catalog: &Catalog) -> anyhow::Result<Self> {
        let delegation = repo.delegation();
        let mut users = BTreeMap::new();
        for user in repo.users().list()? {
            let is_enabled = user.enabled != Some(false);
            let reaches = match (is_enabled, user.is_admin) {
                (false, _) => vec![Reach::default(); catalog.0.len()],
                (true, true) => catalog.0.iter().map(Reach::all).collect(),
                (true, false) => reaches(catalog, &delegation.authority(user.id)?),
            };
            let pictured = PicturedUser {
                username: user.username,
                is_enabled,
                reaches,
            };
            users.insert(user.id, pictured);
        }
        let names: HashMap<i64, String> = repo.groups().list()?.into_iter().map(|it| (it.id, it.name)).collect();
        let mut groups = BTreeMap::new();
        for owner in delegation.group_owners()? {
            let pictured = PicturedGroup {
                name: names.get(&owner.group_id).cloned().unwrap_or_default(),
                owner_id: owner.owner_id,
                reaches: reaches(catalog, &delegation.authority_of_group(owner.group_id, None)?),
            };
            groups.insert(owner.group_id, pictured);
        }
        let mut codes = BTreeMap::new();
        for code in repo.invitation_codes().list()? {
            if let Some(owner) = code.created_by.filter(|_| code.allows_registration)
                && is_offered(repo, &code)?
            {
                codes.insert(code.code, owner);
            }
        }
        Ok(Self { users, groups, codes })
    }
}

/// What of an upstream someone got or lost.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChangedUpstream {
    id: String,
    name: String,
    /// Empty where the models are not known.
    models: Vec<String>,
    /// How many models of the upstream they may use after the change.
    remaining: usize,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Rights {
    models: Vec<ChangedUpstream>,
    /// The names of the upstreams.
    view: Vec<String>,
    edit: Vec<String>,
}

impl Rights {
    fn is_empty(&self) -> bool {
        self.models.is_empty() && self.view.is_empty() && self.edit.is_empty()
    }
}

/// What `more` has and `less` does not. `after` is one of the two.
fn beyond(catalog: &Catalog, more: &Reaches, less: &Reaches, after: &Reaches) -> Rights {
    let mut rights = Rights::default();
    for (at, upstream) in catalog.0.iter().enumerate() {
        let (more, less) = (&more[at], &less[at]);
        let models: Vec<usize> = more.models.difference(&less.models).copied().collect();
        if !models.is_empty() {
            rights.models.push(ChangedUpstream {
                id: upstream.id.clone(),
                name: upstream.name.clone(),
                models: models
                    .iter()
                    .filter_map(|at| upstream.models.get(*at).cloned())
                    .collect(),
                remaining: after[at].models.len(),
            });
        }
        if more.can_view && !less.can_view {
            rights.view.push(upstream.name.clone());
        }
        if more.edit_level > less.edit_level {
            rights.edit.push(upstream.name.clone());
        }
    }
    rights
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChangedUser {
    id: i64,
    username: String,
    /// The nearest account above it that changes too, if there is one.
    through: Option<i64>,
    disabled: bool,
    enabled: bool,
    lost: Rights,
    gained: Rights,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChangedGroup {
    id: i64,
    name: String,
    owner_id: i64,
    lost: Rights,
    gained: Rights,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LostCode {
    code: String,
    created_by: i64,
}

#[derive(Serialize)]
struct Changes {
    users: Vec<ChangedUser>,
    groups: Vec<ChangedGroup>,
    codes: Vec<LostCode>,
}

fn compare(repo: Ctx<'_>, catalog: &Catalog, before: &Picture, after: &Picture) -> anyhow::Result<Changes> {
    let mut users = Vec::new();
    for (&id, was) in &before.users {
        // One that is deleted may do nothing after that.
        let nothing = PicturedUser {
            username: was.username.clone(),
            is_enabled: false,
            reaches: vec![Reach::default(); catalog.0.len()],
        };
        let is = after.users.get(&id).unwrap_or(&nothing);
        let (disabled, enabled) = (was.is_enabled && !is.is_enabled, !was.is_enabled && is.is_enabled);
        if was.reaches == is.reaches && !disabled && !enabled {
            continue;
        }
        users.push(ChangedUser {
            id,
            username: is.username.clone(),
            through: None,
            disabled,
            enabled,
            // One that is disabled loses everything, which goes without saying.
            lost: match disabled {
                true => Rights::default(),
                false => beyond(catalog, &was.reaches, &is.reaches, &is.reaches),
            },
            gained: match enabled {
                true => Rights::default(),
                false => beyond(catalog, &is.reaches, &was.reaches, &is.reaches),
            },
        });
    }
    let changed: HashSet<i64> = users.iter().map(|user| user.id).collect();
    for user in &mut users {
        let mut above = repo.delegation().above(user.id)?.into_iter();
        user.through = above.find(|id| changed.contains(id));
    }
    let mut groups = Vec::new();
    for (&id, was) in &before.groups {
        let Some(is) = after.groups.get(&id) else { continue };
        let lost = beyond(catalog, &was.reaches, &is.reaches, &is.reaches);
        let gained = beyond(catalog, &is.reaches, &was.reaches, &is.reaches);
        if !lost.is_empty() || !gained.is_empty() {
            groups.push(ChangedGroup {
                id,
                name: is.name.clone(),
                owner_id: is.owner_id,
                lost,
                gained,
            });
        }
    }
    let gone = before.codes.iter().filter(|(code, _)| !after.codes.contains_key(*code));
    let codes = gone.map(|(code, owner)| LostCode {
        code: code.clone(),
        created_by: *owner,
    });
    Ok(Changes {
        users,
        groups,
        codes: codes.collect(),
    })
}
