use anyhow::{Context, Result};
use std::path::PathBuf;
use crate::tools::controlled_browser::ControlledBrowser;
use crate::llm_engine::Engine;

/// Settings from desktop\.env (or the environment). All required: a missing one
/// stops start-up with a clear message rather than being guessed.
#[derive(Debug, Clone)]
pub struct Config {
    pub bow_secret: String,
    pub ws_port: u16,
    pub workspace_root: PathBuf,
    /// The shared engine (Engine Manager), e.g. http://127.0.0.1:8090.
    pub engine_url: String,
}

fn required(name: &str) -> Result<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
        .with_context(|| format!("{} not set. Add it to desktop\\.env", name))
}

impl Config {
    #[cfg(test)]
    pub fn test_default(workspace_root: std::path::PathBuf) -> Self {
        Config {
            bow_secret: "test-secret".to_string(),
            ws_port: 9357,
            workspace_root,
            engine_url: "http://127.0.0.1:1".to_string(),
        }
    }

    pub fn from_env() -> Result<Self> {
        for path in &env_candidates() {
            if path.exists() {
                let _ = dotenvy::from_path(path);
            }
        }
        dotenvy::dotenv().ok();

        Ok(Config {
            bow_secret: required("BOW_SECRET")?,
            ws_port: required("BOW_WS_PORT")?.parse::<u16>()
                .context("BOW_WS_PORT must be a valid port number")?,
            workspace_root: required("BOW_WORKSPACE")?.into(),
            engine_url: required("BOW_ENGINE_URL")?.trim_end_matches('/').to_string(),
        })
    }
}

pub(crate) fn env_candidates() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();

    // 1. Next to the running executable
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join(".env"));
        }
    }

    // 2. Hardcoded dev project path
    paths.push(PathBuf::from(r"C:\AI\Apps\agent Bow\desktop\.env"));

    // 3. Current working directory
    paths.push(PathBuf::from(".env"));

    paths
}

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub controlled_browser: ControlledBrowser,
    pub engine: Engine,
}

impl AppState {
    pub fn new(config: Config) -> Self {
        let browser_profile = config.workspace_root.join(".bow_browser_profile");
        Self {
            controlled_browser: ControlledBrowser::new(browser_profile),
            engine: Engine::new(config.engine_url.clone()),
            config,
        }
    }
}
