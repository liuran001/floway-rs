//! Port of `gateway/control-plane/src/access-control/permission-view.ts`:
//! whose permissions an account may look at.

use std::collections::{HashMap, HashSet};

use floway_gateway_access_control::{
    AccessEvaluation, AccessPermission, AccessPrincipal, AccessRequirement, AccessScope,
};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::users::{User, UserDirectory, read_user_directory};
use indexmap::IndexSet;

pub struct PermissionViewContext {
    pub directory: UserDirectory,
    pub user_ids: IndexSet<i64>,
    pub group_ids: IndexSet<i64>,
}

/// The members of each group.
pub fn members_by_group(directory: &UserDirectory) -> HashMap<i64, Vec<i64>> {
    let mut members: HashMap<i64, Vec<i64>> = HashMap::new();
    for membership in &directory.memberships {
        members.entry(membership.group_id).or_default().push(membership.user_id);
    }
    members
}

pub fn load_permission_view_context(repo: Ctx<'_>, subject: &User) -> anyhow::Result<PermissionViewContext> {
    let directory = read_user_directory(&repo)?;
    let users = directory.users.iter().map(|user| user.id);
    let groups = directory.groups.iter().map(|group| group.id);
    if subject.is_admin {
        let (user_ids, group_ids) = (users.collect(), groups.collect());
        return Ok(PermissionViewContext {
            directory,
            user_ids,
            group_ids,
        });
    }
    let members = members_by_group(&directory);
    let has_any = |group: &i64, wanted: &dyn Fn(&i64) -> bool| members.get(group).is_some_and(|m| m.iter().any(wanted));
    let mut principals = vec![AccessPrincipal::User { id: subject.id }];
    principals.extend(
        groups
            .clone()
            .filter(|group| has_any(group, &|user| *user == subject.id))
            .map(|id| AccessPrincipal::Group { id }),
    );
    let resolver = repo
        .access_records()
        .resolver(repo.access_records().list_by_principals(&principals)?)?;
    let may_view = |scope: AccessScope, subject_user_id: Option<i64>| {
        let evaluation = AccessEvaluation {
            target_groups: HashSet::new(),
            subject_user_id,
        };
        let requirement = AccessRequirement::Flag(AccessPermission::PermissionView);
        resolver.satisfies(&scope, requirement, &evaluation)
    };
    let user_ids: IndexSet<i64> = users
        .filter(|user_id| may_view(AccessScope::User { user_id: *user_id }, Some(subject.id)))
        .collect();
    let mut group_ids: IndexSet<i64> = groups
        .clone()
        .filter(|group_id| may_view(AccessScope::Group { group_id: *group_id }, None))
        .collect();
    // The rules of a group explain what its members may do, so whoever sees a
    // user sees that user's groups.
    group_ids.extend(groups.filter(|group| has_any(group, &|user| user_ids.contains(user))));
    Ok(PermissionViewContext {
        directory,
        user_ids,
        group_ids,
    })
}

impl PermissionViewContext {
    pub fn has_target(&self) -> bool {
        !self.user_ids.is_empty() || !self.group_ids.is_empty()
    }

    pub fn visible_principals(&self) -> Vec<AccessPrincipal> {
        let users = self.user_ids.iter().map(|id| AccessPrincipal::User { id: *id });
        let groups = self.group_ids.iter().map(|id| AccessPrincipal::Group { id: *id });
        users.chain(groups).collect()
    }
}

pub fn can_view_principal(repo: Ctx<'_>, subject: &User, principal: &AccessPrincipal) -> anyhow::Result<bool> {
    if subject.is_admin {
        return Ok(true);
    }
    let context = load_permission_view_context(repo, subject)?;
    Ok(match principal {
        AccessPrincipal::User { id } => context.user_ids.contains(id),
        AccessPrincipal::Group { id } => context.group_ids.contains(id),
    })
}

pub fn can_view_permissions(repo: Ctx<'_>, subject: &User) -> anyhow::Result<bool> {
    Ok(subject.is_admin || load_permission_view_context(repo, subject)?.has_target())
}
