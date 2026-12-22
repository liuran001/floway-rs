//! Server-side state of the OpenAI Responses API. Port of
//! `gateway/repo/src/openai-responses`.
//!
//! The schema keeps the spelling from before a rename: `responses_items`,
//! `responses_snapshots`, and the indices and triggers over them.

mod hash;
mod items;
mod payload;
mod retention;
mod snapshots;
mod upstream_state;

pub use hash::{ContentHashError, ContentHashStream, OpenAIResponsesHasher};
pub use items::{OpenAIResponsesItemStore, OpenAIResponsesItems, StoredOpenAIResponsesItem};
pub use retention::{
    OPENAI_RESPONSES_REFRESH_GRANULARITY_MS, openai_responses_state_cutoff, quantize_openai_responses_refreshed_at,
};
pub use snapshots::{OpenAIResponsesSnapshots, StoredOpenAIResponsesSnapshot};
pub use upstream_state::{StoredUpstreamResponsesState, UpstreamResponsesState, UpstreamResponsesStateMatch};
