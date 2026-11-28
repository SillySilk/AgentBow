use anyhow::Result;
use base64::Engine as _;
use crate::tools::controlled_browser::with_deadline;
use serde::Deserialize;
use serde_json::json;
use std::io::Write as IoWrite;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tracing::{debug, info};

/// A cooperative stop signal for scrapes. `None` ⇒ this call is never cancelled.
pub type CancelFlag = Option<Arc<AtomicBool>>;

/// True once the user has asked the current scrape to stop.
fn is_cancelled(cancel: &CancelFlag) -> bool {
    cancel.as_ref().is_some_and(|f| f.load(Ordering::Relaxed))
}

// ── OpenAI-compatible chat-completion response types ─────────────────────────

#[derive(Deserialize)]
struct ChatResponse {
    choices: Vec<ChatChoice>,
}
#[derive(Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}
#[derive(Deserialize)]
struct ChatMessage {
    content: Option<String>,
    reasoning_content: Option<String>,
}

// ── Scraper result type ───────────────────────────────────────────────────────

struct ScrapeResult {
    source: &'static str,
    urls: Vec<String>,
    /// Set when the HTTP call succeeded but 0 URLs were extracted — includes
    /// a snippet of the raw response so the log shows what the site returned.
    debug_hint: Option<String>,
    /// Set when the HTTP call itself failed.
    error: Option<String>,
}

impl ScrapeResult {
    fn ok(source: &'static str, urls: Vec<String>, raw: &str) -> Self {
        let hint = if urls.is_empty() {
            // Skip HTML <head> (first ~800 chars) and grab body content for useful debugging
            let snippet: String = raw.chars().skip(800).take(1200).collect();
            Some(snippet.replace('\n', " "))
        } else {
            None
        };
        Self { source, urls, debug_hint: hint, error: None }
    }
    fn err(source: &'static str, e: String) -> Self {
        Self { source, urls: vec![], debug_hint: None, error: Some(e) }
    }
    fn log_line(&self) -> String {
        if let Some(e) = &self.error {
            format!("  {:8} ERROR: {}", self.source, e)
        } else if self.urls.is_empty() {
            let hint = self.debug_hint.as_deref().unwrap_or("(no response)");
            format!("  {:8} 0 URLs — hint: {:.500}", self.source, hint)
        } else {
            format!("  {:8} {} URLs", self.source, self.urls.len())
        }
    }
}

// ── ScrapeEvent ───────────────────────────────────────────────────────────────

use tokio::sync::mpsc::UnboundedSender;

/// Progress events emitted during a streamed `image_download`.
#[derive(Debug, Clone)]
pub enum ScrapeEvent {
    Phase { label: String },
    Source { source: String, count: usize, error: Option<String> },
    Candidates { total: usize, filtered: usize },
    Verifying { url: String, done: usize, target: usize },
    Downloaded { done: usize, target: usize, path: String, source: String },
    Failed { url: String, reason: String },
    Done { downloaded: Vec<String>, log_note: String, dest_dir: String },
}

impl ScrapeEvent {
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            ScrapeEvent::Phase { label } => json!({ "kind": "phase", "label": label }),
            ScrapeEvent::Source { source, count, error } =>
                json!({ "kind": "source", "source": source, "count": count, "error": error }),
            ScrapeEvent::Candidates { total, filtered } =>
                json!({ "kind": "candidates", "total": total, "filtered": filtered }),
            ScrapeEvent::Verifying { url, done, target } =>
                json!({ "kind": "verifying", "url": url, "done": done, "target": target }),
            ScrapeEvent::Downloaded { done, target, path, source } =>
                json!({ "kind": "downloaded", "done": done, "target": target, "path": path, "source": source }),
            ScrapeEvent::Failed { url, reason } =>
                json!({ "kind": "failed", "url": url, "reason": reason }),
            ScrapeEvent::Done { downloaded, log_note, dest_dir } =>
                json!({ "kind": "done", "downloaded": downloaded, "log_note": log_note, "dest_dir": dest_dir }),
        }
    }
}

// ── Session log ───────────────────────────────────────────────────────────────

pub struct SessionLog {
    path: String,
    file: Option<std::fs::File>,
}

impl SessionLog {
    pub fn new(log_dir: &str, query: &str) -> Self {
        // Ensure logs directory exists; if it fails we'll surface it in flush()
        let _ = std::fs::create_dir_all(log_dir);
        let path = format!("{}\\bow_downloads.log",
            log_dir.trim_end_matches(['\\', '/']));
        let file = std::fs::OpenOptions::new()
            .create(true).append(true).open(&path).ok();
        let mut log = Self { path, file };
        log.push(format!("=== bow image_download [ts:{}] ===", unix_ts()));
        log.push(format!("query: {:?}", query));
        log
    }
    /// Append a line to the log immediately (write-through). A run that hangs or is
    /// interrupted (e.g. the window is closed) still leaves a diagnostic trail —
    /// std::fs::File is unbuffered, so each line hits the OS without an explicit flush.
    fn push(&mut self, line: String) {
        info!("{}", line);
        if let Some(f) = self.file.as_mut() {
            let _ = writeln!(f, "{}", line);
        }
    }
    /// Lines are already on disk (write-through); this just returns a path note for
    /// the UI/result, plus a trailing separator between sessions.
    pub fn flush(&self) -> String {
        match &self.file {
            None => format!("(log unavailable — could not open {})", self.path),
            Some(f) => {
                // &File implements Write; rebind as a mutable place for writeln!.
                let mut fh = f;
                let _ = writeln!(fh);
                format!("Log: {}", self.path)
            }
        }
    }
}

fn unix_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// ── image_verify ──────────────────────────────────────────────────────────────

/// Vision models reject very large payloads; skip verification past this size.
const MAX_VERIFY_BYTES: usize = 4 * 1024 * 1024;

pub async fn image_verify(
    image_path: &str,
    prompt: &str,
    llm_base_url: &str,
    model: &str,
) -> Result<String> {
    let path = Path::new(image_path);
    if !path.exists() {
        return Err(anyhow::anyhow!("Image file not found: {}", image_path));
    }

    let mut image_bytes = std::fs::read(path)
        .map_err(|e| anyhow::anyhow!("Failed to read image '{}': {}", image_path, e))?;

    let mut ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();

    // Most local vision models reject WebP. Transcode it to PNG in-memory so the
    // image can still be verified instead of being skipped.
    if ext == "webp" {
        if let Ok(img) = image::load_from_memory(&image_bytes) {
            let mut buf = Vec::new();
            if img
                .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .is_ok()
            {
                image_bytes = buf;
                ext = "png".to_string();
            }
        }
    }

    if image_bytes.len() > MAX_VERIFY_BYTES {
        return Ok(format!(
            "[image_verify skipped: {} is {:.1} MB — may exceed vision model context window. \
             File exists and appears valid.]",
            image_path,
            image_bytes.len() as f64 / 1024.0 / 1024.0
        ));
    }

    let b64 = base64::engine::general_purpose::STANDARD.encode(&image_bytes);
    let mime = match ext.as_str() {
        "png" => "image/png",
        "gif" => "image/gif",
        _ => "image/jpeg",
    };
    let data_uri = format!("data:{};base64,{}", mime, b64);

    call_vision_model(&data_uri, prompt, llm_base_url, model, 300).await
}

/// POST a vision request (text prompt + one image as a data URI) to the local
/// engine's OpenAI-compatible endpoint and return the model's text. Falls back to
/// the reasoning channel if a reasoning model returned no plain content.
async fn call_vision_model(
    data_uri: &str,
    prompt: &str,
    llm_base_url: &str,
    model: &str,
    max_tokens: u32,
) -> Result<String> {
    let body = json!({
        "model": model,
        "messages": [{ "role": "user", "content": [
            { "type": "text", "text": prompt },
            { "type": "image_url", "image_url": { "url": data_uri } }
        ]}],
        "max_tokens": max_tokens
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{}/v1/chat/completions", llm_base_url))
        .json(&body).send().await
        .map_err(|e| anyhow::anyhow!("LLM engine request failed: {}", e))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow::anyhow!("LLM engine error {}: {}", status, body));
    }

    let data: ChatResponse = resp.json().await
        .map_err(|e| anyhow::anyhow!("Failed to parse LLM engine response: {}", e))?;
    let choice = data.choices.first()
        .ok_or_else(|| anyhow::anyhow!("LLM engine returned no choices"))?;
    let result = choice.message.content.as_deref().unwrap_or("");
    let reasoning = choice.message.reasoning_content.as_deref().unwrap_or("");
    if result.is_empty() && !reasoning.is_empty() { Ok(reasoning.to_string()) }
    else if !result.is_empty() { Ok(result.to_string()) }
    else { Ok("(no response from vision model)".to_string()) }
}

// ── image_autotag ──────────────────────────────────────────────────────────────

/// Caption every image in a folder for LoRA/SD training, writing a `<name>.txt`
/// sidecar next to each one (the kohya caption convention).
///
/// `style` is "tags" (comma-separated booru-style tags) or "caption" (one
/// sentence). `trigger`, if non-empty, is prepended to every line — the standard
/// way to bind a concept to a token. Images are downscaled before tagging (full
/// resolution isn't needed and it speeds up inference). Existing `.txt` files are
/// skipped unless `overwrite` is set.
pub async fn image_autotag(
    dir: &str,
    style: &str,
    trigger: &str,
    recursive: bool,
    overwrite: bool,
    llm_base_url: &str,
    model: &str,
) -> Result<String> {
    let root = Path::new(dir);
    if !root.is_dir() {
        return Err(anyhow::anyhow!("image_autotag: '{}' is not a directory", dir));
    }

    let tags_mode = !style.eq_ignore_ascii_case("caption");
    let prompt = if tags_mode {
        "List 15-25 short descriptive tags for this image as a single comma-separated line. \
         Cover the subject, appearance, hair, clothing, expression, pose, background, and art style. \
         Output ONLY the comma-separated tags — no preamble, no numbering, no sentences."
    } else {
        "Write one concise descriptive sentence captioning this image (subject, appearance, setting). \
         Output only the caption, no preamble."
    };

    let mut paths = Vec::new();
    crate::tools::image_curate::collect_images(root, recursive, &mut paths);
    if paths.is_empty() {
        return Ok(format!("No images found in {}", dir));
    }

    let mut tagged = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut sample: Option<String> = None;

    for path in &paths {
        let sidecar = path.with_extension("txt");
        if sidecar.exists() && !overwrite {
            skipped += 1;
            continue;
        }

        let data_uri = match load_resize_data_uri(path, 1024) {
            Ok(u) => u,
            Err(_) => { failed += 1; continue; }
        };

        // Per-image timeout so one slow/hung inference can't stall the batch.
        let call = call_vision_model(&data_uri, prompt, llm_base_url, model, 200);
        let raw = match tokio::time::timeout(std::time::Duration::from_secs(120), call).await {
            Ok(Ok(text)) => text,
            _ => { failed += 1; continue; }
        };

        let line = clean_caption(&raw, trigger, tags_mode);
        if line.is_empty() || raw.starts_with("(no response") {
            failed += 1;
            continue;
        }

        if std::fs::write(&sidecar, &line).is_ok() {
            tagged += 1;
            if sample.is_none() {
                sample = Some(format!("{} → {}", file_stem(path), line));
            }
        } else {
            failed += 1;
        }
    }

    let mut report = format!(
        "Auto-tagged {} image(s) in {}{} ({} style).\n  written: {}  skipped (existing): {}  failed: {}",
        paths.len(), dir, if recursive { " (recursive)" } else { "" },
        if tags_mode { "tags" } else { "caption" },
        tagged, skipped, failed
    );
    if let Some(s) = sample {
        report.push_str(&format!("\n  e.g. {}", s));
    }
    Ok(report)
}

/// Load an image, downscale so its longest side is at most `max_dim`, and return
/// a PNG data URI suitable for an OpenAI-style image_url field.
fn load_resize_data_uri(path: &Path, max_dim: u32) -> Result<String> {
    let img = image::open(path).map_err(|e| anyhow::anyhow!("decode failed: {}", e))?;
    let (w, h) = {
        use image::GenericImageView;
        img.dimensions()
    };
    let img = if w.max(h) > max_dim {
        img.resize(max_dim, max_dim, image::imageops::FilterType::Lanczos3)
    } else {
        img
    };
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .map_err(|e| anyhow::anyhow!("encode failed: {}", e))?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&buf);
    Ok(format!("data:image/png;base64,{}", b64))
}

/// Normalise raw model output into a single caption line and prepend the trigger.
fn clean_caption(raw: &str, trigger: &str, tags_mode: bool) -> String {
    let mut text = raw.trim().to_string();

    // Drop a common leading label like "Tags:" / "Caption:".
    for prefix in ["tags:", "caption:", "answer:"] {
        if text.to_lowercase().starts_with(prefix) {
            text = text[prefix.len()..].trim().to_string();
        }
    }
    // Strip surrounding quotes/backticks.
    text = text.trim_matches(|c| c == '"' || c == '\'' || c == '`').to_string();

    let body = if tags_mode {
        // Flatten any newlines/bullets into comma-separated tags, then tidy.
        let joined = text
            .lines()
            .map(|l| l.trim().trim_start_matches(['-', '*', '•']).trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        joined
            .split(',')
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        // Caption: collapse to a single line.
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };

    let trigger = trigger.trim();
    if trigger.is_empty() {
        body
    } else if body.is_empty() {
        trigger.to_string()
    } else {
        format!("{}, {}", trigger, body)
    }
}

fn file_stem(p: &Path) -> String {
    p.file_stem().and_then(|s| s.to_str()).unwrap_or("?").to_string()
}

// ── source_enabled ────────────────────────────────────────────────────────────

/// Returns true when the given source key should run.
/// `None` or an empty list means "run all". Matching is case-insensitive.
fn source_enabled(sources: &Option<Vec<String>>, key: &str) -> bool {
    match sources {
        None => true,
        Some(list) if list.is_empty() => true,
        Some(list) => list.iter().any(|s| s.eq_ignore_ascii_case(key)),
    }
}

/// Round-robin several per-source candidate lists into one queue: first candidate from
/// every source, then the second from every source, and so on. Downloading stops as
/// soon as the target count is met, so this is what keeps every engine represented in
/// the saved set instead of only whichever one happened to be listed first.
/// Length is preserved; short lists simply drop out of later rounds.
fn interleave(lists: Vec<Vec<String>>) -> Vec<String> {
    let longest = lists.iter().map(Vec::len).max().unwrap_or(0);
    let mut out = Vec::with_capacity(lists.iter().map(Vec::len).sum());
    for i in 0..longest {
        for list in &lists {
            if let Some(u) = list.get(i) {
                out.push(u.clone());
            }
        }
    }
    out
}

// ── Pacing + vision-QA ──────────────────────────────────────────────────────────

/// Default minimum shorter side, in pixels, for a saved image. Search engines mix
/// full-size originals with thumbnails and sprite-sized icons; 512 keeps anything
/// worth curating and drops the rest.
pub const DEFAULT_MIN_SIDE: u32 = 512;

/// Per-run knobs threaded from the WS request: download pacing + the vision gate.
#[derive(Clone, Default)]
pub struct ScrapeTuning {
    /// Delay between downloads, in milliseconds. 0 + no verify ⇒ fast concurrent path.
    pub delay_ms: u64,
    /// Run the vision-QA inline keep/discard gate.
    pub verify: bool,
    /// Override the default judging prompt (empty/None ⇒ default).
    pub vision_prompt: Option<String>,
    /// Base URL of the embedded engine's OpenAI-compatible server.
    pub llm_base_url: String,
    /// Name of the model loaded in the embedded engine.
    pub llm_model: String,
    /// Whether the loaded model has vision (an mmproj projector). When false,
    /// `verify` is skipped with a warning instead of judging blind.
    pub vision: bool,
    /// Skip images that perceptually match an image already in the bin or kept earlier
    /// this run. Forces the sequential download path so hashing stays ordered.
    pub dedupe: bool,
    /// Which scrapers to run. `None`/empty ⇒ all. Canonical keys: `bing`, `ddg`,
    /// `yandex`, `brave`.
    pub sources: Option<Vec<String>>,
    /// Animus Sorter category (`Character`/`Object`/`Style`). `Some` ⇒ files are named
    /// `<NAME>_NNN_<Category>.ext`; `None` ⇒ legacy `<name>_NNN.ext`.
    pub category: Option<String>,
    /// Reject any image whose *shorter* side is below this many pixels. `0` ⇒ off.
    /// Measured from the downloaded bytes, so thumbnails an engine advertised as
    /// full-size are caught too.
    pub min_side: u32,
    /// Vision gate: also reject images showing anyone besides the subject. Off by
    /// default, since other cast members in a shot can help anchor a style set.
    pub single_subject: bool,
}

/// Resolved vision-gate settings (prompt already query-interpolated).
#[derive(Clone)]
pub struct VerifyConfig {
    pub prompt: String,
    pub base_url: String,
    pub model: String,
}

/// Default judging prompt for the vision gate, with the query interpolated in.
fn default_verify_prompt(query: &str, single_subject: bool) -> String {
    let only = if single_subject {
        "4. Only the subject — reject the image if any other person is visible, even partly \
         or in the background.\n"
    } else {
        ""
    };
    format!(
        "You are curating image-search results for the query: \"{query}\".\n\
         Judge this single image on three things:\n\
         1. Relevance — does it clearly depict \"{query}\"? Reject off-topic images, the wrong \
         subject, or text/memes about the topic rather than the thing itself.\n\
         2. Technical quality — reject blurry, low-resolution, heavily compressed images and \
         upscaled thumbnails.\n\
         3. Cleanliness — reject watermarks, logos, collages or grids of multiple images, \
         screenshots with UI chrome, and heavy text overlays.\n\
         {only}\
         Respond with ONLY a one-line JSON object: {{\"keep\": true or false, \"reason\": \"short reason\"}}."
    )
}

/// Parse a vision reply into (keep, reason): the last `{…}` object holding a
/// boolean `keep`. Fails closed: with the check switched on, an image is kept only
/// on an explicit `"keep": true`. Keeping by default let a reasoning model that ran
/// out of tokens mid-thought wave through nearly every image, explicit ones included.
fn parse_verdict(reply: &str) -> (bool, String) {
    let mut end = reply.len();
    while let Some(e) = reply[..end].rfind('}') {
        if let Some(s) = reply[..e].rfind('{') {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&reply[s..=e]) {
                if let Some(keep) = v["keep"].as_bool() {
                    let reason = v["reason"].as_str().unwrap_or("").to_string();
                    return (keep, reason);
                }
            }
        }
        end = e;
    }
    (false, format!("no clear verdict (rejected): {:.80}", reply.replace('\n', " ")))
}

/// Room for a reasoning model to think before it answers. 200 tokens cut nearly
/// every verdict off mid-thought.
const JUDGE_MAX_TOKENS: u32 = 4096;

/// Longest side, in pixels, of the copy shown to the vision model. Plenty to judge
/// subject and quality, and it keeps large originals under the request size limit.
const JUDGE_MAX_DIM: u32 = 1024;

/// Judge already-downloaded image bytes with the vision model. Fails closed: an
/// image that can't be decoded, a model error, or an unclear answer all reject it.
async fn vision_judge(bytes: &[u8], _ext: &str, cfg: &VerifyConfig) -> (bool, String) {
    let img = match image::load_from_memory(bytes) {
        Ok(i) => i,
        Err(e) => return (false, format!("could not decode for the check (rejected): {}", e)),
    };
    let img = {
        use image::GenericImageView;
        let (w, h) = img.dimensions();
        if w.max(h) > JUDGE_MAX_DIM {
            img.resize(JUDGE_MAX_DIM, JUDGE_MAX_DIM, image::imageops::FilterType::Triangle)
        } else {
            img
        }
    };
    let mut buf = Vec::new();
    if let Err(e) = img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png) {
        return (false, format!("could not prepare for the check (rejected): {}", e));
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&buf);
    let data_uri = format!("data:image/png;base64,{}", b64);
    match call_vision_model(&data_uri, &cfg.prompt, &cfg.base_url, &cfg.model, JUDGE_MAX_TOKENS).await {
        Ok(reply) => {
            let (keep, reason) = parse_verdict(&reply);
            debug!("vision verdict: keep={} {:.160}", keep, reason.replace('\n', " "));
            (keep, reason)
        }
        Err(e) => (false, format!("vision error (rejected): {}", e)),
    }
}

// ── image_download ────────────────────────────────────────────────────────────

/// Download images matching `query` into `dest_dir`, up to `count` files.
/// Writes a session log to `{log_dir}\\bow_downloads.log`.
/// Source selection lives in `tuning.sources` (`None`/empty → run all scrapers).
#[allow(clippy::too_many_arguments)]
pub async fn image_download(
    query: &str,
    count: usize,
    dest_dir: &str,
    log_dir: &str,
    tuning: ScrapeTuning,
    browser: &crate::tools::controlled_browser::ControlledBrowser,
    progress: Option<UnboundedSender<ScrapeEvent>>,
    cancel: CancelFlag,
) -> Result<String> {
    let sources = tuning.sources.clone();
    let emit = |e: ScrapeEvent| { if let Some(tx) = &progress { let _ = tx.send(e); } };

    std::fs::create_dir_all(dest_dir)
        .map_err(|e| anyhow::anyhow!("Failed to create dest_dir '{}': {}", dest_dir, e))?;

    let mut log = SessionLog::new(log_dir, query);
    log.push(format!("dest_dir: {}", dest_dir));

    // A single results page yields ~50 images, so over-fetch per page and paginate
    // until we have `count` *successful* downloads (or the enabled sources run out).
    const MAX_SCRAPE_PAGES: usize = 12;
    let per_page_max = (count * 4).max(50);
    let encoded = urlencoding::encode(query);

    // (key, display, page-url builder, parser, pre-nav cookies). `key` also names the
    // browser tab the engine drives, so the three browser engines scrape concurrently
    // in their own tabs. DDG needs no browser (plain HTTP) and runs alongside them.
    type EngineRow = (
        &'static str,
        &'static str,
        fn(&str, usize, bool) -> String,
        fn(&str, usize) -> Vec<String>,
        &'static [(&'static str, &'static str, &'static str)],
    );
    let browser_engines: &[EngineRow] = &[
        ("yandex", "Yandex", yandex_page_url, parse_yandex,
         &[("safesearch", "0", ".yandex.com"), ("yp", "1999999999.sp.ssp%3D0", ".yandex.com")]),
        // `BCP=AD=0&AL=0&SM=0` is the second half of Bing's adult-filter state; the
        // ADLT flag in SRCHHPGUSR alone is honoured inconsistently without it.
        ("bing", "Bing", bing_page_url, parse_bing,
         &[("SRCHHPGUSR", "SRCHLANG=en&ADLT=OFF&NNT=10&NRSLT=50", ".bing.com"),
           ("BCP", "AD=0&AL=0&SM=0", ".bing.com"),
           ("adlt", "off", ".bing.com")]),
        ("brave", "Brave", brave_page_url, parse_brave,
         &[("safesearch", "off", ".search.brave.com")]),
    ];

    // Ask the engines themselves for large images only whenever the run has a
    // minimum-size gate, so small results never even enter the candidate pool.
    let large_only = tuning.min_side > 0;
    if large_only {
        log.push(format!(
            "Large-images-only requested from Yandex/Bing/DDG (min side {}px)",
            tuning.min_side
        ));
    }

    // Resolve the vision gate once (independent of paging). The gate only runs
    // when the loaded model actually has vision — no auto-detect, no fallback.
    let verify_cfg = if tuning.verify && tuning.vision {
        let prompt = tuning.vision_prompt.clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| default_verify_prompt(query, tuning.single_subject));
        log.push(format!("Vision-QA gate ON (model: {})", tuning.llm_model));
        Some(VerifyConfig {
            prompt,
            base_url: tuning.llm_base_url.clone(),
            model: tuning.llm_model.clone(),
        })
    } else {
        if tuning.verify && !tuning.vision {
            log.push("Vision-QA WARNING: loaded model has no vision — verify skipped".to_string());
            emit(ScrapeEvent::Phase { label: "Loaded model has no vision — verify skipped".into() });
        }
        None
    };

    // Dedicated download client (separate from the scraping `client` above).
    let dl_client = Arc::new(
        reqwest::Client::builder()
            .cookie_store(true)
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                         (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36")
            .timeout(std::time::Duration::from_secs(30))
            .redirect(safe_redirect_policy())
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build HTTP client: {}", e))?
    );

    let naming = NamingScheme::new(query, tuning.category.clone());
    let dest_base = dest_dir.trim_end_matches(['\\', '/']).to_string();

    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Maps each candidate URL to the scraper it came from, so downloads can be tallied
    // per source. Filled per page as results arrive.
    let mut url_sources: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut downloaded: Vec<String> = Vec::new();
    let mut failures: Vec<(String, String)> = Vec::new();
    // Continue numbering after any files already in the bin (resume/append) so an
    // existing set is never overwritten.
    let mut seq = naming.highest_serial(&dest_base);
    // Seed the content-dedup set with the bin's existing images so a resumed scrape
    // skips ones it already holds (even under different filenames).
    let mut seen_hashes: Vec<Phash> = if tuning.dedupe {
        let h = hash_dir_images(&dest_base).await;
        log.push(format!("Dedupe ON — hashed {} existing image(s) in bin", h.len()));
        h
    } else {
        Vec::new()
    };

    log.push("-- Scraping + downloading (paginated until target met) --".to_string());
    emit(ScrapeEvent::Phase { label: "Scraping sources".into() });

    for page in 0..MAX_SCRAPE_PAGES {
        if downloaded.len() >= count {
            break;
        }
        // Stop requested: don't hit the search engines for another page.
        if is_cancelled(&cancel) {
            break;
        }

        // Scrape this page from every enabled source, all at once: each browser engine
        // in its own tab, DDG over plain HTTP. `join_all` preserves the table order in
        // the results, so logging stays deterministic.
        let fetch = BrowserFetch { browser, log_dir, progress: &progress };
        type ScrapeJob<'a> =
            std::pin::Pin<Box<dyn std::future::Future<Output = ScrapeResult> + Send + 'a>>;
        let mut jobs: Vec<ScrapeJob<'_>> = Vec::new();
        for (key, name, page_url, parse, cookies) in browser_engines {
            if source_enabled(&sources, key) {
                let url = page_url(&encoded, page, large_only);
                jobs.push(Box::pin(scrape_via_browser(
                    &fetch, key, name, url, per_page_max, *parse, cookies,
                )));
            }
        }
        if source_enabled(&sources, "ddg") {
            jobs.push(Box::pin(scrape_duckduckgo_via_browser(
                &fetch, query, per_page_max, page, large_only,
            )));
        }
        let results: Vec<ScrapeResult> = futures_util::future::join_all(jobs).await;

        // Decode/paywall-filter each source's URLs *per source* so every candidate keeps
        // an attribution to the scraper it came from (for the per-source download tally),
        // then interleave the per-source lists. Concatenating them (the old behaviour)
        // meant the first engine's results filled the whole target count and the later
        // engines' candidates were collected but never downloaded.
        let mut raw_n = 0usize;
        let mut per_source: Vec<Vec<String>> = Vec::new();
        for r in &results {
            log.push(format!("p{} {}", page, r.log_line()));
            emit(ScrapeEvent::Source { source: r.source.to_string(), count: r.urls.len(), error: r.error.clone() });
            raw_n += r.urls.len();
            let mut mine = Vec::new();
            for u in filter_candidates(r.urls.clone()) {
                url_sources.entry(u.clone()).or_insert_with(|| r.source.to_string());
                mine.push(u);
            }
            per_source.push(mine);
        }
        let decoded_all = interleave(per_source);
        let filtered = raw_n.saturating_sub(decoded_all.len());
        let new_candidates: Vec<String> =
            decoded_all.into_iter().filter(|u| seen.insert(u.clone())).collect();

        emit(ScrapeEvent::Candidates { total: seen.len(), filtered });
        log.push(format!(
            "p{}: +{} new candidates (pool {}), downloaded {}/{}",
            page, new_candidates.len(), seen.len(), downloaded.len(), count
        ));

        // No new candidates this round → the enabled sources are exhausted.
        if new_candidates.is_empty() {
            break;
        }

        download_batch(
            &dl_client, new_candidates, count, &dest_base, &naming,
            tuning.delay_ms, &verify_cfg, tuning.dedupe, tuning.min_side, &mut seen_hashes,
            &mut downloaded, &mut failures, &mut seq, &progress, &cancel,
            &url_sources, "web",
        ).await;
    }

    downloaded.sort();
    let stopped = is_cancelled(&cancel);
    if stopped {
        log.push("-- stopped by user --".to_string());
    }
    log_download_summary(&mut log, &downloaded, &failures, count, verify_cfg.is_some());

    let log_note = log.flush();

    // User-stopped runs always end cleanly with a `done` event (never an error),
    // so the UI returns to idle and keeps whatever was already downloaded.
    if stopped {
        emit(ScrapeEvent::Done { downloaded: downloaded.clone(), log_note: log_note.clone(), dest_dir: dest_dir.to_string() });
        return Ok(format!(
            "Stopped — {} image(s) downloaded to {}\n{}",
            downloaded.len(), dest_dir, log_note
        ));
    }

    if seen.is_empty() {
        return Err(anyhow::anyhow!("No images found for {:?}. {}", query, log_note));
    }

    // Nothing new saved. Distinguish "everything was already in the bin" (a normal
    // resume outcome) from a genuine total failure so the UI doesn't show a scary error.
    if downloaded.is_empty() {
        let dup_skips = failures.iter().filter(|(_, r)| r.starts_with("duplicate")).count();
        let other = failures.len() - dup_skips;
        if dup_skips == 0 {
            return Err(anyhow::anyhow!("All downloads failed for {:?}. {}", query, log_note));
        }
        emit(ScrapeEvent::Done { downloaded: vec![], log_note: log_note.clone(), dest_dir: dest_dir.to_string() });
        return Ok(format!(
            "0 new images for {:?} — {} candidate(s) already in the bin{}.\n{}",
            query, dup_skips,
            if other > 0 { format!(", {} failed", other) } else { String::new() },
            log_note
        ));
    }

    emit(ScrapeEvent::Done { downloaded: downloaded.clone(), log_note: log_note.clone(), dest_dir: dest_dir.to_string() });

    Ok(format!(
        "Downloaded {}/{} images to {}\n{}\nFiles:\n{}",
        downloaded.len(), count, dest_dir, log_note,
        downloaded.join("\n")
    ))
}

// ── Scrapers ──────────────────────────────────────────────────────────────────

/// Shared context for fetching engine pages through the controlled browser:
/// the browser itself, where to dump debug HTML, and the progress channel.
struct BrowserFetch<'a> {
    browser: &'a crate::tools::controlled_browser::ControlledBrowser,
    log_dir: &'a str,
    progress: &'a Option<UnboundedSender<ScrapeEvent>>,
}

/// Fetch an engine's results page through the real headed browser and parse it with
/// `parse`. If the page is a captcha challenge, prompt the user (via a Phase event)
/// and wait for them to solve it before extracting.
/// Ceiling for one engine's results-page fetch: cookie seeding, navigation, the
/// bounded load wait, three scroll passes and the HTML read. Legitimate fetches
/// finish in well under a minute; only a hang gets here.
const ENGINE_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

async fn scrape_via_browser(
    fetch: &BrowserFetch<'_>,
    tab: &'static str,
    source: &'static str,
    url: String,
    max: usize,
    parse: fn(&str, usize) -> Vec<String>,
    cookies: &'static [(&'static str, &'static str, &'static str)],
) -> ScrapeResult {
    let BrowserFetch { browser, log_dir, progress } = *fetch;
    let emit = |e: ScrapeEvent| { if let Some(tx) = progress { let _ = tx.send(e); } };
    // Hold this engine's tab from navigation through the last read (captcha wait
    // included), so a concurrent run can't swap the page out underneath us.
    let _tab = browser.lock_tab(tab).await;

    // Bounded so one wedged tab can only cost this engine its page, never stall the
    // `join_all` that the other engines (and the whole run) are waiting behind.
    // A tab that fails is thrown away and the page fetched once more in a fresh
    // one: a tab that has stopped answering never comes back on its own, and until
    // now every later pass paid the full timeout for it (2026-09-05 run: Yandex and
    // Bing dead from pass 2 to the end, "sources exhausted" at 66/200).
    let mut fresh_tab = false;
    let html = loop {
        let fetch_page = browser.scrape_search_page_in(tab, &url, 3, cookies);
        match with_deadline(&format!("{} results page", source), ENGINE_FETCH_TIMEOUT, fetch_page).await {
            Ok(h) => break h,
            Err(e) if !fresh_tab => {
                tracing::warn!("{}: {} — retrying in a fresh tab", source, e);
                browser.discard_tab(tab).await;
                fresh_tab = true;
            }
            Err(e) => return ScrapeResult::err(source, format!("browser: {}", e)),
        }
    };

    // Parse FIRST. If results are present, any captcha marker is a false positive
    // (e.g. Brave is Cloudflare-fronted, so its normal page mentions cloudflare
    // challenge scripts) — never wait, which avoids multi-minute hangs.
    let urls = parse(&html, max);
    if !urls.is_empty() {
        return ScrapeResult::ok(source, urls, &html);
    }

    // 0 results: dump the rendered HTML for diagnosis…
    dump_debug_html(log_dir, source, &html);

    // …and only treat it as a real captcha if a challenge marker is also present.
    if is_captcha_page(&html) {
        // Put the challenge in front of the user; the tab is otherwise one of
        // several in a window they may not even be looking at.
        browser.show_tab(tab).await;
        emit(ScrapeEvent::Phase {
            label: format!("Solve the captcha for {} in the browser window — then it continues…", source),
        });
        match wait_for_captcha_clear(browser, tab, std::time::Duration::from_secs(120)).await {
            Some(h) => {
                let urls = parse(&h, max);
                if urls.is_empty() { dump_debug_html(log_dir, source, &h); }
                ScrapeResult::ok(source, urls, &h)
            }
            None => ScrapeResult::err(source, "captcha — not solved in time".to_string()),
        }
    } else {
        // Genuinely empty (no results, no challenge).
        ScrapeResult::ok(source, urls, &html)
    }
}

/// Write a browser engine's rendered HTML to `logs\<engine>_debug.html` so a parser
/// that returns 0 URLs can be fixed against the real DOM.
fn dump_debug_html(log_dir: &str, source: &str, html: &str) {
    let _ = std::fs::create_dir_all(log_dir);
    let path = format!("{}\\{}_debug.html",
        log_dir.trim_end_matches(['\\', '/']), source.to_lowercase());
    let _ = std::fs::write(&path, html);
}

/// Poll tab `tab` until it's no longer a captcha challenge, or `timeout` elapses.
/// Returns the cleared HTML on success. Scoped to the engine's own tab so one
/// engine's challenge doesn't read another engine's page.
async fn wait_for_captcha_clear(
    browser: &crate::tools::controlled_browser::ControlledBrowser,
    tab: &str,
    timeout: std::time::Duration,
) -> Option<String> {
    let start = std::time::Instant::now();
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let html = browser.raw_html_in(tab).await.ok()?;
        if !is_captcha_page(&html) {
            return Some(html);
        }
        if start.elapsed() > timeout {
            return None;
        }
    }
}

// ── Per-engine page URLs ────────────────────────────────────────────────────────
// `page` is 0-indexed. Each builder maps it to that engine's pagination param so the
// scraper can keep pulling fresh results until the success target is met.

// `large_only` asks the engine itself to return only large images. It's driven by the
// run's `min_side` gate: filtering server-side means the small results never enter the
// candidate pool at all, instead of being downloaded and then thrown away. Brave's web
// UI exposes no size parameter, so there it stays a download-time gate only.

fn yandex_page_url(encoded_query: &str, page: usize, large_only: bool) -> String {
    format!(
        "https://yandex.com/images/search?text={}&nomisspell=1&numdoc=50&filter=0&itype=photo{}&p={}",
        encoded_query,
        if large_only { "&isize=large" } else { "" },
        page
    )
}

fn bing_page_url(encoded_query: &str, page: usize, large_only: bool) -> String {
    // Bing's `first` is a 1-indexed result offset; 50 results per page.
    // `qft=+filterui:imagesize-large` is the results-page size filter (the `+` must
    // stay percent-encoded); `FORM=IRFLTR` marks the request as a filter refinement.
    format!(
        "https://www.bing.com/images/search?q={}&count=50&first={}&safeSearch=Off&adlt=off&mkt=en-US{}",
        encoded_query,
        page * 50 + 1,
        if large_only { "&qft=%2Bfilterui%3Aimagesize-large&FORM=IRFLTR" } else { "" }
    )
}

fn brave_page_url(encoded_query: &str, page: usize, _large_only: bool) -> String {
    format!(
        "https://search.brave.com/images?q={}&safesearch=off&source=web&offset={}",
        encoded_query, page
    )
}

/// Parse original image URLs from a Bing images results page.
///
/// Bing carries each tile's original URL twice: in the tile's `m="{…}"` JSON blob
/// (`murl`) and in the detail-page link's `mediaurl=` query param. Which of the two
/// survives depends on the layout Bing happens to serve, and the JSON blob may or may
/// not be HTML-entity encoded depending on whether the HTML came off the wire or out
/// of the rendered DOM. So every pattern runs and the union is deduped — the old
/// fallback chain stopped at the first pattern that matched *anything*, which returned
/// a single stray URL once Bing's layout shifted.
fn parse_bing(html: &str, max: usize) -> Vec<String> {
    let mut urls = Vec::new();
    // Entity-encoded tile JSON (server-rendered HTML, and re-serialized DOM).
    extract_between(html, "&quot;murl&quot;:&quot;", "&quot;", max, &mut urls);
    // Plain tile JSON (script blocks / already-decoded attributes).
    extract_between(html, "\"murl\":\"", "\"", max, &mut urls);
    // Older layout.
    extract_between(html, "data-imgurl=\"", "\"", max, &mut urls);
    // Detail-page links. Several links per tile point at the same image, so pull
    // generously and let the dedup below trim it back.
    urls.extend(parse_bing_mediaurls(html, max * 4));

    let mut seen = std::collections::HashSet::new();
    urls.into_iter()
        .filter(|u| u.starts_with("http"))
        .filter(|u| seen.insert(u.clone()))
        .take(max)
        .collect()
}

/// Pull percent-encoded originals out of Bing's `…&mediaurl=<url>&…` detail links.
/// Decoded here because `filter_candidates` only undoes HTML entities.
fn parse_bing_mediaurls(html: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = 0;
    while out.len() < max {
        let Some(rel) = html[pos..].find("mediaurl=") else { break };
        let start = pos + rel + "mediaurl=".len();
        // The value is percent-encoded, so the first `&`, quote or `<` ends it.
        let end = html[start..]
            .find(['&', '"', '\'', '<', ' '])
            .map(|e| start + e)
            .unwrap_or(html.len());
        if let Ok(decoded) = urlencoding::decode(&html[start..end]) {
            out.push(decoded.into_owned());
        }
        pos = end.max(start + 1);
    }
    out
}

/// DuckDuckGo's `i.js` filter string: six comma-separated slots, in order
/// `time,size,color,type,layout,license`. Empty means "no filter" for that slot, so
/// large-only is `,size:Large,,,,`.
fn ddg_filter_string(large_only: bool) -> &'static str {
    if large_only { ",size:Large,,,," } else { ",,,,," }
}

/// DuckDuckGo through the browser, like the other engines. Its image API (`i.js`)
/// refuses plain HTTP clients (403 since 2026-11), so the results page is opened in
/// a real tab and the page asks `i.js` itself, as DDG's own script does.
async fn scrape_duckduckgo_via_browser(
    fetch: &BrowserFetch<'_>,
    query: &str,
    max: usize,
    page: usize,
    large_only: bool,
) -> ScrapeResult {
    const TAB: &str = "ddg";
    let browser = fetch.browser;
    let _tab = browser.lock_tab(TAB).await;
    let encoded = urlencoding::encode(query);
    let page_url = format!("https://duckduckgo.com/?q={}&iax=images&ia=images&kp=-2", encoded);
    let cookies: &[(&str, &str, &str)] = &[("kp", "-2", ".duckduckgo.com")];

    let html = match with_deadline(
        "DDG results page", ENGINE_FETCH_TIMEOUT,
        browser.scrape_search_page_in(TAB, &page_url, 0, cookies),
    ).await {
        Ok(h) => h,
        Err(e) => return ScrapeResult::err("DDG", format!("browser: {}", e)),
    };
    let vqd = match extract_vqd(&html) {
        Some(v) => v,
        None => {
            if is_captcha_page(&html) {
                browser.show_tab(TAB).await;
            }
            dump_debug_html(fetch.log_dir, "DDG", &html);
            return ScrapeResult::err("DDG", "no search token on the results page".to_string());
        }
    };
    let api = format!(
        "/i.js?q={}&vqd={}&o=json&l=us-en&s={}&f={}&p=-2",
        encoded, vqd, page * 100, ddg_filter_string(large_only)
    );
    let js = format!(
        "fetch({}, {{headers: {{'Accept': 'application/json'}}}})\
         .then(r => r.ok ? r.text() : ('HTTP ' + r.status))",
        serde_json::to_string(&api).unwrap_or_default()
    );
    let body = match browser.eval_in(TAB, &js).await {
        Ok(b) => b,
        Err(e) => return ScrapeResult::err("DDG", format!("api: {}", e)),
    };
    if body.starts_with("HTTP ") {
        return ScrapeResult::err("DDG", format!("api {}", body));
    }
    let urls = parse_ddg_results(&body, max);
    ScrapeResult::ok("DDG", urls, &body)
}

/// Original image URLs from a DDG `i.js` JSON reply.
fn parse_ddg_results(body: &str, max: usize) -> Vec<String> {
    let data: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    data["results"].as_array().map(|rs| {
        rs.iter()
            .filter_map(|r| r["image"].as_str())
            .filter(|u| u.starts_with("http"))
            .take(max)
            .map(str::to_string)
            .collect()
    }).unwrap_or_default()
}


/// True when a results page is actually a bot/captcha challenge rather than results.
/// Covers Yandex SmartCaptcha, Google `/sorry`, and generic reCAPTCHA/hCaptcha/Cloudflare.
fn is_captcha_page(html: &str) -> bool {
    const MARKERS: &[&str] = &[
        "SmartCaptcha", "showcaptcha", "/checkcaptcha", "captcha-required",
        "/sorry/index", "g-recaptcha", "h-captcha", "hcaptcha.com",
        "challenges.cloudflare.com", "Checking your browser",
    ];
    MARKERS.iter().any(|m| html.contains(m))
}

/// Parse original image URLs from a Yandex images results page.
fn parse_yandex(html: &str, max: usize) -> Vec<String> {
    let mut urls = Vec::new();

    // img_href lives in the `data-bem` JSON. The real browser serializes that
    // attribute with its quotes HTML-encoded (`&quot;`), while a raw HTTP response
    // uses literal quotes — try both. Yandex also escapes slashes as `\/`.
    let mut hrefs = Vec::new();
    extract_between(html, "&quot;img_href&quot;:&quot;", "&quot;", max, &mut hrefs);
    extract_between(html, "\"img_href\":\"", "\"", max, &mut hrefs);
    for u in &hrefs {
        let unescaped = u.replace("\\/", "/");
        if unescaped.starts_with("http") && unescaped.len() > 12 && !urls.contains(&unescaped) {
            urls.push(unescaped);
        }
    }

    // No-JS layout: extract img_url= from result link hrefs, e.g.
    //   href="/images/search?...&img_url=https%3A%2F%2Fexample.com%2Fimage.jpg&..."
    if urls.is_empty() {
        let mut encoded_urls = Vec::new();
        extract_between(html, "img_url=http", "&", max, &mut encoded_urls);
        for u in &encoded_urls {
            let full = format!("http{}", u);
            let decoded = urlencoding::decode(&full)
                .map(|c| c.into_owned())
                .unwrap_or(full);
            if decoded.len() > 12 { urls.push(decoded); }
        }
    }

    // Thumbnails on avatars.mds.yandex.net
    if urls.is_empty() {
        let mut thumb_urls = Vec::new();
        extract_between(html, "src=\"//avatars.mds.yandex.net/", "\"", max, &mut thumb_urls);
        for u in &thumb_urls {
            urls.push(format!("https://avatars.mds.yandex.net/{}", u));
        }
    }
    // im0-tub style thumbs
    if urls.is_empty() {
        let mut thumb_urls = Vec::new();
        extract_between(html, "src=\"//im", "\"", max, &mut thumb_urls);
        for u in &thumb_urls {
            if u.contains(".yandex.net/") || u.contains(".yandex.ru/") {
                urls.push(format!("https://im{}", u));
            }
        }
    }

    urls
}

/// Parse image URLs from a Brave images results page. Brave proxies every image
/// through `imgs.search.brave.com`, so only those are Brave's results — but the
/// proxied copy is a thumbnail, so each one is swapped for the source URL it
/// encodes (see `brave_original_url`). The `32x32` copies are site favicons, not
/// results, and are dropped.
fn parse_brave(html: &str, max: usize) -> Vec<String> {
    let mut urls = Vec::new();
    let mut all_hrefs = Vec::new();
    extract_between(html, "href=\"", "\"", max * 3, &mut all_hrefs);
    extract_between(html, "src=\"", "\"", max * 3, &mut all_hrefs);
    for u in &all_hrefs {
        if !u.contains("imgs.search.brave.com/") || u.contains("/rs:fit:32:32:") {
            continue;
        }
        // A proxy URL whose payload doesn't decode is still a real image; keep it.
        let url = brave_original_url(u).unwrap_or_else(|| u.clone());
        if !urls.contains(&url) {
            urls.push(url);
        }
        if urls.len() >= max { break; }
    }
    urls
}

/// Recover the source image URL from a Brave proxy URL.
///
/// `imgs.search.brave.com` is an imgproxy front:
/// `/<signature>/rs:fit:500:0:1:0/g:ce/<payload>` where the payload is the source
/// URL in URL-safe base64, split into 16-char chunks by `/`, sometimes with an
/// extension tacked onto the last chunk. Every option segment carries a `:` and
/// payload chunks never do, so the payload is everything after the last option.
///
/// The proxied copies are 500 px wide or 180 px tall, so under a min-size gate a
/// run downloaded and rejected nearly every Brave candidate (220 of 286 "too
/// small" rejects in the 2026-09-05 run) while the full-size originals sat
/// encoded in the URLs it was throwing away.
fn brave_original_url(proxy: &str) -> Option<String> {
    let path = proxy.split_once("imgs.search.brave.com/")?.1;
    let segs: Vec<&str> = path.split('/').collect();
    let last_opt = segs.iter().rposition(|s| s.contains(':'))?;
    let mut payload: String = segs[last_opt + 1..].concat();
    if let Some(dot) = payload.rfind('.') {
        payload.truncate(dot);
    }
    let payload = payload.trim_end_matches('=');
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload).ok()?;
    let url = String::from_utf8(bytes).ok()?;
    (url.starts_with("http://") || url.starts_with("https://")).then_some(url)
}

// ── Content dedup (pHash) ───────────────────────────────────────────────────────

type Phash = image_hasher::ImageHash<Box<[u8]>>;

/// Perceptual-hash encoded image bytes off the async runtime (decode is CPU-heavy).
/// Returns `None` on decode failure.
/// Reject an image whose shorter side is under `min_side` px, returning the skip
/// reason. `0` disables the check. Reads the header only — no full decode. An image
/// whose dimensions can't be read is kept: `validate_image_bytes` already vouched for
/// its magic bytes, so a format this build can't measure should never be dropped
/// silently.
fn small_image_skip(min_side: u32, bytes: &[u8]) -> Option<String> {
    if min_side == 0 {
        return None;
    }
    let (w, h) = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    (w.min(h) < min_side).then(|| format!("too small ({}x{}, min {}px)", w, h, min_side))
}

async fn phash_async(bytes: &[u8]) -> Option<Phash> {
    let bytes = bytes.to_vec();
    tokio::task::spawn_blocking(move || crate::tools::image_curate::phash_bytes(&bytes))
        .await
        .ok()
        .flatten()
}

/// Decide whether a freshly downloaded image is a content duplicate. When `dedupe`
/// is on, hashes `bytes` and compares it against `seen_hashes` (existing bin images
/// plus images kept earlier this run). Returns `Some(reason)` to skip a near-duplicate;
/// otherwise records the hash and returns `None`. Fail-open: an undecodable image is
/// kept. With `dedupe` off it always returns `None`.
async fn dedupe_skip(dedupe: bool, bytes: &[u8], seen_hashes: &mut Vec<Phash>) -> Option<String> {
    if !dedupe {
        return None;
    }
    let h = phash_async(bytes).await?;
    if seen_hashes.iter().any(|e| e.dist(&h) <= crate::tools::image_curate::DEDUPE_DIST) {
        Some("duplicate of existing image".to_string())
    } else {
        seen_hashes.push(h);
        None
    }
}

/// Perceptual-hash every image already in `dir` (non-recursive), off the runtime, so a
/// resumed scrape can skip re-downloading images the bin already holds.
async fn hash_dir_images(dir: &str) -> Vec<Phash> {
    let dir = dir.to_string();
    tokio::task::spawn_blocking(move || {
        let mut paths = Vec::new();
        crate::tools::image_curate::collect_images(Path::new(&dir), false, &mut paths);
        paths
            .iter()
            .filter_map(|p| std::fs::read(p).ok())
            .filter_map(|b| crate::tools::image_curate::phash_bytes(&b))
            .collect()
    })
    .await
    .unwrap_or_default()
}

// ── SSRF guard ──────────────────────────────────────────────────────────────────

/// True for addresses we must never fetch from search results: loopback, private,
/// link-local (incl. the `169.254.169.254` cloud-metadata endpoint), CGNAT,
/// broadcast, documentation, and unspecified ranges. Defense-in-depth against SSRF
/// via a malicious image URL or redirect.
fn is_blocked_ip(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => is_blocked_v4(v4),
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_v4(&mapped);
            }
            let head = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || (head & 0xfe00) == 0xfc00 // fc00::/7 unique-local
                || (head & 0xffc0) == 0xfe80 // fe80::/10 link-local
        }
    }
}

fn is_blocked_v4(v4: &std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_unspecified()
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // 100.64.0.0/10 CGNAT
}

/// Reject a URL whose host is — or resolves to — a non-public address before we ever
/// connect. Public IP literals pass without a DNS lookup; hostnames are resolved and
/// every returned address must be public.
async fn ensure_public_url(url: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url).map_err(|e| anyhow::anyhow!("invalid url: {}", e))?;
    let host = parsed.host_str().ok_or_else(|| anyhow::anyhow!("url has no host"))?;

    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return if is_blocked_ip(&ip) {
            Err(anyhow::anyhow!("blocked non-public address {}", ip))
        } else {
            Ok(())
        };
    }

    let port = parsed.port_or_known_default().unwrap_or(80);
    let mut any = false;
    for addr in tokio::net::lookup_host((host, port)).await
        .map_err(|e| anyhow::anyhow!("dns resolve failed for {}: {}", host, e))?
    {
        any = true;
        if is_blocked_ip(&addr.ip()) {
            return Err(anyhow::anyhow!("{} resolves to blocked address {}", host, addr.ip()));
        }
    }
    if !any {
        return Err(anyhow::anyhow!("dns returned no addresses for {}", host));
    }
    Ok(())
}

/// Redirect policy that follows up to 5 hops but refuses any hop to an IP-literal
/// non-public address — the classic SSRF "public URL → http://127.0.0.1" trick.
fn safe_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("too many redirects");
        }
        if let Some(host) = attempt.url().host_str() {
            if let Ok(ip) = host.parse::<std::net::IpAddr>() {
                if is_blocked_ip(&ip) {
                    return attempt.error("redirect to blocked non-public address");
                }
            }
        }
        attempt.follow()
    })
}

// ── Download ──────────────────────────────────────────────────────────────────

const MAX_IMAGE_BYTES: usize = 6 * 1024 * 1024; // 6 MB

/// Download an image URL, returning (bytes, extension).
const HONEST_USER_AGENT: &str = "AgentBow/1.0 (personal image collection; local use)";

fn is_wikimedia(url: &str) -> bool {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).is_some_and(|h| {
        h == "wikimedia.org" || h.ends_with(".wikimedia.org") || h == "wikipedia.org" || h.ends_with(".wikipedia.org")
    })
}

/// Streams in chunks, validates magic bytes, enforces size cap.
async fn download_image_bytes(client: &reqwest::Client, url: &str) -> Result<(Vec<u8>, &'static str)> {
    use futures_util::StreamExt;

    // Refuse non-public targets before connecting (SSRF guard).
    ensure_public_url(url).await?;

    // Use a domain-appropriate Referer — Reddit images 403 without reddit.com as referer
    let referer = if url.contains("redd.it") || url.contains("reddit.com") {
        "https://www.reddit.com/"
    } else if url.contains("bing.") || url.contains("bing.net") {
        "https://www.bing.com/"
    } else {
        "https://www.google.com/"
    };

    let mut req = client.get(url)
        .header("Referer", referer)
        .header("Accept", "image/jpeg,image/png,image/gif,image/*;q=0.8");
    // Wikimedia asks scripts to name themselves and blocks browser look-alikes
    // (HTTP 429/403); everywhere else the browser identity is what works.
    if is_wikimedia(url) {
        req = req.header("User-Agent", HONEST_USER_AGENT);
    }
    let resp = req.send().await
        .map_err(|e| anyhow::anyhow!("request: {}", e))?;

    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("HTTP {}", resp.status()));
    }

    if let Some(len) = resp.content_length() {
        if len as usize > MAX_IMAGE_BYTES {
            return Err(anyhow::anyhow!("Content-Length {} > {}MB cap", len, MAX_IMAGE_BYTES / 1024 / 1024));
        }
    }

    let ct_ext = resp.headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(content_type_to_ext);

    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::with_capacity(256 * 1024);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| anyhow::anyhow!("stream: {}", e))?;
        if buf.len() + chunk.len() > MAX_IMAGE_BYTES {
            return Err(anyhow::anyhow!("exceeded {}MB cap mid-stream", MAX_IMAGE_BYTES / 1024 / 1024));
        }
        buf.extend_from_slice(&chunk);
    }

    let ext = validate_image_bytes(&buf, ct_ext, url)?;
    Ok((buf, ext))
}

fn validate_image_bytes(bytes: &[u8], _ct_ext: Option<&'static str>, url: &str) -> Result<&'static str> {
    if bytes.len() < 512 {
        return Err(anyhow::anyhow!("too small ({} bytes)", bytes.len()));
    }
    if bytes.starts_with(b"\xFF\xD8\xFF")                              { Ok("jpg") }
    else if bytes.starts_with(b"\x89PNG\r\n\x1a\n")                   { Ok("png") }
    else if bytes.starts_with(b"GIF8")                                 { Ok("gif") }
    else if bytes.len() >= 12 && &bytes[..4] == b"RIFF"
                              && &bytes[8..12] == b"WEBP"              { Ok("webp") }
    else {
        Err(anyhow::anyhow!(
            "not an image (magic {:02X?}): {}", &bytes[..bytes.len().min(4)], url
        ))
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn extract_between(haystack: &str, needle: &str, end_marker: &str, max: usize, out: &mut Vec<String>) {
    let mut pos = 0;
    while out.len() < max {
        match haystack[pos..].find(needle) {
            None => break,
            Some(rel) => {
                let start = pos + rel + needle.len();
                match haystack[start..].find(end_marker) {
                    None => break,
                    Some(end_rel) => {
                        let candidate = &haystack[start..start + end_rel];
                        if candidate.starts_with("http") && !candidate.contains(' ') && candidate.len() > 12 {
                            out.push(candidate.to_string());
                        }
                        pos = start + end_rel + end_marker.len();
                    }
                }
            }
        }
    }
}

fn extract_vqd(html: &str) -> Option<String> {
    for needle in &["vqd='", "vqd=\"", "vqd="] {
        if let Some(pos) = html.find(needle) {
            let rest = &html[pos + needle.len()..];
            let end = rest.find(['\'', '"', '&', ' ', '\n'])
                .unwrap_or_else(|| rest.len().min(80));
            let token = rest[..end].trim_matches(|c| c == '\'' || c == '"').to_string();
            if token.len() > 3 { return Some(token); }
        }
    }
    None
}

/// Returns true for stock-photo CDNs that require auth and always 400/403.
fn is_paywalled_url(url: &str) -> bool {
    const BLOCKED: &[&str] = &[
        "media.gettyimages.com",
        "media.istockphoto.com",
        "shutterstock.com/image",
        "alamy.com/",
        "stock.adobe.com",
        "dreamstime.com/",
        "depositphotos.com/",
        "123rf.com/",
    ];
    BLOCKED.iter().any(|b| url.contains(b))
}

/// HTML-entity decode, remove paywalled URLs, and order-preserving dedup.
pub fn filter_candidates(urls: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    urls.into_iter()
        .map(|u| u.replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\""))
        .filter(|u| !is_paywalled_url(u))
        .filter(|u| seen.insert(u.clone()))
        .collect()
}

/// Pacing + verification knobs for a bulk download run.
#[derive(Default)]
pub struct DownloadOpts {
    /// Delay between downloads, in milliseconds. 0 + no verify ⇒ fast concurrent path.
    pub delay_ms: u64,
    /// Vision-QA keep/discard gate; `None` ⇒ keep everything.
    pub verify: Option<VerifyConfig>,
    /// Reject any image whose shorter side is below this many pixels. `0` ⇒ off.
    pub min_side: u32,
}

/// Download a list of URLs into `dest_dir`, stopping once `count` succeed.
/// Files are named `<name_hint>_NNN.ext` (name_hint is sanitized).
/// Emits `Downloaded`/`Failed` events; logs results into `log`.
/// Returns the sorted list of successfully downloaded file paths.
#[allow(clippy::too_many_arguments)]
pub async fn download_urls_to_dir(
    urls: Vec<String>,
    count: usize,
    dest_dir: &str,
    name_hint: &str,
    opts: DownloadOpts,
    log: &mut SessionLog,
    progress: &Option<UnboundedSender<ScrapeEvent>>,
    cancel: CancelFlag,
) -> Result<Vec<String>> {
    let DownloadOpts { delay_ms, verify, min_side } = opts;
    let emit = |e: ScrapeEvent| { if let Some(tx) = progress { let _ = tx.send(e); } };

    emit(ScrapeEvent::Phase { label: "Downloading".into() });

    let candidates = filter_candidates(urls);
    log.push(format!("-- Downloading (target: {}, pool: {}) --", count, candidates.len()));

    // Page scrape is single-source; keep legacy naming (no Animus category here).
    let naming = NamingScheme::new(name_hint, None);
    let dest_base = dest_dir.trim_end_matches(['\\', '/']).to_string();

    let client = Arc::new(
        reqwest::Client::builder()
            .cookie_store(true)
            .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                         (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36")
            .timeout(std::time::Duration::from_secs(30))
            .redirect(safe_redirect_policy())
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build HTTP client: {}", e))?
    );

    let mut downloaded: Vec<String> = Vec::new();
    let mut failures: Vec<(String, String)> = Vec::new(); // (url, reason)
    let mut seq = naming.highest_serial(&dest_base);

    download_batch(
        &client, candidates, count, &dest_base, &naming,
        delay_ms, &verify, false, min_side, &mut Vec::new(),
        &mut downloaded, &mut failures, &mut seq, progress, &cancel,
        &std::collections::HashMap::new(), "page",
    ).await;

    downloaded.sort();
    log_download_summary(log, &downloaded, &failures, count, verify.is_some());
    Ok(downloaded)
}

/// Download from `candidates`, appending successful paths to `downloaded` and
/// `(url, reason)` pairs to `failures`, until `downloaded` reaches `target_total`
/// successes or the list is exhausted. Only *successful* downloads count toward the
/// target — failures are recorded but never advance it. `seq` is a running file-number
/// counter so naming (`<name>_NNN.ext`) stays unique and continuous across the
/// multiple paginated batches that make up one request.
#[allow(clippy::too_many_arguments)]
async fn download_batch(
    client: &Arc<reqwest::Client>,
    candidates: Vec<String>,
    target_total: usize,
    dest_base: &str,
    naming: &NamingScheme,
    delay_ms: u64,
    verify: &Option<VerifyConfig>,
    dedupe: bool,
    min_side: u32,
    seen_hashes: &mut Vec<Phash>,
    downloaded: &mut Vec<String>,
    failures: &mut Vec<(String, String)>,
    seq: &mut usize,
    progress: &Option<UnboundedSender<ScrapeEvent>>,
    cancel: &CancelFlag,
    url_sources: &std::collections::HashMap<String, String>,
    default_source: &str,
) {
    use std::sync::atomic::AtomicUsize;
    let emit = |e: ScrapeEvent| { if let Some(tx) = progress { let _ = tx.send(e); } };
    // Which scraper a downloaded URL came from (for the per-source tally).
    let source_of = |url: &str| url_sources.get(url).cloned().unwrap_or_else(|| default_source.to_string());

    // The vision gate, content dedup, and any non-zero pacing delay all force the
    // sequential path: download one candidate, optionally judge/hash it, keep or
    // discard, then pace.
    if verify.is_some() || dedupe || delay_ms > 0 {
        for url in &candidates {
            if downloaded.len() >= target_total { break; }
            if is_cancelled(cancel) { break; }
            match download_image_bytes(client, url).await {
                Ok((bytes, ext)) => {
                    // Size gate first: rejecting here saves a vision-model round trip.
                    if let Some(small) = small_image_skip(min_side, &bytes) {
                        debug!("SMALL {} — {}", url, small);
                        failures.push((url.clone(), small.clone()));
                        emit(ScrapeEvent::Failed { url: url.clone(), reason: small });
                        if delay_ms > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        }
                        continue;
                    }
                    let (keep, reason) = match verify {
                        Some(cfg) => {
                            emit(ScrapeEvent::Verifying { url: url.clone(), done: downloaded.len(), target: target_total });
                            vision_judge(&bytes, ext, cfg).await
                        }
                        None => (true, String::new()),
                    };
                    if !keep {
                        let reason = format!("rejected: {}", reason);
                        debug!("SKIP {} — {}", url, reason);
                        failures.push((url.clone(), reason.clone()));
                        emit(ScrapeEvent::Failed { url: url.clone(), reason });
                    } else if let Some(dup) = dedupe_skip(dedupe, &bytes, seen_hashes).await {
                        debug!("DUP  {} — {}", url, dup);
                        failures.push((url.clone(), dup.clone()));
                        emit(ScrapeEvent::Failed { url: url.clone(), reason: dup });
                    } else {
                        let path = naming.next_free_path(dest_base, ext, seq);
                        match std::fs::write(&path, &bytes) {
                            Ok(_) => {
                                debug!("OK  {}", path);
                                downloaded.push(path.clone());
                                emit(ScrapeEvent::Downloaded { done: downloaded.len(), target: target_total, path, source: source_of(url) });
                            }
                            Err(e) => {
                                let reason = format!("write: {}", e);
                                failures.push((url.clone(), reason.clone()));
                                emit(ScrapeEvent::Failed { url: url.clone(), reason });
                            }
                        }
                    }
                }
                Err(e) => {
                    failures.push((url.clone(), e.to_string()));
                    emit(ScrapeEvent::Failed { url: url.clone(), reason: e.to_string() });
                }
            }
            if delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
        }
        return;
    }

    // Fast path: 3 concurrent downloads, no verification or pacing. A shared atomic
    // hands out file numbers so concurrent successes never collide, continuing from
    // `seq` (the count carried over from previous pages).
    let sem = Arc::new(Semaphore::new(3));
    let seq_atomic = Arc::new(AtomicUsize::new(*seq));
    let mut tasks = tokio::task::JoinSet::new();

    for url in candidates {
        // Stop requested: quit handing out new downloads. Tasks already spawned
        // (≤ concurrency limit in flight) are awaited below, so their files are kept.
        if is_cancelled(cancel) { break; }
        let client = client.clone();
        let sem = sem.clone();
        let naming = naming.clone();
        let dest_base = dest_base.to_string();
        let seq_atomic = seq_atomic.clone();
        let cancel = cancel.clone();
        tasks.spawn(async move {
            let _permit = sem.acquire().await.ok()?;
            // Re-check after waiting for a permit: a task queued before Stop but not
            // yet started should skip its download rather than fetch pointlessly.
            if is_cancelled(&cancel) { return None; }
            match download_image_bytes(&client, &url).await {
                Ok((bytes, ext)) => {
                    if let Some(small) = small_image_skip(min_side, &bytes) {
                        return Some((false, url, String::new(), small));
                    }
                    // Unique number per success; skip any number whose file already
                    // exists (resume into a non-empty bin never overwrites).
                    let mut n = seq_atomic.fetch_add(1, Ordering::SeqCst) + 1;
                    let mut path = format!("{}\\{}", dest_base, naming.file_name(n, ext));
                    while Path::new(&path).exists() {
                        n = seq_atomic.fetch_add(1, Ordering::SeqCst) + 1;
                        path = format!("{}\\{}", dest_base, naming.file_name(n, ext));
                    }
                    match std::fs::write(&path, &bytes) {
                        Ok(_) => Some((true, url, path, String::new())),
                        Err(e) => Some((false, url, String::new(), format!("write: {}", e))),
                    }
                }
                Err(e) => Some((false, url, String::new(), e.to_string())),
            }
        });
    }

    while let Some(task_result) = tasks.join_next().await {
        if let Ok(Some((ok, url, path, reason))) = task_result {
            if ok {
                debug!("OK  {}", path);
                let source = source_of(&url);
                downloaded.push(path.clone());
                emit(ScrapeEvent::Downloaded { done: downloaded.len(), target: target_total, path, source });
                if downloaded.len() >= target_total {
                    tasks.abort_all();
                    break;
                }
            } else {
                debug!("FAIL {} — {}", url, reason);
                failures.push((url.clone(), reason.clone()));
                emit(ScrapeEvent::Failed { url, reason });
            }
        }
    }
    *seq = seq_atomic.load(Ordering::SeqCst);
}

/// Append the post-download summary to the session log: success count, grouped
/// failure reasons, a sample of failed URLs, and the final file list.
fn log_download_summary(
    log: &mut SessionLog,
    downloaded: &[String],
    failures: &[(String, String)],
    count: usize,
    verify_on: bool,
) {
    log.push(format!("Downloaded: {}/{}", downloaded.len(), count));
    if downloaded.len() < count {
        log.push(format!(
            "Short of target: approved {}/{} — sources exhausted{}",
            downloaded.len(), count,
            if verify_on { " (raise count or loosen the vision prompt)" } else { " (raise count or enable more sources)" }
        ));
    }
    if !failures.is_empty() {
        log.push(format!("Failed: {} URLs", failures.len()));
        // Group failures by reason for readability.
        let mut reason_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for (_, reason) in failures {
            let key = reason.chars().take(60).collect::<String>();
            *reason_counts.entry(key).or_insert(0) += 1;
        }
        for (reason, c) in &reason_counts {
            log.push(format!("  x{} — {}", c, reason));
        }
        // Log up to 10 specific failed URLs for targeted debugging.
        log.push("  Sample failed URLs:".to_string());
        for (url, reason) in failures.iter().take(10) {
            log.push(format!("    [{}] {}", reason.chars().take(40).collect::<String>(), url));
        }
    }
    if !downloaded.is_empty() {
        log.push("Files:".to_string());
        for f in downloaded {
            log.push(format!("  {}", f));
        }
    }
}

fn content_type_to_ext(ct: &str) -> Option<&'static str> {
    if ct.contains("jpeg") || ct.contains("jpg") { Some("jpg") }
    else if ct.contains("png")  { Some("png") }
    else if ct.contains("gif")  { Some("gif") }
    else if ct.contains("webp") { Some("webp") }
    else { None }
}

/// Count image files directly inside `dir` (non-recursive). A bin is "empty" when
/// this is 0 — `_bow_dupes` and non-image files don't count.
fn bin_image_count(dir: &Path) -> usize {
    let mut v = Vec::new();
    crate::tools::image_curate::collect_images(dir, false, &mut v);
    v.len()
}

/// Auto-select a bin under `parent`: the lowest `N` in `1..=10` that is either
/// missing or exists but holds no images (reusing an empty bin). Creates the chosen
/// bin if needed. Errors when all ten bins already contain images.
pub fn pick_auto_bin(parent: &str) -> Result<String> {
    let base = parent.trim_end_matches(['\\', '/']);
    std::fs::create_dir_all(base)
        .map_err(|e| anyhow::anyhow!("Failed to create '{}': {}", base, e))?;
    for n in 1..=10u32 {
        let candidate = format!("{}\\{}", base, n);
        let path = Path::new(&candidate);
        if !path.exists() {
            std::fs::create_dir(&candidate)
                .map_err(|e| anyhow::anyhow!("Failed to create '{}': {}", candidate, e))?;
            return Ok(candidate);
        }
        if path.is_dir() && bin_image_count(path) == 0 {
            return Ok(candidate);
        }
    }
    Err(anyhow::anyhow!(
        "All 10 bins under '{}' contain images — clear one or pick a bin manually.", base
    ))
}

/// Resolve a user-chosen bin number (`1..=10`) under `parent` to its path, creating
/// it if needed. Returns the bin even when it already contains images (resume/append).
pub fn resolve_manual_bin(parent: &str, n: u32) -> Result<String> {
    if !(1..=10).contains(&n) {
        return Err(anyhow::anyhow!("Bin must be between 1 and 10 (got {})", n));
    }
    let base = parent.trim_end_matches(['\\', '/']);
    let candidate = format!("{}\\{}", base, n);
    std::fs::create_dir_all(&candidate)
        .map_err(|e| anyhow::anyhow!("Failed to create '{}': {}", candidate, e))?;
    Ok(candidate)
}

/// Highest `N` among files named `<prefix>_NNN.<ext>` directly in `dir` (0 if none).
/// Lets a resumed scrape continue numbering instead of overwriting existing files.
fn highest_existing_index(dir: &str, prefix: &str) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let needle = format!("{}_", prefix);
    let mut max = 0usize;
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_image_name(name) { continue; }
        let Some(stem) = Path::new(name).file_stem().and_then(|s| s.to_str()) else { continue };
        if let Some(rest) = stem.strip_prefix(&needle) {
            if let Ok(n) = rest.parse::<usize>() {
                max = max.max(n);
            }
        }
    }
    max
}

/// True when `name` has a known image extension (case-insensitive).
fn is_image_name(name: &str) -> bool {
    matches!(
        Path::new(name).extension().and_then(|e| e.to_str()).map(|e| e.to_lowercase()).as_deref(),
        Some("jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "tif" | "tiff")
    )
}

/// Advance `*seq` to the next index whose `<prefix>_NNN.<ext>` path doesn't already
/// exist in `dest_base`, and return that path. Guarantees existing files are never
/// overwritten, even across paginated batches and resumed scrapes.
fn next_free_path(dest_base: &str, prefix: &str, ext: &str, seq: &mut usize) -> String {
    loop {
        *seq += 1;
        let path = format!("{}\\{}_{:03}.{}", dest_base, prefix, *seq, ext);
        if !Path::new(&path).exists() {
            return path;
        }
    }
}

fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect::<String>()
        .trim_matches('_')
        .to_string()
}

/// How a scrape names its downloaded files.
///
/// Legacy mode (`category: None`) keeps Bow's historic `<prefix>_NNN.ext`. Animus mode
/// (`category: Some`) matches the Animus Sorter suite convention `<NAME>_NNN_<Category>.ext`,
/// where NAME preserves spaces and the underscore is reserved as the structural separator.
#[derive(Clone)]
pub struct NamingScheme {
    name: String,
    category: Option<String>,
}

impl NamingScheme {
    /// Build from the raw query/subject and an optional category. Unknown category
    /// strings fall back to legacy naming.
    pub fn new(query: &str, category: Option<String>) -> Self {
        let category = category.and_then(normalize_category);
        let name = if category.is_some() { animus_name(query) } else { sanitize_filename(query) };
        Self { name, category }
    }

    /// Filename (no directory) for one serial + extension.
    fn file_name(&self, serial: usize, ext: &str) -> String {
        match &self.category {
            Some(cat) => format!("{}_{:03}_{}.{}", self.name, serial, cat, ext),
            None => format!("{}_{:03}.{}", self.name, serial, ext),
        }
    }

    /// Highest serial already on disk in `dir` for this scheme, so resumes/appends
    /// continue past existing files instead of colliding.
    fn highest_serial(&self, dir: &str) -> usize {
        let Some(cat) = &self.category else { return highest_existing_index(dir, &self.name) };
        let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
        let prefix = format!("{}_", self.name);
        let suffix = format!("_{}", cat);
        let mut max = 0usize;
        for e in entries.flatten() {
            let fname = e.file_name();
            let Some(fname) = fname.to_str() else { continue };
            if !is_image_name(fname) { continue; }
            let Some(stem) = Path::new(fname).file_stem().and_then(|s| s.to_str()) else { continue };
            if let Some(mid) = stem.strip_prefix(&prefix).and_then(|r| r.strip_suffix(&suffix)) {
                if let Ok(n) = mid.parse::<usize>() { max = max.max(n); }
            }
        }
        max
    }

    /// Advance `*seq` to the next non-colliding path in `dest_base` and return it.
    fn next_free_path(&self, dest_base: &str, ext: &str, seq: &mut usize) -> String {
        if self.category.is_none() {
            return next_free_path(dest_base, &self.name, ext, seq);
        }
        loop {
            *seq += 1;
            let path = format!("{}\\{}", dest_base, self.file_name(*seq, ext));
            if !Path::new(&path).exists() { return path; }
        }
    }
}

/// Accept only the three Animus categories (case-insensitive), normalized to title case.
fn normalize_category(c: String) -> Option<String> {
    match c.trim().to_lowercase().as_str() {
        "character" => Some("Character".to_string()),
        "object" => Some("Object".to_string()),
        "style" => Some("Style".to_string()),
        _ => None,
    }
}

/// Build the Animus NAME field: the structural underscore and any Windows-illegal
/// character become spaces, runs of whitespace collapse, and the result is trimmed.
/// Spaces and hyphens (the multi-subject separator) survive.
fn animus_name(query: &str) -> String {
    let cleaned: String = query
        .chars()
        .map(|c| if c == '_' || "<>:\"/\\|?*".contains(c) { ' ' } else { c })
        .collect();
    let joined = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.is_empty() { "image".to_string() } else { joined }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn source_enabled_filters() {
        assert!(source_enabled(&None, "bing"));
        assert!(source_enabled(&Some(vec![]), "bing"));
        assert!(source_enabled(&Some(vec!["bing".into(), "ddg".into()]), "BING"));
        assert!(!source_enabled(&Some(vec!["ddg".into()]), "bing"));
    }

    #[test]
    fn parse_ddg_results_keeps_http_images_up_to_max() {
        let body = r#"{"results":[{"image":"https://a/1.jpg"},{"image":"data:x"},{"image":"https://a/2.jpg"},{"image":"https://a/3.jpg"}]}"#;
        assert_eq!(parse_ddg_results(body, 2), vec!["https://a/1.jpg", "https://a/2.jpg"]);
        assert!(parse_ddg_results("HTTP 403", 5).is_empty());
    }

    #[test]
    fn single_subject_adds_the_only_the_subject_rule() {
        assert!(!default_verify_prompt("Carol Brady", false).contains("Only the subject"));
        let p = default_verify_prompt("Carol Brady", true);
        assert!(p.contains("Only the subject"));
        assert!(p.contains("\"keep\""), "the answer format must survive");
    }

    #[test]
    fn only_wikimedia_hosts_get_the_named_user_agent() {
        assert!(is_wikimedia("https://upload.wikimedia.org/wikipedia/commons/a/ab/X.jpg"));
        assert!(is_wikimedia("https://en.wikipedia.org/x.png"));
        assert!(!is_wikimedia("https://notwikimedia.org.evil.com/x.jpg"));
        assert!(!is_wikimedia("https://i.pinimg.com/x.jpg"));
    }

    #[test]
    fn parse_verdict_keep_discard_and_malformed() {
        let (k, _) = parse_verdict("{\"keep\": true, \"reason\": \"sharp cat\"}");
        assert!(k);
        let (k, r) = parse_verdict("sure: {\"keep\": false, \"reason\": \"blurry\"} done");
        assert!(!k);
        assert_eq!(r, "blurry");
        // No clear answer (e.g. cut off mid-reasoning) → reject: fail closed.
        let (k, r) = parse_verdict("The user wants me to judge an image based on three");
        assert!(!k);
        assert!(r.contains("rejected"));
        // Reasoning that quotes the format before the real answer: the last verdict wins.
        let (k, _) = parse_verdict(
            "Format is {\"keep\": true or false}. Thinking... ```json {\"keep\": false, \"reason\": \"two people\"} ```");
        assert!(!k);
        // A brace without a keep field is not a verdict.
        let (k, _) = parse_verdict("{\"note\": 1}");
        assert!(!k);
    }

    fn write_test_png(path: &Path) {
        use image::{Rgb, RgbImage};
        RgbImage::from_pixel(8, 8, Rgb([1, 2, 3])).save(path).unwrap();
    }

    fn fresh_base(tag: &str) -> (std::path::PathBuf, String) {
        let base = std::env::temp_dir().join(format!("bow_bin_{}_{}", tag, uuid::Uuid::new_v4().simple()));
        let s = base.to_string_lossy().to_string();
        (base, s)
    }

    #[test]
    fn auto_bin_reuses_existing_empty_bin() {
        let (base, base_s) = fresh_base("reuse");
        // Bin 1 has an image; bin 2 exists but is empty → reuse 2.
        std::fs::create_dir_all(base.join("1")).unwrap();
        write_test_png(&base.join("1").join("a.png"));
        std::fs::create_dir_all(base.join("2")).unwrap();

        let chosen = pick_auto_bin(&base_s).unwrap();
        assert!(chosen.ends_with("\\2"), "should reuse empty bin 2, got {}", chosen);

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn auto_bin_creates_lowest_missing_when_no_empty_bin() {
        let (base, base_s) = fresh_base("missing");
        // Bin 1 has an image; bins 2..=10 don't exist → create 2.
        std::fs::create_dir_all(base.join("1")).unwrap();
        write_test_png(&base.join("1").join("a.png"));

        let chosen = pick_auto_bin(&base_s).unwrap();
        assert!(chosen.ends_with("\\2"), "should create bin 2, got {}", chosen);
        assert!(Path::new(&chosen).is_dir());

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn auto_bin_errors_when_all_ten_contain_images() {
        let (base, base_s) = fresh_base("full");
        for n in 1..=10 {
            let d = base.join(n.to_string());
            std::fs::create_dir_all(&d).unwrap();
            write_test_png(&d.join("a.png"));
        }
        assert!(pick_auto_bin(&base_s).is_err(), "all 10 full → error");

        std::fs::remove_dir_all(&base).ok();
    }

    fn encode_png(img: image::RgbImage) -> Vec<u8> {
        let mut buf = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        buf
    }
    fn gradient_png(w: u32, h: u32) -> Vec<u8> {
        use image::{Rgb, RgbImage};
        let mut img = RgbImage::new(w, h);
        for y in 0..h { for x in 0..w { let v = ((x + y) % 256) as u8; img.put_pixel(x, y, Rgb([v, v, v])); } }
        encode_png(img)
    }
    fn checker_png(w: u32, h: u32) -> Vec<u8> {
        use image::{Rgb, RgbImage};
        let mut img = RgbImage::new(w, h);
        for y in 0..h { for x in 0..w {
            let c = if (x / 64 + y / 64) % 2 == 0 { [0, 0, 0] } else { [255, 255, 255] };
            img.put_pixel(x, y, Rgb(c));
        } }
        encode_png(img)
    }

    #[test]
    fn blocks_private_and_reserved_ips() {
        use std::net::IpAddr;
        for s in ["127.0.0.1", "10.0.0.1", "192.168.1.5", "172.16.0.1",
                  "169.254.169.254", "100.64.0.1", "0.0.0.0",
                  "::1", "fe80::1", "fc00::1", "::ffff:127.0.0.1"] {
            assert!(is_blocked_ip(&s.parse::<IpAddr>().unwrap()), "{} should be blocked", s);
        }
        for s in ["8.8.8.8", "1.1.1.1", "93.184.216.34",
                  "2606:2800:220:1:248:1893:25c8:1946"] {
            assert!(!is_blocked_ip(&s.parse::<IpAddr>().unwrap()), "{} should be allowed", s);
        }
    }

    #[tokio::test]
    async fn ensure_public_url_blocks_local_and_metadata_targets() {
        assert!(ensure_public_url("http://127.0.0.1/x").await.is_err());
        assert!(ensure_public_url("http://169.254.169.254/latest/meta-data").await.is_err());
        assert!(ensure_public_url("http://[::1]:8080/").await.is_err());
        assert!(ensure_public_url("http://10.1.2.3/img.jpg").await.is_err());
        assert!(ensure_public_url("http://localhost/").await.is_err()); // resolves to loopback
        assert!(ensure_public_url("not a url").await.is_err());
        // Public IP literal: allowed without any DNS lookup.
        assert!(ensure_public_url("https://8.8.8.8/img.jpg").await.is_ok());
    }

    #[tokio::test]
    async fn dedupe_skip_detects_duplicate_and_keeps_distinct() {
        let big = gradient_png(256, 256);
        // A true downscale of the gradient — perceptually identical → duplicate.
        let small = {
            let img = image::load_from_memory(&big).unwrap()
                .resize(128, 128, image::imageops::FilterType::Lanczos3)
                .to_rgb8();
            encode_png(img)
        };
        let distinct = checker_png(256, 256);

        let mut hashes: Vec<Phash> = Vec::new();
        // First image is novel → kept and remembered.
        assert!(dedupe_skip(true, &big, &mut hashes).await.is_none());
        assert_eq!(hashes.len(), 1);
        // Its downscale is a near-duplicate → skipped, not remembered.
        assert!(dedupe_skip(true, &small, &mut hashes).await.is_some());
        assert_eq!(hashes.len(), 1);
        // A structurally different image → kept.
        assert!(dedupe_skip(true, &distinct, &mut hashes).await.is_none());
        assert_eq!(hashes.len(), 2);
        // dedupe disabled → never skips, never records.
        assert!(dedupe_skip(false, &big, &mut hashes).await.is_none());
        assert_eq!(hashes.len(), 2);
    }

    #[test]
    fn highest_existing_index_finds_max_for_prefix() {
        let (base, base_s) = fresh_base("seq");
        std::fs::create_dir_all(&base).unwrap();
        write_test_png(&base.join("query_001.png"));
        write_test_png(&base.join("query_004.png"));
        write_test_png(&base.join("dog_009.png")); // different prefix — ignored
        std::fs::write(base.join("query_007.txt"), b"x").unwrap(); // non-image — ignored
        assert_eq!(highest_existing_index(&base_s, "query"), 4);
        assert_eq!(highest_existing_index(&base_s, "cat"), 0); // none → 0
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn next_free_path_skips_existing_files() {
        let (base, base_s) = fresh_base("free");
        std::fs::create_dir_all(&base).unwrap();
        write_test_png(&base.join("query_001.png"));
        let mut seq = 0usize;
        let p = next_free_path(&base_s, "query", "png", &mut seq);
        assert!(p.ends_with("query_002.png"), "got {}", p);
        assert_eq!(seq, 2);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn manual_bin_rejects_out_of_range() {
        let (base, base_s) = fresh_base("range");
        std::fs::create_dir_all(&base).unwrap();
        assert!(resolve_manual_bin(&base_s, 0).is_err());
        assert!(resolve_manual_bin(&base_s, 11).is_err());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn manual_bin_creates_and_returns_requested() {
        let (base, base_s) = fresh_base("manual");
        let p = resolve_manual_bin(&base_s, 5).unwrap();
        assert!(p.ends_with("\\5"), "got {}", p);
        assert!(Path::new(&p).is_dir());
        // Returns the same bin even when it already has images.
        write_test_png(&Path::new(&p).join("a.png"));
        let p2 = resolve_manual_bin(&base_s, 5).unwrap();
        assert_eq!(p, p2);
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn captcha_page_detected() {
        assert!(is_captcha_page("<html>... SmartCaptcha ...</html>"));
        assert!(is_captcha_page("redirect to /checkcaptcha?key=1"));
        assert!(is_captcha_page("<div class=\"g-recaptcha\"></div>"));
        assert!(is_captcha_page("challenges.cloudflare.com/turnstile"));
        assert!(!is_captcha_page("<html><div class=\"serp-item\">img</div></html>"));
    }

    #[test]
    fn page_urls_advance_per_engine_offsets() {
        // Yandex: 0-indexed page param.
        assert!(yandex_page_url("cats", 0, false).contains("&p=0"));
        assert!(yandex_page_url("cats", 3, false).contains("&p=3"));
        // Bing: 1-indexed result offset, 50 per page.
        assert!(bing_page_url("cats", 0, false).contains("first=1"));
        assert!(bing_page_url("cats", 1, false).contains("first=51"));
        assert!(bing_page_url("cats", 2, false).contains("first=101"));
        // Brave: offset param echoes the page index.
        assert!(brave_page_url("cats", 0, false).contains("offset=0"));
        assert!(brave_page_url("cats", 4, false).contains("offset=4"));
    }

    #[test]
    fn large_only_adds_each_engines_size_filter() {
        assert!(yandex_page_url("cats", 0, true).contains("&isize=large"));
        assert!(!yandex_page_url("cats", 0, false).contains("isize"));
        // The `+` in `+filterui:...` must reach Bing percent-encoded, not as a space.
        assert!(bing_page_url("cats", 0, true).contains("qft=%2Bfilterui%3Aimagesize-large"));
        assert!(!bing_page_url("cats", 0, false).contains("qft"));
        // Brave's web UI has no size parameter — the URL is unchanged either way.
        assert_eq!(brave_page_url("cats", 0, true), brave_page_url("cats", 0, false));
        // DDG's i.js filter slots are time,size,color,type,layout,license.
        assert_eq!(ddg_filter_string(true), ",size:Large,,,,");
        assert_eq!(ddg_filter_string(false), ",,,,,");
    }

    #[test]
    fn interleave_round_robins_and_keeps_everything() {
        let out = interleave(vec![
            vec!["y1".into(), "y2".into(), "y3".into()],
            vec!["b1".into()],
            vec!["r1".into(), "r2".into()],
        ]);
        assert_eq!(out, vec!["y1", "b1", "r1", "y2", "r2", "y3"]);
        assert!(interleave(vec![]).is_empty());
        assert!(interleave(vec![vec![], vec![]]).is_empty());
    }

    #[test]
    fn parse_bing_extracts_murl() {
        let html = "x &quot;murl&quot;:&quot;https://a.com/1.jpg&quot; y \
                    &quot;murl&quot;:&quot;https://b.com/2.png&quot; z";
        let urls = parse_bing(html, 10);
        assert_eq!(urls, vec!["https://a.com/1.jpg", "https://b.com/2.png"]);
    }

    /// A layout where the tile JSON yields one stray hit and the real originals live
    /// only in `mediaurl=` links — the case the old fallback chain returned 1 URL for.
    #[test]
    fn parse_bing_unions_murl_and_mediaurl() {
        let html = "&quot;murl&quot;:&quot;https://a.com/1.jpg&quot;                     <a href=\"/images/search?view=detailV2&amp;mediaurl=https%3a%2f%2fb.com%2f2.png%3fv%3d9&amp;exph=800\">x</a>                    <a href=\"/images/search?mediaurl=https%3a%2f%2fc.com%2f3.jpg&amp;w=1\">y</a>";
        let urls = parse_bing(html, 10);
        assert_eq!(urls, vec![
            "https://a.com/1.jpg",
            "https://b.com/2.png?v=9",
            "https://c.com/3.jpg",
        ]);
    }

    /// The same original appears in several links per tile; the union must dedup.
    #[test]
    fn parse_bing_dedups_repeated_mediaurls() {
        let link = "mediaurl=https%3a%2f%2fa.com%2f1.jpg&amp;";
        let html = format!("{}{}{}", link, link, link);
        assert_eq!(parse_bing(&html, 10), vec!["https://a.com/1.jpg"]);
    }

    #[test]
    fn small_image_skip_gates_on_shorter_side() {
        let png = |w, h| {
            let mut buf = Vec::new();
            image::RgbImage::new(w, h)
                .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
                .unwrap();
            buf
        };
        // Wide but short: the 200px side decides.
        assert!(small_image_skip(512, &png(1200, 200)).is_some());
        assert!(small_image_skip(512, &png(400, 400)).is_some());
        assert!(small_image_skip(512, &png(1024, 768)).is_none());
        assert!(small_image_skip(512, &png(512, 512)).is_none(), "the floor itself passes");
        // 0 disables, and unreadable bytes are kept rather than silently dropped.
        assert!(small_image_skip(0, &png(8, 8)).is_none());
        assert!(small_image_skip(512, b"not an image").is_none());
    }

    #[test]
    fn parse_brave_keeps_only_proxy_urls() {
        let html = "<a href=\"https://imgs.search.brave.com/abc\">x</a>\
                    <img src=\"https://other.com/skip.jpg\">\
                    <img src=\"https://imgs.search.brave.com/def\">";
        let urls = parse_brave(html, 10);
        assert_eq!(urls, vec![
            "https://imgs.search.brave.com/abc",
            "https://imgs.search.brave.com/def",
        ]);
    }

    /// Build a Brave proxy URL the way imgs.search.brave.com does: URL-safe base64 of
    /// the source URL, split into 16-char chunks separated by `/`.
    fn brave_proxy(source: &str, opts: &str, suffix: &str) -> String {
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(source.as_bytes());
        let chunks: Vec<String> = b64.as_bytes().chunks(16)
            .map(|c| std::str::from_utf8(c).unwrap().to_string()).collect();
        format!("https://imgs.search.brave.com/SIGNATURE/{}/{}{}", opts, chunks.join("/"), suffix)
    }

    #[test]
    fn brave_original_url_decodes_chunked_payload() {
        let src = "https://example.com/pics/cat.jpg?x=1&y=2";
        assert_eq!(brave_original_url(&brave_proxy(src, "rs:fit:500:0:1:0/g:ce", "")).as_deref(), Some(src));
        // Brave sometimes appends an extension to the last chunk.
        assert_eq!(brave_original_url(&brave_proxy(src, "rs:fit:0:180:1:0/g:ce", ".jpeg")).as_deref(), Some(src));
        // Not a proxy URL, or a payload that isn't a URL → nothing.
        assert_eq!(brave_original_url("https://example.com/cat.jpg"), None);
        assert_eq!(brave_original_url("https://imgs.search.brave.com/abc"), None);
        assert_eq!(brave_original_url("https://imgs.search.brave.com/SIG/rs:fit:500:0:1:0/g:ce/bm90IGEgdXJs"), None);
    }

    #[test]
    fn parse_brave_hands_out_source_urls_and_skips_favicons() {
        let src = "https://cdn.example.org/full/francine.png";
        let thumb = brave_proxy(src, "rs:fit:500:0:1:0/g:ce", "");
        let tall = brave_proxy(src, "rs:fit:0:180:1:0/g:ce", "");
        let favicon = brave_proxy("https://example.org/favicon.ico", "rs:fit:32:32:1:0/g:ce", "");
        let html = format!(
            "<a href=\"{thumb}\">x</a><img src=\"{tall}\"><img src=\"{favicon}\"><img src=\"https://other.com/skip.jpg\">"
        );
        // Both proxy copies decode to the same source, so it comes out once; the
        // favicon copy is dropped; non-Brave URLs never come from this parser.
        assert_eq!(parse_brave(&html, 10), vec![src]);
    }

    /// Live repro for engine tabs that stop answering after a pass (the
    /// "Yandex results page timed out after 90s" / "goto: Request timed out"
    /// failures). Scrapes page 0 in parallel tabs exactly like a run, idles for
    /// `BOW_IDLE_SECS` (default 60) the way a download batch would, then scrapes
    /// page 1 and prints per-engine outcomes with the per-step timings from
    /// `scrape_search_page_in`:
    /// `BOW_IDLE_SECS=600 cargo test --lib idle_tabs_repro_live -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires a real Chrome/Edge install and network; run manually with --ignored --nocapture"]
    async fn idle_tabs_repro_live() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("bow_desktop_lib=debug")
            .with_test_writer()
            .try_init();
        let idle: u64 = std::env::var("BOW_IDLE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
        let profile = std::env::temp_dir().join("bow_idle_tabs_repro");
        let browser = crate::tools::controlled_browser::ControlledBrowser::new(profile);
        let log_dir = std::env::temp_dir().join("bow_idle_tabs_repro_logs").to_string_lossy().to_string();
        let fetch = BrowserFetch { browser: &browser, log_dir: &log_dir, progress: &None };
        let encoded = urlencoding::encode("Francine Smith American dad").to_string();
        type Row = (
            &'static str,
            &'static str,
            fn(&str, usize, bool) -> String,
            fn(&str, usize) -> Vec<String>,
            &'static [(&'static str, &'static str, &'static str)],
        );
        let engines: [Row; 3] = [
            ("yandex", "Yandex", yandex_page_url, parse_yandex,
             &[("safesearch", "0", ".yandex.com"), ("yp", "1999999999.sp.ssp%3D0", ".yandex.com")]),
            ("bing", "Bing", bing_page_url, parse_bing,
             &[("SRCHHPGUSR", "SRCHLANG=en&ADLT=OFF&NNT=10&NRSLT=50", ".bing.com"),
               ("BCP", "AD=0&AL=0&SM=0", ".bing.com"),
               ("adlt", "off", ".bing.com")]),
            ("brave", "Brave", brave_page_url, parse_brave,
             &[("safesearch", "off", ".search.brave.com")]),
        ];
        for page in 0..2 {
            let t0 = std::time::Instant::now();
            let jobs = engines.iter().map(|(key, name, page_url, parse, cookies)| {
                scrape_via_browser(&fetch, key, name, page_url(&encoded, page, true), 200, *parse, cookies)
            });
            let results = futures_util::future::join_all(jobs).await;
            for r in &results {
                eprintln!("p{} {}   [{:.1?}]", page, r.log_line(), t0.elapsed());
            }
            if page == 0 {
                eprintln!("-- idling {}s --", idle);
                tokio::time::sleep(std::time::Duration::from_secs(idle)).await;
            }
        }
    }

    #[test]
    fn parse_yandex_unescapes_img_href() {
        let html = r#"...{"img_href":"https:\/\/ex.com\/cat.jpg"}...{"img_href":"https:\/\/ex.com\/dog.png"}..."#;
        let urls = parse_yandex(html, 10);
        assert_eq!(urls, vec!["https://ex.com/cat.jpg", "https://ex.com/dog.png"]);
    }

    #[test]
    fn parse_yandex_handles_browser_entity_encoded() {
        // page.content() serializes data-bem quotes as &quot; — the real-browser case.
        let html = "data-bem=\"{&quot;serp-item&quot;:{&quot;img_href&quot;:&quot;https:\\/\\/ex.com\\/a.jpg&quot;}}\"";
        let urls = parse_yandex(html, 10);
        assert_eq!(urls, vec!["https://ex.com/a.jpg"]);
    }

    #[test]
    fn scrape_event_to_json_shapes() {
        let e = ScrapeEvent::Source { source: "Bing".into(), count: 35, error: None };
        let v = e.to_json();
        assert_eq!(v["kind"], "source");
        assert_eq!(v["source"], "Bing");
        assert_eq!(v["count"], 35);

        let d = ScrapeEvent::Downloaded { done: 3, target: 15, path: "C:\\x\\a.jpg".into(), source: "Yandex".into() };
        let dv = d.to_json();
        assert_eq!(dv["kind"], "downloaded");
        assert_eq!(dv["done"], 3);
        assert_eq!(dv["target"], 15);
        assert_eq!(dv["path"], "C:\\x\\a.jpg");
        assert_eq!(dv["source"], "Yandex");
    }

    #[test]
    fn naming_scheme_legacy_and_animus() {
        let legacy = NamingScheme::new("Woman holding a rose", None);
        assert_eq!(legacy.file_name(1, "jpg"), "Woman_holding_a_rose_001.jpg");

        let animus = NamingScheme::new("Woman holding a rose", Some("character".into()));
        assert_eq!(animus.file_name(7, "png"), "Woman holding a rose_007_Character.png");

        // Underscore (structural) becomes a space in the Animus NAME field.
        let underscored = NamingScheme::new("mountain_lake", Some("Object".into()));
        assert_eq!(underscored.file_name(2, "webp"), "mountain lake_002_Object.webp");

        // Unknown category → legacy naming.
        let bad = NamingScheme::new("cat", Some("Nonsense".into()));
        assert_eq!(bad.file_name(1, "jpg"), "cat_001.jpg");
    }

    #[test]
    fn clean_tags_flattens_and_prepends_trigger() {
        let raw = "Tags: red hair, blue eyes\n- smiling\n- school uniform";
        let out = clean_caption(raw, "alice", true);
        assert_eq!(out, "alice, red hair, blue eyes, smiling, school uniform");
    }

    #[test]
    fn clean_tags_dedupes_whitespace_and_commas() {
        let out = clean_caption("a,,  b , ,c", "", true);
        assert_eq!(out, "a, b, c");
    }

    #[test]
    fn clean_caption_collapses_to_one_line() {
        let raw = "\"A woman with\n   red hair.\"";
        let out = clean_caption(raw, "", false);
        assert_eq!(out, "A woman with red hair.");
    }

    #[test]
    fn clean_caption_prepends_trigger_for_caption() {
        let out = clean_caption("standing in a field", "bob", false);
        assert_eq!(out, "bob, standing in a field");
    }

    #[test]
    fn filter_candidates_drops_paywalled_and_dedupes() {
        let out = filter_candidates(vec![
            "https://e.com/a.jpg".into(),
            "https://e.com/a.jpg".into(),
            "https://media.gettyimages.com/x.jpg".into(),
        ]);
        assert_eq!(out, vec!["https://e.com/a.jpg".to_string()]);
    }

    #[test]
    fn filter_candidates_decodes_html_entities() {
        let out = filter_candidates(vec![
            "https://e.com/a?foo=1&amp;bar=2".into(),
        ]);
        assert_eq!(out, vec!["https://e.com/a?foo=1&bar=2".to_string()]);
    }

    #[test]
    fn load_resize_produces_png_data_uri_and_downscales() {
        use image::{Rgb, RgbImage};
        let dir = std::env::temp_dir().join(format!("bow_autotag_{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("big.png");
        RgbImage::from_pixel(2000, 1000, Rgb([10, 20, 30])).save(&p).unwrap();

        let uri = load_resize_data_uri(Path::new(&p), 1024).unwrap();
        assert!(uri.starts_with("data:image/png;base64,"), "uri: {}", &uri[..40.min(uri.len())]);

        // Decode the embedded PNG and confirm the longest side was capped.
        let b64 = uri.strip_prefix("data:image/png;base64,").unwrap();
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        use image::GenericImageView;
        assert_eq!(decoded.dimensions(), (1024, 512));

        std::fs::remove_dir_all(&dir).ok();
    }
}

