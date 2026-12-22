//! Port of `upstreams/core/shared/src/proxy-fallback-list.ts`.

use std::collections::HashSet;

use floway_json::string::trim;
use serde::{Deserialize, Serialize};

/// One entry of `UpstreamRecord.proxyFallbackList`: a proxy id from the
/// catalog or a built-in transport, and an optional whitelist of runtime
/// locations. Absent `colos` means every location; an empty list is never
/// persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyFallbackEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colos: Option<Vec<String>>,
}

// Built-in egress candidates share the list with operator-managed proxies but
// do not resolve through the proxies table.
pub const DIRECT_FETCH_ID: &str = "direct_fetch";
pub const DIRECT_CONNECT_ID: &str = "direct_connect";

/// `isDirectFallbackId`.
pub fn is_direct_fallback_id(id: &str) -> bool {
    id == DIRECT_FETCH_ID || id == DIRECT_CONNECT_ID
}

fn normalize_colos(colos: &[String]) -> Option<Vec<String>> {
    let mut seen = HashSet::new();
    let colos: Vec<String> = colos
        .iter()
        .map(|raw| trim(raw).to_uppercase())
        .filter(|colo| !colo.is_empty() && seen.insert(colo.clone()))
        .collect();
    (!colos.is_empty()).then_some(colos)
}

/// `normalizeProxyFallbackList`: a set by `id`, the first occurrence winning.
/// Colo codes are uppercased to match what the dial layer compares against.
pub fn normalize_proxy_fallback_list(entries: &[ProxyFallbackEntry]) -> Vec<ProxyFallbackEntry> {
    let mut seen = HashSet::new();
    entries
        .iter()
        .filter_map(|raw| {
            let id = trim(&raw.id);
            (!id.is_empty() && seen.insert(id)).then(|| ProxyFallbackEntry {
                id: id.to_owned(),
                colos: raw.colos.as_deref().and_then(normalize_colos),
            })
        })
        .collect()
}
