//! Failures of Floway itself, reported with their whole chain of causes. Port
//! of `gateway/runtime/src/middleware/internal-error-response.ts`.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use axum::Json;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::FutureExt as _;
use http::{Method, StatusCode};
use serde_json::{Value, json};

/// What a handler returns when it fails for a reason that is not the
/// client's. [`internal_errors`] writes the answer.
#[derive(Debug)]
pub struct InternalError(pub anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for InternalError {
    fn from(error: E) -> Self {
        Self(error.into())
    }
}

#[derive(Clone)]
struct Reported(Arc<anyhow::Error>);

impl IntoResponse for InternalError {
    fn into_response(self) -> Response {
        let mut response = StatusCode::INTERNAL_SERVER_ERROR.into_response();
        response.extensions_mut().insert(Reported(Arc::new(self.0)));
        response
    }
}

fn causes(mut chain: std::iter::Skip<anyhow::Chain<'_>>) -> Option<Value> {
    let error = chain.next()?;
    let mut cause = json!({ "name": "Error", "message": error.to_string() });
    if let Some(next) = causes(chain) {
        cause["cause"] = next;
    }
    Some(cause)
}

/// `InternalDebugError`: what clients are told of a failure of Floway itself.
#[derive(Debug, Clone, PartialEq)]
pub struct DebugError {
    pub name: &'static str,
    pub message: String,
    pub stack: String,
    pub cause: Option<Value>,
}

impl DebugError {
    /// `toInternalDebugError`.
    pub fn new(error: &anyhow::Error) -> Self {
        Self {
            name: "Error",
            message: error.to_string(),
            stack: format!("{error:?}"),
            cause: causes(error.chain().skip(1)),
        }
    }
}

pub fn internal_error_body(error: &anyhow::Error, method: &Method, path: &str) -> Value {
    let DebugError {
        name,
        message,
        stack,
        cause,
    } = DebugError::new(error);
    let mut body = json!({ "type": "internal_error", "name": name, "message": message, "stack": stack });
    if let Some(cause) = cause {
        body["cause"] = cause;
    }
    body["method"] = json!(method.as_str());
    body["path"] = json!(path);
    json!({ "error": body })
}

/// Middleware around every route: writes the answer of an [`InternalError`],
/// and of a handler that panicked, and logs it.
pub async fn internal_errors(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let error = match AssertUnwindSafe(next.run(request)).catch_unwind().await {
        Ok(mut response) => match response.extensions_mut().remove::<Reported>() {
            Some(Reported(error)) => error,
            None => return response,
        },
        Err(panic) => {
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("The request handler panicked");
            Arc::new(anyhow::anyhow!("{message}"))
        }
    };
    tracing::error!(%method, path, "{error:?}");
    let body = internal_error_body(&error, &method, &path);
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use axum::Router;
    use axum::body::Body;
    use axum::routing::get;
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    async fn call(path: &str) -> (StatusCode, Value) {
        let failing = || async {
            Err::<(), _>(InternalError(
                std::fs::read("/no/such/file")
                    .context("Cannot read the settings")
                    .context("Cannot start")
                    .unwrap_err(),
            ))
        };
        let app = Router::new()
            .route("/fail", get(failing))
            .route("/panic", get(|| async { panic!("broken {}", 1) }))
            .route("/teapot", get(|| async { (StatusCode::IM_A_TEAPOT, "{}") }))
            .layer(axum::middleware::from_fn(internal_errors));
        let response = app
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn reports_the_chain() {
        let (status, body) = call("/fail?x=1").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let error = &body["error"];
        assert_eq!(error["type"], "internal_error");
        assert_eq!(error["message"], "Cannot start");
        assert!(error["stack"].as_str().unwrap().contains("Cannot read the settings"));
        assert_eq!(error["cause"]["message"], "Cannot read the settings");
        assert!(error["cause"]["cause"]["message"].is_string());
        assert_eq!(error["method"], "GET");
        assert_eq!(error["path"], "/fail");
    }

    #[tokio::test]
    async fn reports_panics_and_leaves_other_answers_alone() {
        let (status, body) = call("/panic").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"]["message"], "broken 1");
        assert_eq!(call("/teapot").await, (StatusCode::IM_A_TEAPOT, json!({})));
    }
}
