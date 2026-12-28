//! The kept HTTP/1.1 connections of `PooledFetcher`, one request at a time on
//! each, as undici's pool keeps them for Node's `fetch`: an idle connection
//! to the same origin takes the next request, and a kept connection that
//! closed before a request went out hands it to another one. hyper's own pool
//! does not say which connection takes a request, and the ordered head
//! (`ordered_head.rs`) is told to the connection that writes it.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use hyper::body::Incoming;
use hyper::client::conn::http1::{self, SendRequest};
use hyper_util::rt::TokioIo;

use crate::error::{BoxError, HttpError};
use crate::io::BoxedIo;
use crate::ordered_head::{HeadSlot, OrderedHeadIo, WireLine};
use crate::socket::{connect_tcp, connect_tcp_public};
use crate::tls::{TlsClientProfile, TlsOptions, start_tls};

pub(crate) type OutgoingBody = UnsyncBoxBody<Bytes, HttpError>;

/// How long an idle connection is kept: the default of hyper-util's pool,
/// which kept them before.
const IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Where a connection goes; requests share connections by it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Origin {
    pub(crate) tls: bool,
    /// The dial host, without IPv6 brackets.
    pub(crate) host: String,
    pub(crate) port: u16,
}

struct Kept {
    sender: SendRequest<OutgoingBody>,
    head: HeadSlot,
}

struct Idle {
    kept: Kept,
    since: Instant,
}

impl Idle {
    fn is_usable(&self, now: Instant) -> bool {
        now.duration_since(self.since) < IDLE_TIMEOUT && self.kept.sender.is_ready()
    }
}

pub(crate) struct Pool {
    only_public: bool,
    idle: Mutex<HashMap<Origin, Vec<Idle>>>,
}

impl Pool {
    pub(crate) fn new(only_public: bool) -> Self {
        Self {
            only_public,
            idle: Mutex::default(),
        }
    }

    /// Sends `request`, its head in the order and case of `lines`, on a kept
    /// connection to `origin` or a new one.
    pub(crate) async fn send(
        self: &Arc<Self>,
        origin: &Origin,
        lines: &[WireLine],
        mut request: http::Request<OutgoingBody>,
    ) -> Result<http::Response<Incoming>, BoxError> {
        loop {
            let (mut kept, reused) = match self.checkout(origin) {
                Some(kept) => (kept, true),
                None => (self.connect(origin).await?, false),
            };
            kept.head.set(lines.to_vec());
            match kept.sender.try_send_request(request).await {
                Ok(response) => {
                    self.release(origin.clone(), kept);
                    return Ok(response);
                }
                // A kept connection closed before the request went out: the
                // request is whole, and another connection takes it.
                Err(mut error) => match error.take_message() {
                    Some(unsent) if reused => request = unsent,
                    _ => return Err(error.into_error().into()),
                },
            }
        }
    }

    fn checkout(&self, origin: &Origin) -> Option<Kept> {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = idle.get_mut(origin)?;
        let now = Instant::now();
        // The most recently used first, as hyper-util's pool takes them.
        while let Some(entry) = kept.pop() {
            if entry.is_usable(now) {
                return Some(entry.kept);
            }
        }
        None
    }

    async fn connect(&self, origin: &Origin) -> Result<Kept, BoxError> {
        let stream = dial(origin, self.only_public).await?;
        let head = HeadSlot::default();
        let io = TokioIo::new(OrderedHeadIo::new(stream, head.clone()));
        let (sender, connection) = http1::Builder::new().handshake(io).await?;
        tokio::spawn(async move {
            // A failure here also fails the request or the body using the
            // connection, which is where it is reported.
            let _ = connection.await;
        });
        Ok(Kept { sender, head })
    }

    /// Keeps the connection once its response has been read to the end:
    /// at once when it already has been, as hyper-util's pool does.
    fn release(self: &Arc<Self>, origin: Origin, mut kept: Kept) {
        if kept.sender.is_ready() {
            self.put(origin, kept);
            return;
        }
        let pool: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            // An error means the connection closed and is not kept.
            if kept.sender.ready().await.is_ok()
                && let Some(pool) = pool.upgrade()
            {
                pool.put(origin, kept);
            }
        });
    }

    fn put(&self, origin: Origin, kept: Kept) {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        idle.retain(|_, entries| {
            entries.retain(|entry| entry.is_usable(now));
            !entries.is_empty()
        });
        idle.entry(origin).or_default().push(Idle { kept, since: now });
    }
}

/// Opens a connection as a direct dial does.
async fn dial(origin: &Origin, only_public: bool) -> io::Result<BoxedIo> {
    let connected = match only_public {
        true => connect_tcp_public(&origin.host, origin.port).await?,
        false => connect_tcp(&origin.host, origin.port).await?,
    };
    let stream: BoxedIo = Box::new(connected);
    if !origin.tls {
        return Ok(stream);
    }
    let profile = TlsClientProfile::for_host(&origin.host);
    let alpn = match profile {
        TlsClientProfile::ClaudeCodeOAuth => None,
        _ => Some(vec!["http/1.1".to_owned()]),
    };
    let options = TlsOptions {
        host: origin.host.clone(),
        alpn,
        profile,
        ..TlsOptions::default()
    };
    Ok(start_tls(stream, &options).await?.0)
}
