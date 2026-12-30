//! The vendors Floway has integrations for. Port of
//! `gateway/app/src/upstreams/index.ts`.

use std::sync::Arc;

use floway_upstream_aistudio::AiStudioUpstream;
use floway_upstream_aistudio_control_plane::AiStudioControlPlane;
use floway_upstream_azure::AzureUpstream;
use floway_upstream_azure_control_plane::AzureControlPlane;
use floway_upstream_chatgpt::ChatGPTUpstream;
use floway_upstream_chatgpt_control_plane::ChatGPTControlPlane;
use floway_upstream_claude_code::ClaudeCodeUpstream;
use floway_upstream_claude_code_control_plane::ClaudeCodeControlPlane;
use floway_upstream_cloudflare::CloudflareUpstream;
use floway_upstream_cloudflare_control_plane::CloudflareControlPlane;
use floway_upstream_control_plane::UpstreamControlPlanes;
use floway_upstream_copilot::CopilotUpstream;
use floway_upstream_copilot_control_plane::CopilotControlPlane;
use floway_upstream_custom::CustomUpstream;
use floway_upstream_custom_control_plane::CustomControlPlane;
use floway_upstream_kimi_code::KimiCodeUpstream;
use floway_upstream_kimi_code_control_plane::KimiCodeControlPlane;
use floway_upstream_ollama::OllamaUpstream;
use floway_upstream_ollama_control_plane::OllamaControlPlane;
use floway_upstream_runtime::registry::UpstreamRegistry;
use floway_upstream_vertex::VertexUpstream;
use floway_upstream_vertex_control_plane::VertexControlPlane;

pub struct Vendors {
    pub runtime: UpstreamRegistry,
    pub control_planes: UpstreamControlPlanes,
}

pub fn vendors() -> Vendors {
    // What these remember of requests also concerns their control planes.
    let chatgpt = Arc::new(ChatGPTUpstream::default());
    let claude_code = Arc::new(ClaudeCodeUpstream::default());
    let ollama = Arc::new(OllamaUpstream::default());
    let probes = ollama.probes.clone();
    Vendors {
        runtime: UpstreamRegistry::new(vec![
            Arc::new(CopilotUpstream::default()),
            Arc::new(CustomUpstream::default()),
            Arc::new(AzureUpstream::default()),
            Arc::new(CloudflareUpstream::default()),
            Arc::new(AiStudioUpstream::default()),
            Arc::new(VertexUpstream::default()),
            chatgpt.clone(),
            claude_code.clone(),
            Arc::new(KimiCodeUpstream::default()),
            ollama,
        ]),
        control_planes: UpstreamControlPlanes::new(vec![
            Arc::new(CopilotControlPlane),
            Arc::new(CustomControlPlane),
            Arc::new(AzureControlPlane),
            Arc::new(CloudflareControlPlane),
            Arc::new(AiStudioControlPlane),
            Arc::new(VertexControlPlane),
            Arc::new(ChatGPTControlPlane { upstream: chatgpt }),
            Arc::new(ClaudeCodeControlPlane { upstream: claude_code }),
            Arc::new(KimiCodeControlPlane),
            Arc::new(OllamaControlPlane { probes }),
        ]),
    }
}
