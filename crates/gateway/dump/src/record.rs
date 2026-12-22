//! A dump on its way to storage. Port of the write shapes of
//! `gateway/contracts/src/dump-types.ts`.

use bytes::Bytes;
use floway_gateway_contracts::dump::DumpMetadata;
use floway_http::RequestBody;

use crate::events::DumpEvents;

pub type HeaderLines = Vec<(String, String)>;

/// A message as it went over the wire, or as much of it as did.
#[derive(Debug, Clone)]
pub struct WriteResponse {
    pub status: u16,
    pub headers: HeaderLines,
    pub body: Bytes,
    pub complete: bool,
    pub error: Option<String>,
}

/// `DumpWriteExchange`: a request to an upstream and its answer.
#[derive(Debug, Clone)]
pub struct WriteExchange {
    pub upstream_id: String,
    pub url: String,
    pub method: String,
    pub headers: HeaderLines,
    /// Read again when the dump is written.
    pub body: RequestBody,
    pub response: Option<WriteResponse>,
    pub error: Option<String>,
}

/// The answer to the client, byte for byte.
#[derive(Debug, Clone)]
pub struct WriteRawResponse {
    pub body: Bytes,
    pub complete: bool,
    pub error: Option<String>,
}

/// `DumpWriteCapture`.
#[derive(Debug, Clone, Default)]
pub struct WriteCapture {
    pub exchanges: Vec<WriteExchange>,
    pub response: Option<WriteRawResponse>,
}

/// `StoredDumpResponseBody`.
#[derive(Default)]
pub enum WriteBody {
    Stream(DumpEvents),
    Bytes(Bytes),
    #[default]
    None,
}

/// `StoredDumpUpstreamResponse`: what the upstream of a translated turn
/// answered, in its own protocol.
pub struct WriteUpstream {
    pub status: Option<u16>,
    pub headers: HeaderLines,
    pub body: WriteBody,
}

/// `PreparedDumpRequestBody`: compressed while the request is in flight, so
/// the body itself need not be kept.
#[derive(Debug, Clone, Default)]
pub struct PreparedRequestBody {
    pub gzip: Bytes,
    pub decoded_length: u64,
}

impl PreparedRequestBody {
    pub fn new(body: &[u8]) -> std::io::Result<Self> {
        Ok(Self {
            gzip: floway_platform::gzip::gzip_bytes(body)?.into(),
            decoded_length: body.len() as u64,
        })
    }
}

/// `DumpWriteRecord`.
pub struct WriteRecord {
    pub metadata: DumpMetadata,
    pub capture: Option<WriteCapture>,
    pub request_headers: HeaderLines,
    pub request_body: PreparedRequestBody,
    pub response_headers: HeaderLines,
    pub response_body: WriteBody,
    pub upstream: Option<WriteUpstream>,
}
