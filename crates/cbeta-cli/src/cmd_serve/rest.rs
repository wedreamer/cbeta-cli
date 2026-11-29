//! REST `POST /search` and `GET /healthz` for HTTP serve.

use std::sync::Arc;
use std::time::Instant;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use cbeta_search::DEFAULT_LIMIT;
use serde_json::json;
use tokio::sync::Semaphore;

use super::reload::IndexHolder;
use crate::mcp::handlers;
use crate::mcp::tools::SearchArgs;

const SLOW_HTTP_MS: u128 = 200;

/// Shared state for REST handlers (hot-reloading index holder + concurrency gate).
#[derive(Clone)]
pub struct RestState {
    /// Hot-reloading index holder (`None` → 503).
    pub holder: IndexHolder,
    /// Concurrency limit shared with MCP handlers.
    pub semaphore: Option<Arc<Semaphore>>,
    /// Configured max concurrency (reported on `/healthz`).
    pub max_concurrency: usize,
}

/// `GET /healthz` → 200 when an index is loaded, 503 otherwise (unauthenticated for CLB probes).
pub async fn get_healthz(State(state): State<RestState>) -> Response {
    let in_flight = state
        .semaphore
        .as_ref()
        .map(|s| state.max_concurrency.saturating_sub(s.available_permits()))
        .unwrap_or(0);
    let Some(index) = state.holder.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "no_index",
                "index_loaded": false,
                "in_flight": in_flight,
            })),
        )
            .into_response();
    };
    let meta = index.meta.as_ref();
    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "index_loaded": true,
            "artifact_id": meta.map(|m| m.artifact_id.as_str()).unwrap_or(""),
            "cbeta_tag": meta.map(|m| m.cbeta_tag.as_str()).unwrap_or(""),
            "scope": meta.map(|m| m.scope.as_str()).unwrap_or(""),
            "work_count": meta.map(|m| m.work_count).unwrap_or(0),
            "in_flight": in_flight,
        })),
    )
        .into_response()
}

/// `POST /search` → `{ "hits": [ Hit… ], "total": N, ... }` (200 even when empty).
pub async fn post_search(
    State(state): State<RestState>,
    body: Result<Json<SearchArgs>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(args) = match body {
        Ok(j) => j,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("bad JSON: {e}") })),
            )
                .into_response();
        }
    };

    let _permit = match state.semaphore.as_ref() {
        Some(sem) => match sem.clone().acquire_owned().await {
            Ok(p) => Some(p),
            Err(e) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({ "error": format!("server busy: {e}") })),
                )
                    .into_response();
            }
        },
        None => None,
    };

    let Some(index) = state.holder.get() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": "no index; run: cbeta build --scope <name>"
            })),
        )
            .into_response();
    };

    let t0 = Instant::now();
    let outcome = tokio::task::spawn_blocking(move || {
        handlers::run_search_with_default(args, Some(index), DEFAULT_LIMIT)
    })
    .await
    .unwrap_or_else(|e| Err(format!("join: {e}")));

    let ms = t0.elapsed().as_millis();
    if ms >= SLOW_HTTP_MS {
        tracing::warn!(
            route = "/search",
            elapsed_ms = ms,
            ok = outcome.is_ok(),
            "slow search"
        );
    } else {
        tracing::info!(
            route = "/search",
            elapsed_ms = ms,
            ok = outcome.is_ok(),
            "rest search"
        );
    }

    match outcome {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(msg) => {
            let status = if msg.contains("no index") {
                StatusCode::SERVICE_UNAVAILABLE
            } else if msg.contains("unknown mode")
                || msg.contains("requires q")
                || msg.contains("fullwidth")
            {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (status, Json(json!({ "error": msg }))).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::env_paths::env_lock;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::{get, post};
    use axum::Router;
    use cbeta_core::{Action, Command, Filters, Format};
    use cbeta_search::OpenIndex;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn mini_corpus() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
    }

    fn temp_dir(prefix: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "cbeta-rest-ut-{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn app(index: Option<Arc<OpenIndex>>) -> Router {
        let state = RestState {
            holder: IndexHolder::fixed(index),
            semaphore: Some(Arc::new(Semaphore::new(4))),
            max_concurrency: 4,
        };
        Router::new()
            .route("/search", post(post_search))
            .route("/healthz", get(get_healthz))
            .with_state(state)
    }

    async fn post_body(app: Router, body: &str) -> (StatusCode, String) {
        let req = Request::builder()
            .method("POST")
            .uri("/search")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    #[tokio::test]
    async fn post_search_bad_json_is_400_and_healthz_503() {
        let (st, body) = post_body(app(None), "not-json").await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        assert!(body.contains("bad JSON") || body.contains("error"));

        let res = app(None)
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn post_search_no_index_is_503() {
        let (st, body) = post_body(app(None), r#"{"q":"真性有为空"}"#).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("no index"));
    }

    #[tokio::test]
    async fn post_search_and_healthz_with_mini_index() {
        let (open, index_dir) = {
            let _g = env_lock();
            let corpus = mini_corpus();
            let index_dir = temp_dir("idx");
            std::env::set_var("CBETA_CORPUS", &corpus);
            std::env::set_var("CBETA_INDEX", &index_dir);
            let build = Command {
                action: Action::Build,
                q: Some("ci-minimal".into()),
                filters: Filters::default(),
                format: Format::Plain,
                explain: false,
                parsed_query: None,
                context: None,
                copy: false,
            };
            assert_eq!(crate::cmd_build::run(&build, false), 0);
            let open = Arc::new(OpenIndex::open(&index_dir).unwrap());
            std::env::remove_var("CBETA_CORPUS");
            std::env::remove_var("CBETA_INDEX");
            (open, index_dir)
        };

        let hz = app(Some(open.clone()))
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hz.status(), StatusCode::OK);

        let (st, body) = post_body(app(Some(open.clone())), r#"{"q":"真性有为空"}"#).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert!(body.contains("hits"));
        assert!(body.contains("T30n1578") || body.contains("line_id"));

        let (st, body) = post_body(app(Some(open)), r#"{"q":"x","mode":"not-a-mode"}"#).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");

        let _ = std::fs::remove_dir_all(&index_dir);
    }
}
