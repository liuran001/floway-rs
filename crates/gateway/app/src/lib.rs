//! Puts the gateway together. Port of `gateway/app/src`.

mod middleware;
mod upstreams;

use std::sync::Arc;
use std::time::Instant;

use axum::extract::Request;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, HeaderName};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::Response;
use axum::routing::{MethodRouter, any};
use axum::{Extension, Router};
use floway_gateway_catalog::ModelsRefresher;
use floway_gateway_control_plane::{ControlPlane, Services, admin_only, agent_setup_scripts, control_plane_routes};
use floway_gateway_data_plane::{CodexCatalogs, Environment, data_plane_routes, try_model};
use floway_gateway_dial::DialEnvironment;
use floway_gateway_dump::{DumpBroker, DumpStore, Dumps};
use floway_gateway_repo::Repo;
use floway_gateway_runtime::auth::control_plane_auth;
use floway_gateway_runtime::{Auth, CachedImageProcessor, Caller, internal_errors};
use floway_gateway_scheduled::Maintenance;
use floway_http::{PooledFetcher, PublicFetcher};
use floway_platform::Env;
use floway_upstream_control_plane::UpstreamControlPlanes;
use tower::ServiceExt as _;

pub use upstreams::{Vendors, vendors};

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
    /// Read when a request needs it.
    pub env: Env,
}

pub struct Gateway {
    environment: Arc<Environment>,
    control_plane: ControlPlane,
}

/// The paths of administrators end where those of everyone do: other accounts
/// learn that they may not go there, and not whether there is something.
async fn hide_admin_paths(caller: Caller, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    if path == "/api" || path.starts_with("/api/") {
        admin_only(caller, request, next).await
    } else {
        next.run(request).await
    }
}

impl Gateway {
    pub fn new(options: GatewayOptions) -> Self {
        let GatewayOptions {
            repo,
            admin_key,
            production,
            runtime_location,
            env,
        } = options;
        let vendors = vendors();
        let environment = Environment {
            files: Arc::new(repo.files().clone()),
            auth: Auth::new(repo.clone(), admin_key.as_deref(), production),
            upstreams: vendors.runtime,
            dial: DialEnvironment::new(repo.clone(), Some(runtime_location.clone())),
            external: Arc::new(PooledFetcher::default()),
            external_resources: Arc::new(PublicFetcher::default()),
            images: Arc::new(CachedImageProcessor::new(repo.clone())),
            dumps: Dumps {
                store: DumpStore::new(repo.clone()),
                broker: DumpBroker::default(),
            },
            codex_catalogs: CodexCatalogs::default(),
            sticky_sessions: Default::default(),
            runtime_location,
            repo,
        };
        Self::with_environment(environment, vendors.control_planes, env)
    }

    pub fn with_environment(environment: Environment, vendor_control_planes: UpstreamControlPlanes, env: Env) -> Self {
        let environment = Arc::new(environment);
        let control_plane = ControlPlane(Arc::new(Services {
            repo: environment.repo.clone(),
            auth: environment.auth.clone(),
            env,
            dumps: environment.dumps.clone(),
            dial: environment.dial.clone(),
            models: ModelsRefresher {
                registry: environment.upstreams.clone(),
                dial: environment.dial.clone(),
            },
            try_model: {
                let environment = environment.clone();
                Box::new(move |user, kind, candidate| {
                    let trial = try_model(environment.clone(), user, kind, candidate);
                    Box::pin(async move { Ok(serde_json::to_value(trial.await?)?) })
                })
            },
            vendor_control_planes,
            external: environment.external.clone(),
            runtime_location: environment.runtime_location.clone(),
            started: Instant::now(),
            leaderboard: Default::default(),
        }));
        Self {
            environment,
            control_plane,
        }
    }

    /// `createApp`: every route of the gateway.
    pub fn router(&self) -> Router {
        // Require credentials before reporting 404 on unmatched paths so
        // unauthenticated probes cannot enumerate routes.
        let not_found: MethodRouter = any(|| async { NOT_FOUND })
            .layer(from_fn(hide_admin_paths))
            .layer(from_fn_with_state(self.environment.auth.clone(), control_plane_auth));
        let unmatched = move |request: Request| {
            let answer = not_found.clone().oneshot(request);
            async { (Extension(middleware::Unmatched), answer.await) }
        };
        let routes = control_plane_routes(self.control_plane.clone())
            .merge(data_plane_routes(self.environment.clone()))
            .method_not_allowed_fallback(unmatched.clone())
            .fallback(unmatched);
        Router::new()
            .fallback_service(routes)
            .layer(from_fn(middleware::hide_methods))
            .layer(from_fn(internal_errors))
            .layer(from_fn(middleware::cors))
            .layer(from_fn(middleware::access_log))
            .layer(from_fn_with_state(self.control_plane.clone(), agent_setup_scripts))
    }

    /// The work that is due every minute.
    pub fn maintenance(&self) -> Maintenance {
        Maintenance {
            refresher: ModelsRefresher {
                registry: self.environment.upstreams.clone(),
                dial: self.environment.dial.clone(),
            },
            dumps: self.environment.dumps.store.clone(),
        }
    }
}
