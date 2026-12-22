//! By what Copilot knows who asks. Port of `buildCopilotHeaders` in
//! `upstreams/copilot/runtime/src/auth.ts`.

use std::sync::LazyLock;

use floway_http::HttpHeaders;
use floway_upstream_runtime::uuid;

// The versions of the plugin, of VS Code and of Copilot's API belong together:
// an editor ships them as one, and Copilot checks the combination. They are
// those of a maintained implementation, not looked up when Floway starts.
// https://github.com/caozhiyuan/copilot-api/blob/b16e01909e747b5ad49ce38137a6c1453e0052a6/src/lib/api-config.ts#L148-L156
// https://github.com/caozhiyuan/copilot-api/blob/b16e01909e747b5ad49ce38137a6c1453e0052a6/src/services/get-vscode-version.ts#L1
const EDITOR_VERSION: &str = "vscode/1.124.2";
const EDITOR_PLUGIN_VERSION: &str = "copilot-chat/0.52.0";
pub const USER_AGENT: &str = "GitHubCopilotChat/0.52.0";
const COPILOT_API_VERSION: &str = "2026-06-01";

/// `CLAUDE_AGENT_USER_AGENT`: what VS Code's Copilot Chat states where it
/// stands between the SDK of Claude Code and Copilot.
/// <https://github.com/caozhiyuan/copilot-api/blob/88840ed80000635902b90a35989b1e795d289fdf/src/services/copilot/create-messages.ts#L110-L116>
pub const CLAUDE_AGENT_USER_AGENT: &str = "vscode_claude_code/2.1.112 (external, sdk-ts, agent-sdk/0.2.112)";

/// VS Code makes one when it is installed; here every process has one.
static EDITOR_DEVICE_ID: LazyLock<String> = LazyLock::new(uuid::v4);

/// The headers of a request with `token`, made for `intent`:
/// `conversation-agent`, or `model-access` where models are listed.
pub fn copilot_headers(token: &str, intent: &str) -> HttpHeaders {
    // VS Code ties a request to the task behind it by one id.
    let request_id = uuid::v4();
    let mut headers = HttpHeaders::new();
    headers.set_secret("Authorization", format!("Bearer {token}"));
    let own = [
        ("editor-version", EDITOR_VERSION),
        ("editor-plugin-version", EDITOR_PLUGIN_VERSION),
        ("editor-device-id", &EDITOR_DEVICE_ID),
        ("user-agent", USER_AGENT),
        ("x-github-api-version", COPILOT_API_VERSION),
        ("x-vscode-user-agent-library-version", "electron-fetch"),
        ("x-request-id", &request_id),
        ("x-agent-task-id", &request_id),
        ("copilot-integration-id", "vscode-chat"),
        ("openai-intent", intent),
        ("x-interaction-type", intent),
    ];
    for (name, value) in own {
        headers.append(name, value);
    }
    headers
}
