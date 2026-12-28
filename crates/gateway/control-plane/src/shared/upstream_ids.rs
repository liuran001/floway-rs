//! Port of `gateway/control-plane/src/shared/upstream-ids.ts`.

use std::collections::HashSet;

use floway_gateway_repo::Ctx;
use serde_json::Value;

/// What an import holds under `upstreamIds`: null, or ids that differ.
pub fn parse_upstream_ids_value(raw: Option<&Value>) -> Result<Option<Vec<String>>, String> {
    let items = match raw {
        Some(Value::Null) => return Ok(None),
        Some(Value::Array(items)) => items,
        _ => return Err("upstream_ids must be null or an array of upstream ids".into()),
    };
    let mut ids: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let id = item.as_str().filter(|id| !id.is_empty());
        let id = id.ok_or("upstream_ids must be non-empty strings")?;
        if ids.iter().any(|known| known == id) {
            return Err(format!("upstream_ids contains duplicate id {id}"));
        }
        ids.push(id.to_owned());
    }
    Ok(Some(ids))
}

/// What a key may be limited to: upstreams and, here only, groups of them.
pub fn load_known_upstream_ids(repo: Ctx<'_>) -> anyhow::Result<HashSet<String>> {
    let mut known: HashSet<String> = repo.upstreams().list_ids()?.into_iter().collect();
    known.extend(repo.upstream_groups().list()?.into_iter().map(|group| group.id));
    Ok(known)
}

pub fn unknown_upstream_ids_error(ids: Option<&[String]>, known: &HashSet<String>) -> Option<String> {
    let unknown: Vec<&str> = ids?
        .iter()
        .filter(|id| !known.contains(*id))
        .map(String::as_str)
        .collect();
    (!unknown.is_empty()).then(|| format!("Unknown upstream(s): {}", unknown.join(", ")))
}

/// A key may still name upstreams that are gone; those are not shown. An empty
/// list stays one, which allows nothing, unlike null.
pub fn prune_unknown_upstream_ids(ids: Option<Vec<String>>, known: &HashSet<String>) -> Option<Vec<String>> {
    ids.map(|ids| ids.into_iter().filter(|id| known.contains(id)).collect())
}
