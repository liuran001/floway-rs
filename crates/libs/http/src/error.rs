//! Outbound HTTP failure classes, mirroring `libs/http/src/errors.ts` and
//! `libs/proxy/runtime/src/dial-error.ts`.
//!
//! The TS code tells failure classes apart with symbol tags on `Error`
//! objects. Here each class is one variant, so the failover decision is a
//! match instead of a tag lookup.

use std::error::Error as StdError;
use std::fmt;

pub type BoxError = Box<dyn StdError + Send + Sync + 'static>;

/// `HttpProtocolErrorCode`: which grammar, framing or cap rule was broken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolErrorCode {
    BadStatusLine,
    BadHeaders,
    ObsFold,
    ClAndTe,
    MultipleCl,
    BadCl,
    TeNotChunked,
    TeDoubleChunked,
    ChunkBadSize,
    ChunkTooLong,
    TrailersTooLong,
    TooManyHeaders,
    HeaderBufferOverflow,
    UnsupportedContentEncoding,
    WsMessageTooLarge,
    Eof,
    TrailingBodyBytes,
    HeadRequestRejected,
}

impl ProtocolErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadStatusLine => "BAD_STATUS_LINE",
            Self::BadHeaders => "BAD_HEADERS",
            Self::ObsFold => "OBS_FOLD",
            Self::ClAndTe => "CL_AND_TE",
            Self::MultipleCl => "MULTIPLE_CL",
            Self::BadCl => "BAD_CL",
            Self::TeNotChunked => "TE_NOT_CHUNKED",
            Self::TeDoubleChunked => "TE_DOUBLE_CHUNKED",
            Self::ChunkBadSize => "CHUNK_BAD_SIZE",
            Self::ChunkTooLong => "CHUNK_TOO_LONG",
            Self::TrailersTooLong => "TRAILERS_TOO_LONG",
            Self::TooManyHeaders => "TOO_MANY_HEADERS",
            Self::HeaderBufferOverflow => "HEADER_BUFFER_OVERFLOW",
            Self::UnsupportedContentEncoding => "UNSUPPORTED_CONTENT_ENCODING",
            Self::WsMessageTooLarge => "WS_MESSAGE_TOO_LARGE",
            Self::Eof => "EOF",
            Self::TrailingBodyBytes => "TRAILING_BODY_BYTES",
            Self::HeadRequestRejected => "HEAD_REQUEST_REJECTED",
        }
    }
}

/// `ProxyDialError.stage`: where in the dial path a failure happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialStage {
    Config,
    TcpConnect,
    OuterTls,
    ProxyHandshake,
    InnerTls,
}

impl DialStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::TcpConnect => "tcp-connect",
            Self::OuterTls => "outer-tls",
            Self::ProxyHandshake => "proxy-handshake",
            Self::InnerTls => "inner-tls",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    /// `HttpProtocolError`.
    #[error("{message}")]
    Protocol {
        code: ProtocolErrorCode,
        message: String,
        rfc: Option<&'static str>,
    },
    /// `HttpBodySourceError`: the local request body failed. Never fails over.
    #[error("{message}")]
    BodySource {
        message: String,
        #[source]
        source: Option<BoxError>,
    },
    /// `HttpTransportError`: the network call itself failed. Fails over.
    #[error("{message}")]
    Transport {
        message: String,
        #[source]
        source: Option<BoxError>,
    },
    /// `ProxyDialError`. Fails over unless the stage is `config`.
    #[error("{message}")]
    Dial {
        stage: DialStage,
        message: String,
        #[source]
        source: Option<BoxError>,
    },
    /// `WebSocketUpgradeRejectedError`: the server answered the upgrade with
    /// a non-101 response. Never fails over.
    #[error("WebSocket upgrade rejected with HTTP {status}{}", status_text_suffix(.status_text))]
    UpgradeRejected {
        status: u16,
        status_text: String,
        headers: Vec<(String, String)>,
        body: bytes::Bytes,
    },
    /// The caller's abort signal fired.
    #[error("{0}")]
    Aborted(String),
    /// `AggregateError`, as the two-pass dial throws when every entry failed.
    #[error("{message}")]
    Aggregate { message: String, errors: Vec<HttpError> },
    /// An untagged `TypeError` / `RangeError`: a local fault that the dial
    /// boundary decides about, as `runUpstreamTransport` does for any
    /// unclassified throw.
    #[error("{0}")]
    Local(String),
}

fn status_text_suffix(status_text: &str) -> String {
    if status_text.is_empty() {
        String::new()
    } else {
        format!(" {status_text}")
    }
}

impl HttpError {
    pub fn protocol(code: ProtocolErrorCode, message: impl Into<String>, rfc: Option<&'static str>) -> Self {
        Self::Protocol {
            code,
            message: message.into(),
            rfc,
        }
    }

    pub fn transport(source: impl Into<BoxError>) -> Self {
        let source = source.into();
        Self::Transport {
            message: source.to_string(),
            source: Some(source),
        }
    }

    pub fn dial(stage: DialStage, message: impl Into<String>, source: Option<BoxError>) -> Self {
        Self::Dial {
            stage,
            message: message.into(),
            source,
        }
    }

    /// `name` of the TS error class this variant stands for.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Protocol { .. } => "HttpProtocolError",
            Self::BodySource { .. } => "HttpBodySourceError",
            Self::Transport { .. } => "HttpTransportError",
            Self::Dial { .. } => "ProxyDialError",
            Self::UpgradeRejected { .. } => "WebSocketUpgradeRejectedError",
            Self::Aborted(_) => "AbortError",
            Self::Aggregate { .. } => "AggregateError",
            Self::Local(_) => "Error",
        }
    }
}

/// `findHttpBodySourceError`: the first body-source failure inside an
/// aggregate or a source chain.
pub fn find_body_source_error(error: &HttpError) -> Option<&HttpError> {
    match error {
        HttpError::BodySource { .. } => Some(error),
        HttpError::Aggregate { errors, .. } => errors.iter().find_map(find_body_source_error),
        _ => {
            let mut source = StdError::source(error);
            while let Some(current) = source {
                if let Some(inner) = current.downcast_ref::<HttpError>() {
                    return find_body_source_error(inner);
                }
                source = current.source();
            }
            None
        }
    }
}

/// `isFailoverTransportError`.
pub fn is_failover_transport_error(error: &HttpError) -> bool {
    if find_body_source_error(error).is_some() {
        return false;
    }
    match error {
        HttpError::Transport { .. } => true,
        HttpError::Dial { stage, .. } => *stage != DialStage::Config,
        HttpError::Aggregate { errors, .. } => !errors.is_empty() && errors.iter().all(is_failover_transport_error),
        _ => false,
    }
}

impl HttpError {
    /// The typed failure a stream layer carried through `io::Error` (a proxy
    /// handshake that failed on first read), or a transport failure of the
    /// stream itself.
    pub fn from_io(error: std::io::Error) -> Self {
        if error.get_ref().is_some_and(|inner| inner.is::<HttpError>()) {
            let inner = error.into_inner().expect("a custom error was just seen");
            return *inner.downcast::<HttpError>().expect("the inner error was just checked");
        }
        Self::transport(error)
    }

    /// Carry this failure through an `AsyncRead` / `AsyncWrite` layer, for
    /// [`HttpError::from_io`] to take back out.
    pub fn into_io(self) -> std::io::Error {
        std::io::Error::other(self)
    }
}

pub struct DisplayChain<'a>(pub &'a (dyn StdError + 'static));

impl fmt::Display for DisplayChain<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)?;
        let mut source = self.0.source();
        while let Some(current) = source {
            write!(f, ": {current}")?;
            source = current.source();
        }
        Ok(())
    }
}
