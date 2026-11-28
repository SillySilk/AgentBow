//! The shared engine Bow uses (Engine Manager's llama-server, at BOW_ENGINE_URL).
//! Bow never starts, loads or stops a model: it asks the engine what is loaded
//! and sends its vision requests (photo check, captions) there.

use serde_json::Value;

#[derive(Clone, Debug, serde::Serialize)]
pub struct EngineStatus {
    /// "ready" when a model is loaded, otherwise "stopped".
    pub state: String,
    pub error: Option<String>,
    /// Name of the loaded model.
    pub model: Option<String>,
    pub base_url: Option<String>,
    /// The loaded model can read images.
    pub vision: bool,
}

impl EngineStatus {
    fn down(msg: String) -> Self {
        EngineStatus { state: "stopped".into(), error: Some(msg), model: None, base_url: None, vision: false }
    }

    /// User-facing message for why a model-dependent action can't run right now.
    pub fn not_ready_message(&self) -> String {
        self.error.clone().unwrap_or_else(|| "no model is loaded in the shared engine".into())
    }
}

#[derive(Clone)]
pub struct Engine {
    base: String,
}

impl Engine {
    pub fn new(base_url: String) -> Self {
        Engine { base: base_url.trim_end_matches('/').to_string() }
    }

    pub async fn status(&self) -> EngineStatus {
        let client = match reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5)).build() {
            Ok(c) => c,
            Err(e) => return EngineStatus::down(e.to_string()),
        };
        let v: Value = match client.get(format!("{}/v1/models", self.base)).send().await {
            Ok(r) => match r.json().await {
                Ok(v) => v,
                Err(e) => return EngineStatus::down(e.to_string()),
            },
            Err(_) => return EngineStatus::down(format!(
                "the shared engine at {} is not running; start Engine Manager", self.base)),
        };
        status_from_models(&self.base, &v)
    }
}

/// Read llama-server's model list. In router mode every model is listed with a
/// status; a single-model server lists just one, without one.
fn status_from_models(base: &str, v: &Value) -> EngineStatus {
    let list = v["data"].as_array().cloned().unwrap_or_default();
    let loaded = list.iter().find(|m| m["status"]["value"].as_str() == Some("loaded"))
        .or_else(|| if list.len() == 1 && list[0].get("status").is_none() { list.first() } else { None });
    match loaded {
        Some(m) => EngineStatus {
            state: "ready".into(),
            error: None,
            model: m["id"].as_str().map(str::to_string),
            base_url: Some(base.to_string()),
            vision: m["architecture"]["input_modalities"].as_array()
                .map(|a| a.iter().any(|x| x.as_str() == Some("image"))).unwrap_or(false),
        },
        None => EngineStatus::down("no model is loaded in the shared engine; load one in Engine Manager".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_loaded_model_is_found_in_router_mode() {
        let v = json!({"data": [
            {"id": "a", "status": {"value": "unloaded"}},
            {"id": "b", "status": {"value": "loaded"},
             "architecture": {"input_modalities": ["text", "image"]}}]});
        let st = status_from_models("http://e", &v);
        assert_eq!(st.state, "ready");
        assert_eq!(st.model.as_deref(), Some("b"));
        assert!(st.vision);
    }

    #[test]
    fn nothing_loaded_is_not_ready() {
        let v = json!({"data": [{"id": "a", "status": {"value": "unloaded"}}]});
        let st = status_from_models("http://e", &v);
        assert_eq!(st.state, "stopped");
        assert!(st.not_ready_message().contains("Engine Manager"));
    }

    #[tokio::test]
    async fn an_engine_that_is_not_running_is_reported() {
        let st = Engine::new("http://127.0.0.1:1".into()).status().await;
        assert_eq!(st.state, "stopped");
        assert!(st.not_ready_message().contains("not running"));
    }
}
