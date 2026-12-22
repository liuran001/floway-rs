//! Puts the gateway together. Port of `gateway/app/src`.

mod middleware;
mod upstreams;

use std::sync::Arc;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, HeaderName};
use axum::middleware::{from_fn, from_fn_with_state};
use axum::routing::{MethodRouter, any};
use axum::{Extension, Router};
use floway_gateway_catalog::ModelsRefresher;
use floway_gateway_data_plane::{CodexCatalogs, Environment, data_plane_routes};
use floway_gateway_dial::DialEnvironment;
use floway_gateway_dump::{DumpBroker, DumpStore, Dumps};
use floway_gateway_repo::Repo;
use floway_gateway_runtime::auth::control_plane_auth;
use floway_gateway_runtime::{Auth, CachedImageProcessor, internal_errors};
use floway_gateway_scheduled::Maintenance;
use floway_http::{PooledFetcher, PublicFetcher};
use tower::ServiceExt as _;

pub use upstreams::upstream_registry;

/// Hono's.
const NOT_FOUND: (StatusCode, [(HeaderName, &str); 1], &str) = (
    StatusCode::NOT_FOUND,
    [(CONTENT_TYPE, "text/plain; charset=UTF-8")],
    "404 Not Found",
);

/// What the process hands the gateway.
pub struct GatewayOptions {
    pub repo: Repo,
    /// `ADMIN_KEY`.
    pub admin_key: Option<String>,
    /// `NODE_ENV === 'production'`.
    pub production: bool,
    /// `RUNTIME_LOCATION`, in upper case.
    pub runtime_location: String,
}

pub struct Gateway(Arc<Environment>);

impl Gateway {
    pub fn new(options: GatewayOptions) -> Self {
        let GatewayOptions {
            repo,
            admin_key,
            production,
            runtime_location,
        } = options;
        Self(Arc::new(Environment {
            files: Arc::new(repo.files().clone()),
            auth: Auth::new(repo.clone(), admin_key.as_deref(), production),
            upstreams: upstream_registry(),
            dial: DialEnvironment::new(repo.clone(), Some(runtime_location.clone())),
            external: Arc::new(PooledFetcher::default()),
            external_resources: Arc::new(PublicFetcher::default()),
            images: Arc::new(CachedImageProcessor::new(repo.clone())),
            dumps: Dumps {
                store: DumpStore::new(repo.clone()),
                broker: DumpBroker::default(),
            },
            codex_catalogs: CodexCatalogs::default(),
            runtime_location,
            repo,
        }))
    }

    /// `createApp`: every route of the gateway.
    pub fn router(&self) -> Router {
        // Require credentials before reporting 404 on unmatched paths so
        // unauthenticated probes cannot enumerate routes.
        let not_found: MethodRouter =
            any(|| async { NOT_FOUND }).layer(from_fn_with_state(self.0.auth.clone(), control_plane_auth));
        let unmatched = move |request: Request| {
            let answer = not_found.clone().oneshot(request);
            async { (Extension(middleware::Unmatched), answer.await) }
        };
        let routes = floway_gateway_control_plane::public_routes()
            .merge(data_plane_routes(self.0.clone()))
            .method_not_allowed_fallback(unmatched.clone())
            .fallback(unmatched);
        Router::new()
            .fallback_service(routes)
            .layer(from_fn(middleware::hide_methods))
            .layer(from_fn(internal_errors))
            .layer(from_fn(middleware::cors))
            .layer(from_fn(middleware::access_log))
    }

    /// The work that is due every minute.
    pub fn maintenance(&self) -> Maintenance {
        Maintenance {
            refresher: ModelsRefresher {
                registry: self.0.upstreams.clone(),
                dial: self.0.dial.clone(),
            },
            dumps: self.0.dumps.store.clone(),
        }
    }
}
