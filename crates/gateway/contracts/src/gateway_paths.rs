//! Every path prefix and exact path owned by the gateway rather than the
//! dashboard SPA. Ported from `gateway/contracts/src/gateway-paths.ts`.

pub const GATEWAY_PATH_PREFIXES: &[&str] = &[
    "/api/",
    "/auth/",
    "/v1/",
    "/v2/",
    "/v1beta/",
    "/jina/",
    "/voyage/",
    "/azure-api.codex/",
];

pub const GATEWAY_EXACT_PATHS: &[&str] = &[
    "/api",
    "/auth",
    "/favicon.ico",
    "/v1",
    "/v2",
    "/v1beta",
    "/jina",
    "/voyage",
    "/azure-api.codex",
    "/alpha/search",
    "/completions",
    "/chat/completions",
    "/responses",
    "/responses/compact",
    "/messages",
    "/messages/count_tokens",
    "/embeddings",
    "/models",
    "/images/generations",
    "/images/edits",
];

pub fn is_gateway_path(pathname: &str) -> bool {
    GATEWAY_EXACT_PATHS.contains(&pathname) || GATEWAY_PATH_PREFIXES.iter().any(|prefix| pathname.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_gateway_and_dashboard_paths() {
        assert!(is_gateway_path("/api/health"));
        assert!(is_gateway_path("/v1"));
        assert!(is_gateway_path("/messages/count_tokens"));
        assert!(!is_gateway_path("/apis"));
        assert!(!is_gateway_path("/"));
        assert!(!is_gateway_path("/assets/index.js"));
        assert!(!is_gateway_path("/messages/other"));
    }
}
