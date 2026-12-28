//! HTTP and WebSockets over a fallback list. Port of
//! `gateway/dial/src/{fetcher,replayable-request,websocket-dialer}.ts`.

use std::sync::Arc;

use floway_http::{
    BoxFuture, FetchRequest, Fetcher, HttpError, HttpRequest, HttpResponse, PooledFetcher, WebSocketConnection,
    WebSocketDialer, is_bun_fetch_target, normalize_dial_host,
};
use floway_proxy::{
    DialOptions, ProxyRequestTarget, WebSocketRequest, run_direct_connect_request, run_direct_connect_web_socket,
    run_proxied_request, run_proxied_web_socket,
};
use url::Url;

use crate::catalog::ProxyEntry;
use crate::fallback::{FallbackDial, Route, classify_transport_error};

/// The ways a request leaves the process.
pub trait Transport: Send + Sync {
    /// `direct_fetch`: over the runtime's pooled connections.
    fn direct_fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>>;

    fn direct_connect<'a>(
        &'a self,
        target: &'a ProxyRequestTarget,
        request: &'a HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpError>>;

    fn proxied<'a>(
        &'a self,
        proxy: &'a ProxyEntry,
        target: &'a ProxyRequestTarget,
        request: &'a HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpError>>;

    /// Through a proxy, or directly without one.
    fn web_socket<'a>(
        &'a self,
        proxy: Option<&'a ProxyEntry>,
        target: &'a ProxyRequestTarget,
        request: &'a WebSocketRequest,
    ) -> BoxFuture<'a, Result<WebSocketConnection, HttpError>>;
}

/// The network.
pub struct NetworkTransport {
    pub fetcher: PooledFetcher,
    pub options: DialOptions,
}

impl NetworkTransport {
    fn options_for(&self, proxy: &ProxyEntry) -> DialOptions {
        DialOptions {
            dial_timeout: proxy.dial_timeout,
            ..self.options.clone()
        }
    }
}

impl Transport for NetworkTransport {
    fn direct_fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        self.fetcher.fetch(request)
    }

    fn direct_connect<'a>(
        &'a self,
        target: &'a ProxyRequestTarget,
        request: &'a HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpError>> {
        Box::pin(run_direct_connect_request(target, request, &self.options))
    }

    fn proxied<'a>(
        &'a self,
        proxy: &'a ProxyEntry,
        target: &'a ProxyRequestTarget,
        request: &'a HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let options = self.options_for(proxy);
            run_proxied_request(&proxy.config, target, request, &options).await
        })
    }

    fn web_socket<'a>(
        &'a self,
        proxy: Option<&'a ProxyEntry>,
        target: &'a ProxyRequestTarget,
        request: &'a WebSocketRequest,
    ) -> BoxFuture<'a, Result<WebSocketConnection, HttpError>> {
        Box::pin(async move {
            let Some(proxy) = proxy else {
                return run_direct_connect_web_socket(target, request, &self.options).await;
            };
            let options = self.options_for(proxy);
            run_proxied_web_socket(&proxy.config, target, request, &options).await
        })
    }
}

/// The host a URL names and the path to ask it for.
fn locate(url: &str) -> Result<(ProxyRequestTarget, String), HttpError> {
    let url = Url::parse(url).map_err(|_| HttpError::Local("Invalid URL".to_owned()))?;
    let tls = matches!(url.scheme(), "https" | "wss");
    let target = ProxyRequestTarget {
        host: normalize_dial_host(url.host_str().unwrap_or_default()).to_owned(),
        port: url.port().unwrap_or(if tls { 443 } else { 80 }),
        tls,
        ..ProxyRequestTarget::default()
    };
    let mut path = url.path().to_owned();
    // A bare "?" is no query to `URL.search`.
    if let Some(query) = url.query().filter(|query| !query.is_empty()) {
        path.push('?');
        path.push_str(query);
    }
    Ok((target, path))
}

/// `buildPreparedRequest`: where the request goes and what is sent there.
fn prepare(request: &FetchRequest) -> Result<(ProxyRequestTarget, HttpRequest), HttpError> {
    let (target, path) = locate(&request.url)?;
    let bun = is_bun_fetch_target(&target.host, target.tls);
    let headers = request.headers.iter();
    let sent = HttpRequest {
        method: request.method.clone(),
        path,
        headers: headers
            .map(|(name, value)| (if bun { name.clone() } else { name.to_lowercase() }, value.clone()))
            .collect(),
        body: request.body.clone(),
    };
    Ok((target, sent))
}

/// `createFetcher` and `createWebSocketDialer`.
pub(crate) struct FallbackFetcher {
    /// Or what is wrong with the upstream's list.
    pub(crate) fallback: Result<FallbackDial, HttpError>,
    pub(crate) transport: Arc<dyn Transport>,
}

impl FallbackFetcher {
    fn fallback(&self) -> Result<&FallbackDial, HttpError> {
        let list = self.fallback.as_ref();
        list.map_err(|error| HttpError::Local(error.to_string()))
    }
}

impl WebSocketDialer for FallbackFetcher {
    fn connect(
        &self,
        url: String,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<WebSocketConnection, HttpError>> {
        Box::pin(async move {
            let fallback = self.fallback()?;
            let (target, path) = locate(&url)?;
            let request = WebSocketRequest { path, headers };
            let (target, request) = (&target, &request);
            // The runtime has no pooled upgrades, so `direct_fetch` connects.
            let attempt = |route: Route<'_>| {
                let proxy = match route {
                    Route::DirectFetch | Route::DirectConnect => None,
                    Route::Proxied(proxy) => Some(proxy.clone()),
                };
                async move {
                    let connected = self.transport.web_socket(proxy.as_ref(), target, request).await;
                    connected.map_err(classify_transport_error)
                }
            };
            fallback.run(attempt).await
        })
    }
}

impl Fetcher for FallbackFetcher {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let fallback = self.fallback()?;
            let request = &request;
            let attempt = |route: Route<'_>| {
                let sent = match route {
                    Route::DirectFetch => {
                        let fetched = self.transport.direct_fetch(request.clone());
                        return Box::pin(async move { fetched.await.map_err(classify_transport_error) })
                            as BoxFuture<'_, _>;
                    }
                    Route::DirectConnect => None,
                    Route::Proxied(proxy) => Some(proxy.clone()),
                };
                Box::pin(async move {
                    let (target, prepared) = prepare(request)?;
                    let response = match &sent {
                        None => self.transport.direct_connect(&target, &prepared).await,
                        Some(proxy) => self.transport.proxied(proxy, &target, &prepared).await,
                    };
                    response.map_err(classify_transport_error)
                })
            };
            fallback.run(attempt).await
        })
    }
}
