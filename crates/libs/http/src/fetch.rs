//! `Fetcher`, and the one that Node's own `fetch` was: HTTP/1.1 over pooled
//! connections. Port of `platforms/node/src/fetch.ts` with what undici does
//! under it.
//!
//! The head goes out as the caller wrote it: every line in its order and the
//! case of its name, repeated names as separate lines, a credential where the
//! caller put it. The lines the client adds itself follow the caller's, and
//! only for names the caller did not give: undici's, or for the host Claude
//! Code reaches with Bun's `fetch`, the ones Bun adds. The caller's
//! Content-Length keeps its place with the body's real length; without one, it
//! comes last.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt};
use http::header::LOCATION;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, BodyStream as HttpBodyStream, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use url::{Host, Position, Url};

use crate::body::{ReplayableBody, RequestBody, ResponseBody};
use crate::bun_fetch::{self, is_bun_fetch_target};
use crate::client::HttpResponse;
use crate::decode::decode_content_encoding;
use crate::error::HttpError;
use crate::ordered_head::WireLine;
use crate::pool::{Origin, OutgoingBody, Pool};
use crate::socket::{NOT_PUBLIC, is_public, normalize_dial_host};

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

/// The runtime's `fetch`. Clones share the pool.
#[derive(Clone)]
pub struct PooledFetcher {
    pool: Arc<Pool>,
    follows_redirects: bool,
}

impl PooledFetcher {
    fn new(only_public: bool, follows_redirects: bool) -> Self {
        Self {
            pool: Arc::new(Pool::new(only_public)),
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

/// The client whose own header lines a request carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Client {
    /// undici under Node's `fetch`.
    Undici,
    /// Bun's `fetch`, which Claude Code reaches `api.anthropic.com` with:
    /// see [`is_bun_fetch_target`].
    BunFetch,
}

impl Client {
    fn for_url(url: &Url) -> Self {
        match is_bun_fetch_target(url.host_str().unwrap_or_default(), url.scheme() == "https") {
            true => Self::BunFetch,
            false => Self::Undici,
        }
    }

    /// The lines it adds behind the caller's, in this order, unless the
    /// caller gave one of that name.
    fn own_lines(self, url: &Url) -> Vec<(&'static str, String)> {
        let host = url.host_str().unwrap_or_default();
        let authority = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        match self {
            // undici writes `host` and `connection` itself, and `fetch` adds
            // the rest to the header list.
            // <https://github.com/nodejs/undici/blob/7392d6f9f565e550e9047458c275ae77aeaefbb9/lib/web/fetch/index.js>
            // <https://github.com/nodejs/undici/blob/7392d6f9f565e550e9047458c275ae77aeaefbb9/lib/dispatcher/client-h1.js>
            Self::Undici => {
                let codings = if url.scheme() == "https" {
                    "br, gzip, deflate"
                } else {
                    "gzip, deflate"
                };
                vec![
                    ("host", authority),
                    ("connection", "keep-alive".to_owned()),
                    ("accept", "*/*".to_owned()),
                    ("accept-language", "*".to_owned()),
                    ("sec-fetch-mode", "cors".to_owned()),
                    ("user-agent", "node".to_owned()),
                    ("accept-encoding", codings.to_owned()),
                ]
            }
            Self::BunFetch => bun_fetch::own_lines(&authority),
        }
    }

    fn content_length_name(self) -> &'static str {
        match self {
            Self::Undici => "content-length",
            Self::BunFetch => bun_fetch::CONTENT_LENGTH,
        }
    }
}

/// The caller's lines as they go out. The body says how it is framed, so a
/// Transfer-Encoding line is dropped, and only the first Content-Length line
/// stays, to mark where the length goes.
fn caller_lines(lines: &[(String, String)]) -> Result<Vec<WireLine>, HttpError> {
    let mut out = Vec::with_capacity(lines.len());
    let mut has_length = false;
    for (name, value) in lines {
        let invalid = || HttpError::Local(format!("Headers.append: {name:?} is an invalid header."));
        HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
        // One byte per character, as a ByteString is sent.
        let bytes: Option<Vec<u8>> = value
            .trim_matches([' ', '\t', '\r', '\n'])
            .chars()
            .map(latin1)
            .collect();
        let value = bytes
            .filter(|bytes| HeaderValue::from_bytes(bytes).is_ok())
            .ok_or_else(invalid)?;
        let is_length = name.eq_ignore_ascii_case("content-length");
        if name.eq_ignore_ascii_case("transfer-encoding") || (is_length && has_length) {
            continue;
        }
        has_length |= is_length;
        out.push(WireLine {
            name: name.clone(),
            value: value.into(),
        });
    }
    Ok(out)
}

fn latin1(character: char) -> Option<u8> {
    u8::try_from(u32::from(character)).ok()
}

/// Every line of the head of a request to `url`, in wire order.
fn head_lines(caller: &[WireLine], url: &Url, length: Option<u64>) -> Vec<WireLine> {
    let client = Client::for_url(url);
    let mut lines: Vec<(String, Bytes)> = caller
        .iter()
        .map(|line| (line.name.clone(), line.value.clone()))
        .collect();
    bun_fetch::fill_in(&mut lines, client.own_lines(url), length, client.content_length_name());
    lines
        .into_iter()
        .map(|(name, value)| WireLine { name, value })
        .collect()
}

/// The same lines for hyper, which frames the request by them.
fn header_map(lines: &[WireLine]) -> Result<HeaderMap, HttpError> {
    let mut map = HeaderMap::with_capacity(lines.len());
    for line in lines {
        let invalid = || HttpError::Local(format!("Headers.append: {:?} is an invalid header.", line.name));
        let name = HeaderName::from_bytes(line.name.as_bytes()).map_err(|_| invalid())?;
        let value = HeaderValue::from_maybe_shared(line.value.clone()).map_err(|_| invalid())?;
        map.append(name, value);
    }
    Ok(map)
}

fn origin(url: &Url) -> Result<Origin, HttpError> {
    let tls = match url.scheme() {
        "https" => true,
        "http" => false,
        _ => return Err(failed("unknown scheme")),
    };
    let host = url.host_str().filter(|host| !host.is_empty());
    let host = host.ok_or_else(|| failed("URL has no host"))?;
    Ok(Origin {
        tls,
        host: normalize_dial_host(host).to_owned(),
        port: url.port_or_known_default().unwrap_or(if tls { 443 } else { 80 }),
    })
}

/// Fetch §http-network-fetch allows this many.
const MAX_REDIRECTS: usize = 20;

impl PooledFetcher {
    async fn run(&self, request: FetchRequest) -> Result<HttpResponse, HttpError> {
        let mut url = Url::parse(&request.url)
            .map_err(|error| HttpError::Local(format!("Failed to parse URL from {}: {error}", request.url)))?;
        let mut method = Method::from_bytes(request.method.as_bytes())
            .map_err(|_| HttpError::Local(format!("'{}' is not a valid HTTP method.", request.method)))?;
        let mut headers = caller_lines(&request.headers)?;
        let mut body = request.body;

        for _ in 0..=MAX_REDIRECTS {
            let origin = origin(&url)?;
            let lines = head_lines(&headers, &url, body.as_ref().map(RequestBody::content_length));
            let mut sent = http::Request::new(outgoing(body.as_ref()));
            *sent.method_mut() = method.clone();
            *sent.uri_mut() = url[Position::BeforePath..Position::AfterQuery]
                .parse()
                .map_err(failed)?;
            *sent.headers_mut() = header_map(&lines)?;
            let response = self.pool.send(&origin, &lines, sent).await.map_err(failed)?;
            let Some(next) = redirect(&url, &response).filter(|_| self.follows_redirects) else {
                return to_response(response);
            };
            let next = next?;
            let drops_body = match response.status() {
                StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => method == Method::POST,
                StatusCode::SEE_OTHER => method != Method::GET,
                _ => false,
            };
            let mut drop_lines = |names: &[&str]| {
                headers.retain(|line| !names.iter().any(|name| line.name.eq_ignore_ascii_case(name)));
            };
            if drops_body {
                method = Method::GET;
                body = None;
                drop_lines(&[
                    "content-encoding",
                    "content-language",
                    "content-location",
                    "content-type",
                ]);
            }
            // Fetch §http-redirect-fetch: credentials stay with their origin.
            if next.origin() != url.origin() {
                drop_lines(&["authorization", "proxy-authorization", "cookie", "host"]);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(lines: &[(&str, &str)]) -> Vec<WireLine> {
        let lines: Vec<(String, String)> = lines.iter().map(|(n, v)| ((*n).into(), (*v).into())).collect();
        caller_lines(&lines).unwrap()
    }

    fn wire(lines: &[WireLine]) -> Vec<(String, String)> {
        let text = |value: &Bytes| String::from_utf8(value.to_vec()).unwrap();
        lines
            .iter()
            .map(|line| (line.name.clone(), text(&line.value)))
            .collect()
    }

    fn pairs(lines: &[(&str, &str)]) -> Vec<(String, String)> {
        lines.iter().map(|(n, v)| ((*n).into(), (*v).into())).collect()
    }

    #[test]
    fn own_lines_only_fill_in_behind_the_callers() {
        let url = Url::parse("http://[::1]:8080/a").unwrap();
        let given = caller(&[
            ("Accept", "application/json"),
            ("Authorization", " Bearer k "),
            ("x-a", "1"),
            ("transfer-encoding", "chunked"),
            ("Content-Length", "999"),
            ("x-a", "2"),
            ("content-length", "1"),
            ("User-Agent", "agent"),
        ]);
        assert_eq!(
            wire(&head_lines(&given, &url, Some(4))),
            pairs(&[
                ("Accept", "application/json"),
                ("Authorization", "Bearer k"),
                ("x-a", "1"),
                ("Content-Length", "4"),
                ("x-a", "2"),
                ("User-Agent", "agent"),
                ("host", "[::1]:8080"),
                ("connection", "keep-alive"),
                ("accept-language", "*"),
                ("sec-fetch-mode", "cors"),
                ("accept-encoding", "gzip, deflate"),
            ])
        );
        // Without a body there is no length to give.
        let lines = head_lines(&given, &url, None);
        assert!(
            !lines
                .iter()
                .any(|line| line.name.eq_ignore_ascii_case("content-length"))
        );
    }

    #[test]
    fn bun_adds_its_own_tail_for_claude_code_messages() {
        let url = Url::parse("https://api.anthropic.com/v1/messages?beta=true").unwrap();
        let given = caller(&[("Accept", "application/json"), ("Authorization", "Bearer k")]);
        assert_eq!(
            wire(&head_lines(&given, &url, Some(2))),
            pairs(&[
                ("Accept", "application/json"),
                ("Authorization", "Bearer k"),
                ("Connection", "keep-alive"),
                ("Host", "api.anthropic.com"),
                ("Accept-Encoding", "gzip, deflate, br, zstd"),
                ("Content-Length", "2"),
            ])
        );
        let url = Url::parse("https://platform.claude.com/v1/oauth/token").unwrap();
        assert_eq!(Client::for_url(&url), Client::Undici);
    }

    #[test]
    fn invalid_lines_are_refused_before_anything_is_sent() {
        for (name, value) in [("bad name", "v"), ("x", "line\nbreak"), ("x", "\u{100}")] {
            let error = caller_lines(&[(name.into(), value.into())]).unwrap_err();
            assert!(matches!(error, HttpError::Local(message) if message.contains("is an invalid header")));
        }
    }
}
