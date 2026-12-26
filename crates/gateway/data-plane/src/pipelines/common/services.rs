//! What serving one request takes. Port of `pipelines/common/services.ts`.

use std::future::Future;
use std::ops::Deref;
use std::sync::{Arc, LazyLock, OnceLock};

use anyhow::Result;
use floway_gateway_catalog::{GatewayModelCandidate, UpstreamState};
use floway_gateway_dial::{DialEnvironment, RequestDial, UpstreamDialTarget};
use floway_gateway_dump::{DumpAccumulator, Dumps};
use floway_gateway_repo::Repo;
use floway_gateway_repo::openai_responses::{StoredUpstreamResponsesState, openai_responses_hasher};
use floway_gateway_runtime::{ApiKeyCaller, Auth};
use floway_gateway_web_search::WebSearchService;
use floway_http::{BoxFuture, FetchRequest, Fetcher, HttpError, HttpResponse, WebSocketConnection, WebSocketDialer};
use floway_images::ImageProcessor;
use floway_json::Json;
use floway_platform::FileStore;
use floway_protocols::openai_responses::content_hash::OpenAIResponsesHasher;
use floway_upstream_runtime::graceful_interrupt::GracefulInterrupt;
use floway_upstream_runtime::http::HttpCapture;
use floway_upstream_runtime::registry::UpstreamRegistry;
use floway_upstream_runtime::responses_session::{ResponsesSessionStore, SessionMatch, SessionRecord};
use floway_upstream_runtime::services::{UpstreamHttp, UpstreamServices};
use floway_upstream_runtime::web_socket::WebSocketSlot;
use floway_upstream_shared::record::UpstreamSnapshot;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use crate::codex::CodexCatalogs;
use crate::pipelines::chat::ChatCodecs;
use crate::pipelines::chat::anthropic_messages::sticky::StickySessionStore;

/// What all requests share.
pub struct Environment {
    pub repo: Repo,
    pub files: Arc<FileStore>,
    pub auth: Auth,
    pub upstreams: UpstreamRegistry,
    pub dial: DialEnvironment,
    /// Reaches web search backends and Codex's releases.
    pub external: Arc<dyn Fetcher>,
    /// Reaches hosts that a request or a model names, and does not follow
    /// redirects.
    pub external_resources: Arc<dyn Fetcher>,
    pub images: Arc<dyn ImageProcessor>,
    pub dumps: Dumps,
    pub codex_catalogs: CodexCatalogs,
    pub sticky_sessions: StickySessionStore,
    pub runtime_location: String,
}

/// The connections of one request's upstreams, whose proxies are read when
/// the first one is dialed.
struct RequestHttp(Arc<RequestDial>);

struct LazyDial {
    dial: Arc<RequestDial>,
    target: UpstreamDialTarget,
}

/// A failure to read how an upstream is reached. It says nothing about the
/// upstream, so no other one is tried.
fn unreadable(error: anyhow::Error) -> HttpError {
    HttpError::Local(format!("{error:#}"))
}

impl Fetcher for LazyDial {
    fn fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let fetcher = self.dial.fetcher(&self.target).await.map_err(unreadable)?;
            fetcher.fetch(request).await
        })
    }
}

impl WebSocketDialer for LazyDial {
    fn connect(
        &self,
        url: String,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<WebSocketConnection, HttpError>> {
        Box::pin(async move {
            let dialer = self.dial.web_socket_dialer(&self.target).await.map_err(unreadable)?;
            dialer.connect(url, headers).await
        })
    }
}

impl RequestHttp {
    fn dial(&self, upstream: &UpstreamSnapshot) -> Arc<LazyDial> {
        Arc::new(LazyDial {
            dial: self.0.clone(),
            target: UpstreamDialTarget {
                id: upstream.id.clone(),
                proxy_fallback_list: upstream.proxy_fallback_list.clone(),
            },
        })
    }
}

impl UpstreamHttp for RequestHttp {
    fn fetcher(&self, upstream: &UpstreamSnapshot) -> Arc<dyn Fetcher> {
        self.dial(upstream)
    }

    fn web_socket_dialer(&self, upstream: &UpstreamSnapshot) -> Arc<dyn WebSocketDialer> {
        self.dial(upstream)
    }
}

/// `createScopedResponsesSessionStore`: the conversations of one API key that
/// upstreams remember.
struct KeySessions {
    repo: Repo,
    api_key_id: String,
    hasher: Arc<LazyHasher>,
}

type LazyHasher = LazyLock<OpenAIResponsesHasher, Box<dyn FnOnce() -> OpenAIResponsesHasher + Send>>;

impl ResponsesSessionStore for KeySessions {
    fn hasher(&self) -> &OpenAIResponsesHasher {
        &self.hasher
    }

    fn lookup_longest_prefix(
        &self,
        upstream_id: &str,
        candidates: Vec<String>,
        now_ms: i64,
    ) -> BoxFuture<'static, Result<Option<SessionMatch>>> {
        let (repo, key, upstream) = (self.repo.clone(), self.api_key_id.clone(), upstream_id.to_owned());
        Box::pin(async move {
            let found = repo
                .call(move |repo| {
                    let state = repo.upstream_responses_state();
                    state.lookup_longest_prefix(&upstream, &key, &candidates, now_ms)
                })
                .await?;
            Ok(found.map(|found| SessionMatch {
                prefix_hash: found.prefix_hash,
                response_id: found.response_id,
                expires_at: found.expires_at,
            }))
        })
    }

    fn upsert(&self, record: SessionRecord) -> BoxFuture<'static, Result<()>> {
        let repo = self.repo.clone();
        let record = StoredUpstreamResponsesState {
            upstream_id: record.upstream_id,
            api_key_id: self.api_key_id.clone(),
            prefix_hash: record.prefix_hash,
            response_id: record.response_id,
            parent_prefix_hash: record.parent_prefix_hash,
            expires_at: record.expires_at,
        };
        Box::pin(async move {
            repo.record(move |repo| repo.upstream_responses_state().upsert(&record))
                .await
        })
    }

    fn delete_ancestors(&self, upstream_id: &str, prefix_hash: &str) -> BoxFuture<'static, Result<()>> {
        let (repo, key) = (self.repo.clone(), self.api_key_id.clone());
        let (upstream, prefix) = (upstream_id.to_owned(), prefix_hash.to_owned());
        Box::pin(async move {
            let delete = move |repo: floway_gateway_repo::Ctx<'_>| {
                let state = repo.upstream_responses_state();
                state.delete_ancestors(&upstream, &key, &prefix).map(drop)
            };
            repo.record(delete).await
        })
    }
}

/// What a client's own WebSocket keeps between its turns.
#[derive(Clone)]
pub struct ConnectionServices {
    pub web_sockets: Arc<WebSocketSlot>,
    pub dial: Arc<RequestDial>,
    pub web_search: Arc<WebSearchService>,
}

/// What a turn on a client's own WebSocket takes of it.
pub struct Connection {
    pub shared: ConnectionServices,
    pub graceful_interrupt: Arc<GracefulInterrupt>,
}

pub struct RequestServices {
    pub environment: Arc<Environment>,
    pub caller: ApiKeyCaller,
    pub started_at: i64,
    /// Absent for requests nobody keeps a record of.
    pub dump: Option<Arc<DumpAccumulator>>,
    pub upstream: UpstreamServices,
    pub web_search: Arc<WebSearchService>,
    /// What a request that only tries a model out asks, whatever it names.
    /// Nothing is recorded of such a request.
    pub trial: Option<GatewayModelCandidate>,
    dial: Arc<RequestDial>,
    hasher: Arc<LazyHasher>,
    chat: Arc<OnceLock<ChatCodecs>>,
    runtime: Handle,
}

/// `GatewayServices`.
#[derive(Clone)]
pub struct Services(Arc<RequestServices>);

impl Deref for Services {
    type Target = RequestServices;

    fn deref(&self) -> &RequestServices {
        &self.0
    }
}

impl Services {
    /// `createGatewayServices`. Must be called within a Tokio runtime.
    pub fn new(
        environment: Arc<Environment>,
        caller: ApiKeyCaller,
        started_at: i64,
        dump: Option<Arc<DumpAccumulator>>,
        connection: Option<Connection>,
    ) -> Result<Self> {
        Self::create(environment, caller, started_at, dump, connection, None)
    }

    /// Those of a request that tries `candidate` out.
    pub fn for_trial(
        environment: Arc<Environment>,
        caller: ApiKeyCaller,
        candidate: GatewayModelCandidate,
    ) -> Result<Self> {
        let started_at = environment.repo.now_ms();
        Self::create(environment, caller, started_at, None, None, Some(candidate))
    }

    fn create(
        environment: Arc<Environment>,
        caller: ApiKeyCaller,
        started_at: i64,
        dump: Option<Arc<DumpAccumulator>>,
        connection: Option<Connection>,
        trial: Option<GatewayModelCandidate>,
    ) -> Result<Self> {
        let (dial, web_search) = match &connection {
            Some(connection) => (connection.shared.dial.clone(), connection.shared.web_search.clone()),
            None => {
                let web_search = WebSearchService::new(environment.repo.clone(), environment.external.clone());
                let dial = RequestDial::new(environment.dial.clone());
                (Arc::new(dial), Arc::new(web_search))
            }
        };
        let secret =
            floway_gateway_repo::server_secret::parse_server_secret(&caller.api_key.server_secret, "server secret")?
                .to_owned();
        // Most requests hash nothing, and the key table takes a while.
        let hasher: Arc<LazyHasher> = Arc::new(LazyLock::new(Box::new(move || {
            openai_responses_hasher(&secret).expect("a server secret that was parsed")
        })));
        let capture = dump.as_ref().and_then(|dump| dump.http_capture());
        let mut upstream = upstream_services(
            &environment,
            &caller,
            &dial,
            &hasher,
            capture,
            connection,
            TaskTracker::new(),
        );
        if trial.is_some() {
            // Its key is made up, and nobody goes on with the conversation.
            upstream.responses_session = None;
        }
        Ok(Self(Arc::new(RequestServices {
            environment,
            caller,
            started_at,
            dump,
            upstream,
            web_search,
            trial,
            dial,
            hasher,
            chat: Arc::default(),
            runtime: Handle::current(),
        })))
    }

    /// `subRequestServices`, for a request Floway makes of itself. What it
    /// uses and how it fails stay out of the client's log entry; the
    /// exchanges with its upstreams are still recorded.
    pub fn sub_request(&self) -> Self {
        let capture = self.upstream.capture.clone();
        let background = self.upstream.background.clone();
        let (environment, caller) = (&self.environment, &self.caller);
        Self(Arc::new(RequestServices {
            environment: environment.clone(),
            caller: caller.clone(),
            started_at: environment.repo.now_ms(),
            dump: None,
            upstream: upstream_services(environment, caller, &self.dial, &self.hasher, capture, None, background),
            web_search: self.web_search.clone(),
            trial: self.trial.clone(),
            dial: self.dial.clone(),
            hasher: self.hasher.clone(),
            chat: self.chat.clone(),
            runtime: self.runtime.clone(),
        }))
    }

    pub fn repo(&self) -> &Repo {
        &self.environment.repo
    }

    pub fn hasher(&self) -> &OpenAIResponsesHasher {
        &self.hasher
    }

    /// What seals the state that clients carry between their requests.
    pub fn chat(&self) -> &ChatCodecs {
        self.chat.get_or_init(|| {
            ChatCodecs::new(&self.caller.api_key.server_secret).expect("a server secret that was parsed")
        })
    }

    /// Does `work`, which reads the texts of `payload` that were spilled into
    /// files.
    pub async fn with_files<T: Send + 'static>(
        &self,
        payload: &Json,
        work: impl FnOnce(&FileStore) -> T + Send + 'static,
    ) -> T {
        if !payload.contains_lazy_text() {
            return work(&self.environment.files);
        }
        self.read_files(work).await
    }

    /// Does `work`, which reads files, where it may block.
    pub async fn read_files<T: Send + 'static>(&self, work: impl FnOnce(&FileStore) -> T + Send + 'static) -> T {
        let files = self.environment.files.clone();
        let work = self.0.runtime.spawn_blocking(move || work(&files));
        work.await
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic.into_panic()))
    }

    pub fn runtime(&self) -> &Handle {
        &self.0.runtime
    }

    /// Work that outlives the response. The record of the request is written
    /// after it.
    pub fn detach(&self, work: impl Future<Output = Result<()>> + Send + 'static) {
        let work = async move {
            if let Err(error) = work.await {
                tracing::error!("background work of a request failed: {error:#}");
            }
        };
        self.upstream.background.spawn_on(work, &self.runtime);
    }

    /// Waits for what was [detached](Self::detach).
    pub async fn drain(&self) {
        self.upstream.background.close();
        self.upstream.background.wait().await;
    }
}

fn upstream_services(
    environment: &Environment,
    caller: &ApiKeyCaller,
    dial: &Arc<RequestDial>,
    hasher: &Arc<LazyHasher>,
    capture: Option<Arc<dyn HttpCapture>>,
    connection: Option<Connection>,
    background: TaskTracker,
) -> UpstreamServices {
    let (web_sockets, graceful_interrupt) = connection
        .map(|connection| (connection.shared.web_sockets, connection.graceful_interrupt))
        .unzip();
    UpstreamServices {
        http: Arc::new(RequestHttp(dial.clone())),
        capture,
        repo: Arc::new(UpstreamState(environment.repo.clone())),
        files: environment.files.clone(),
        images: environment.images.clone(),
        web_sockets,
        graceful_interrupt,
        responses_session: Some(Arc::new(KeySessions {
            repo: environment.repo.clone(),
            api_key_id: caller.api_key.id.clone(),
            hasher: hasher.clone(),
        })),
        background,
    }
}
