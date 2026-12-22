//! Port of `gateway/control-plane/src/access-control/check.ts`.

use std::collections::{HashMap, HashSet};

use anyhow::bail;
use floway_gateway_access_control::{
    AccessEvaluation, AccessPermission, AccessPrincipal, AccessRecord, AccessRequirement, AccessResolver, AccessScope,
    permissions_for_scope,
};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::users::User;

/// The rules of an account and of its groups.
pub fn records_of(repo: Ctx<'_>, user_id: i64) -> anyhow::Result<Vec<AccessRecord>> {
    let groups = repo.groups().list_ids_by_user_id(user_id)?;
    let mut principals = vec![AccessPrincipal::User { id: user_id }];
    principals.extend(groups.into_iter().map(|id| AccessPrincipal::Group { id }));
    repo.access_records().list_by_principals(&principals)
}

pub fn load_subject_access_resolver(repo: Ctx<'_>, subject: &User) -> anyhow::Result<AccessResolver> {
    Ok(AccessResolver::new(records_of(repo, subject.id)?)?)
}

/// Whether `subject` may do each of `checks`.
pub fn check_many(
    repo: Ctx<'_>,
    subject: &User,
    checks: &[(AccessScope, AccessRequirement)],
) -> anyhow::Result<Vec<bool>> {
    for (target, requirement) in checks {
        let permission = requirement.permission();
        if !permissions_for_scope(target).contains(&permission) {
            bail!("{} is not valid for {}", permission.name(), target.kind());
        }
    }
    let is_free = |(target, requirement): &(AccessScope, AccessRequirement)| {
        let is_own = matches!(target, AccessScope::User { user_id } if *user_id == subject.id);
        subject.is_admin || (is_own && requirement.permission() == AccessPermission::UserViewStats)
    };
    if checks.iter().all(is_free) {
        return Ok(vec![true; checks.len()]);
    }
    let resolver = load_subject_access_resolver(repo, subject)?;
    let users: HashSet<i64> = checks
        .iter()
        .filter_map(|(target, _)| match target {
            AccessScope::User { user_id } => Some(*user_id),
            _ => None,
        })
        .collect();
    let users: Vec<i64> = users.into_iter().collect();
    let groups: HashMap<i64, Vec<i64>> = repo.groups().list_ids_by_user_ids(&users)?.into_iter().collect();
    let satisfies = |check: &(AccessScope, AccessRequirement)| {
        let (target, requirement) = check;
        let target_groups = match target {
            AccessScope::User { user_id } => groups.get(user_id),
            _ => None,
        };
        let evaluation = AccessEvaluation {
            target_groups: target_groups.into_iter().flatten().copied().collect(),
            subject_user_id: Some(subject.id),
        };
        is_free(check) || resolver.satisfies(target, *requirement, &evaluation)
    };
    Ok(checks.iter().map(satisfies).collect())
}
