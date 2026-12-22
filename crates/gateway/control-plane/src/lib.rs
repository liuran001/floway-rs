//! Control-plane HTTP API. Mirrors `gateway/control-plane` in the Floway
//! TypeScript tree; routes are ported group by group from
//! `gateway/control-plane/src/routes.ts`.

pub mod schemas;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use serde_json::{Value, json};

/// Routes that need no authentication.
pub fn public_routes() -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
}

async fn health() -> axum::Json<Value> {
    axum::Json(json!({ "status": "ok", "service": "floway" }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use http::Request;
    use tower::ServiceExt as _;

    #[tokio::test]
    async fn health_matches_node_target() {
        let res = public_routes()
            .oneshot(Request::get("/api/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["content-type"], "application/json");
        let body = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&body[..], br#"{"status":"ok","service":"floway"}"#);
    }

    #[tokio::test]
    async fn favicon_is_empty_204() {
        let res = public_routes()
            .oneshot(Request::get("/favicon.ico").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
    }
}
