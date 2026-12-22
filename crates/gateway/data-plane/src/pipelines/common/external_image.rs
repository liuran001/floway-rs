//! Fetching the images that a request or a web search names. Port of
//! `pipelines/common/lib/external-image-fetcher.ts`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use floway_http::{FetchRequest, Fetcher, HttpError, HttpHeaders};
use futures_util::StreamExt;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use url::Url;

const MAX_REDIRECTS: usize = 5;
const DEFAULT_MAX_BYTES: usize = 50 * 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// `ExternalImageFetchResult` of a success.
#[derive(Debug, Clone)]
pub struct ExternalImage {
    /// The `content-type` header.
    pub media_type: Option<String>,
    pub data: Bytes,
}

/// The other `ExternalImageFetchResult`s.
#[derive(Debug, Clone)]
pub enum ExternalImageError {
    InvalidUrl,
    /// Of a response with this status.
    InvalidRedirect(u16),
    Http(u16),
    TooLarge(usize),
    EmptyBody,
    Timeout,
    Transport(Arc<HttpError>),
}

impl From<HttpError> for ExternalImageError {
    fn from(error: HttpError) -> Self {
        Self::Transport(Arc::new(error))
    }
}

pub type FetchedImage = Result<ExternalImage, ExternalImageError>;

/// Fetches each URL once.
pub struct ExternalImageFetcher {
    fetcher: Arc<dyn Fetcher>,
    max_bytes: usize,
    timeout: Duration,
    requests: Mutex<HashMap<String, Shared<BoxFuture<'static, FetchedImage>>>>,
}

/// `parseExternalUrl`.
fn external(url: Result<Url, url::ParseError>) -> Option<Url> {
    let mut url = url.ok()?;
    let has_credentials = !url.username().is_empty() || url.password().is_some_and(|password| !password.is_empty());
    if !matches!(url.scheme(), "http" | "https") || has_credentials {
        return None;
    }
    url.set_fragment(None);
    Some(url)
}

async fn fetch(fetcher: Arc<dyn Fetcher>, mut url: Url, max_bytes: usize) -> FetchedImage {
    for redirects in 0.. {
        let request = FetchRequest {
            url: url.as_str().to_owned(),
            method: "GET".to_owned(),
            headers: Vec::new(),
            body: None,
        };
        let response = fetcher.fetch(request).await?;
        let status = response.status;
        let headers = HttpHeaders::from_response(&response.headers);
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            let location = headers.get("location").filter(|_| redirects < MAX_REDIRECTS);
            let location = location.and_then(|location| external(url.join(location)));
            url = location.ok_or(ExternalImageError::InvalidRedirect(status))?;
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(ExternalImageError::Http(status));
        }
        let stated = headers
            .get("content-length")
            .and_then(|length| length.parse::<usize>().ok());
        if stated.is_some_and(|length| length > max_bytes) {
            return Err(ExternalImageError::TooLarge(max_bytes));
        }
        let mut data = Vec::new();
        let mut body = response.body.into_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            if data.len() + chunk.len() > max_bytes {
                return Err(ExternalImageError::TooLarge(max_bytes));
            }
            data.extend_from_slice(&chunk);
        }
        if data.is_empty() {
            return Err(ExternalImageError::EmptyBody);
        }
        return Ok(ExternalImage {
            media_type: headers.get("content-type").map(|media_type| media_type.to_string()),
            data: data.into(),
        });
    }
    unreachable!("a redirect ends the loop")
}

impl ExternalImageFetcher {
    /// `fetcher` must not follow redirects.
    pub fn new(fetcher: Arc<dyn Fetcher>, max_bytes: usize, timeout: Duration) -> Self {
        Self {
            fetcher,
            max_bytes,
            timeout,
            requests: Mutex::default(),
        }
    }

    /// One with the usual limits.
    pub fn with_defaults(fetcher: Arc<dyn Fetcher>) -> Self {
        Self::new(fetcher, DEFAULT_MAX_BYTES, DEFAULT_TIMEOUT)
    }

    pub async fn fetch(&self, url: &str) -> FetchedImage {
        let url = external(Url::parse(url)).ok_or(ExternalImageError::InvalidUrl)?;
        let request = {
            let mut requests = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
            let start = || {
                let fetched = fetch(self.fetcher.clone(), url.clone(), self.max_bytes);
                let timeout = self.timeout;
                let fetched = async move {
                    tokio::time::timeout(timeout, fetched)
                        .await
                        .unwrap_or(Err(ExternalImageError::Timeout))
                };
                fetched.boxed().shared()
            };
            requests.entry(url.to_string()).or_insert_with(start).clone()
        };
        request.await
    }
}
