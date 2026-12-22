//! Port of `upstreams/chatgpt/runtime/src/constants.ts`: what the client of
//! Codex states and asks for.

/// The public OAuth client of the Codex CLI.
/// <https://github.com/openai/codex/blob/87b808bb570f01f4b6fc8485c5459052fac0e320/codex-rs/login/src/auth/manager.rs>
/// <https://github.com/170-carry/codex-tools/blob/0b0910b2b5351372e9ece1a82b3d5ea2ce7c3da5/src-tauri/src/auth.rs>
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
/// The one that is registered for the client.
pub const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
/// Without the scopes `api.connectors.read` and `.invoke`, which only MCP
/// connectors need.
pub const OAUTH_SCOPE: &str = "openid profile email offline_access";
/// Of the sign-in, which goes on accepting this version whatever that of the
/// data plane is. The name is spelled otherwise than there.
pub const OAUTH_USER_AGENT: &str = "codex-cli/0.91.0";

pub const BACKEND_BASE: &str = "https://chatgpt.com/backend-api";
pub const RESPONSES_PATH: &str = "/codex/responses";
/// <https://github.com/openai/codex/blob/2e1607ee2fa8099a233df7437adee5f16a741905/codex-rs/codex-api/src/endpoint/search.rs#L31-L47>
pub const ALPHA_SEARCH_PATH: &str = "/codex/alpha/search";
/// Codex itself mostly asks `/codex/responses` to compact, by an item, and
/// keeps this one to fall back on.
/// <https://github.com/openai/codex/blob/f5f812389ee49ab4c9ef1237781ea1013e733fdc/codex-rs/core/src/client.rs#L155>
pub const RESPONSES_COMPACT_PATH: &str = "/codex/responses/compact";
pub const MODELS_PATH: &str = "/codex/models";
/// <https://github.com/openai/codex/blob/1badea29abf49e56530a778ac3bb2d3da3bc4d5e/codex-rs/backend-client/src/client/rate_limit_resets.rs#L148-L153>
pub const USAGE_PATH: &str = "/wham/usage";
/// <https://github.com/openai/codex/blob/ac7634b9f73ec1bf96466be7a5869f0949d20b30/codex-rs/backend-client/src/client/rate_limit_resets.rs#L112-L171>
pub const RATE_LIMIT_RESET_CREDITS_PATH: &str = "/wham/rate-limit-reset-credits";
pub const RATE_LIMIT_RESET_CREDITS_CONSUME_PATH: &str = "/wham/rate-limit-reset-credits/consume";

/// Codex knows this model by itself; `/codex/models` does not list it.
/// <https://github.com/openai/codex/blob/646f7c0a91b8e327d263335da68ae8ef212895ce/codex-rs/ext/image-generation/src/tool.rs#L51-L59>
/// <https://github.com/openai/codex/blob/646f7c0a91b8e327d263335da68ae8ef212895ce/codex-rs/codex-api/src/endpoint/images.rs#L33-L70>
pub const IMAGE_MODEL_ID: &str = "gpt-image-2";
pub const IMAGES_GENERATIONS_PATH: &str = "/codex/images/generations";
pub const IMAGES_EDITS_PATH: &str = "/codex/images/edits";

/// `CHATGPT_CLI_VERSION`. An old one can leave models out of the catalog, and
/// have them refused. It is stated by the query of the catalog, by the header
/// `version` and by [`USER_AGENT`].
/// <https://github.com/openai/codex/releases/tag/rust-v0.177.3>
/// <https://github.com/openai/codex/blob/fe74a774532af67b5a4a3dec03ce9469e17f89af/codex-rs/model-provider-info/src/lib.rs#L386-L400>
/// <https://github.com/openai/codex/blob/58a34cdec07973026e933ce8ee6d436df11d22b9/codex-rs/models-manager/models.json>
pub const CLI_VERSION: &str = "0.177.3";
pub const ORIGINATOR: &str = "codex_cli_rs";
/// With the version of [`CLI_VERSION`].
pub const USER_AGENT: &str = "codex_cli_rs/0.177.3 (Mac OS 26.5.0; arm64) iTerm.app/3.6.10";

/// How a request states that it is one of Responses Lite, over HTTP and over a
/// WebSocket.
/// <https://github.com/openai/codex/blob/3d2ee51ca2d5db578f328aa75e20aa22c0197c9a/codex-rs/core/src/client.rs#L163-L169>
pub const RESPONSES_LITE_HEADER: &str = "x-openai-internal-codex-responses-lite";
pub const RESPONSES_LITE_METADATA_KEY: &str = "ws_request_header_x_openai_internal_codex_responses_lite";

/// <https://github.com/openai/codex/blob/bdf9511ddee7a8c9eeaa70f4510b1773ad9f33bd/codex-rs/core/src/client.rs#L189>
pub const RESPONSES_WEBSOCKET_BETA: &str = "responses_websockets=2026-02-06";
/// <https://github.com/openai/codex/blob/bdf9511ddee7a8c9eeaa70f4510b1773ad9f33bd/codex-rs/codex-api/src/endpoint/responses_websocket.rs#L437>
pub const WEBSOCKET_MAX_MESSAGE_BYTES_HEADER: &str = "x-codex-websocket-max-message-bytes";
