//! The vendors Floway has integrations for. Port of
//! `gateway/app/src/upstreams/index.ts`.

use std::sync::Arc;

use floway_upstream_azure::AzureUpstream;
use floway_upstream_cloudflare::CloudflareUpstream;
use floway_upstream_custom::CustomUpstream;
use floway_upstream_ollama::OllamaUpstream;
use floway_upstream_runtime::registry::UpstreamRegistry;

pub fn upstream_registry() -> UpstreamRegistry {
    UpstreamRegistry::new(vec![
        Arc::new(CustomUpstream::default()),
        Arc::new(AzureUpstream::default()),
        Arc::new(CloudflareUpstream::default()),
        Arc::new(OllamaUpstream::default()),
    ])
}
