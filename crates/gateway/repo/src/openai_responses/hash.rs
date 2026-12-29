//! The key Responses content is hashed with.

use std::sync::{Arc, Mutex, PoisonError};

use floway_protocols::openai_responses::content_hash::OpenAIResponsesHasher;

use crate::server_secret::{ServerSecretDomain, derive_server_secret_subkey};

/// `createOpenAIResponsesContentHasher`.
pub fn openai_responses_hasher(server_secret: &str) -> anyhow::Result<OpenAIResponsesHasher> {
    let subkey = derive_server_secret_subkey(server_secret, ServerSecretDomain::ResponsesContent)?;
    Ok(OpenAIResponsesHasher::new(subkey)?)
}

const MAX_CACHED_HASHERS: usize = 64;

/// The hashers of the keys used last, by server secret, since deriving one
/// takes a while. The latest is at the end.
#[derive(Default)]
pub(crate) struct HasherCache(Mutex<Vec<(String, Arc<OpenAIResponsesHasher>)>>);

impl std::fmt::Debug for HasherCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HasherCache(..)")
    }
}

impl HasherCache {
    pub(crate) fn get(&self, server_secret: &str) -> anyhow::Result<Arc<OpenAIResponsesHasher>> {
        let mut cached = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = match cached.iter().position(|(secret, _)| secret == server_secret) {
            Some(at) => cached.remove(at),
            None => (
                server_secret.to_owned(),
                Arc::new(openai_responses_hasher(server_secret)?),
            ),
        };
        if cached.len() >= MAX_CACHED_HASHERS {
            cached.remove(0);
        }
        let hasher = entry.1.clone();
        cached.push(entry);
        Ok(hasher)
    }
}
