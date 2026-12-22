//! HTTP over a fallback list. Port of
//! `gateway/dial/src/{fetcher,replayable-request}.ts`.

use std::sync::Arc;

use floway_http::{
    BoxFuture, FetchRequest, Fetcher, HttpError, HttpRequest, HttpResponse, PooledFetcher, normalize_dial_host,
};
use floway_proxy::{DialOptions, ProxyRequestTarget, run_direct_connect_request, run_proxied_request};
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
}

/// The network.
pub struct NetworkTransport {
    pub fetcher: PooledFetcher,
    pub options: DialOptions,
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
            let options = DialOptions {
                dial_timeout: proxy.dial_timeout,
                ..self.options.clone()
            };
            run_proxied_request(&proxy.config, target, request, &options).await
        })
    }
}

/// `buildPreparedRequest`: where the request goes and what is sent there.
fn prepare(request: &FetchRequest) -> Result<(ProxyRequestTarget, HttpRequest), HttpError> {
    let url = Url::parse(&request.url).map_err(|_| HttpError::Local("Invalid URL".to_owned()))?;
    let tls = url.scheme() == "https";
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
    let headers = request.headers.iter();
    let sent = HttpRequest {
        method: request.method.clone(),
        path,
        headers: headers
            .map(|(name, value)| (name.to_lowercase(), value.clone()))
            .collect(),
        body: request.body.clone(),
    };
    Ok((target, sent))
}

/// `createFetcher`.
pub(crate) struct FallbackFetcher {
    /// Or what is wrong with the upstream's list.
    pub(crate) fallback: Result<FallbackDial, HttpError>,
    pub(crate) transport: Arc<dyn Transport>,
}

impl Fetcher for FallbackFetcher {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let fallback = match &self.fallback {
                Ok(fallback) => fallback,
                Err(error) => return Err(HttpError::Local(error.to_string())),
            };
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
