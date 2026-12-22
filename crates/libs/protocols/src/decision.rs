//! Port of `decision`.

/// Decision endpoints speak one of three wire dialects, and one model serves
/// exactly one of them: Copilot answers 400 `no_available_model_endpoints`
/// when a model is called over another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionProtocol {
    /// `state` and a map of typed questions. Spoken by TypeSafe Jev's and
    /// Ollama's /v1/systemone, Copilot's microsoft-decision-1 /v1/systemone,
    /// and Microsoft-Decision-1's /providers/microsoft/v1/systemone on Foundry.
    TypesafeSystemone,
    /// `input` and a list of `predicate`, `choice` and `score` questions.
    /// Copilot serves it at gpt-6-luna-decisions' /v1/decisions.
    OpenAIDecisions,
    /// `input` and a map of `noul`, `choice` and `score` questions. The Gemini
    /// Developer API serves it at /v1beta/decisions, Vertex AI at its
    /// location's /decisions.
    GeminiDecisions,
}

impl DecisionProtocol {
    pub const ALL: [Self; 3] = [Self::TypesafeSystemone, Self::OpenAIDecisions, Self::GeminiDecisions];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TypesafeSystemone => "typesafe-systemone",
            Self::OpenAIDecisions => "openai-decisions",
            Self::GeminiDecisions => "gemini-decisions",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|protocol| protocol.as_str() == name)
    }

    pub fn default_path(self) -> &'static str {
        match self {
            // The TypeSafe Jev HTTP contract, which every System One
            // implementation copies. https://docs.typesafe.ai/api
            Self::TypesafeSystemone => "/v1/systemone",
            // An Azure OpenAI deployment needs its own `path` override: the
            // Azure provider joins this to the resource host, but the endpoint
            // lives under /openai/v1.
            // https://developers.openai.com/api/docs/guides/decisions
            Self::OpenAIDecisions => "/v1/decisions",
            // https://aistudio.google.com/api-reference/decisions
            Self::GeminiDecisions => "/v1beta/decisions",
        }
    }
}
