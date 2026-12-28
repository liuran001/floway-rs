//! What the limit of an API key comes to. Of this server only: a limit may name
//! a group of upstreams beside single ones, and counts for nothing where the
//! owner of the key cannot know what it names.

use std::collections::HashSet;

use floway_gateway_access_control::{AccessPermission, AccessRequirement, AccessScope, UpstreamEditLevel};

use crate::api_keys::ApiKey;
use crate::ctx::Ctx;
use crate::users::User;

/// Whether the limits on the keys of `owner` count. They do not for someone who
/// sees none of the upstreams they may use: they could neither pick from these
/// nor tell why a limit from before refuses their requests.
pub fn limits_count(repo: Ctx<'_>, owner: &User) -> anyhow::Result<bool> {
    if owner.is_admin {
        return Ok(true);
    }
    let authority = repo.delegation().authority(owner.id)?;
    let plan = authority.plan_model_use();
    let mut may_use_any = false;
    for upstream_id in repo.upstreams().list_ids()? {
        if !plan.admits(&upstream_id) {
            continue;
        }
        may_use_any = true;
        let upstream = AccessScope::Upstream { upstream_id };
        let is_seen = [
            AccessRequirement::Flag(AccessPermission::UpstreamView),
            AccessRequirement::Edit(UpstreamEditLevel::Models),
        ]
        .into_iter()
        .any(|requirement| authority.satisfies(&upstream, requirement, HashSet::new()));
        if is_seen {
            return Ok(true);
        }
    }
    Ok(!may_use_any)
}

/// The upstreams that `key` is limited to, in the order to try them, with those
/// that its groups have now in the place of each group. `None`: no limit.
pub fn upstreams_of_key(repo: Ctx<'_>, key: &ApiKey, owner: &User) -> anyhow::Result<Option<Vec<String>>> {
    match &key.upstream_ids {
        Some(ids) if limits_count(repo, owner)? => repo.upstream_groups().expand(ids).map(Some),
        _ => Ok(None),
    }
}
