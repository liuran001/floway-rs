//! Port of `rerank`.

/// The dialects rerank endpoints speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RerankProtocol {
    CohereV1,
    CohereV2,
    JinaV1,
    VoyageV1,
    DashscopeCompatible,
    DashscopeNative,
}

impl RerankProtocol {
    pub const ALL: [Self; 6] = [
        Self::CohereV1,
        Self::CohereV2,
        Self::JinaV1,
        Self::VoyageV1,
        Self::DashscopeCompatible,
        Self::DashscopeNative,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::CohereV1 => "cohere-v1",
            Self::CohereV2 => "cohere-v2",
            Self::JinaV1 => "jina-v1",
            Self::VoyageV1 => "voyage-v1",
            Self::DashscopeCompatible => "dashscope-compatible",
            Self::DashscopeNative => "dashscope-native",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|protocol| protocol.as_str() == name)
    }

    /// Whether clients may speak it to the gateway.
    pub fn is_source(self) -> bool {
        !matches!(self, Self::DashscopeCompatible | Self::DashscopeNative)
    }

    pub fn default_path(self) -> &'static str {
        match self {
            // https://github.com/cohere-ai/cohere-python/blob/41f344bde2b195e0a7e51d259f4b3701e62605b5/src/cohere/raw_base_client.py#L1837-L1908
            Self::CohereV1 => "/v1/rerank",
            // https://github.com/cohere-ai/cohere-python/blob/41f344bde2b195e0a7e51d259f4b3701e62605b5/src/cohere/v2/raw_client.py#L985-L1048
            Self::CohereV2 => "/v2/rerank",
            // https://api.jina.ai/openapi.json
            Self::JinaV1 => "/v1/rerank",
            // https://docs.voyageai.com/reference/reranker-api.md
            Self::VoyageV1 => "/v1/rerank",
            // DashScope's compatible and native structures are deliberately
            // separate: https://help.aliyun.com/zh/model-studio/text-rerank-api
            Self::DashscopeCompatible => "/compatible-api/v1/reranks",
            // https://github.com/dashscope/dashscope-sdk-python/blob/f974f108526e87326b2b755b1586054d77a26679/tests/unit/test_rerank.py#L48-L65
            Self::DashscopeNative => "/api/v1/services/rerank/text-rerank/text-rerank",
        }
    }
}
