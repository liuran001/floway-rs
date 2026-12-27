//! Port of `gateway/control-plane/src/access-control/check.ts`. An account that
//! is under another one may do no more than it, and sees the statistics of
//! those below itself.

use std::collections::{HashMap, HashSet};

use anyhow::bail;
use floway_gateway_access_control::{AccessPermission, AccessRequirement, AccessScope, permissions_for_scope};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::users::User;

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
    let authority = repo.delegation().authority(subject.id)?;
    let asks_for_stats = |(_, requirement): &(AccessScope, AccessRequirement)| {
        requirement.permission() == AccessPermission::UserViewStats
    };
    let below = match checks.iter().any(asks_for_stats) {
        true => repo.delegation().below(subject.id)?,
        false => Vec::new(),
    };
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
        let is_below = matches!(target, AccessScope::User { user_id } if below.contains(user_id));
        let target_groups = target_groups.into_iter().flatten().copied().collect();
        is_free(check)
            || (is_below && asks_for_stats(check))
            || authority.satisfies(target, *requirement, target_groups)
    };
    Ok(checks.iter().map(satisfies).collect())
}
