use std::path::{Path, PathBuf};

/// Chromium-based executables that chromiumoxide can drive over CDP.
fn is_chromium_based(path: &Path) -> bool {
    matches!(
        path.file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_ascii_lowercase())
            .as_deref(),
        Some("chrome.exe" | "msedge.exe" | "brave.exe" | "vivaldi.exe" | "chromium.exe" | "opera.exe")
    )
}

/// Extract the executable path from a registry `shell\open\command` value,
/// e.g. `"C:\...\msedge.exe" --single-argument %1`.
fn exe_from_command(command: &str) -> Option<String> {
    if let Some(rest) = command.strip_prefix('"') {
        rest.split('"').next().map(str::to_string)
    } else {
        command.split_whitespace().next().map(str::to_string)
    }
}

/// The user's default browser per the Windows registry, if it is Chromium-based
/// (CDP automation can't drive Firefox and friends).
fn default_browser_executable() -> Option<PathBuf> {
    use winreg::enums::{HKEY_CLASSES_ROOT, HKEY_CURRENT_USER};
    use winreg::RegKey;
    let prog_id: String = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\http\UserChoice")
        .ok()?
        .get_value("ProgId")
        .ok()?;
    let command: String = RegKey::predef(HKEY_CLASSES_ROOT)
        .open_subkey(format!(r"{}\shell\open\command", prog_id))
        .ok()?
        .get_value("")
        .ok()?;
    let pb = PathBuf::from(exe_from_command(&command)?);
    (pb.exists() && is_chromium_based(&pb)).then_some(pb)
}

/// Pick the browser for CDP automation: explicit `CHROME_PATH` override, then the
/// user's default browser (when Chromium-based), then known install locations —
/// Edge first, since it ships with Windows.
pub fn chrome_executable() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CHROME_PATH") {
        let pb = PathBuf::from(&p);
        if pb.exists() {
            return Some(pb);
        }
    }
    if let Some(pb) = default_browser_executable() {
        return Some(pb);
    }
    const CANDIDATES: &[&str] = &[
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    ];
    CANDIDATES.iter().map(PathBuf::from).find(|p| p.exists())
}

use anyhow::{anyhow, Result};
use base64::Engine as _;
use chromiumoxide::cdp::browser_protocol::network::{
    CookieParam, DeleteCookiesParams, GetCookiesParams,
};
use chromiumoxide::{Browser, BrowserConfig, Page};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Mutex;
use url::Url;

use crate::tools::recipe::Candidate;

/// Run one browser step with a hard deadline, naming the step in the error.
///
/// chromiumoxide's `wait_for_navigation` has no timeout of its own: it resolves only
/// when the main frame reports a `load` lifecycle event, and when that event is missed
/// (upstream issue #52) it never resolves. Three scrapes in a row froze this way with
/// the pages fully loaded in Edge. Every wait the scraper depends on goes through here
/// so a silent hang becomes an error the caller can log and move past.
/// Longest we wait for a navigated page to report `load`. Real pages finish in
/// 1-2 s; the hung scrapes all had `document.readyState == "complete"` while the
/// library still waited, so past this point the page is read as-is.
const NAV_LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// Ceiling for any single CDP step the scraper takes (a cookie read, a script
/// evaluation, an HTML read). chromiumoxide's own per-command timeout is 30 s;
/// healthy tabs answer these in milliseconds, so a step that runs past this is a
/// tab that has stopped answering, and the scraper should give up on the tab
/// rather than pay 30 s for every step that follows.
const STEP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Wait for `page` to finish loading, never longer than `NAV_LOAD_TIMEOUT`. A missed
/// load event is not fatal: the caller reads whatever the page holds, exactly as it
/// did before, minus the possibility of waiting forever.
async fn await_load(page: &Page) {
    let waited = with_deadline("page load", NAV_LOAD_TIMEOUT, async {
        page.wait_for_navigation()
            .await
            .map(|_| ())
            .map_err(|e| anyhow!("wait_for_navigation: {}", e))
    })
    .await;
    if let Err(e) = waited {
        tracing::warn!("{} — reading the page as-is", e);
    }
}

/// Wait for the navigation `scrape_search_page_in` issued to produce a fully
/// loaded document, never longer than `limit` (then the page is read as-is, exactly
/// as `await_load` does). The `__bow_nav` marker set on the old document just
/// before `location.assign` dies with that document, so its absence together with
/// `readyState === "complete"` means the new one is in place.
async fn wait_for_document(page: &Page, limit: std::time::Duration) {
    const READY: &str =
        "typeof window.__bow_nav === 'undefined' && document.readyState === 'complete'";
    let start = std::time::Instant::now();
    while start.elapsed() < limit {
        // An evaluation can fail mid-transition (the execution context is torn down
        // while the new document commits); that just means "not yet".
        let ready = with_deadline("readiness poll", STEP_TIMEOUT, async {
            page.evaluate(READY).await.map_err(|e| anyhow!("{}", e))
        })
        .await
        .ok()
        .and_then(|r| r.value().and_then(|v| v.as_bool()))
        .unwrap_or(false);
        if ready {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    tracing::warn!("page load timed out after {:.0?} — reading the page as-is", limit);
}

pub(crate) async fn with_deadline<T>(
    step: &str,
    limit: std::time::Duration,
    fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(limit, fut).await {
        Ok(r) => r,
        Err(_) => Err(anyhow!("{} timed out after {:.0?}", step, limit)),
    }
}

/// Raw shape the page-extraction JS returns (URLs not yet absolutized).
#[derive(serde::Deserialize)]
pub struct RawCandidate {
    pub preview_url: String,
    pub href: Option<String>,
    pub selector: String,
    #[serde(default)]
    pub w: u32,
    #[serde(default)]
    pub h: u32,
}

/// Absolutize preview_url/href against `base`, drop `data:`/non-http previews,
/// and assign stable ids. Pure & unit-tested.
pub fn resolve_candidate_urls(raw: Vec<RawCandidate>, base: &str) -> Vec<Candidate> {
    let base_url = Url::parse(base).ok();
    let abs = |s: &str| -> Option<String> {
        let s = s.trim();
        if s.is_empty() || s.starts_with("data:") {
            return None;
        }
        if s.starts_with("http") {
            return Some(s.to_string());
        }
        base_url.as_ref().and_then(|b| b.join(s).ok()).map(|u| u.to_string())
    };
    let mut out = Vec::new();
    for r in raw {
        let Some(preview_url) = abs(&r.preview_url) else { continue };
        let href = r.href.as_deref().and_then(abs);
        out.push(Candidate {
            id: out.len(),
            preview_url,
            href,
            selector: r.selector,
            w: r.w,
            h: r.h,
        });
    }
    out
}

struct BrowserState {
    // Held alive to keep the browser process running, and used by `named_page` to
    // open additional tabs after launch.
    browser: Browser,
    page: Page,
    /// Extra tabs keyed by caller-chosen name (one per scraper engine), so several
    /// scrapers can drive their own page at the same time instead of queueing on
    /// the single primary tab.
    tabs: std::collections::HashMap<String, Page>,
    _handler: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
pub struct ControlledBrowser {
    inner: Arc<Mutex<Option<BrowserState>>>,
    profile_dir: PathBuf,
    /// One user at a time per named tab (see `lock_tab`).
    tab_locks: Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl ControlledBrowser {
    pub fn new(profile_dir: PathBuf) -> Self {
        ControlledBrowser {
            inner: Arc::new(Mutex::new(None)),
            profile_dir,
            tab_locks: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Bring the named tab to the front so the user can act in it (a captcha).
    pub async fn show_tab(&self, key: &str) {
        let page = {
            let guard = self.inner.lock().await;
            guard.as_ref().and_then(|st| st.tabs.get(key).cloned())
        };
        if let Some(page) = page {
            if let Err(e) = page.bring_to_front().await {
                tracing::warn!(tab = key, "could not bring tab to front: {}", e);
            }
        }
    }

    /// Exclusive use of the named tab until the guard is dropped. Two scrapes run at
    /// once share the per-engine tabs: without this, the second navigation replaced
    /// the first's results page and both runs read the same page — one query got the
    /// other's images (Carol and Mike Brady runs: 8 of 8 identical files).
    pub async fn lock_tab(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut map = self.tab_locks.lock().unwrap_or_else(|p| p.into_inner());
            map.entry(key.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }

    /// Close the browser and its processes (used before Bow exits).
    pub async fn close(&self) {
        if let Some(mut st) = self.inner.lock().await.take() {
            let _ = st.browser.close().await;
            let _ = st.browser.wait().await;
        }
    }

    #[cfg(test)]
    pub async fn is_running(&self) -> bool {
        self.inner.lock().await.is_some()
    }

    /// Launch Chrome with the persistent profile if not already running.
    pub async fn ensure_launched(&self, headless: bool) -> Result<()> {
        let mut guard = self.inner.lock().await;
        if guard.is_some() {
            return Ok(());
        }

        // A previous Bow may have left its browser running: `taskkill` on Bow does
        // not reach the Edge child, which then holds the profile lock, and a fresh
        // launch dies with "Input/Output error while resolving websocket URL" — every
        // engine dead for the whole run (the 2026-09-04 "Krusty" run). That instance
        // advertises its DevTools endpoint in the profile, so attach to it instead.
        let (browser, mut handler) = match self.connect_existing().await {
            Some(pair) => pair,
            None => {
                let exe = chrome_executable().ok_or_else(|| {
                    anyhow!("No Chrome/Edge found. Set CHROME_PATH in .env to the chrome.exe path.")
                })?;
                std::fs::create_dir_all(&self.profile_dir).ok();

                let mut builder = BrowserConfig::builder()
                    .chrome_executable(exe)
                    .user_data_dir(self.profile_dir.clone())
                    // Scraper tabs run in the background while only one is foregrounded.
                    // Without these, Chrome throttles background renderers and timers, so
                    // lazy-loaded result tiles never render and a parallel scrape returns
                    // far fewer URLs from every tab but the visible one.
                    .arg("--disable-background-timer-throttling")
                    .arg("--disable-backgrounding-occluded-windows")
                    .arg("--disable-renderer-backgrounding");
                if !headless {
                    builder = builder.with_head();
                }
                let cfg = builder.build().map_err(|e| anyhow!("BrowserConfig: {}", e))?;

                Browser::launch(cfg)
                    .await
                    .map_err(|e| anyhow!("Chrome launch failed: {}", e))?
            }
        };
        // The handler stream MUST be polled for the browser to function.
        let handler_task = tokio::spawn(async move { while (handler.next().await).is_some() {} });
        let page = browser
            .new_page("about:blank")
            .await
            .map_err(|e| anyhow!("new_page: {}", e))?;

        *guard = Some(BrowserState {
            browser,
            page,
            tabs: std::collections::HashMap::new(),
            _handler: handler_task,
        });
        Ok(())
    }

    /// Attach to a browser already running on this profile, if its DevTools endpoint
    /// answers. Chrome writes `DevToolsActivePort` (port, then the ws path) into the
    /// profile at startup and removes it on a clean exit; a stale file just fails the
    /// connect and falls through to a normal launch.
    async fn connect_existing(&self) -> Option<(Browser, chromiumoxide::handler::Handler)> {
        let text = std::fs::read_to_string(self.profile_dir.join("DevToolsActivePort")).ok()?;
        let mut lines = text.lines();
        let port: u16 = lines.next()?.trim().parse().ok()?;
        let path = lines.next()?.trim().to_string();
        let ws = format!("ws://127.0.0.1:{}{}", port, path);
        let attached = with_deadline("attach to running browser", std::time::Duration::from_secs(5), async {
            Browser::connect(ws.clone()).await.map_err(|e| anyhow!("{}", e))
        })
        .await;
        match attached {
            Ok(pair) => {
                tracing::info!("attached to the browser already running on {}", ws);
                Some(pair)
            }
            Err(e) => {
                tracing::debug!("no reusable browser on this profile ({}) — launching one", e);
                None
            }
        }
    }

    /// Get-or-create the tab named `key`. Each name owns its own Chrome tab, so two
    /// callers with different names can navigate and scrape concurrently — the lock
    /// is only held long enough to look the tab up (or open it the first time).
    ///
    /// A tab the user closed manually is detected here and reopened, so a stray
    /// close can't wedge that engine for the rest of the session.
    async fn named_page(&self, key: &str) -> Result<Page> {
        self.ensure_launched(false).await?;
        let existing = {
            let guard = self.inner.lock().await;
            guard.as_ref().and_then(|st| st.tabs.get(key).cloned())
        };
        if let Some(page) = existing {
            // Liveness probe, run outside the lock so one engine's stalled tab can't
            // hold up the other engines' lookups. `url()` is answered by the driver
            // itself: a closed tab (its target gone) errors, anything else answers
            // at once — so the deadline only ever trips on a dead driver.
            let t0 = std::time::Instant::now();
            let probe = with_deadline("tab probe", STEP_TIMEOUT, async {
                page.url().await.map_err(|e| anyhow!("{}", e))
            })
            .await;
            tracing::debug!(tab = key, "named_page: probe {} in {:.1?}",
                if probe.is_ok() { "ok" } else { "failed" }, t0.elapsed());
            if probe.is_ok() {
                return Ok(page);
            }
        }
        let mut guard = self.inner.lock().await;
        let st = guard
            .as_mut()
            .ok_or_else(|| anyhow!("Browser not launched — call browser_open first"))?;
        st.tabs.remove(key);
        let page = st
            .browser
            .new_page("about:blank")
            .await
            .map_err(|e| anyhow!("new_page({}): {}", key, e))?;
        st.tabs.insert(key.to_string(), page.clone());
        Ok(page)
    }

    /// Internal: run a closure with the current page, erroring if not launched.
    async fn with_page<F, Fut, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(Page) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let guard = self.inner.lock().await;
        let st = guard
            .as_ref()
            .ok_or_else(|| anyhow!("Browser not launched — call browser_open first"))?;
        let page = st.page.clone();
        drop(guard);
        f(page).await
    }

    /// Navigate to `url`, waiting for load. Returns `"Navigated to <final url>"`.
    pub async fn navigate(&self, url: &str) -> Result<Value> {
        self.ensure_launched(false).await?;
        let u = url.to_string();
        self.with_page(|page| async move {
            page.goto(&u).await.map_err(|e| anyhow!("goto: {}", e))?;
            await_load(&page).await;
            let final_url = page.url().await.ok().flatten().unwrap_or(u);
            Ok(json!(format!("Navigated to {}", final_url)))
        })
        .await
    }

    /// Navigate to a search-results `url` in the headed window, scroll `scrolls`
    /// times to lazy-load more tiles, and return the **raw** page HTML (not distilled
    /// — the per-engine parsers need the embedded JSON intact). Used by the
    /// browser-primary scraper.
    ///
    /// `cookies` (name, value, domain) are seeded **before** navigation — this is how
    /// we default safe-search OFF, since these engines honour their cookie/account
    /// setting over URL params. Seeding is non-destructive: if the persistent profile
    /// already holds a cookie with that name (e.g. Bing rewrote `SRCHHPGUSR` after the
    /// user signed in and set their own preferences), the existing cookie wins —
    /// clobbering it would silently undo a logged-in account's SafeSearch setting.
    /// `tab` names the tab to drive; each engine passes its own name so the scrapes
    /// run side by side rather than queueing on one page.
    pub async fn scrape_search_page_in(
        &self,
        tab: &str,
        url: &str,
        scrolls: u32,
        cookies: &[(&str, &str, &str)],
    ) -> Result<String> {
        // Every step is timed and bounded by `STEP_TIMEOUT`. A wedged tab and a slow
        // page look identical from the outside, so the log says *which* step stopped
        // answering, and a step that does stop answering fails fast so the caller
        // can recycle the tab instead of paying chromiumoxide's 30 s per command.
        let t0 = std::time::Instant::now();
        let page = self.named_page(tab).await?;
        tracing::debug!(tab, "scrape: tab ready at {:.1?}", t0.elapsed());
        let u = url.to_string();

        // Seed safe-search-off cookies before the page loads, skipping any the
        // profile already has (a logged-in session's own prefs take precedence).
        with_deadline("cookie seeding", STEP_TIMEOUT, async {
            let existing: std::collections::HashSet<String> = page
                .execute(GetCookiesParams { urls: Some(vec![u.clone()]) })
                .await
                .map_err(|e| anyhow!("getCookies: {}", e))?
                .result
                .cookies
                .iter()
                .map(|c| c.name.clone())
                .collect();
            for (n, v, d) in cookies {
                if existing.contains(*n) {
                    continue;
                }
                // `url` is required alongside `domain`: without it chromiumoxide falls
                // back to the tab's current URL, and on a freshly opened tab that is
                // about:blank, which it refuses ("Blank page can not have cookie") —
                // so the very first pass in every fresh tab used to seed nothing.
                let url = format!("https://{}/", d.trim_start_matches('.'));
                if let Ok(cp) = serde_json::from_value::<CookieParam>(
                    json!({ "name": n, "value": v, "domain": d, "path": "/", "url": url }),
                ) {
                    if let Err(e) = page.set_cookie(cp).await {
                        tracing::warn!(tab, "scrape: setCookie {} failed: {}", n, e);
                    }
                }
            }
            Ok(())
        })
        .await?;
        tracing::debug!(tab, "scrape: cookies seeded at {:.1?}", t0.elapsed());

        // Navigate from inside the page rather than with `Page.navigate`.
        // chromiumoxide routes `Page.navigate` through its own navigation watcher,
        // which resolves only when it sees the frame's `load` lifecycle event — and
        // on later navigations of a long-lived tab it misses that event (upstream
        // issue #52), so `goto` sat for 30 s and reported "Request timed out" while
        // Edge had already loaded the page: the tab that survived the 2026-09-05 run
        // had every "timed out" pass in its navigation history. A script-driven
        // navigation never touches the watcher; readiness is polled from the page.
        let nav = format!("window.__bow_nav = 1; location.assign({});", serde_json::to_string(&u)?);
        with_deadline("navigate", STEP_TIMEOUT, async {
            page.evaluate(nav).await.map(|_| ()).map_err(|e| anyhow!("navigate: {}", e))
        })
        .await?;
        tracing::debug!(tab, "scrape: navigation issued at {:.1?}", t0.elapsed());
        wait_for_document(&page, NAV_LOAD_TIMEOUT).await;
        tracing::debug!(tab, "scrape: document ready at {:.1?}", t0.elapsed());

        // Let the initial result tiles render.
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        for _ in 0..scrolls {
            with_deadline("scroll", STEP_TIMEOUT, async {
                page.evaluate("window.scrollTo(0,document.body.scrollHeight)")
                    .await
                    .map(|_| ())
                    .map_err(|e| anyhow!("scroll: {}", e))
            })
            .await?;
            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
        }
        let html = with_deadline("html read", STEP_TIMEOUT, async {
            page.content().await.map_err(|e| anyhow!("content: {}", e))
        })
        .await?;
        tracing::debug!(tab, "scrape: html read at {:.1?} ({} bytes)", t0.elapsed(), html.len());
        Ok(html)
    }

    /// Drop tab `key` so the next `named_page(key)` opens a fresh one. The close is
    /// best-effort and bounded: a tab is discarded precisely because it stopped
    /// answering, so waiting on it would defeat the point.
    pub async fn discard_tab(&self, key: &str) {
        let page = {
            let mut guard = self.inner.lock().await;
            guard.as_mut().and_then(|st| st.tabs.remove(key))
        };
        if let Some(page) = page {
            let closed = with_deadline("close tab", STEP_TIMEOUT, async {
                page.close().await.map_err(|e| anyhow!("{}", e))
            })
            .await;
            match closed {
                Ok(()) => tracing::info!(tab = key, "discarded tab"),
                Err(e) => tracing::warn!(tab = key, "discarded tab (close failed: {})", e),
            }
        }
    }

    /// Return tab `tab`'s raw HTML without navigating (used to poll while the user
    /// solves a captcha in that engine's tab).
    /// Run `js` in the named tab and return its result as a string (awaits a
    /// returned promise). Requests it makes go out as that page's own requests.
    pub async fn eval_in(&self, tab: &str, js: &str) -> Result<String> {
        let page = self.named_page(tab).await?;
        let r = with_deadline("eval", STEP_TIMEOUT, async {
            page.evaluate(js.to_string()).await.map_err(|e| anyhow!("eval: {}", e))
        })
        .await?;
        r.into_value::<String>().map_err(|e| anyhow!("eval result: {}", e))
    }

    pub async fn raw_html_in(&self, tab: &str) -> Result<String> {
        let page = self.named_page(tab).await?;
        page.content().await.map_err(|e| anyhow!("content: {}", e))
    }

    /// Return the current page's `{ url, title }`.
    pub async fn get_url(&self) -> Result<Value> {
        self.with_page(|page| async move {
            let url = page.url().await.ok().flatten().unwrap_or_default();
            let title = page.get_title().await.ok().flatten().unwrap_or_default();
            Ok(json!({ "url": url, "title": title }))
        })
        .await
    }

    /// Read the current page in `mode` ("text" | "html" | "links").
    /// HTML is distilled; text is distilled + truncated; links is a JSON array.
    pub async fn read_page(&self, mode: &str) -> Result<Value> {
        let mode = mode.to_string();
        self.with_page(|page| async move {
            let url = page.url().await.ok().flatten().unwrap_or_default();
            let title = page.get_title().await.ok().flatten().unwrap_or_default();
            let html = page.content().await.map_err(|e| anyhow!("content: {}", e))?;
            let content = match mode.as_str() {
                "html" => crate::util::distill_html(&html),
                "links" => {
                    let expr = "JSON.stringify(Array.from(document.querySelectorAll('a[href]')).map(a=>({text:a.innerText.trim().slice(0,100),href:a.href})).filter(l=>l.text&&l.href))".to_string();
                    let v: Value = page
                        .evaluate(expr)
                        .await
                        .ok()
                        .and_then(|r| r.into_value().ok())
                        .unwrap_or(Value::Null);
                    v.as_str()
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| v.to_string())
                }
                _ => crate::util::truncate_text(&crate::util::distill_html(&html), 8000),
            };
            Ok(json!({ "url": url, "title": title, "content": content }))
        })
        .await
    }

    /// Scroll the page: "top", "bottom", "up", "down", or a CSS selector.
    pub async fn scroll(&self, target: &str, pixels: i64) -> Result<Value> {
        let target_label = target.to_string();
        let js = match target {
            "top" => "window.scrollTo(0,0)".to_string(),
            "bottom" => "window.scrollTo(0,document.body.scrollHeight)".to_string(),
            "up" => format!("window.scrollBy(0,-{})", pixels),
            "down" => format!("window.scrollBy(0,{})", pixels),
            sel => format!(
                "document.querySelector({:?})?.scrollIntoView({{behavior:'smooth',block:'center'}})",
                sel
            ),
        };
        self.with_page(|page| async move {
            page.evaluate(js).await.map_err(|e| anyhow!("scroll: {}", e))?;
            Ok(json!(format!("Scrolled: {}", target_label)))
        })
        .await
    }

    /// Collect absolute, image-looking URLs from the current page
    /// (`img[src]`/`currentSrc`, `img[srcset]`, and `a[href]`).
    pub async fn extract_image_urls(&self) -> Result<Vec<String>> {
        self.ensure_launched(false).await?;
        self.with_page(|page| async move {
            let base = page.url().await.ok().flatten().unwrap_or_default();
            let expr = r#"
                JSON.stringify((() => {
                  const out = [];
                  document.querySelectorAll('img').forEach(im => {
                    const u = im.getAttribute('data-src') || im.getAttribute('data-original') || im.currentSrc || im.src;
                    if (u) out.push(u);
                    if (im.srcset) im.srcset.split(',').forEach(s => out.push(s.trim().split(' ')[0]));
                  });
                  document.querySelectorAll('a[href]').forEach(a => out.push(a.href));
                  return out;
                })())
            "#
            .to_string();
            let raw: Value = page
                .evaluate(expr)
                .await
                .ok()
                .and_then(|r| r.into_value().ok())
                .unwrap_or(Value::Null);
            let list: Vec<String> = raw
                .as_str()
                .and_then(|s| serde_json::from_str(s).ok())
                .or_else(|| serde_json::from_value(raw.clone()).ok())
                .unwrap_or_default();
            Ok(normalize_image_urls(list, &base))
        })
        .await
    }

    /// Extract structured candidates (img + wrapping link) from the live page,
    /// reading lazy attributes and recording each repeating unit's CSS path.
    /// Used by the "Case the gallery" guided-grab flow.
    pub async fn extract_candidates(&self) -> Result<Vec<Candidate>> {
        self.ensure_launched(false).await?;
        self.with_page(|page| async move {
            let base = page.url().await.ok().flatten().unwrap_or_default();
            let expr = r#"
                JSON.stringify((() => {
                  function cssPath(el) {
                    const parts = [];
                    while (el && el.nodeType === 1 && parts.length < 8) {
                      let seg = el.tagName.toLowerCase();
                      if (el.id) { parts.unshift(seg + '#' + el.id); break; }
                      const p = el.parentElement;
                      if (p) {
                        const same = Array.from(p.children).filter(c => c.tagName === el.tagName);
                        if (same.length > 1) seg += ':nth-of-type(' + (same.indexOf(el) + 1) + ')';
                      }
                      parts.unshift(seg);
                      el = el.parentElement;
                    }
                    return parts.join(' > ');
                  }
                  function pick(im) {
                    return im.getAttribute('data-src') || im.getAttribute('data-original')
                      || im.getAttribute('data-lazy') || im.currentSrc || im.src
                      || (im.srcset ? im.srcset.split(',')[0].trim().split(' ')[0] : '');
                  }
                  const out = [];
                  document.querySelectorAll('img').forEach(im => {
                    const preview = pick(im);
                    if (!preview) return;
                    const a = im.closest('a[href]');
                    const unit = a || im;
                    out.push({ preview_url: preview, href: a ? a.href : null,
                      selector: cssPath(unit), w: im.naturalWidth || im.width || 0, h: im.naturalHeight || im.height || 0 });
                  });
                  return out;
                })())
            "#
            .to_string();
            let raw: Value = page
                .evaluate(expr)
                .await
                .ok()
                .and_then(|r| r.into_value().ok())
                .unwrap_or(Value::Null);
            let list: Vec<RawCandidate> = raw
                .as_str()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            Ok(resolve_candidate_urls(list, &base))
        })
        .await
    }

    /// Click the first element matching `selector`.
    pub async fn click(&self, selector: &str) -> Result<Value> {
        let sel = selector.to_string();
        self.with_page(|page| async move {
            let el = page
                .find_element(&sel)
                .await
                .map_err(|_| anyhow!("Element not found: {}", sel))?;
            el.click().await.map_err(|e| anyhow!("click: {}", e))?;
            Ok(json!(format!("Clicked: {}", sel)))
        })
        .await
    }

    /// Focus the first element matching `selector`, type `value`, and optionally
    /// press Enter to submit.
    pub async fn fill(&self, selector: &str, value: &str, submit: bool) -> Result<Value> {
        let (sel, val) = (selector.to_string(), value.to_string());
        self.with_page(|page| async move {
            let el = page
                .find_element(&sel)
                .await
                .map_err(|_| anyhow!("Element not found: {}", sel))?;
            el.click().await.ok();
            el.type_str(&val)
                .await
                .map_err(|e| anyhow!("type: {}", e))?;
            if submit {
                el.press_key("Enter").await.ok();
            }
            Ok(json!(format!("Filled: {}", sel)))
        })
        .await
    }

    /// Evaluate arbitrary JavaScript in the page and return its JSON result.
    pub async fn exec_js(&self, js: &str) -> Result<Value> {
        let js = js.to_string();
        self.with_page(|page| async move {
            let r = page.evaluate(js).await.map_err(|e| anyhow!("eval: {}", e))?;
            Ok(r.into_value::<Value>().unwrap_or(Value::Null))
        })
        .await
    }

    /// Capture a PNG screenshot of the current page. Returns the same
    /// image+text content-array shape the old BrowserBridge produced so it can
    /// be embedded directly into a `tool_result` content field.
    pub async fn screenshot(&self) -> Result<Value> {
        self.with_page(|page| async move {
            let bytes = page
                .screenshot(chromiumoxide::page::ScreenshotParams::builder().build())
                .await
                .map_err(|e| anyhow!("screenshot: {}", e))?;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            Ok(json!([
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": b64
                    }
                },
                {
                    "type": "text",
                    "text": "Screenshot of current browser tab."
                }
            ]))
        })
        .await
    }

    /// Navigate back in history. chromiumoxide 0.9.1 has no native history API,
    /// so this is driven via `history.back()` (see report for the adaptation).
    pub async fn back(&self) -> Result<Value> {
        self.with_page(|page| async move {
            page.evaluate("history.back()")
                .await
                .map_err(|e| anyhow!("back: {}", e))?;
            await_load(&page).await;
            let url = page.url().await.ok().flatten().unwrap_or_default();
            let title = page.get_title().await.ok().flatten().unwrap_or_default();
            Ok(json!({ "url": url, "title": title }))
        })
        .await
    }

    /// Navigate forward in history (driven via `history.forward()`).
    pub async fn forward(&self) -> Result<Value> {
        self.with_page(|page| async move {
            page.evaluate("history.forward()")
                .await
                .map_err(|e| anyhow!("forward: {}", e))?;
            await_load(&page).await;
            let url = page.url().await.ok().flatten().unwrap_or_default();
            let title = page.get_title().await.ok().flatten().unwrap_or_default();
            Ok(json!({ "url": url, "title": title }))
        })
        .await
    }

    /// Reload the current page. chromiumoxide 0.9.1's `reload()` takes no
    /// cache-bypass flag, so `_bypass` is accepted for signature parity only.
    pub async fn reload(&self, _bypass: bool) -> Result<Value> {
        self.with_page(|page| async move {
            page.reload().await.map_err(|e| anyhow!("reload: {}", e))?;
            let url = page.url().await.ok().flatten().unwrap_or_default();
            let title = page.get_title().await.ok().flatten().unwrap_or_default();
            Ok(json!({ "url": url, "title": title }))
        })
        .await
    }

    /// Return cookies for the current page as a JSON array. chromiumoxide's
    /// `get_cookies` is scoped to the tab's current URL, so `_url` is accepted
    /// for signature parity only.
    pub async fn get_cookies(&self, _url: &str) -> Result<Value> {
        self.with_page(|page| async move {
            let cookies = page
                .get_cookies()
                .await
                .map_err(|e| anyhow!("get_cookies: {}", e))?;
            Ok(serde_json::to_value(cookies).unwrap_or(Value::Null))
        })
        .await
    }

    /// Set a single cookie from a JSON object matching CDP's `CookieParam`
    /// (`{ name, value, url?, domain?, path?, ... }`).
    pub async fn set_cookie(&self, params: &Value) -> Result<Value> {
        let cookie: CookieParam = serde_json::from_value(params.clone())
            .map_err(|e| anyhow!("set_cookie: invalid cookie params: {}", e))?;
        self.with_page(|page| async move {
            page.set_cookie(cookie)
                .await
                .map_err(|e| anyhow!("set_cookie: {}", e))?;
            Ok(json!("Cookie set"))
        })
        .await
    }

    /// Delete cookies for `url`. If `name` is given, only that cookie is
    /// removed; otherwise every cookie scoped to the current page is removed.
    pub async fn delete_cookies(&self, url: &str, name: Option<&str>) -> Result<Value> {
        let url = url.to_string();
        let name = name.map(|s| s.to_string());
        self.with_page(|page| async move {
            let targets: Vec<DeleteCookiesParams> = match name {
                Some(n) => vec![DeleteCookiesParams::builder()
                    .name(n)
                    .url(url)
                    .build()
                    .map_err(|e| anyhow!("delete_cookies: {}", e))?],
                None => {
                    let existing = page
                        .get_cookies()
                        .await
                        .map_err(|e| anyhow!("delete_cookies: {}", e))?;
                    existing
                        .into_iter()
                        .map(|c| {
                            DeleteCookiesParams::builder()
                                .name(c.name)
                                .url(url.clone())
                                .build()
                                .map_err(|e| anyhow!("delete_cookies: {}", e))
                        })
                        .collect::<Result<Vec<_>>>()?
                }
            };
            let count = targets.len();
            if !targets.is_empty() {
                page.delete_cookies(targets)
                    .await
                    .map_err(|e| anyhow!("delete_cookies: {}", e))?;
            }
            Ok(json!(format!("Deleted {} cookie(s)", count)))
        })
        .await
    }

    /// Capture a screenshot + distilled page text in one call (same shape the
    /// old BrowserBridge returned).
    pub async fn analyze_page(&self) -> Result<Value> {
        let (shot, page) = tokio::join!(self.screenshot(), self.read_page("text"));
        let b64 = shot.ok().and_then(|v| {
            v.as_array()?
                .first()?
                .get("source")?
                .get("data")?
                .as_str()
                .map(|s| s.to_string())
        });
        let (url, title, text): (String, String, String) = match page {
            Ok(v) => (
                v["url"].as_str().unwrap_or("").to_string(),
                v["title"].as_str().unwrap_or("").to_string(),
                v["content"].as_str().unwrap_or("").to_string(),
            ),
            Err(_) => (String::new(), String::new(), String::new()),
        };
        let mut out = json!({ "url": url, "title": title, "text_content": text });
        if let Some(b) = b64 {
            out["screenshot_base64"] = json!(b);
            out["screenshot_note"] =
                json!("PNG screenshot available if your model supports vision.");
        }
        Ok(out)
    }
}

const IMG_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "tif", "tiff", "avif",
];

/// Resolve relative URLs against `base`, drop `data:`/non-image URLs, and
/// dedupe — keeping only `http(s)` image-looking URLs. Pure & unit-tested.
pub fn normalize_image_urls(raw: Vec<String>, base: &str) -> Vec<String> {
    let base_url = Url::parse(base).ok();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for r in raw {
        let r = r.trim();
        if r.is_empty() || r.starts_with("data:") {
            continue;
        }
        let abs = if r.starts_with("http") {
            r.to_string()
        } else if let Some(b) = &base_url {
            match b.join(r) {
                Ok(u) => u.to_string(),
                Err(_) => continue,
            }
        } else {
            continue;
        };
        let lower = abs.split('?').next().unwrap_or(&abs).to_lowercase();
        let last_seg = lower.rsplit('/').next().unwrap_or("");
        let has_ext = last_seg.contains('.');
        let looks_img = IMG_EXTS.iter().any(|e| lower.ends_with(&format!(".{}", e)));
        // Keep known image extensions, OR extensionless paths (CDN image routes
        // like /image/12345). Reject only URLs whose last path segment carries a
        // *non-image* extension (.html, .js, .css…).
        if has_ext && !looks_img {
            continue;
        }
        if seen.insert(abs.clone()) {
            out.push(abs);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn with_deadline_passes_through_a_result_that_arrives_in_time() {
        let v = with_deadline("quick step", std::time::Duration::from_secs(5), async { Ok(7) })
            .await
            .expect("finished well inside the deadline");
        assert_eq!(v, 7);
    }

    #[tokio::test]
    async fn with_deadline_errors_instead_of_hanging_on_a_stuck_future() {
        // chromiumoxide's wait_for_navigation can never resolve (upstream #52); the
        // scraper must get an error back, not block forever.
        let stuck = std::future::pending::<Result<()>>();
        let err = with_deadline("page load", std::time::Duration::from_millis(30), stuck)
            .await
            .expect_err("a future that never resolves must time out");
        let msg = err.to_string();
        assert!(msg.contains("page load"), "names the step: {msg}");
        assert!(msg.contains("timed out"), "says it timed out: {msg}");
    }
    #[test]
    fn chrome_executable_honors_env_override() {
        // Point CHROME_PATH at a file we know exists (this test binary itself).
        let me = std::env::current_exe().unwrap();
        std::env::set_var("CHROME_PATH", &me);
        assert_eq!(chrome_executable(), Some(me));
        std::env::remove_var("CHROME_PATH");
    }

    #[test]
    fn exe_from_command_handles_quoted_and_bare() {
        assert_eq!(
            exe_from_command(r#""C:\Program Files\Microsoft\Edge\Application\msedge.exe" --single-argument %1"#),
            Some(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe".to_string())
        );
        assert_eq!(
            exe_from_command(r"C:\Tools\chrome.exe %1"),
            Some(r"C:\Tools\chrome.exe".to_string())
        );
        assert_eq!(exe_from_command(""), None);
    }

    #[test]
    fn is_chromium_based_filters_by_exe_name() {
        assert!(is_chromium_based(Path::new(r"C:\x\msedge.exe")));
        assert!(is_chromium_based(Path::new(r"C:\x\CHROME.EXE")));
        assert!(!is_chromium_based(Path::new(r"C:\x\firefox.exe")));
    }

    #[test]
    fn normalize_resolves_dedupes_and_filters() {
        let raw = vec![
            "https://e.com/a.jpg".to_string(),
            "https://e.com/a.jpg".to_string(),        // dup
            "/img/b.png".to_string(),                 // relative
            "data:image/png;base64,xxxx".to_string(), // data URI dropped
            "https://e.com/script.js".to_string(),    // non-image dropped
        ];
        let out = normalize_image_urls(raw, "https://e.com/gallery/");
        assert_eq!(
            out,
            vec![
                "https://e.com/a.jpg".to_string(),
                "https://e.com/img/b.png".to_string(),
            ]
        );
    }

    #[test]
    fn resolve_candidate_urls_absolutizes_and_assigns_ids() {
        let raw = vec![
            RawCandidate { preview_url: "/img/a".into(), href: Some("/p/1".into()), selector: "div > a:nth-of-type(1) > img".into(), w: 100, h: 90 },
            RawCandidate { preview_url: "data:image/png;base64,xx".into(), href: None, selector: "img".into(), w: 1, h: 1 }, // dropped
            RawCandidate { preview_url: "https://cdn.e.com/x".into(), href: None, selector: "img:nth-of-type(2)".into(), w: 50, h: 50 },
        ];
        let out = resolve_candidate_urls(raw, "https://e.com/gallery/");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].id, 0);
        assert_eq!(out[0].preview_url, "https://e.com/img/a");
        assert_eq!(out[0].href.as_deref(), Some("https://e.com/p/1"));
        assert_eq!(out[1].id, 1);
        assert_eq!(out[1].preview_url, "https://cdn.e.com/x");
    }

    #[test]
    fn normalize_keeps_extensionless_image_hosts() {
        let raw = vec![
            "https://cdn.e.com/image/12345".to_string(), // extensionless, kept
            "https://e.com/page.html".to_string(),       // .html dropped
            "https://e.com/a.jpg".to_string(),           // kept
        ];
        let out = normalize_image_urls(raw, "https://e.com/");
        assert!(out.contains(&"https://cdn.e.com/image/12345".to_string()));
        assert!(out.contains(&"https://e.com/a.jpg".to_string()));
        assert!(!out.iter().any(|u| u.ends_with("page.html")));
    }

    /// Plain CDP `Runtime.evaluate`, bypassing chromiumoxide's `evaluate` wrapper — that
    /// wrapper waits on the same navigation bookkeeping this test deliberately wedges.
    async fn raw_eval(page: &Page, js: &str) -> Option<serde_json::Value> {
        let params = chromiumoxide::cdp::js_protocol::runtime::EvaluateParams::builder()
            .expression(js)
            .return_by_value(true)
            .build()
            .ok()?;
        page.execute(params).await.ok()?.result.result.value.clone()
    }

    /// The freeze that ended three scrapes at 37/100, 73/100 and 0/100: Edge showed the
    /// results page fully loaded, yet chromiumoxide's load wait never returned. Recreate
    /// that state: load a page completely, then start a navigation that never commits
    /// (`/slow` is held open by the server and never answered). Chrome reports
    /// `frameStartedLoading`, the library clears its "loaded" flag, and no new document
    /// ever arrives to set it again — while the loaded page stays on screen. Once wedged
    /// the library stalls every CDP command too, so the pending navigation is confirmed
    /// from the server's side. `await_load` must come back anyway.
    #[tokio::test]
    #[ignore = "requires a real Chrome install; run manually with --ignored"]
    async fn await_load_returns_when_chromiumoxide_never_sees_load() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let slow_hits = Arc::new(AtomicUsize::new(0));
        let hits = slow_hits.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                if req.starts_with("GET /page") {
                    let body = "<p>loaded</p>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(), body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                } else if req.starts_with("GET /slow") {
                    hits.fetch_add(1, Ordering::SeqCst);
                    held.push(sock); // hold the request open, never reply
                }
            }
        });
        let dir = std::env::temp_dir().join("bow_cb_stuck_load");
        let cb = ControlledBrowser::new(dir);
        cb.ensure_launched(true).await.expect("launch");
        cb.navigate(&format!("http://127.0.0.1:{port}/page")).await.expect("a page that loads");
        let page = cb.inner.lock().await.as_ref().expect("launched").page.clone();
        assert_eq!(raw_eval(&page, "document.readyState").await, Some("complete".into()));

        raw_eval(&page, "setTimeout(() => location.assign('/slow'), 0); 'started'").await;
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert_eq!(slow_hits.load(Ordering::SeqCst), 1, "Chrome must have started, and be stuck in, the /slow navigation");

        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(60), await_load(&page)).await;
        eprintln!("await_load took {:?}", started.elapsed());
        assert!(outcome.is_ok(), "await_load hung past 60s while the loaded page sat on screen");
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(10),
            "returned in {:?} — the library still saw the page as loaded, so the deadline path was never exercised",
            started.elapsed()
        );
    }

    #[tokio::test]
    #[ignore = "requires a real Chrome install; run manually with --ignored"]
    async fn launches_and_navigates_live() {
        let dir = std::env::temp_dir().join("bow_cb_live");
        let cb = ControlledBrowser::new(dir);
        cb.ensure_launched(true).await.expect("launch");
        assert!(cb.is_running().await);
    }

    /// End-to-end drive of the Case pipeline against real Chrome + real DOM:
    /// build a gallery in the page, extract candidates, generalize one example,
    /// and confirm only the 3 sibling thumbnails (not the header logo) match.
    #[tokio::test]
    #[ignore = "requires a real Chrome install; run manually with --ignored"]
    async fn extract_and_generalize_live() {
        let dir = std::env::temp_dir().join("bow_cb_extract");
        let cb = ControlledBrowser::new(dir);
        cb.ensure_launched(true).await.expect("launch");
        cb.navigate("about:blank").await.expect("navigate");
        let html = "<div id='g'>\
            <div><a href='https://e.com/p/1'><img src='https://e.com/t1.jpg'></a></div>\
            <div><a href='https://e.com/p/2'><img src='https://e.com/t2.jpg'></a></div>\
            <div><a href='https://e.com/p/3'><img src='https://e.com/t3.jpg'></a></div>\
            </div><header><a href='https://e.com/home'><img src='https://e.com/logo.png'></a></header>";
        cb.exec_js(&format!("document.body.innerHTML = {:?}", html)).await.expect("set html");
        let cands = cb.extract_candidates().await.expect("extract");
        assert_eq!(cands.len(), 4, "3 grid thumbs + 1 logo");
        let example = cands.iter().find(|c| c.href.as_deref() == Some("https://e.com/p/1")).expect("grid example");
        let (recipe, sibs) = crate::tools::recipe::generalize(example, &cands, 0, "e.com");
        assert_eq!(sibs.len(), 3, "the 3 gallery items, not the header logo");
        assert!(recipe.link_selector.is_some(), "grid items are links");
    }
}


#[cfg(test)]
mod tab_lock_tests {
    use super::*;

    #[tokio::test]
    async fn a_named_tab_has_one_user_at_a_time() {
        let b = ControlledBrowser::new(std::env::temp_dir().join("bow_tab_lock_test"));
        let first = b.lock_tab("bing").await;
        let b2 = b.clone();
        let waiter = tokio::spawn(async move { let _g = b2.lock_tab("bing").await; });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!waiter.is_finished(), "second user got the tab while the first held it");
        let _other = b.lock_tab("yandex").await; // other engines are not blocked
        drop(first);
        tokio::time::timeout(std::time::Duration::from_secs(2), waiter).await.unwrap().unwrap();
    }
}
