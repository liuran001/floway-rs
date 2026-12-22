use floway_json::{ParseError, SpilledTextError, UnspillError};
use floway_protocols::common::TokenCountError;

/// `TranslateInputError`: a request its target cannot state. The client's to
/// fix, unlike every other [`TranslateError`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct InputError {
    pub message: String,
    pub param: Option<String>,
    pub code: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum TranslateError {
    #[error(transparent)]
    Input(#[from] InputError),
    /// An upstream's stream that does not follow its protocol, or states what
    /// the client's protocol cannot.
    #[error("{0}")]
    Stream(String),
    #[error(transparent)]
    TokenCount(#[from] TokenCountError),
    #[error(transparent)]
    Json(#[from] ParseError),
    #[error(transparent)]
    Unspill(#[from] UnspillError),
    #[error(transparent)]
    Spilled(#[from] SpilledTextError),
    #[error(transparent)]
    Sidecar(#[from] Box<dyn std::error::Error + Send + Sync>),
}

impl TranslateError {
    pub(crate) fn input(message: impl Into<String>) -> Self {
        Self::Input(InputError {
            message: message.into(),
            param: None,
            code: None,
        })
    }

    /// An input error about the field at `param`.
    pub(crate) fn input_at(message: impl Into<String>, param: impl Into<String>) -> Self {
        Self::Input(InputError {
            message: message.into(),
            param: Some(param.into()),
            code: None,
        })
    }

    pub(crate) fn stream(message: impl Into<String>) -> Self {
        Self::Stream(message.into())
    }
}
