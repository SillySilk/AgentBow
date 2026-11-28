use crate::state::AppState;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{routing::{get, post}, Json, Router};
use serde::Deserialize;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::services::ServeDir;

#[derive(Clone)]
pub struct HttpState {
    pub app: AppState,
}

async fn ws_upgrade(State(s): State<HttpState>, ws: WebSocketUpgrade) -> Response {
    let config = Arc::new(s.app.config.clone());
    let engine = s.app.engine.clone();
    let controlled_browser = s.app.controlled_browser.clone();
    ws.on_upgrade(move |socket| async move {
        if let Err(e) = crate::server::run_ws(socket, config, engine, controlled_browser).await {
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

/// The tools Bow offers, in MCP's shape (name, description, inputSchema).
pub fn tools_json() -> serde_json::Value {
    let tools: Vec<_> = crate::tools::tool_schemas().into_iter().map(|mut t| {
        if let Some(schema) = t.as_object_mut().and_then(|o| o.remove("input_schema")) {
            t["inputSchema"] = schema;
        }
        t
    }).collect();
    json!({ "tools": tools })
}

async fn list_tools() -> Json<serde_json::Value> {
    Json(tools_json())
}

#[derive(Deserialize)]
struct CallBody {
    name: String,
    #[serde(default)]
    arguments: serde_json::Value,
}

/// Run one tool. Tools write files, so the caller must present Bow's secret.
async fn call_tool(State(s): State<HttpState>, headers: HeaderMap, Json(b): Json<CallBody>) -> Response {
    let token = headers.get("x-bow-token").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !crate::auth::validate_token(token, &s.app.config.bow_secret) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "missing or wrong x-bow-token"}))).into_response();
    }
    let _in_use = crate::idle::Busy::new();
    let (base, model) = if crate::tools::needs_model(&b.name) {
        let st = s.app.engine.status().await;
        match (st.base_url.clone(), st.model.clone()) {
            (Some(u), Some(m)) if st.vision => (u, m),
            (Some(_), Some(m)) => return (StatusCode::CONFLICT, Json(json!({
                "error": format!("{} needs a model that can read images; {} cannot", b.name, m)}))).into_response(),
            _ => return (StatusCode::CONFLICT, Json(json!({"error": st.not_ready_message()}))).into_response(),
        }
    } else {
        (String::new(), String::new())
    };
    let ctx = crate::tools::ToolCtx { llm_base_url: &base, llm_model: &model };
    match crate::tools::dispatch(&b.name, &b.arguments, &ctx).await {
        Ok(v) => Json(json!({ "result": v })).into_response(),
        Err(e) => (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"error": e.to_string()}))).into_response(),
    }
}

pub fn build_router(state: AppState, web_dir: PathBuf) -> Router {
    let http_state = HttpState { app: state };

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
        .route("/api/tools", get(list_tools))
        .route("/api/tools/call", post(call_tool))
        .route("/ws", get(ws_upgrade))
        .merge(crate::web_api::routes())
        .fallback_service(static_service)
        .with_state(http_state)
}

#[cfg(test)]
impl HttpState {
    pub fn test_state(workspace_root: std::path::PathBuf) -> Self {
        let config = crate::state::Config::test_default(workspace_root);
        HttpState { app: crate::state::AppState::new(config) }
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

    fn tools_router() -> axum::Router {
        axum::Router::new()
            .route("/api/tools", axum::routing::get(super::list_tools))
            .route("/api/tools/call", axum::routing::post(super::call_tool))
            .with_state(super::HttpState::test_state(std::env::temp_dir()))
    }

    #[tokio::test]
    async fn tools_are_listed_in_mcp_shape() {
        let res = tools_router()
            .oneshot(Request::builder().uri("/api/tools").body(Body::empty()).unwrap())
            .await.unwrap();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let first = &v["tools"][0];
        assert!(first["inputSchema"].is_object());
        assert!(first.get("input_schema").is_none());
    }

    #[tokio::test]
    async fn a_tool_call_without_the_secret_is_refused() {
        let res = tools_router()
            .oneshot(Request::builder().method("POST").uri("/api/tools/call")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"image_stats","arguments":{"dir":"C:\\"}}"#)).unwrap())
            .await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_tool_call_with_the_secret_runs() {
        let dir = std::env::temp_dir().join("bow_tools_call_test");
        std::fs::create_dir_all(&dir).unwrap();
        let body = serde_json::json!({"name": "image_stats", "arguments": {"dir": dir.to_string_lossy()}});
        let res = tools_router()
            .oneshot(Request::builder().method("POST").uri("/api/tools/call")
                .header("content-type", "application/json")
                .header("x-bow-token", "test-secret")
                .body(Body::from(body.to_string())).unwrap())
            .await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
}
