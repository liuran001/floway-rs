//! Serves a route over a client's WebSocket. Port of
//! `gateway/data-plane/src/hosts/websocket.ts`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, FromRequestParts, Request};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use floway_gateway_contracts::request_log::RequestLogOperation;
use floway_gateway_dial::RequestDial;
use floway_gateway_dump::record::HeaderLines;
use floway_gateway_dump::{CapturedResponse, DumpAccumulator, RequestLogConfig, RequestSnapshot};
use floway_gateway_repo::settings::RequestLogSettings;
use floway_gateway_runtime::auth::{presented_api_key, resolve_api_key};
use floway_gateway_runtime::{ApiKeyCaller, AuthFailure, client_ip, header_text};
use floway_gateway_web_search::WebSearchService;
use floway_http::{BoxFuture, HttpHeaders};
use floway_json::json;
use floway_upstream_runtime::graceful_interrupt::GracefulInterrupt;
use floway_upstream_runtime::web_socket::WebSocketSlot;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::http::{strip_floway_auth, unrecorded};
use super::multipart::decode_lossy;
use crate::pipelines::common::services::{Connection, ConnectionServices, Environment, Services};
use crate::pipelines::common::{HostError, InboundResponse, json_response};

/// As the `ws` package has it.
/// <https://github.com/websockets/ws/blob/8.23.2/lib/websocket-server.js#L64>
const MAX_MESSAGE_BYTES: usize = 100 * 1024 * 1024;

/// How long the client may take to end the connection it said goodbye on.
const CLOSE_GRACE_PERIOD: Duration = Duration::from_secs(5);

/// What clients say, until they are gone.
pub type Messages = mpsc::UnboundedReceiver<Bytes>;

/// A route over WebSockets.
#[derive(Clone, Copy)]
pub struct WebSocketRoute {
    /// Serves one connection.
    pub run: fn(Arc<Client>, Messages) -> BoxFuture<'static, ()>,
    /// Of the answer to the handshake.
    pub headers: &'static [(&'static str, &'static str)],
    pub render_error: fn(HostError<'_>) -> InboundResponse,
}

/// A client's own WebSocket.
pub struct Client {
    environment: Arc<Environment>,
    raw_key: String,
    path: String,
    /// Of the handshake, without Floway's credentials.
    pub headers: Arc<HttpHeaders>,
    stated_headers: HeaderLines,
    ip: Option<String>,
    shared: ConnectionServices,
    outbound: mpsc::UnboundedSender<String>,
    /// The client is gone.
    pub gone: CancellationToken,
}

/// Who a client is now, and what is kept of its requests.
pub struct Identity {
    pub caller: ApiKeyCaller,
    request_logs: RequestLogSettings,
}

impl Client {
    pub fn environment(&self) -> &Environment {
        &self.environment
    }

    /// Whether the client may still get it.
    pub fn send(&self, message: String) -> bool {
        !self.gone.is_cancelled() && self.outbound.send(message).is_ok()
    }

    /// A key that was disabled since, or whose settings changed, counts from
    /// the next turn on.
    pub async fn authenticate(&self) -> Result<Result<Identity, AuthFailure>> {
        let raw_key = self.raw_key.clone();
        let resolve = move |repo: floway_gateway_repo::Ctx<'_>| {
            let request_logs = repo.site_settings().get()?.request_logs;
            let caller = resolve_api_key(repo, &raw_key)?;
            Ok(caller.map(|caller| Identity { caller, request_logs }))
        };
        self.environment.repo.call(resolve).await
    }

    /// `createTurnServices`: what one turn takes. `message` is what asked for
    /// it.
    pub fn services(
        &self,
        identity: Identity,
        message: &Bytes,
        started_at: i64,
        graceful_interrupt: Arc<GracefulInterrupt>,
    ) -> Result<Services> {
        let Identity { caller, request_logs } = identity;
        let environment = &self.environment;
        let captures = caller.api_key.dump_retention_seconds.is_some();
        let dump = (captures || request_logs.enabled).then(|| {
            let snapshot = RequestSnapshot {
                method: "WS".to_owned(),
                path: self.path.clone(),
                headers: if captures {
                    self.stated_headers.clone()
                } else {
                    Vec::new()
                },
                body_length: message.len() as u64,
                stream_error: None,
            };
            let request_log = request_logs.enabled.then(|| RequestLogConfig {
                user_id: caller.user.id,
                operation: RequestLogOperation::Chat,
                runtime_location: environment.runtime_location.clone(),
                client_ip: self.ip.clone().filter(|_| request_logs.record_ip),
            });
            Arc::new(DumpAccumulator::new(
                environment.repo.clone(),
                caller.api_key.id.clone(),
                snapshot,
                if captures { message.clone() } else { Bytes::new() },
                started_at,
                captures.then(|| environment.dumps.clone()),
                request_log,
            ))
        });
        let connection = Connection {
            shared: self.shared.clone(),
            graceful_interrupt,
        };
        Services::new(environment.clone(), caller, started_at, dump, Some(connection))
    }

    /// `persistTurnDump`: writes the record of a turn after its background
    /// work, which adds to it.
    pub fn record(&self, services: &Services, status: u16) {
        let Some(dump) = services.dump.clone() else { return };
        let services = services.clone();
        tokio::spawn(async move {
            services.drain().await;
            let written = dump.write_captured(CapturedResponse {
                status,
                headers: Vec::new(),
                raw_captured: false,
                streamed: true,
                bytes: Bytes::new(),
                payload_bytes: dump.sent_payload_bytes(),
                stream_error: None,
            });
            if let Err(error) = written.await {
                tracing::error!("[dump] archive write failed: {error:#}");
            }
        });
    }
}

/// The text of a message, whatever kind of message it is.
pub fn message_text(message: &Bytes) -> String {
    decode_lossy(message)
}

impl WebSocketRoute {
    pub async fn serve(self, environment: Arc<Environment>, request: Request) -> Response {
        self.upgrade(environment, request).await.unwrap_or_else(|error| {
            tracing::error!("opening a WebSocket failed: {error:#}");
            let rendered = unrecorded((self.render_error)(HostError::Panic(&error)));
            rendered.expect("errors are rendered without upstream headers")
        })
    }

    async fn upgrade(self, environment: Arc<Environment>, request: Request) -> Result<Response> {
        let (mut parts, _) = request.into_parts();
        let caller = environment.auth.data_plane(&parts.headers, &parts.uri).await?;
        if let Err(failure) = caller {
            return unrecorded((self.render_error)(HostError::Unauthorized(&failure)));
        }
        let wanted = header_text(&parts.headers, "upgrade");
        if !wanted.is_some_and(|protocol| protocol.eq_ignore_ascii_case("websocket")) {
            return unrecorded(json_response(426, json!({ "error": "Expected Upgrade: websocket" })));
        }
        let raw_key = presented_api_key(&parts.headers, &parts.uri).unwrap_or_default();
        let remote = parts.extensions.get::<ConnectInfo<SocketAddr>>().map(|info| info.0);
        let headers = HttpHeaders::from_response(&parts.headers);
        let stated_headers = headers.to_wire();
        let (outbound, sent) = mpsc::unbounded_channel();
        let client = Client {
            raw_key,
            path: parts.uri.path().to_owned(),
            headers: Arc::new(strip_floway_auth(headers)),
            stated_headers,
            ip: client_ip(&parts.headers, remote),
            shared: ConnectionServices {
                web_sockets: Arc::new(WebSocketSlot::default()),
                dial: Arc::new(RequestDial::new(environment.dial.clone())),
                web_search: Arc::new(WebSearchService::new(
                    environment.repo.clone(),
                    environment.external.clone(),
                )),
            },
            outbound,
            gone: CancellationToken::new(),
            environment,
        };

        let mut upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
            Ok(upgrade) => upgrade,
            Err(rejection) => return Ok(rejection.into_response()),
        };
        // The first one offered, which is what the `ws` package takes.
        // https://github.com/websockets/ws/blob/8.23.2/lib/websocket-server.js#L391-L403
        let protocol = upgrade.requested_protocols().next().cloned();
        if let Some(protocol) = protocol {
            upgrade.set_selected_protocol(protocol);
        }
        let upgrade = upgrade
            .max_message_size(MAX_MESSAGE_BYTES)
            .max_frame_size(MAX_MESSAGE_BYTES)
            .on_failed_upgrade(|error| tracing::error!("[websocket] {error}"));
        let mut response = upgrade.on_upgrade(move |socket| self.connected(Arc::new(client), socket, sent));
        for (name, value) in self.headers {
            let headers = response.headers_mut();
            headers.append(*name, http::HeaderValue::from_static(value));
        }
        Ok(response)
    }

    async fn connected(self, client: Arc<Client>, socket: WebSocket, mut sent: mpsc::UnboundedReceiver<String>) {
        let (mut sink, mut stream) = socket.split();
        let (heard, messages) = mpsc::unbounded_channel();
        let gone = &client.gone;
        let write = async {
            while let Some(Some(message)) = gone.run_until_cancelled(sent.recv()).await {
                if sink.send(Message::Text(message.into())).await.is_err() {
                    gone.cancel();
                }
            }
        };
        let read = async {
            while let Some(Some(Ok(message))) = gone.run_until_cancelled(stream.next()).await {
                let message = match message {
                    Message::Text(text) => text.into(),
                    Message::Binary(bytes) => bytes,
                    Message::Ping(_) | Message::Pong(_) => continue,
                    Message::Close(_) => break,
                };
                let _ = heard.send(message);
            }
            gone.cancel();
            drop(heard);
            client.shared.web_sockets.close();
            // Reading on sends the answer to the client's goodbye.
            let goodbye = async { while let Some(Ok(_)) = stream.next().await {} };
            let _ = tokio::time::timeout(CLOSE_GRACE_PERIOD, goodbye).await;
        };
        tokio::join!((self.run)(client.clone(), messages), write, read);
    }
}
