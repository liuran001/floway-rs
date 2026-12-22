//! Port of `upstreams/core/runtime/src/outbound-websocket.ts` and
//! `gateway/data-plane/src/pipelines/common/lib/outbound-websocket.ts`: the one
//! WebSocket to an upstream that a client's WebSocket keeps between its turns.
//!
//! The TS slot keeps a state its users give it a meaning. Only Responses
//! sessions use it, so here it is theirs.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use floway_http::{HttpError, HttpHeaders, WebSocketConnection, WebSocketDialer};
use floway_upstream_shared::record::UpstreamSnapshot;
use tokio::time::Instant;
use url::Url;

use crate::responses_session::LocalRecord;

const CLOSE_NORMAL: u16 = 1000;

/// A reused connection turned out to be dead before the upstream answered, so
/// a new one is worth a try.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct WebSocketStaleConnectionError {
    pub message: String,
    #[source]
    pub source: Option<HttpError>,
}

/// The message is longer than the upstream says it takes. Nothing was sent.
#[derive(Debug, thiserror::Error)]
#[error("WebSocket request payload ({length} bytes) exceeds server limit ({limit} bytes).")]
pub struct WebSocketMessageTooLargeError {
    pub length: u64,
    pub limit: u64,
}

/// `toWebSocketUrl`.
pub fn to_web_socket_url(url: &str) -> anyhow::Result<String> {
    let mut url = Url::parse(url).map_err(|_| anyhow::anyhow!("Invalid URL"))?;
    let scheme = match url.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        other => anyhow::bail!("Cannot convert URL with protocol \"{other}:\" to WebSocket URL"),
    };
    let changed = url.set_scheme(scheme);
    changed.map_err(|()| anyhow::anyhow!("Cannot convert URL to WebSocket URL"))?;
    Ok(url.into())
}

/// Whom a connection belongs to. A turn of anyone else closes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSocketOwner {
    pub upstream_id: String,
    pub upstream_version: i64,
    /// `ProtocolOp::NAME`.
    pub operation: &'static str,
}

struct Active {
    owner: WebSocketOwner,
    key: String,
    generation: u64,
    connection: Arc<WebSocketConnection>,
    state: Option<LocalRecord>,
}

#[derive(Default)]
struct Slot {
    active: Option<Active>,
    next_generation: u64,
    cooldowns: HashMap<String, Instant>,
    is_closed: bool,
}

/// `createOutboundWebSocketSlot`. Connections are told apart by a key: a turn
/// with another key needs another connection.
#[derive(Default)]
pub struct WebSocketSlot(Mutex<Slot>);

/// `OutboundWebSocketHandle`.
pub struct WebSocketHandle {
    pub connection: Arc<WebSocketConnection>,
    pub is_reused: bool,
    generation: u64,
    slot: Arc<WebSocketSlot>,
}

impl WebSocketHandle {
    /// Closes the connection, unless it is no longer the slot's.
    pub fn close(&self, reason: &str) {
        if let Some(connection) = self.take() {
            connection.close(CLOSE_NORMAL, reason);
        }
    }

    pub fn abort(&self, reason: &str) {
        if let Some(connection) = self.take() {
            connection.abort(reason);
        }
    }

    fn take(&self) -> Option<Arc<WebSocketConnection>> {
        self.slot.take_active(|active| active.generation == self.generation)
    }
}

impl WebSocketSlot {
    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take_active(&self, matches: impl FnOnce(&Active) -> bool) -> Option<Arc<WebSocketConnection>> {
        let active = self.lock().active.take_if(|active| matches(active))?;
        Some(active.connection)
    }

    fn drop_active(&self, reason: &str, matches: impl FnOnce(&Active) -> bool) {
        if let Some(connection) = self.take_active(matches) {
            connection.close(CLOSE_NORMAL, reason);
        }
    }

    /// What the last turn left on the open connection for `key`.
    pub fn state(&self, key: &str) -> Option<LocalRecord> {
        let slot = self.lock();
        let active = slot.active.as_ref().filter(|active| active.is_open_for(key))?;
        active.state.clone()
    }

    pub fn generation(&self, key: &str) -> Option<u64> {
        let slot = self.lock();
        let active = slot.active.as_ref().filter(|active| active.is_open_for(key))?;
        Some(active.generation)
    }

    pub fn set_state(&self, generation: u64, state: LocalRecord) {
        let mut slot = self.lock();
        if let Some(active) = slot.active.as_mut().filter(|active| active.generation == generation) {
            active.state = Some(state);
        }
    }

    pub fn clear_state(&self, key: &str) {
        let mut slot = self.lock();
        if let Some(active) = slot.active.as_mut().filter(|active| active.key == key) {
            active.state = None;
        }
    }

    /// Whether to use HTTP for a while.
    pub fn is_cooling_down(&self, key: &str) -> bool {
        let mut slot = self.lock();
        let Some(until) = slot.cooldowns.get(key) else {
            return false;
        };
        let cools = Instant::now() < *until;
        if !cools {
            slot.cooldowns.remove(key);
        }
        cools
    }

    pub fn cool_down(&self, key: &str, duration: Duration) {
        let mut slot = self.lock();
        if !slot.is_closed {
            slot.cooldowns.insert(key.to_owned(), Instant::now() + duration);
        }
    }

    /// The connection for `key`, which is opened if there is none.
    pub async fn acquire(
        self: &Arc<Self>,
        dialer: &dyn WebSocketDialer,
        upstream: &UpstreamSnapshot,
        operation: &'static str,
        key: &str,
        url: &str,
        headers: &HttpHeaders,
    ) -> Result<WebSocketHandle, HttpError> {
        let closed = || HttpError::Local("Inbound WebSocket connection is closed".to_owned());
        {
            let slot = self.lock();
            if slot.is_closed {
                return Err(closed());
            }
            if let Some(active) = slot.active.as_ref().filter(|active| active.is_open_for(key)) {
                return Ok(self.handle(active, true));
            }
        }
        self.drop_active("switching outbound websocket", |_| true);
        let connection = Arc::new(dialer.connect(url.to_owned(), headers.to_request()).await?);
        if self.lock().is_closed {
            connection.close(CLOSE_NORMAL, "inbound websocket closed during dial");
            return Err(closed());
        }
        self.drop_active("superseded outbound websocket", |_| true);
        let mut slot = self.lock();
        slot.next_generation += 1;
        let active = Active {
            owner: WebSocketOwner {
                upstream_id: upstream.id.clone(),
                upstream_version: upstream.version,
                operation,
            },
            key: key.to_owned(),
            generation: slot.next_generation,
            connection,
            state: None,
        };
        let handle = self.handle(&active, false);
        slot.active = Some(active);
        Ok(handle)
    }

    fn handle(self: &Arc<Self>, active: &Active, is_reused: bool) -> WebSocketHandle {
        WebSocketHandle {
            connection: active.connection.clone(),
            is_reused,
            generation: active.generation,
            slot: self.clone(),
        }
    }

    pub fn discard(&self, key: &str, reason: &str) {
        self.drop_active(reason, |active| active.key == key);
    }

    /// Closes a connection that is not of the next turn's.
    pub fn evict_mismatched(&self, owner: &WebSocketOwner) {
        self.drop_active("switching upstream", |active| active.owner != *owner);
    }

    /// The client is gone.
    pub fn close(&self) {
        {
            let mut slot = self.lock();
            slot.is_closed = true;
            slot.cooldowns.clear();
        }
        self.drop_active("inbound websocket closed", |_| true);
    }
}

impl Active {
    fn is_open_for(&self, key: &str) -> bool {
        self.key == key && self.connection.is_open()
    }
}
