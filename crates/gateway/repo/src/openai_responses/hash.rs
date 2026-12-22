//! The key Responses content is hashed with.

use floway_protocols::openai_responses::content_hash::OpenAIResponsesHasher;

use crate::server_secret::{ServerSecretDomain, derive_server_secret_subkey};

/// `createOpenAIResponsesContentHasher`.
pub fn openai_responses_hasher(server_secret: &str) -> anyhow::Result<OpenAIResponsesHasher> {
    let subkey = derive_server_secret_subkey(server_secret, ServerSecretDomain::ResponsesContent)?;
    Ok(OpenAIResponsesHasher::new(subkey)?)
}
