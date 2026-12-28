//! Outbound HTTP/1.1 over dialed streams: the Rust side of `libs/http`
//! (`fetchOnStream`, response decoding, failure classes) and the Node socket
//! dial (`connect`, `startTls`).

mod body;
mod boringssl;
mod bun_fetch;
mod client;
mod decode;
mod error;
mod fetch;
mod grammar;
mod headers;
mod io;
mod ordered_head;
mod parser;
mod pool;
mod request;
mod socket;
mod tls;
mod uri;
mod ws;
mod ws_client;

pub use body::{BodyStream, ReplayableBody, RequestBody, ResponseBody, read_replayable_body};
pub use bun_fetch::is_bun_fetch_target;
pub use client::{HttpResponse, fetch_on_stream, fetch_on_stream_with};
pub use error::{
    BoxError, DialStage, DisplayChain, HttpError, ProtocolErrorCode, find_body_source_error,
    is_failover_transport_error,
};
pub use fetch::{BoxFuture, FetchRequest, Fetcher, PooledFetcher, PublicFetcher};
pub use headers::{HeaderEntry, HttpHeaders};
pub use io::{BoxedIo, Io, PrefixedIo};
pub use request::{HttpRequest, StreamHead};
pub use socket::{connect_tcp, normalize_dial_host};
pub use tls::{TlsClientProfile, TlsOptions, start_tls, tls_stream};
pub use uri::decode_uri_component;
pub use ws::{RandomSource, WsUpgradeOptions, ws_upgrade_and_frame};
pub use ws_client::{WebSocketCloseInfo, WebSocketConnection, WebSocketDialer, WebSocketMessage, ws_connect_on_stream};
