//! What `gateway/dial/__tests__` states of fallback lists, on a transport
//! that answers by script.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use floway_gateway_dial::{DialEnvironment, DialPolicyError, ProxyEntry, RequestDial, Transport, UpstreamDialTarget};
use floway_gateway_repo::proxies::{BackoffRow, ProxyDialBackoffPolicy, ProxyInput};
use floway_gateway_repo::{Ctx, MigrationSource, Repo, SqlDatabase, SystemRepoEnv, apply_migrations};
use floway_http::{
    BoxFuture, DialStage, FetchRequest, HttpError, HttpRequest, HttpResponse, ProtocolErrorCode, RandomSource,
    RequestBody, ResponseBody, WebSocketConnection, WsUpgradeOptions, is_failover_transport_error,
    ws_connect_on_stream,
};
use floway_platform::FileStore;
use floway_proxy::{ProxyRequestTarget, WebSocketRequest};
use floway_upstream_shared::proxy_fallback_list::ProxyFallbackEntry;

type Outcome = Result<(), HttpError>;

/// Answers each route by its name with the outcomes queued for it, and with
/// success afterwards.
#[derive(Default)]
struct Script {
    outcomes: Mutex<HashMap<String, Vec<Outcome>>>,
    calls: Mutex<Vec<String>>,
}

impl Script {
    fn answer(&self, route: String, sent: String) -> Result<HttpResponse, HttpError> {
        self.calls.lock().unwrap().push(format!("{route} {sent}"));
        let mut outcomes = self.outcomes.lock().unwrap();
        let queued = outcomes.get_mut(&route).filter(|queued| !queued.is_empty());
        queued.map_or(Ok(()), |queued| queued.remove(0))?;
        Ok(HttpResponse {
            status: 200,
            status_text: route,
            headers: Default::default(),
            body: ResponseBody::empty(),
        })
    }

    fn fails(&self, route: &str, error: HttpError) {
        let mut outcomes = self.outcomes.lock().unwrap();
        outcomes.entry(route.to_owned()).or_default().push(Err(error));
    }

    fn routes(&self) -> Vec<String> {
        let calls = std::mem::take(&mut *self.calls.lock().unwrap());
        let routes = calls.iter().map(|call| call.split(' ').next().unwrap().to_owned());
        routes.collect()
    }
}

fn spell(target: &ProxyRequestTarget, request: &HttpRequest) -> String {
    let ProxyRequestTarget { host, port, tls, .. } = target;
    let HttpRequest {
        method, path, headers, ..
    } = request;
    format!("{method} {host} {port} {tls} {path} {headers:?} {:?}", request.body)
}

impl Transport for Script {
    fn direct_fetch(&self, request: FetchRequest) -> BoxFuture<'_, Result<HttpResponse, HttpError>> {
        let sent = format!("{} {} {:?}", request.method, request.url, request.headers);
        Box::pin(async move { self.answer("direct_fetch".to_owned(), sent) })
    }

    fn direct_connect<'a>(
        &'a self,
        target: &'a ProxyRequestTarget,
        request: &'a HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpError>> {
        Box::pin(async move { self.answer("direct_connect".to_owned(), spell(target, request)) })
    }

    fn proxied<'a>(
        &'a self,
        proxy: &'a ProxyEntry,
        target: &'a ProxyRequestTarget,
        request: &'a HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpError>> {
        Box::pin(async move { self.answer(route_name(proxy), spell(target, request)) })
    }

    fn web_socket<'a>(
        &'a self,
        proxy: Option<&'a ProxyEntry>,
        target: &'a ProxyRequestTarget,
        request: &'a WebSocketRequest,
    ) -> BoxFuture<'a, Result<WebSocketConnection, HttpError>> {
        Box::pin(async move {
            let route = proxy.map_or("direct_connect".to_owned(), route_name);
            let ProxyRequestTarget { host, port, tls, .. } = target;
            self.answer(route, format!("{host} {port} {tls} {request:?}"))?;
            Ok(accepted_connection().await)
        })
    }
}

fn route_name(proxy: &ProxyEntry) -> String {
    let timeout = proxy.dial_timeout.map(|timeout| timeout.as_secs());
    format!("{}/{timeout:?}", proxy.config.host())
}

struct Zeros;

impl RandomSource for Zeros {
    fn fill(&self, buf: &mut [u8]) {
        buf.fill(0);
    }
}

/// A connection whose peer answers for a key of zeros and is gone.
async fn accepted_connection() -> WebSocketConnection {
    let (client, mut server) = tokio::io::duplex(1024);
    let answer = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
        Sec-WebSocket-Accept: ICX+Yqv66kxgM0FcWaLWlFLwTAI=\r\n\r\n";
    tokio::io::AsyncWriteExt::write_all(&mut server, answer.as_bytes())
        .await
        .unwrap();
    let options = WsUpgradeOptions {
        host: "h".to_owned(),
        path: "/".to_owned(),
        ..WsUpgradeOptions::default()
    };
    ws_connect_on_stream(Box::new(client), &options, None, Arc::new(Zeros))
        .await
        .unwrap()
}

struct World {
    script: Arc<Script>,
    environment: DialEnvironment,
    _files: tempfile::TempDir,
}

const A: &str = "a.example/None";
const B: &str = "b.example/Some(3)";

async fn world(location: Option<&str>) -> World {
    let files = tempfile::tempdir().unwrap();
    let database = SqlDatabase::open_in_memory().unwrap();
    database
        .call_blocking(|conn| apply_migrations(conn, &MigrationSource::Embedded))
        .unwrap();
    let repo = Repo::new(
        database,
        FileStore::open(files.path()).unwrap(),
        Arc::new(SystemRepoEnv),
    );
    let proxies = [
        ("a", "http://a.example:8080", None),
        ("b", "socks5://b.example:1080", Some(3)),
        ("bad", "ftp://nowhere", None),
    ];
    repo.call(move |repo| {
        repo.conn.execute(
            "INSERT INTO upstreams (id, kind, name, created_at, updated_at, config_json, hue) VALUES ('up', 'custom', 'up', '', '', '{}', 0)",
            [],
        )?;
        for (id, url, dial_timeout_seconds) in proxies {
            repo.proxies().insert(&ProxyInput {
                id: id.to_owned(),
                name: id.to_owned(),
                url: url.to_owned(),
                dial_timeout_seconds,
            })?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let script = Arc::new(Script::default());
    let environment = DialEnvironment {
        repo,
        transport: script.clone(),
        runtime_location: location.map(str::to_owned),
    };
    World {
        script,
        environment,
        _files: files,
    }
}

fn entry(id: &str, colos: Option<&[&str]>) -> ProxyFallbackEntry {
    ProxyFallbackEntry {
        id: id.to_owned(),
        colos: colos.map(|colos| colos.iter().map(|colo| (*colo).to_owned()).collect()),
    }
}

fn upstream(list: &[&str]) -> UpstreamDialTarget {
    UpstreamDialTarget {
        id: "up".to_owned(),
        proxy_fallback_list: list.iter().map(|id| entry(id, None)).collect(),
    }
}

fn request() -> FetchRequest {
    FetchRequest {
        url: "https://[::1]:8443/v1/x?a=b#c".to_owned(),
        method: "POST".to_owned(),
        headers: vec![("X-A".to_owned(), "1".to_owned()), ("x-a".to_owned(), "2".to_owned())],
        body: Some(RequestBody::Bytes(Bytes::from_static(b"body"))),
    }
}

fn dial_error(stage: DialStage) -> HttpError {
    HttpError::dial(stage, "no way", None)
}

impl World {
    async fn fetch(&self, upstream: &UpstreamDialTarget) -> Result<HttpResponse, HttpError> {
        let dial = RequestDial::new(self.environment.clone());
        dial.fetcher(upstream).await.unwrap().fetch(request()).await
    }

    async fn backoffs(&self) -> Vec<BackoffRow> {
        let rows = self.environment.repo.call(|repo| repo.proxy_backoffs().list_all());
        rows.await.unwrap()
    }
}

#[tokio::test]
async fn tries_the_entries_in_order_until_one_answers() {
    let world = world(None).await;
    world.script.fails(A, dial_error(DialStage::ProxyHandshake));
    let response = world.fetch(&upstream(&["a", "b", "direct_connect"])).await.unwrap();
    assert_eq!(response.status_text, B);
    assert_eq!(world.script.routes(), [A, B]);
    let [failure] = &world.backoffs().await[..] else {
        panic!("one proxy failed")
    };
    assert_eq!((failure.proxy_id.as_str(), failure.upstream_id.as_str()), ("a", "up"));
    assert_eq!(failure.last_error.as_deref(), Some("[proxy-handshake] no way"));
    assert_eq!(failure.fail_count, 1);
}

#[tokio::test]
async fn a_cooling_proxy_comes_last_and_an_answer_clears_it() {
    let world = world(None).await;
    let policy = ProxyDialBackoffPolicy {
        initial_delay_seconds: 60,
        max_delay_seconds: 3600,
    };
    let failure = move |repo: Ctx<'_>| repo.proxy_backoffs().record_dial_failure("a", "up", "earlier", policy);
    world.environment.repo.call(failure).await.unwrap();
    let list = upstream(&["a", "direct_connect"]);
    assert_eq!(world.fetch(&list).await.unwrap().status_text, "direct_connect");
    assert_eq!(world.script.routes(), ["direct_connect"]);

    world.script.fails("direct_connect", dial_error(DialStage::TcpConnect));
    assert_eq!(world.fetch(&list).await.unwrap().status_text, A);
    assert_eq!(world.script.routes(), ["direct_connect", A]);
    assert_eq!(world.backoffs().await, []);
}

#[tokio::test]
async fn every_failure_is_reported_when_nothing_answers() {
    let world = world(None).await;
    world.script.fails(A, dial_error(DialStage::OuterTls));
    world
        .script
        .fails("direct_fetch", HttpError::Local("undici".to_owned()));
    let error = world
        .fetch(&upstream(&["a", "gone", "direct_fetch"]))
        .await
        .unwrap_err();
    // The list holds an unknown proxy, which is a fault of the configuration.
    assert!(!is_failover_transport_error(&error));
    let HttpError::Aggregate { message, errors } = error else {
        panic!("{error}")
    };
    assert_eq!(message, "all proxies failed at the dial layer");
    let errors: Vec<String> = errors
        .iter()
        .map(|error| format!("{}: {error}", error.name()))
        .collect();
    assert_eq!(
        errors,
        [
            "ProxyDialError: no way",
            "ProxyDialError: unknown proxy id in fallback list: gone",
            "HttpTransportError: undici",
        ]
    );

    world.script.fails("direct_connect", dial_error(DialStage::TcpConnect));
    let error = world.fetch(&upstream(&[])).await.unwrap_err();
    assert!(matches!(error, HttpError::Dial { .. }), "{error}");
    assert!(is_failover_transport_error(&error));
}

#[tokio::test]
async fn failures_past_the_dial_end_the_chain() {
    let world = world(None).await;
    let malformed = || HttpError::protocol(ProtocolErrorCode::BadStatusLine, "bad line", None);
    for route in ["a", "direct_connect"] {
        world.script.fails(if route == "a" { A } else { route }, malformed());
        let error = world.fetch(&upstream(&[route, "b"])).await.unwrap_err();
        assert!(matches!(&error, HttpError::Transport { message, .. } if message == "bad line"));
        assert_eq!(world.script.routes().len(), 1);
    }
    for route in ["a", "direct_connect", "direct_fetch"] {
        let source = HttpError::BodySource {
            message: "the file is gone".to_owned(),
            source: None,
        };
        world
            .script
            .fails(if route == "a" { A } else { route }, HttpError::transport(source));
        let error = world.fetch(&upstream(&[route, "b"])).await.unwrap_err();
        assert!(matches!(&error, HttpError::BodySource { message, .. } if message == "the file is gone"));
        assert_eq!(world.script.routes().len(), 1);
    }
    assert_eq!(world.backoffs().await, []);
}

#[tokio::test]
async fn a_malformed_proxy_fails_only_those_who_name_it() {
    let world = world(Some("HKG")).await;
    let dial = RequestDial::new(world.environment.clone());
    let fetcher = dial.fetcher(&upstream(&["direct_connect", "bad"])).await.unwrap();
    let error = fetcher.fetch(request()).await.unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("upstream up references malformed proxy bad: ")
    );
    assert!(!is_failover_transport_error(&error));
    assert_eq!(world.script.routes(), [""; 0]);

    // Nor where the entry is for elsewhere, unless all of the list is checked.
    let elsewhere = UpstreamDialTarget {
        proxy_fallback_list: vec![entry("bad", Some(&["LAX"])), entry("a", Some(&["HKG"]))],
        ..upstream(&[])
    };
    assert_eq!(world.fetch(&elsewhere).await.unwrap().status_text, A);
    let Err(DialPolicyError::InvalidProxy(message)) = world.environment.validated_fetcher(&elsewhere).await else {
        panic!("the list is invalid")
    };
    assert!(message.starts_with("upstream up references malformed proxy bad: "));
    let Err(error) = world.environment.validated_fetcher(&upstream(&["gone"])).await else {
        panic!("the list is invalid")
    };
    assert_eq!(error.to_string(), "unknown proxy id in fallback list: gone");
}

#[tokio::test]
async fn entries_for_other_places_do_not_count() {
    let list = UpstreamDialTarget {
        proxy_fallback_list: vec![entry("a", Some(&["LAX"]))],
        ..upstream(&[])
    };
    for location in [None, Some("HKG")] {
        let world = world(location).await;
        assert_eq!(world.fetch(&list).await.unwrap().status_text, "direct_connect");
    }
    let world = world(Some("LAX")).await;
    assert_eq!(world.fetch(&list).await.unwrap().status_text, A);
}

#[tokio::test]
async fn an_unsaved_list_records_nothing() {
    let world = world(None).await;
    world.script.fails(A, dial_error(DialStage::TcpConnect));
    let list = [entry(" a ", None), entry("a", None), entry("direct_connect", None)];
    let fetcher = world.environment.detached_fetcher(&list).await.unwrap();
    assert_eq!(fetcher.fetch(request()).await.unwrap().status_text, "direct_connect");
    assert_eq!(world.backoffs().await, []);
    for (id, start) in [
        ("bad", "malformed proxy bad: "),
        ("gone", "unknown proxy id in fallback list: gone"),
    ] {
        let Err(error) = world.environment.detached_fetcher(&[entry(id, None)]).await else {
            panic!("the list is invalid")
        };
        assert!(error.to_string().starts_with(start), "{error}");
    }
}

#[tokio::test]
async fn sends_the_request_as_the_dialers_take_it() {
    let world = world(None).await;
    world.fetch(&upstream(&[])).await.unwrap();
    let sent = r#"direct_connect POST ::1 8443 true /v1/x?a=b [("x-a", "1"), ("x-a", "2")] Some(Bytes(4))"#;
    assert_eq!(*world.script.calls.lock().unwrap(), [sent]);
}

#[tokio::test]
async fn claude_https_preserves_caller_header_names_for_direct_and_proxied_dials() {
    let world = world(None).await;
    let dial = RequestDial::new(world.environment.clone());
    let request = FetchRequest {
        url: "https://api.anthropic.com/v1/messages?beta=true".to_owned(),
        ..request()
    };
    for upstream in [upstream(&[]), upstream(&["a"])] {
        dial.fetcher(&upstream)
            .await
            .unwrap()
            .fetch(request.clone())
            .await
            .unwrap();
    }
    let calls = world.script.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].starts_with("direct_connect "));
    assert!(calls[1].starts_with(A));
    for call in calls.iter() {
        assert!(call.contains(r#"("X-A", "1"), ("x-a", "2")"#), "{call}");
        assert!(!call.contains(r#"("x-a", "1")"#), "{call}");
    }
}

#[tokio::test]
async fn web_sockets_take_the_same_ways() {
    let world = world(None).await;
    let connect = async |list: &[&str], url: &str| {
        let dial = RequestDial::new(world.environment.clone());
        let dialer = dial.web_socket_dialer(&upstream(list)).await.unwrap();
        let headers = vec![("X-A".to_owned(), "1".to_owned())];
        dialer.connect(url.to_owned(), headers).await
    };
    world.script.fails(A, dial_error(DialStage::ProxyHandshake));
    connect(&["a", "direct_fetch"], "wss://up.example/v1/x?a=b")
        .await
        .unwrap();
    let sent = r#"up.example 443 true WebSocketRequest { path: "/v1/x?a=b", headers: [("X-A", "1")] }"#;
    let calls = [format!("{A} {sent}"), format!("direct_connect {sent}")];
    assert_eq!(*world.script.calls.lock().unwrap(), calls);
    assert_eq!(world.backoffs().await.len(), 1);
    world.script.routes();

    // An answer to the upgrade ends the chain, whatever it says.
    let refusal = HttpError::UpgradeRejected {
        status: 429,
        status_text: String::new(),
        headers: Vec::new(),
        body: Bytes::new(),
    };
    world.script.fails("direct_connect", refusal);
    let error = connect(&["direct_connect", "b"], "ws://up.example:81/")
        .await
        .unwrap_err();
    assert!(matches!(error, HttpError::UpgradeRejected { status: 429, .. }));
    assert_eq!(world.script.routes(), ["direct_connect"]);
}
