//! Startup sequence of `platforms/node/entry.ts`: open the files directory and
//! the database, refuse a production start without `ADMIN_KEY`, migrate, then
//! serve until SIGINT or SIGTERM.

use std::sync::Arc;

use anyhow::{Context as _, bail};
use axum::Router;

use floway_gateway_repo::{MigrationSource, SqlDatabase, apply_migrations};

use crate::config::Config;
use crate::static_web::{AssetSource, with_static_web};

struct Platform {
    db: SqlDatabase,
}

/// `bootstrapNodePlatform`: the files store creates its root, then the
/// database opens inside the (now existing) data directory.
fn bootstrap(config: &Config) -> anyhow::Result<Platform> {
    std::fs::create_dir_all(&config.files_dir)
        .with_context(|| format!("create files dir {}", config.files_dir.display()))?;
    let db = SqlDatabase::open(&config.db_path)?;
    Ok(Platform { db })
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
    if config.production && !config.has_admin_key {
        bail!("NODE_ENV=production requires ADMIN_KEY. Passwordless admin login is only allowed on dev instances.");
    }

    migrate(&config, &platform.db).await?;

    let gateway: Router = floway_gateway_control_plane::public_routes();
    let assets = match &config.web_dist_dir {
        Some(dir) => AssetSource::Directory(Arc::new(dir.clone())),
        None => {
            if AssetSource::embedded_count() == 0 {
                tracing::warn!("this binary was built without the web dashboard");
            }
            AssetSource::Embedded
        }
    };
    let app = with_static_web(gateway, assets);

    let listener = tokio::net::TcpListener::bind((config.host.as_str(), config.port))
        .await
        .with_context(|| format!("listen on {}:{}", config.host, config.port))?;
    let port = listener.local_addr()?.port();
    println!("Floway listening on http://localhost:{port}");

    // The Node target exits as soon as a signal arrives, without draining
    // in-flight requests: a drain would wait on hour-long streams. SQLite's
    // rollback journal keeps an interrupted write consistent.
    tokio::select! {
        result = axum::serve(listener, app) => {
            result.context("HTTP server failed")?;
            drop(platform);
            Ok(0)
        }
        code = shutdown_signal() => Ok(code),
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
