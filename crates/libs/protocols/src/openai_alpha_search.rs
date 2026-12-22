//! Port of `openai-alpha-search`: the OpenAI Codex Search API
//! (`POST /v1/alpha/search`), an open wire contract.
//! <https://github.com/openai/codex/blob/2f19a57704fb7b1db032bc38cf995034254eaebb/codex-rs/codex-api/src/search.rs#L215-L295>
//! <https://github.com/openai/codex/blob/2f19a57704fb7b1db032bc38cf995034254eaebb/codex-rs/ext/web-search/web_run_description.md#L25-L27>

pub const CONTEXT_SIZES: [&str; 3] = ["low", "medium", "high"];
pub const RESPONSE_LENGTHS: [&str; 3] = ["short", "medium", "long"];
