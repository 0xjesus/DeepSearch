use crate::{engine::Engine, research::Research};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Request, State},
    http::{Method, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::any,
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::Arc;
use subtle::ConstantTimeEq;

#[derive(Clone)]
pub struct App {
    pub engine: Arc<Engine>,
    pub research: Arc<Research>,
    pub token: Arc<Vec<u8>>,
}
async fn auth(State(app): State<App>, request: Request, next: Next) -> Response {
    let token = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if !token.is_some_and(|v| bool::from(v.as_bytes().ct_eq(app.token.as_slice()))) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"unauthorized"})),
        )
            .into_response();
    }
    next.run(request).await
}
async fn handle(State(app): State<App>, uri: Uri, method: Method, body: Bytes) -> Response {
    if method == Method::GET && uri.path() == "/health" {
        let mut result = app.engine.health().await;
        result["research"] = app.research.health().await;
        result["runtime"] =
            json!({"language":"rust","version":env!("CARGO_PKG_VERSION"),"local_inference":false});
        return Json(result).into_response();
    }
    if method != Method::POST {
        return (StatusCode::NOT_FOUND, Json(json!({"error":"not found"}))).into_response();
    }
    let args = match serde_json::from_slice::<Value>(if body.is_empty() { b"{}" } else { &body }) {
        Ok(v) if v.is_object() => v,
        _ => return (StatusCode::BAD_REQUEST, Json(json!({"error":"bad json"}))).into_response(),
    };
    let result = match uri.path() {
        "/search" => app.engine.search(args).await,
        "/fetch" => app.engine.fetch(args).await,
        "/probe" => app.engine.probe(args).await,
        "/observe" => app.engine.observe(args).await,
        "/research/start" => app.research.start(args).await,
        "/research/status" => app.research.status(args).await,
        "/research/result" => app.research.result(args).await,
        "/research/cancel" => app.research.cancel(args).await,
        _ => return (StatusCode::NOT_FOUND, Json(json!({"error":"not found"}))).into_response(),
    };
    let status = match result["status"].as_str() {
        Some("invalid" | "rejected") => StatusCode::BAD_REQUEST,
        Some("not_found") => StatusCode::NOT_FOUND,
        _ => StatusCode::OK,
    };
    (status, Json(result)).into_response()
}
pub fn router(app: App) -> Router {
    Router::new()
        .route("/{*path}", any(handle))
        .route("/", any(handle))
        .layer(DefaultBodyLimit::max(65536))
        .layer(middleware::from_fn_with_state(app.clone(), auth))
        .with_state(app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;
    fn app(dir: &std::path::Path) -> App {
        let c = Arc::new(
            json!({"token":"secret","providers":{},"telegram":{"enabled":false},"research":{}}),
        );
        let engine = Arc::new(Engine::new(c.clone(), dir.to_path_buf()).unwrap());
        let research = Research::new(c, dir.join("jobs.sqlite3"), engine.clone()).unwrap();
        App {
            engine,
            research,
            token: Arc::new(b"secret".to_vec()),
        }
    }
    #[tokio::test]
    async fn auth_precedes_body_and_health_is_rust() {
        let dir = tempfile::tempdir().unwrap();
        let r = router(app(dir.path()));
        let response = r
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
        let response = r
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("authorization", "Bearer secret")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = axum::body::to_bytes(response.into_body(), 100000)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["runtime"]["language"], "rust");
        assert!(!String::from_utf8_lossy(&body).contains("secret"));
    }
    #[tokio::test]
    async fn rejects_oversize_and_bad_json() {
        let dir = tempfile::tempdir().unwrap();
        let r = router(app(dir.path()));
        for (body, status) in [("x".to_string(), 400), ("x".repeat(65537), 413)] {
            let response = r
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/search")
                        .header("authorization", "Bearer secret")
                        .body(axum::body::Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), status);
        }
    }
}
