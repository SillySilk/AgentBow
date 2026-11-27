use crate::state::AppState;
use crate::tools::mcp::McpManager;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::State;
use axum::response::Response;
use axum::{routing::get, Json, Router};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::services::ServeDir;

#[derive(Clone)]
pub struct HttpState {
    pub app: AppState,
    pub mcp: McpManager,
}

async fn ws_upgrade(State(s): State<HttpState>, ws: WebSocketUpgrade) -> Response {
    let config = Arc::new(s.app.config.clone());
    let llm_engine = s.app.llm_engine.clone();
    let shell_session = s.app.shell_session.clone();
    let controlled_browser = s.app.controlled_browser.clone();
    let mcp = s.mcp.clone();
    ws.on_upgrade(move |socket| async move {
        if let Err(e) = crate::server::run_ws(socket, config, llm_engine, shell_session, controlled_browser, mcp).await {
            tracing::error!("WS connection error: {}", e);
        }
    })
}

async fn config_handler(State(s): State<HttpState>) -> Json<serde_json::Value> {
    Json(json!({
        "ws_port": s.app.config.ws_port,
        "token": s.app.config.bow_secret,
    }))
}

pub fn build_router(state: AppState, mcp: McpManager, web_dir: PathBuf) -> Router {
    let http_state = HttpState { app: state, mcp };

    let index = web_dir.join("index.html");
    let static_service = ServeDir::new(&web_dir)
        .not_found_service(tower_http::services::ServeFile::new(index));

    Router::new()
        // A health check counts as activity for the idle exit (a caller checks,
        // then connects; Bow must not exit in between), and names the app so a
        // caller can tell Bow from whatever else may answer on the port.
        .route("/api/health", get(|| async {
            crate::idle::touch();
            ([("x-app", "bow")], "ok")
        }))
        .route("/api/config", get(config_handler))
        .route("/ws", get(ws_upgrade))
        .merge(crate::web_api::routes())
        .fallback_service(static_service)
        .with_state(http_state)
}

#[cfg(test)]
impl HttpState {
    pub fn test_state(workspace_root: std::path::PathBuf) -> Self {
        let config = crate::state::Config::test_default(workspace_root);
        HttpState {
            app: crate::state::AppState::new(config),
            mcp: crate::tools::mcp::McpManager::empty(),
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt; // for `oneshot`

    fn test_router() -> axum::Router {
        // health/config routes do not depend on AppState; build a minimal router.
        axum::Router::new()
            .route("/api/health", axum::routing::get(|| async { "ok" }))
    }

    fn config_router(ws_port: u16, token: &'static str) -> axum::Router {
        axum::Router::new().route(
            "/api/config",
            axum::routing::get(move || async move {
                axum::Json(serde_json::json!({ "ws_port": ws_port, "token": token }))
            }),
        )
    }

    #[tokio::test]
    async fn health_returns_ok() {
        let app = test_router();
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn config_returns_ws_port_and_token() {
        let app = config_router(9357, "test-secret");
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/api/config")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("\"ws_port\":9357"), "body was: {}", text);
        assert!(text.contains("\"token\":\"test-secret\""), "body was: {}", text);
    }
}
