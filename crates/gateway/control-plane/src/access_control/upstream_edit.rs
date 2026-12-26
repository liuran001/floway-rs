//! Port of `gateway/control-plane/src/access-control/upstream-edit.ts`.

use axum::http::StatusCode;
use floway_gateway_access_control::{AccessPermission, AccessRequirement, AccessScope, UpstreamEditLevel};
use floway_gateway_repo::Ctx;
use floway_gateway_repo::users::User;

use super::check::check_many;
use crate::http::{Fault, not_found, refused};

#[derive(Debug, Clone, Copy)]
pub struct UpstreamAccess {
    pub view: bool,
    pub edit: UpstreamEditLevel,
}

impl UpstreamAccess {
    /// Whether the upstream may be known to exist.
    pub fn is_seen(self) -> bool {
        self.view || self.edit != UpstreamEditLevel::Off
    }
}

/// What `subject` may do with each upstream, in the order of `upstream_ids`.
pub fn resolve_upstream_accesses(
    repo: Ctx<'_>,
    subject: &User,
    upstream_ids: &[String],
) -> anyhow::Result<Vec<UpstreamAccess>> {
    if subject.is_admin {
        let full = UpstreamAccess {
            view: true,
            edit: UpstreamEditLevel::Full,
        };
        return Ok(vec![full; upstream_ids.len()]);
    }
    let requirements = [
        AccessRequirement::Flag(AccessPermission::UpstreamView),
        AccessRequirement::Edit(UpstreamEditLevel::Models),
        AccessRequirement::Edit(UpstreamEditLevel::Full),
    ];
    let checks: Vec<_> = upstream_ids
        .iter()
        .flat_map(|id| {
            let target = AccessScope::Upstream {
                upstream_id: id.clone(),
            };
            requirements.map(|requirement| (target.clone(), requirement))
        })
        .collect();
    let allowed = check_many(repo, subject, &checks)?;
    let access = |allowed: &[bool]| UpstreamAccess {
        view: allowed[0],
        edit: match allowed {
            [_, _, true] => UpstreamEditLevel::Full,
            [_, true, _] => UpstreamEditLevel::Models,
            _ => UpstreamEditLevel::Off,
        },
    };
    Ok(allowed.chunks(requirements.len()).map(access).collect())
}

pub fn can_view_upstreams(repo: Ctx<'_>, subject: &User) -> anyhow::Result<bool> {
    if subject.is_admin {
        return Ok(true);
    }
    let accesses = resolve_upstream_accesses(repo, subject, &repo.upstreams().list_ids()?)?;
    Ok(accesses.into_iter().any(UpstreamAccess::is_seen))
}

/// The upstreams `subject` may know of. `None` for an administrator, who may
/// know of all, also of those that are gone.
pub fn seen_upstream_ids(repo: Ctx<'_>, subject: &User) -> anyhow::Result<Option<Vec<String>>> {
    if subject.is_admin {
        return Ok(None);
    }
    let ids = repo.upstreams().list_ids()?;
    let accesses = resolve_upstream_accesses(repo, subject, &ids)?;
    let seen = ids.into_iter().zip(accesses).filter(|(_, access)| access.is_seen());
    Ok(Some(seen.map(|(id, _)| id).collect()))
}

pub fn resolve_upstream_edit_level(
    repo: Ctx<'_>,
    subject: &User,
    upstream_id: &str,
) -> anyhow::Result<UpstreamEditLevel> {
    let accesses = resolve_upstream_accesses(repo, subject, &[upstream_id.to_owned()])?;
    Ok(accesses.first().map_or(UpstreamEditLevel::Off, |access| access.edit))
}

/// Refuses an action on the whole of an upstream to those who may not take it.
/// An empty id stands for an upstream that is yet to be created.
pub fn check_full_upstream_action(repo: Ctx<'_>, subject: &User, upstream_id: &str) -> Result<(), Fault> {
    if upstream_id.is_empty() {
        return if subject.is_admin {
            Ok(())
        } else {
            Err(refused(
                StatusCode::FORBIDDEN,
                "Creating upstream credentials requires administrator privileges",
            ))
        };
    }
    let level = resolve_upstream_edit_level(repo, subject, upstream_id)?;
    let exists = !repo.upstreams().get_meta_by_ids(&[upstream_id.to_owned()])?.is_empty();
    if level == UpstreamEditLevel::Full && exists {
        Ok(())
    } else {
        Err(not_found("Upstream not found"))
    }
}
