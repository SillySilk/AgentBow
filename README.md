# Bow

**George's image toolbox.** Bow finds, downloads, checks and curates images for
George (C:\AI\George), the local coding/agent setup. George's model does the
thinking and calls Bow's tools through George's `bow-images` add-on; Bow runs
no model of its own and sends its vision work (photo check, captions) to the
shared engine run by Engine Manager.

## What it does

| Tool | What it does |
|---|---|
| `image_download` | Search four image engines (Yandex, Bing, Brave, DuckDuckGo) in a real browser; skip small images, error pages and duplicates; keep only pictures the vision model judges to match the search. Optional "only that person" rule. |
| `image_page_grab` | Download the images on one web page (galleries, wiki categories); MediaWiki thumbnails are swapped for their full-size originals. |
| `image_verify` | Ask the vision model about one image. |
| `image_dedupe` | Find near-duplicates in a folder; optionally move them to `_bow_dupes`. |
| `image_stats` | Count, formats, sizes and broken files in a folder. |
| `image_resize` | Resize/convert a folder into a new folder for training. |
| `image_autotag` | Write LoRA caption `.txt` files next to each image, with a trigger word. |
| `image_face_match` | Keep only one person: compare every face with 1-3 reference pictures; move non-matches to `_not_them`, no-clear-face pictures to `_face_unsure`. |
| `image_face_sort` | Split a folder into `person_1`, `person_2`, … by the main face in each picture. |

The first two run over Bow's WebSocket (they stream progress); the rest are
`POST /api/tools/call` (header `x-bow-token: <BOW_SECRET>`). `GET /api/tools`
or `bow-desktop --list-tools` lists them.

## How it runs

- **Started by George, on demand.** The add-on starts `bow-desktop.exe`
  headless (`BOW_NO_BROWSER=1`, `BOW_PORT_FILE`) and Bow exits by itself after
  `BOW_IDLE_EXIT_SECS` unused, closing its scrape browser.
- **By hand:** `bow.bat` builds and opens the **picking page**
  (`http://127.0.0.1:9357`): choose an image set on the left, then delete the
  misses, cull duplicates or open the folder. `kill-bow.bat` stops Bow.
- **Engine:** the shared engine from Engine Manager (`BOW_ENGINE_URL`). Bow
  never starts, loads or stops a model.
- **Faces:** InsightFace buffalo_l (SCRFD-10G finder + ArcFace R50 recognizer)
  run with ONNX Runtime on the CPU, so the graphics card stays free for the
  engine. Same person usually scores 0.4-0.8, different people below 0.3.
  The weights are licensed for non-commercial research: fine for personal use.
- **Captchas:** when a search engine asks "are you a robot?", Bow brings that
  tab to the front and waits two minutes; George's add-on shows a Windows
  pop-up.
- **Downloads** land in `<BOW_WORKSPACE>\bow-images\<set>\<run number>`;
  George copies them to the folder you asked for.

## Setup

Requirements: Windows, Rust, Node.js, Edge or Chrome, Engine Manager.

`desktop/.env` (all required):

```
BOW_SECRET=<any long random string>
BOW_WS_PORT=9357
BOW_WORKSPACE="C:\\AI\\workspace"
BOW_ENGINE_URL=http://127.0.0.1:8090
BOW_FACE_MODELS="C:\\Users\\<you>\\.insightface\\models\\buffalo_l"
```

Windows paths go in double quotes with doubled backslashes; unquoted, the
`.env` reader stops at the first backslash.

Then run `bow.bat` once to build.

## Tests

- `desktop/src-tauri`: `cargo test`
- `desktop/webapp`: `npm test`, `npm run lint`

## Notes

- Searches run with the engines' adult filters off. The photo check is what
  keeps results on topic: it checks that each picture matches the search, not
  what kind of content it is.
- The scrape browser keeps its own profile (`<BOW_WORKSPACE>\.bow_browser_profile`).
