//! A dump on its way to storage. Port of the write shapes of
//! `gateway/contracts/src/dump-types.ts`.

use bytes::Bytes;
use floway_gateway_contracts::dump::DumpMetadata;

use crate::events::DumpEvents;
use crate::spill::CapturedBody;

pub type HeaderLines = Vec<(String, String)>;

/// A message as it went over the wire, or as much of it as did.
pub(crate) struct WriteResponse {
    pub(crate) status: u16,
    pub(crate) headers: HeaderLines,
    pub(crate) body: CapturedBody,
    pub(crate) complete: bool,
    pub(crate) error: Option<String>,
}

/// `DumpWriteExchange`: a request to an upstream and its answer.
pub(crate) struct WriteExchange {
    pub(crate) upstream_id: String,
    pub(crate) url: String,
    pub(crate) method: String,
    pub(crate) headers: HeaderLines,
    pub(crate) body: CapturedBody,
    pub(crate) response: Option<WriteResponse>,
    pub(crate) error: Option<String>,
}

/// The answer to the client, byte for byte.
pub(crate) struct WriteRawResponse {
    pub(crate) body: Bytes,
    pub(crate) complete: bool,
    pub(crate) error: Option<String>,
}

/// `DumpWriteCapture`.
pub(crate) struct WriteCapture {
    pub(crate) exchanges: Vec<WriteExchange>,
    pub(crate) response: Option<WriteRawResponse>,
}

/// `StoredDumpResponseBody` and `StoredDumpUpstreamBody`.
pub(crate) enum WriteBody<B> {
    Stream(DumpEvents),
    Bytes(B),
    None,
}

/// `StoredDumpUpstreamResponse`: what the upstream of a translated turn
/// answered, in its own protocol.
pub(crate) struct WriteUpstream {
    pub(crate) status: Option<u16>,
    pub(crate) headers: HeaderLines,
    pub(crate) body: WriteBody<CapturedBody>,
}

/// `DumpWriteRecord`.
pub(crate) struct WriteRecord {
    pub(crate) metadata: DumpMetadata,
    pub(crate) capture: WriteCapture,
    pub(crate) request_headers: HeaderLines,
    pub(crate) request_body: CapturedBody,
    pub(crate) response_headers: HeaderLines,
    pub(crate) response_body: WriteBody<Bytes>,
    pub(crate) upstream: Option<WriteUpstream>,
}
