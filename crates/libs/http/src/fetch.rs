//! `Fetcher`, and the one that Node's own `fetch` was: HTTP/1.1 over pooled
//! connections. Port of `platforms/node/src/fetch.ts` with what undici does
//! under it.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt};
use http::header::{ACCEPT, ACCEPT_ENCODING, ACCEPT_LANGUAGE, CONTENT_LENGTH, LOCATION, USER_AGENT};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, BodyStream as HttpBodyStream, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tower_service::Service;
use url::{Host, Url};

use crate::body::{ReplayableBody, RequestBody, ResponseBody};
use crate::client::HttpResponse;
use crate::decode::decode_content_encoding;
use crate::error::HttpError;
use crate::io::BoxedIo;
use crate::socket::{NOT_PUBLIC, connect_tcp, connect_tcp_public, is_public, normalize_dial_host};
use crate::tls::{TlsClientProfile, TlsOptions, start_tls};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The arguments of `Fetcher`. Dropping the future of a fetch is what
/// aborting its signal was.
#[derive(Clone, Debug)]
pub struct FetchRequest {
    pub url: String,
    pub method: String,
    /// Header lines in wire order; repeated names stay separate lines.
    pub headers: Vec<(String, String)>,
    pub body: Option<RequestBody>,
}

/// `Fetcher`: how an upstream is reached.
pub trait Fetcher: Send + Sync {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>>;
}

struct Pooled(BoxedIo);

impl AsyncRead for Pooled {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Pooled {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl Connection for Pooled {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}

/// Opens the pool's connections as a direct dial does.
#[derive(Clone)]
struct Connector {
    only_public: bool,
}

impl Service<Uri> for Connector {
    type Response = TokioIo<Pooled>;
    type Error = io::Error;
    type Future = BoxFuture<'static, io::Result<Self::Response>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let only_public = self.only_public;
        Box::pin(async move {
            let tls = uri.scheme_str() == Some("https");
            let host = normalize_dial_host(uri.host().unwrap_or_default()).to_owned();
            let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
            let connected = match only_public {
                true => connect_tcp_public(&host, port).await?,
                false => connect_tcp(&host, port).await?,
            };
            let mut stream: BoxedIo = Box::new(connected);
            if tls {
                let profile = TlsClientProfile::for_host(&host);
                let alpn = match profile {
                    TlsClientProfile::ClaudeCodeOAuth => None,
                    _ => Some(vec!["http/1.1".to_owned()]),
                };
                let options = TlsOptions {
                    host,
                    alpn,
                    profile,
                    ..TlsOptions::default()
                };
                stream = start_tls(stream, &options).await?.0;
            }
            Ok(TokioIo::new(Pooled(stream)))
        })
    }
}

type OutgoingBody = UnsyncBoxBody<Bytes, HttpError>;

/// The runtime's `fetch`. Clones share the pool.
#[derive(Clone)]
pub struct PooledFetcher {
    client: Client<Connector, OutgoingBody>,
    follows_redirects: bool,
}

impl PooledFetcher {
    fn new(only_public: bool, follows_redirects: bool) -> Self {
        let client = Client::builder(TokioExecutor::new()).build(Connector { only_public });
        Self {
            client,
            follows_redirects,
        }
    }
}

impl Default for PooledFetcher {
    fn default() -> Self {
        Self::new(false, true)
    }
}

/// `createNodeExternalResourceFetcher`: fetches what a request or a model
/// names, so it reaches nothing but the public internet. Redirects are left to
/// the caller. Clones share the pool.
#[derive(Clone)]
pub struct PublicFetcher(PooledFetcher);

impl Default for PublicFetcher {
    fn default() -> Self {
        Self(PooledFetcher::new(true, false))
    }
}

impl Fetcher for PublicFetcher {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        let host = Url::parse(&request.url).ok().and_then(|url| match url.host()? {
            Host::Domain(_) => None,
            Host::Ipv4(address) => Some(address.into()),
            Host::Ipv6(address) => Some(address.into()),
        });
        if host.is_some_and(|address| !is_public(address)) {
            return Box::pin(async { Err(HttpError::transport(NOT_PUBLIC)) });
        }
        self.0.fetch(request)
    }
}

/// Fetch §main-fetch: a network error is a `TypeError` with this text.
fn failed(cause: impl Into<crate::BoxError>) -> HttpError {
    HttpError::Transport {
        message: "fetch failed".to_owned(),
        source: Some(cause.into()),
    }
}

/// Fails a stream that is not as long as it says.
fn held_to_length(body: &dyn ReplayableBody) -> impl Stream<Item = Result<Bytes, HttpError>> + Send + use<> {
    let mut left = Some(body.content_length());
    let end = futures_util::stream::once(async { Ok(Bytes::new()) });
    body.open().chain(end).map(move |chunk| {
        let chunk = chunk?;
        let is_end = chunk.is_empty();
        let remaining = left.unwrap_or(0).checked_sub(chunk.len() as u64);
        match remaining {
            Some(remaining) if !is_end || remaining == 0 => {
                left = Some(remaining);
                Ok(chunk)
            }
            _ => Err(HttpError::Local(
                "Request body length does not match content-length header".to_owned(),
            )),
        }
    })
}

fn outgoing(body: Option<&RequestBody>) -> OutgoingBody {
    match body {
        None => UnsyncBoxBody::new(Full::default().map_err(|never| match never {})),
        Some(RequestBody::Bytes(bytes)) => UnsyncBoxBody::new(Full::new(bytes.clone()).map_err(|never| match never {})),
        Some(RequestBody::Replayable(body)) => {
            UnsyncBoxBody::new(StreamBody::new(held_to_length(body.as_ref()).map_ok(Frame::data)))
        }
    }
}

/// The headers undici's `fetch` sends unless the caller does.
/// <https://github.com/nodejs/undici/blob/7392d6f9f565e550e9047458c275ae77aeaefbb9/lib/web/fetch/index.js>
fn default_headers(is_https: bool) -> [(HeaderName, &'static str); 5] {
    let codings = if is_https { "br, gzip, deflate" } else { "gzip, deflate" };
    [
        (ACCEPT, "*/*"),
        (ACCEPT_LANGUAGE, "*"),
        (HeaderName::from_static("sec-fetch-mode"), "cors"),
        (USER_AGENT, "node"),
        (ACCEPT_ENCODING, codings),
    ]
}

fn header_map(lines: &[(String, String)]) -> Result<HeaderMap, HttpError> {
    let mut headers = HeaderMap::new();
    for (name, value) in lines {
        let invalid = || HttpError::Local(format!("Headers.append: {name:?} is an invalid header."));
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
        // One byte per character, as a ByteString is sent.
        let bytes: Option<Vec<u8>> = value
            .trim_matches([' ', '\t', '\r', '\n'])
            .chars()
            .map(latin1)
            .collect();
        let value = bytes.and_then(|bytes| HeaderValue::from_bytes(&bytes).ok());
        headers.append(name, value.ok_or_else(invalid)?);
    }
    Ok(headers)
}

fn latin1(character: char) -> Option<u8> {
    u8::try_from(u32::from(character)).ok()
}

/// Fetch §http-network-fetch allows this many.
const MAX_REDIRECTS: usize = 20;

impl PooledFetcher {
    async fn run(&self, request: FetchRequest) -> Result<HttpResponse, HttpError> {
        let mut url = Url::parse(&request.url)
            .map_err(|error| HttpError::Local(format!("Failed to parse URL from {}: {error}", request.url)))?;
        let mut method = Method::from_bytes(request.method.as_bytes())
            .map_err(|_| HttpError::Local(format!("'{}' is not a valid HTTP method.", request.method)))?;
        let mut headers = header_map(&request.headers)?;
        for (name, value) in default_headers(url.scheme() == "https") {
            headers.entry(name).or_insert(HeaderValue::from_static(value));
        }
        headers.remove(CONTENT_LENGTH);
        let mut body = request.body;

        for _ in 0..=MAX_REDIRECTS {
            let mut sent = http::Request::new(outgoing(body.as_ref()));
            *sent.method_mut() = method.clone();
            *sent.uri_mut() = url.as_str().parse().map_err(failed)?;
            *sent.headers_mut() = headers.clone();
            if let Some(body) = &body {
                sent.headers_mut().insert(CONTENT_LENGTH, body.content_length().into());
            }
            let response = self.client.request(sent).await.map_err(failed)?;
            let Some(next) = redirect(&url, &response).filter(|_| self.follows_redirects) else {
                return to_response(response);
            };
            let next = next?;
            let drops_body = match response.status() {
                StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => method == Method::POST,
                StatusCode::SEE_OTHER => method != Method::GET,
                _ => false,
            };
            if drops_body {
                method = Method::GET;
                body = None;
                for name in [
                    "content-encoding",
                    "content-language",
                    "content-location",
                    "content-type",
                ] {
                    headers.remove(name);
                }
            }
            // Fetch §http-redirect-fetch: credentials stay with their origin.
            if next.origin() != url.origin() {
                for name in ["authorization", "proxy-authorization", "cookie", "host"] {
                    headers.remove(name);
                }
            }
            url = next;
        }
        Err(failed("redirect count exceeded"))
    }
}

/// Where a response redirects to, if it does.
fn redirect(url: &Url, response: &http::Response<Incoming>) -> Option<Result<Url, HttpError>> {
    if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let location = String::from_utf8_lossy(response.headers().get(LOCATION)?.as_bytes()).into_owned();
    Some(match url.join(&location) {
        Ok(next) if matches!(next.scheme(), "http" | "https") => Ok(next),
        Ok(_) => Err(failed("URL scheme must be a HTTP(S) scheme")),
        Err(error) => Err(failed(error)),
    })
}

fn to_response(response: http::Response<Incoming>) -> Result<HttpResponse, HttpError> {
    let (parts, body) = response.into_parts();
    let mut headers = parts.headers;
    let status = parts.status.as_u16();
    let reason = parts.extensions.get::<hyper::ext::ReasonPhrase>();
    let status_text = match reason {
        Some(reason) => reason.as_bytes().iter().copied().map(char::from).collect(),
        None => parts.status.canonical_reason().unwrap_or_default().to_owned(),
    };
    let body = match status {
        204 | 304 => ResponseBody::empty(),
        _ => {
            let data = HttpBodyStream::new(body).try_filter_map(|frame| async { Ok(frame.into_data().ok()) });
            // What undici makes of a connection lost midway.
            let data = data.map_err(|error| HttpError::Transport {
                message: "terminated".to_owned(),
                source: Some(error.into()),
            });
            ResponseBody::from_stream(decode_content_encoding(Box::pin(data), &mut headers)?)
        }
    };
    Ok(HttpResponse {
        status,
        status_text,
        headers,
        body,
    })
}

impl Fetcher for PooledFetcher {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(self.run(request))
    }
}
