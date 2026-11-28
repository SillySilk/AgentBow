# Bow — Project Instructions

## ⚡ FIRST THING EVERY SESSION: scan for agentic-app advancements

Bow is the image toolbox of an **agentic AI app** (George) in a fast-moving category — the state of the art
shifts almost daily. **Before doing substantive work in this repo, run a web
search for the latest advancements, techniques, and tooling** relevant to Bow,
then briefly summarize anything new and actionable for the user before starting.

Do this at the start of each working session (not on every trivial reply). If
the most recent results were already gathered earlier in the *same* session,
don't repeat the search.

**What to search for** (favor results from the last ~30–60 days; include the
current month/year in queries):
- Agent architecture & loops — planning, ReAct, Reflexion, self-verification,
  multi-agent orchestration, long-horizon / memory strategies
- Tool calling — schemas, parallel dispatch, structured output, reliability
- Local LLM serving — **llama.cpp / `llama-server` above all** (that's what Bow
  embeds: watch for releases, flag changes, GGUF/quant and vision/`--mmproj`
  developments); also LM Studio, vLLM, Ollama for comparison. New local models
  good at tool use / function calling and their quirks
- **MCP (Model Context Protocol)** ecosystem — spec changes, new servers,
  transport/auth updates
- Browser automation & web scraping for agents; image search/scrape + vision
  (captioning, dedupe, tagging) techniques
- Prompting techniques and evals for agentic systems

**How to report:** lead with 2–5 bullets of *new* things that matter for Bow
(what changed, why it's relevant, whether to adopt). Cite sources. Then proceed
with the requested work.

> If WebSearch/WebFetch is unavailable, say so explicitly rather than skipping
> silently, then continue with the task.

---

## What Bow is

**George's image toolbox.** Since 2026-11-28 Bow is not a standalone agent: it
is the image helper for George (C:\AI\George), which calls its tools through
George's `bow-images` add-on (`addons/bow-images.mjs` in the George repo).
George's model does the thinking; Bow does image work:

- **search & download** from four engines (Yandex, Bing, Brave, DuckDuckGo) in a
  real browser, with a size floor, de-duplication and a vision photo check
- **page grab**: every image on one web page
- **tools**: `image_verify`, `image_dedupe`, `image_stats`, `image_resize`,
  `image_autotag` (LoRA captions), `image_face_match`, `image_face_sort`
- **the picking page** (`http://127.0.0.1:9357`): review a downloaded set,
  delete misses, cull duplicates

Bow runs **no model of its own**: vision requests go to the shared engine run
by Engine Manager (`BOW_ENGINE_URL`, normally `http://127.0.0.1:8090`). George
starts Bow headless when a tool is needed (`BOW_NO_BROWSER=1`), and Bow exits
after `BOW_IDLE_EXIT_SECS` with nothing to do. One Rust binary (`bow-desktop`):
axum REST + WebSocket + tray icon.

## Layout

- `desktop/src-tauri/src/` — the Rust backend (Tauri itself is gone; the
  directory name is legacy):
  - `tools/mod.rs` — the tools offered to George (`GET /api/tools`,
    `POST /api/tools/call` with the `x-bow-token` header; `bow-desktop
    --list-tools` prints the list without starting anything)
  - `tools/image_search.rs` — search engines, downloads, photo check
  - `tools/controlled_browser.rs` — the scrape browser (Edge/Chrome, own profile)
  - `tools/image_curate.rs` — dedupe, stats, resize
  - `tools/faces.rs` — face finder/recognizer (buffalo_l, ONNX Runtime, CPU):
    `image_face_match`, `image_face_sort`
  - `server.rs` — WebSocket: `scrape_request`, `page_scrape_request`,
    `stop_scrape`, with progress events
  - `llm_engine.rs` — asks the shared engine which model is loaded
  - `idle.rs` — idle exit; `web_api.rs` — the picking page's endpoints
- `desktop/webapp/` — the picking page (React/TypeScript), built to
  `desktop/webapp/dist` and served by the backend.
- `desktop/.env` — `BOW_SECRET`, `BOW_WS_PORT`, `BOW_WORKSPACE`,
  `BOW_ENGINE_URL` (all required); `BOW_FACE_MODELS` for the face tools.
  Quote Windows paths and double their backslashes.
- `bow.bat` / `kill-bow.bat` — build-and-open the picking page / stop Bow (repo
  root by convention).

## Commands

- `bow.bat` — build web page + backend, open the picking page
- `desktop/webapp`: `npm run build`, `npm test` (vitest), `npm run lint`
- `desktop/src-tauri`: `cargo test`, `cargo build`

## Working agreements

- Local models only — never reintroduce Anthropic/cloud model calls. Bow never
  starts, loads or stops a model; the engine is Engine Manager's.
- Don't add tools George already has (files, shell, web search, browser
  control, planning/memory): Bow keeps only the best tool for each image job.
- Fix compiler/linter warnings even when non-fatal.
- Helper processes must stay silent (no popup window).
- Commit only when explicitly asked — **except**: at the end of any redesign
  task (a visual/UI rebrand or restyling pass), commit the finished work
  locally and push to `origin master` without asking first. This exception is
  scoped to redesign work; all other commit/push activity still requires
  explicit sign-off.
- Keep `.bat`/launcher files in the repo root, never buried in subdirectories.
