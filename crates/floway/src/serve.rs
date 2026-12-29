//! Startup sequence of `platforms/node/entry.ts`: open the files directory and
//! the database, refuse a production start without `ADMIN_KEY`, migrate, then
//! serve until SIGINT or SIGTERM.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail};
use axum::Router;
use axum::extract::{ConnectInfo, Request};
use axum::serve::{Listener as _, ListenerExt as _};
use floway_gateway_app::{Gateway, GatewayOptions};
use floway_gateway_repo::{MigrationSource, Repo, SqlDatabase, SystemRepoEnv, apply_migrations};
use floway_platform::{Env, FileStore};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpSocket};
use tower::ServiceExt as _;

use crate::config::Config;
use crate::static_web::{AssetSource, with_static_web};

/// `server.headersTimeout` of Node. Here it also ends connections that wait
/// for their next request.
/// <https://nodejs.org/api/http.html#serverheaderstimeout>
const HEADERS_TIMEOUT: Duration = Duration::from_secs(60);

struct Platform {
    db: SqlDatabase,
    files: FileStore,
}

/// `bootstrapNodePlatform`: the files store creates its root, then the
/// database opens inside the (now existing) data directory.
fn bootstrap(config: &Config) -> anyhow::Result<Platform> {
    let files =
        FileStore::open(&config.files_dir).with_context(|| format!("open files dir {}", config.files_dir.display()))?;
    let db = SqlDatabase::open(&config.db_path)?;
    Ok(Platform { db, files })
}

async fn migrate(config: &Config, db: &SqlDatabase) -> anyhow::Result<()> {
    let source = match &config.migrations_dir {
        Some(dir) => MigrationSource::Directory(dir.clone()),
        None => MigrationSource::Embedded,
    };
    let applied = db.call(move |conn| apply_migrations(conn, &source)).await?;
    if !applied.is_empty() {
        tracing::info!(
            count = applied.len(),
            last = applied.last().map(String::as_str),
            "applied migrations"
        );
    }
    Ok(())
}

pub async fn migrate_only(config: Config) -> anyhow::Result<()> {
    let platform = bootstrap(&config)?;
    migrate(&config, &platform.db).await
}

/// Serves until a signal arrives and returns the exit code the Node target
/// uses for it (130 for SIGINT, 143 for SIGTERM).
pub async fn serve(config: Config) -> anyhow::Result<i32> {
    let platform = bootstrap(&config)?;

    // Passwordless admin auth is a dev-only shortcut; a production instance
    // without ADMIN_KEY must fail at boot, not at the first admin request.
    if config.production && config.admin_key.is_none() {
        bail!("NODE_ENV=production requires ADMIN_KEY. Passwordless admin login is only allowed on dev instances.");
    }

    migrate(&config, &platform.db).await?;

    let db = platform.db.with_journal(config.journal_mode)?;

    let gateway = Gateway::new(GatewayOptions {
        repo: Repo::new(db.clone(), platform.files, Arc::new(SystemRepoEnv)),
        admin_key: config.admin_key,
        production: config.production,
        runtime_location: config.runtime_location,
        env: Env::process(),
    });
    let assets = match &config.web_dist_dir {
        Some(dir) => AssetSource::Directory(Arc::new(dir.clone())),
        None => {
            if AssetSource::embedded_count() == 0 {
                tracing::warn!("this binary was built without the web dashboard");
            }
            AssetSource::Embedded
        }
    };
    let app = with_static_web(gateway.router(), assets);

    let listener = listen(&config.host, config.port)
        .await
        .with_context(|| format!("listen on {}:{}", config.host, config.port))?;
    let port = listener.local_addr()?.port();
    println!("Floway listening on http://localhost:{port}");

    gateway.maintenance().start();

    // The Node target exits as soon as a signal arrives, without draining
    // in-flight requests: a drain would wait on hour-long streams. SQLite's
    // journal keeps an interrupted write consistent. A write-ahead log goes into
    // the file first, or a copy of the file alone would lack the last writes.
    tokio::select! {
        never = accept(listener, app) => match never {},
        code = shutdown_signal() => {
            if let Err(error) = tokio::task::spawn_blocking(move || db.settle()).await? {
                tracing::warn!("the write-ahead log stays beside the database: {error:#}");
            }
            Ok(code)
        }
    }
}

/// How many connections may wait to be accepted: Node's number. The 128 of
/// `TcpListener::bind` overflow when hundreds of clients connect at once, and
/// each one turned away tries again only after a second.
/// <https://github.com/nodejs/node/blob/v26.15.1/lib/net.js>
const BACKLOG: u32 = 511;

/// `TcpListener::bind` with [`BACKLOG`].
async fn listen(host: &str, port: u16) -> std::io::Result<TcpListener> {
    let mut last = None;
    for address in tokio::net::lookup_host((host, port)).await? {
        let bound = || {
            let socket = if address.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            // On Windows this would let two servers share the port.
            #[cfg(not(windows))]
            socket.set_reuseaddr(true)?;
            socket.bind(address)?;
            socket.listen(BACKLOG)
        };
        match bound() {
            Ok(listener) => return Ok(listener),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "the host has no address")))
}

/// Serves each connection in a task of its own.
async fn accept(listener: TcpListener, app: Router) -> std::convert::Infallible {
    let mut listener = listener.tap_io(|stream| {
        // Node's servers do this: an event of a stream must not wait for more.
        if let Err(error) = stream.set_nodelay(true) {
            tracing::debug!("set TCP_NODELAY: {error}");
        }
    });
    let mut http = hyper::server::conn::http1::Builder::new();
    http.timer(TokioTimer::new()).header_read_timeout(HEADERS_TIMEOUT);
    loop {
        let (stream, remote) = listener.accept().await;
        let app = app
            .clone()
            .map_request(move |request: hyper::Request<hyper::body::Incoming>| {
                let mut request: Request = request.map(axum::body::Body::new);
                request.extensions_mut().insert(ConnectInfo(remote));
                request
            });
        let connection = http.serve_connection(TokioIo::new(stream), TowerToHyperService::new(app));
        tokio::spawn(async move {
            if let Err(error) = connection.with_upgrades().await {
                tracing::debug!(%remote, "connection failed: {error}");
            }
        });
    }
}

#[cfg(unix)]
async fn shutdown_signal() -> i32 {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt()).expect("install SIGINT handler");
    let mut terminate = signal(SignalKind::terminate()).expect("install SIGTERM handler");
    tokio::select! {
        _ = interrupt.recv() => 130,
        _ = terminate.recv() => 143,
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() -> i32 {
    tokio::signal::ctrl_c().await.expect("install Ctrl-C handler");
    130
}
