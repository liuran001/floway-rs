//! The vendors Floway has integrations for. Port of
//! `gateway/app/src/upstreams/index.ts`.

use std::sync::Arc;

use floway_upstream_azure::AzureUpstream;
use floway_upstream_chatgpt::ChatGPTUpstream;
use floway_upstream_cloudflare::CloudflareUpstream;
use floway_upstream_copilot::CopilotUpstream;
use floway_upstream_custom::CustomUpstream;
use floway_upstream_kimi_code::KimiCodeUpstream;
use floway_upstream_ollama::OllamaUpstream;
use floway_upstream_runtime::registry::UpstreamRegistry;
use floway_upstream_vertex::VertexUpstream;

pub fn upstream_registry() -> UpstreamRegistry {
    UpstreamRegistry::new(vec![
        Arc::new(CopilotUpstream::default()),
        Arc::new(CustomUpstream::default()),
        Arc::new(AzureUpstream::default()),
        Arc::new(CloudflareUpstream::default()),
        Arc::new(VertexUpstream::default()),
        Arc::new(ChatGPTUpstream::default()),
        Arc::new(KimiCodeUpstream::default()),
        Arc::new(OllamaUpstream::default()),
    ])
}
