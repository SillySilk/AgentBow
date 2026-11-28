//! The WebSocket George's image add-on talks to: image search/download and page
//! grabs, which stream progress events while they run. Everything else Bow
//! offers is a plain request/response tool (see http.rs, tools/mod.rs).

use crate::auth;
use anyhow::Result;
use axum::extract::ws::{Message as WsMessage, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{info, warn};

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InboundMsg {
    Auth { token: String, #[allow(dead_code)] session_id: String },
    ScrapeRequest {
        query: String,
        count: u32,
        dest_dir: String,
        #[serde(default)] sources: Option<Vec<String>>,
        /// Delay between downloads (ms). 0 + verify=false ⇒ fast concurrent path.
        #[serde(default)] delay_ms: u64,
        /// Run the vision-QA inline keep/discard gate.
        #[serde(default)] verify: bool,
        /// Optional override for the vision judging prompt.
        #[serde(default)] vision_prompt: Option<String>,
        /// Target a specific bin (1–10). None ⇒ auto-pick the lowest empty bin.
        #[serde(default)] bin: Option<u32>,
        /// Skip images that perceptually match ones already in the bin or this run.
        #[serde(default = "default_true")] dedupe: bool,
        /// Animus Sorter category (`Character`/`Object`/`Style`). `None` ⇒ legacy naming.
        #[serde(default)] category: Option<String>,
        /// Reject images whose shorter side is under this many pixels. 0 ⇒ off.
        #[serde(default = "default_min_side")] min_side: u32,
        /// Vision gate: also reject images where anyone besides the subject appears.
        #[serde(default)] single_subject: bool,
    },
    /// Open `url` in the scrape browser and download up to `count` images from it.
    PageScrapeRequest { url: String, count: u32, dest_dir: String, #[serde(default)] scrolls: u32 },
    /// Cooperatively stop any in-flight scrape (query or page). Downloads already
    /// completed are kept; the run finishes with a normal `done` event.
    StopScrape,
}

fn default_true() -> bool { true }
fn default_min_side() -> u32 { crate::tools::image_search::DEFAULT_MIN_SIDE }

pub async fn run_ws(
    socket: WebSocket,
    config: Arc<crate::state::Config>,
    engine: crate::llm_engine::Engine,
    controlled_browser: crate::tools::controlled_browser::ControlledBrowser,
) -> Result<()> {
    let (mut ws_sink, mut ws_source) = socket.split();
    // An open connection counts as "in use" for the idle exit.
    let _in_use = crate::idle::Busy::new();

    let (out_tx, mut out_rx) = mpsc::channel::<String>(128);
    let sink_handle = tokio::spawn(async move {
        while let Some(text) = out_rx.recv().await {
            if ws_sink.send(WsMessage::Text(text)).await.is_err() {
                break;
            }
        }
    });

    let mut authenticated = false;
    // Cooperative stop signal for scrapes (query + page). Set by `stop_scrape`,
    // reset when a fresh scrape starts, checked between downloads by the scraper.
    let scrape_cancel = Arc::new(AtomicBool::new(false));

    while let Some(msg) = ws_source.next().await {
        let text = match msg {
            Ok(WsMessage::Text(t)) => t,
            Ok(WsMessage::Close(_)) | Err(_) => break,
            Ok(_) => continue,
        };
        crate::idle::touch();
        let raw: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => { warn!("Invalid JSON: {}", e); continue; }
        };
        if raw["type"].as_str() == Some("ping") {
            continue;
        }
        let inbound: InboundMsg = match serde_json::from_value(raw) {
            Ok(m) => m,
            Err(e) => {
                warn!("Invalid message: {}", e);
                send_json(&out_tx, json!({"type":"error","code":"bad_message","message": e.to_string()})).await;
                continue;
            }
        };

        match inbound {
            InboundMsg::Auth { token, .. } => {
                if auth::validate_token(&token, &config.bow_secret) {
                    authenticated = true;
                    send_json(&out_tx, json!({"type": "auth_ok"})).await;
                    info!("Auth OK");
                } else {
                    send_json(&out_tx, json!({"type": "auth_error", "message": "Invalid token"})).await;
                }
            }

            InboundMsg::StopScrape => {
                scrape_cancel.store(true, Ordering::Relaxed);
            }

            InboundMsg::ScrapeRequest { query, count, dest_dir, sources, delay_ms, verify, vision_prompt, bin, dedupe, category, min_side, single_subject } => {
                if !authenticated {
                    send_json(&out_tx, json!({"type":"error","code":"unauthenticated","message":"Must authenticate first"})).await;
                    continue;
                }
                // Guard dest_dir to the workspace (Fix 1).
                let dest_dir = match crate::web_api::resolve_within_workspace(&config.workspace_root, &dest_dir) {
                    Some(p) => p.to_string_lossy().to_string(),
                    None => {
                        let err = serde_json::json!({"type":"scrape_event","kind":"error","message":"dest_dir is outside the workspace"});
                        let _ = out_tx.send(err.to_string()).await;
                        continue;
                    }
                };
                // Resolve the target bin: a manual 1–10 choice (resume/append, even if
                // non-empty) or auto-pick the lowest empty bin (error if all ten are full).
                let bin_result = match bin {
                    Some(n) => crate::tools::image_search::resolve_manual_bin(&dest_dir, n),
                    None => crate::tools::image_search::pick_auto_bin(&dest_dir),
                };
                let dest_dir = match bin_result {
                    Ok(p) => p,
                    Err(e) => {
                        let err = serde_json::json!({"type":"scrape_event","kind":"error","message": format!("bin: {}", e)});
                        let _ = out_tx.send(err.to_string()).await;
                        continue;
                    }
                };
                let _ = out_tx.send(serde_json::json!({"type":"scrape_event","kind":"phase","label": format!("Set folder: {}", dest_dir)}).to_string()).await;
                // Clamp count to a sane bound (Fix 4).
                let count = (count as usize).clamp(1, 500);
                // Clamp pacing to a sane ceiling (0–30s between downloads).
                let delay_ms = delay_ms.min(30_000);
                // Resolve the embedded engine's endpoint once per scrape. Only the
                // vision-QA gate needs a model — a plain scrape proceeds without one.
                let st = engine.status().await;
                let (llm_base_url, llm_model, vision) = match (st.base_url.clone(), st.model.clone()) {
                    (Some(b), Some(m)) if st.state == "ready" => (b, m, st.vision),
                    _ if verify => {
                        let err = serde_json::json!({"type":"scrape_event","kind":"error","message": st.not_ready_message()});
                        let _ = out_tx.send(err.to_string()).await;
                        continue;
                    }
                    // Engine not ready but verify is off: the LLM fields are unused
                    // on this path, so scrape anyway.
                    _ => (String::new(), String::new(), false),
                };
                let tuning = crate::tools::image_search::ScrapeTuning {
                    delay_ms,
                    verify,
                    vision_prompt,
                    llm_base_url,
                    llm_model,
                    vision,
                    dedupe,
                    sources,
                    category,
                    // Guard against a client asking for something no image
                    // can satisfy; 0 stays "off".
                    min_side: min_side.min(8192),
                    single_subject,
                };
                let out_tx = out_tx.clone();
                let cb = controlled_browser.clone();
                let log_dir = format!("{}\\logs", config.workspace_root.to_string_lossy().trim_end_matches(['\\', '/']));
                // Fresh scrape: clear any prior stop request, then hand a clone to the task.
                scrape_cancel.store(false, Ordering::Relaxed);
                let cancel = scrape_cancel.clone();
                tokio::spawn(async move {
                    // Keep Bow alive until the scrape ends, even if the client left.
                    let _in_use = crate::idle::Busy::new();
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<crate::tools::image_search::ScrapeEvent>();
                    // Forward events to the client as they arrive.
                    let fwd_tx = out_tx.clone();
                    let forwarder = tokio::spawn(async move {
                        while let Some(ev) = rx.recv().await {
                            let mut v = ev.to_json();
                            v["type"] = serde_json::Value::String("scrape_event".into());
                            let _ = fwd_tx.send(v.to_string()).await;
                        }
                    });
                    let result = crate::tools::image_search::image_download(
                        &query, count, &dest_dir, &log_dir, tuning, &cb, Some(tx), Some(cancel),
                    ).await;
                    // tx dropped here → forwarder drains and exits.
                    let _ = forwarder.await;
                    if let Err(e) = result {
                        let err = serde_json::json!({"type":"scrape_event","kind":"error","message": e.to_string()});
                        let _ = out_tx.send(err.to_string()).await;
                    }
                });
            }

            InboundMsg::PageScrapeRequest { url, count, dest_dir, scrolls } => {
                if !authenticated {
                    send_json(&out_tx, json!({"type":"error","code":"unauthenticated","message":"Must authenticate first"})).await;
                    continue;
                }
                let cb = controlled_browser.clone();
                let out_tx = out_tx.clone();
                let workspace = config.workspace_root.clone();
                let log_dir = format!("{}\\logs", workspace.to_string_lossy().trim_end_matches(['\\', '/']));
                let count = (count as usize).clamp(1, 500);
                // Fresh scrape: clear any prior stop request, then hand a clone to the task.
                scrape_cancel.store(false, Ordering::Relaxed);
                let cancel = scrape_cancel.clone();
                tokio::spawn(async move {
                    // Keep Bow alive until the scrape ends, even if the client left.
                    let _in_use = crate::idle::Busy::new();
                    let dest = match crate::web_api::resolve_within_workspace(&workspace, &dest_dir) {
                        Some(p) => p.to_string_lossy().to_string(),
                        None => {
                            let _ = out_tx.send(serde_json::json!({"type":"scrape_event","kind":"error","message":"dest_dir outside workspace"}).to_string()).await;
                            return;
                        }
                    };
                    // Auto-select a bin per page-scrape too (see ScrapeRequest).
                    let dest = match crate::tools::image_search::pick_auto_bin(&dest) {
                        Ok(p) => p,
                        Err(e) => {
                            let _ = out_tx.send(serde_json::json!({"type":"scrape_event","kind":"error","message": format!("set folder: {}", e)}).to_string()).await;
                            return;
                        }
                    };
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<crate::tools::image_search::ScrapeEvent>();
                    let fwd = out_tx.clone();
                    let forwarder = tokio::spawn(async move {
                        while let Some(ev) = rx.recv().await {
                            let mut v = ev.to_json();
                            v["type"] = serde_json::Value::String("scrape_event".into());
                            let _ = fwd.send(v.to_string()).await;
                        }
                    });
                    // Open the page first (in the scrape browser).
                    if let Err(e) = cb.navigate(&url).await {
                        let _ = tx.send(crate::tools::image_search::ScrapeEvent::Phase { label: format!("could not open {}: {}", url, e) });
                        let _ = tx.send(crate::tools::image_search::ScrapeEvent::Done { downloaded: vec![], log_note: format!("could not open {}: {}", url, e), dest_dir: dest.clone() });
                        drop(tx);
                        let _ = forwarder.await;
                        return;
                    }
                    if scrolls > 0 {
                        let _ = tx.send(crate::tools::image_search::ScrapeEvent::Phase { label: "Scrolling page".into() });
                    }
                    for _ in 0..scrolls {
                        let _ = cb.scroll("down", 1200).await;
                        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                    }
                    let _ = tx.send(crate::tools::image_search::ScrapeEvent::Phase { label: "Extracting images".into() });
                    let urls = cb.extract_image_urls().await.unwrap_or_default();
                    let _ = tx.send(crate::tools::image_search::ScrapeEvent::Candidates { total: urls.len(), filtered: 0 });
                    let mut log = crate::tools::image_search::SessionLog::new(&log_dir, "page_scrape");
                    let result = crate::tools::image_search::download_urls_to_dir(
                        urls, count, &dest, "page",
                        // Paced: a page's images usually come from one site, and many
                                // sites (Wikimedia among them) refuse rapid-fire downloads.
                                crate::tools::image_search::DownloadOpts { min_side: default_min_side(), delay_ms: 1500, ..Default::default() },
                        &mut log, &Some(tx.clone()), Some(cancel),
                    ).await;
                    let log_note = log.flush();
                    let downloaded = result.unwrap_or_default();
                    let _ = tx.send(crate::tools::image_search::ScrapeEvent::Done { downloaded, log_note, dest_dir: dest.clone() });
                    drop(tx);
                    let _ = forwarder.await;
                });
            }

        }
    }

    sink_handle.abort();
    Ok(())
}

async fn send_json(tx: &mpsc::Sender<String>, value: Value) {
    if let Ok(s) = serde_json::to_string(&value) {
        let _ = tx.send(s).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrape_request_parses() {
        let v = json!({"type":"scrape_request","query":"cats","count":15,"dest_dir":"C:\\x"});
        match serde_json::from_value::<InboundMsg>(v).unwrap() {
            InboundMsg::ScrapeRequest { query, count, dest_dir, sources, delay_ms, verify, bin, dedupe, single_subject, .. } => {
                assert_eq!(query, "cats");
                assert_eq!(count, 15);
                assert_eq!(dest_dir, "C:\\x");
                assert!(sources.is_none());
                assert_eq!(delay_ms, 0);
                assert!(!verify);
                assert!(bin.is_none(), "bin defaults to None (auto)");
                assert!(dedupe, "dedupe defaults to ON");
                assert!(!single_subject);
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn page_scrape_needs_a_url() {
        let ok: InboundMsg = serde_json::from_value(json!({"type":"page_scrape_request","url":"https://x","count":20,"dest_dir":"C:\\x","scrolls":3})).unwrap();
        assert!(matches!(ok, InboundMsg::PageScrapeRequest { count: 20, scrolls: 3, .. }));
        assert!(serde_json::from_value::<InboundMsg>(json!({"type":"page_scrape_request","count":20,"dest_dir":"C:\\x"})).is_err());
    }

    #[test]
    fn stop_scrape_parses() {
        assert!(matches!(serde_json::from_value::<InboundMsg>(json!({"type":"stop_scrape"})).unwrap(), InboundMsg::StopScrape));
    }

    #[test]
    fn the_old_agent_messages_are_gone() {
        assert!(serde_json::from_value::<InboundMsg>(json!({"type":"user_message","content":"hi","message_id":"1"})).is_err());
    }
}
