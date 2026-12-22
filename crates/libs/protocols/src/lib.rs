//! The LLM API protocols the gateway speaks. Port of `libs/protocols`.
//!
//! Payloads, events and results stay [`floway_json::Json`]: whatever a client
//! or an upstream sends beyond what this code knows reaches the other side.
//! Where a known field holds a value of the wrong type, it is read as absent;
//! the TypeScript coerces some of them to text (`"null"`, `"[object Object]"`).

pub mod anthropic_messages;
pub mod common;
pub mod decision;
pub mod gemini_generate_content;
pub mod openai_alpha_search;
pub mod openai_audio;
pub mod openai_chat_completions;
pub mod openai_completions;
pub mod openai_images;
pub mod openai_responses;
pub mod rerank;
