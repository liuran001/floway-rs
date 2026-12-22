//! Port of the backend names in `gateway/contracts/src/web-search.ts`.

use serde::{Deserialize, Serialize};

/// `WebSearchBackendName`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WebSearchBackendName {
    Tavily,
    MicrosoftWebIq,
    Jina,
}

impl WebSearchBackendName {
    pub const ALL: [Self; 3] = [Self::Tavily, Self::MicrosoftWebIq, Self::Jina];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tavily => "tavily",
            Self::MicrosoftWebIq => "microsoft-web-iq",
            Self::Jina => "jina",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Invalid web search backend: {0}")]
pub struct InvalidWebSearchBackend(pub String);

/// `assertWebSearchBackendName`.
impl std::str::FromStr for WebSearchBackendName {
    type Err = InvalidWebSearchBackend;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|name| name.as_str() == value)
            .ok_or_else(|| InvalidWebSearchBackend(value.to_owned()))
    }
}
