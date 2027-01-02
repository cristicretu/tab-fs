<img src=".github/header.webp" alt="tab-fs. Click, type and screenshot from the shell." width="100%">

# tab-fs

Plan 9 `/proc` for live browsers on macOS over pure-Rust localhost NFSv3. No kernel extensions, no macFUSE, no browser extension, and no root privileges.

Mount your running Chrome, Helium, Firefox, and Safari tabs at `~/tabs` and inspect or drive them with `ls`, `cat`, `grep`, `tail -f`, `echo`, and `cp`.

## Install

**npm (prebuilt macOS arm64 / x64 binary):**

```bash
npm install -g @cristicretu/tab-fs
# or run without installing
npx @cristicretu/tab-fs --version
```

**Shell installer (GitHub Releases with SHA-256 check):**

```bash
curl -fsSL https://raw.githubusercontent.com/cristicretu/tab-fs/main/scripts/install.sh | sh
```

**Agent skill:**

```bash
npx skills add cristicretu/tab-fs
```

**From source (Rust):**

```bash
cargo build --release
```

## Quick start

Launch any debug-enabled browser (or connect to one already running with a debug port or `DevToolsActivePort`):

```bash
tab-fs launch chrome   # port 9222
tab-fs launch helium   # port 9223
tab-fs launch firefox  # port 9224 (native WebDriver BiDi)
tab-fs launch headless-shell --headless --fast --port 9227   # low-memory headless E2E
```

Mount `~/tabs`:

```bash
tab-fs ~/tabs
```

Press `Ctrl+C` (or send `SIGTERM`) to unmount cleanly.

## Shell workflow

```bash
ls ~/tabs/
# active  browsers.json  by-id  chrome  helium  firefox

cat ~/tabs/active/a11y.txt
# # Login — http://localhost:3000/login
# @e1 [link] "Home" href="/"
# @e2 [input:email] "Email" value=""
# @e3 [input:password] "Password" value=""
# @e4 [button] "Sign in"
# @e5 [button] "Shadow Save" (shadow)

echo "fill @e2 alice@example.com" > ~/tabs/active/ctl
echo "click @e4" > ~/tabs/active/ctl
cat ~/tabs/active/last_result.json

tail -f ~/tabs/active/console.log
cat ~/tabs/active/errors.log

grep -r "500" ~/tabs/*/network/
cat ~/tabs/active/network/summary.tsv

cp ~/tabs/active/screenshot.png /tmp/shot.png
cp ~/tabs/active/screenshot-annotated.png /tmp/shot-som.png

echo "document.title" > ~/tabs/active/eval && cat ~/tabs/active/eval
echo "https://example.com" > ~/tabs/chrome/new
rmdir ~/tabs/chrome/2-example-com   # or: echo "close" > .../ctl
```

Use `type Hello!` for keystrokes in the focused editor and `key Enter` or `key Tab` for line breaks or focus changes. On Chromium, `type` and `key` use a US keyboard layout and insert other characters (such as `é` or `🙂`) directly. In shortcuts, spell out Shift for uppercase letters. Both `shortcut Cmd+F` and `shortcut Cmd+f` send Command with lowercase `f`. Use `shortcut Cmd+Shift+F` for uppercase `F`.

## Filesystem layout

```text
~/tabs/
├── active -> chrome/1-localhost-3000
├── browsers.json
├── by-id/<global-tab-id> -> ../chrome/1-localhost-3000
└── <browser>/
    ├── active -> 1-localhost-3000
    ├── capabilities.json
    ├── new                          # write URL to open a tab; read returns created path
    └── <index>-<host-slug>/
        ├── url                      # read URL; write URL to navigate
        ├── title
        ├── state.json
        ├── capabilities.json
        ├── a11y.txt                 # compact @eN interactive tree (light DOM, open Shadow DOM, iframes)
        ├── a11y.json                # structured @eN metadata with viewport rects
        ├── dom.md                   # readable markdown extract of visible page content
        ├── text.txt                 # visible innerText
        ├── html                     # outerHTML snapshot
        ├── cookies.json
        ├── storage.json             # localStorage + sessionStorage
        ├── console.log              # push-streamed in-memory ring buffer (supports tail -f)
        ├── errors.log               # push-streamed uncaught exceptions & console errors
        ├── network/
        │   ├── summary.tsv          # push-streamed seq, status, method, duration_ms, size, mime, url
        │   ├── <seq>-<METHOD>-<slug>.json
        │   └── <seq>-<METHOD>-<slug>.body
        ├── screenshot.png           # Fast 1x viewport lossless PNG (optimizeForSpeed)
        ├── screenshot-2x.png        # Crisp 2x Retina HiDPI lossless PNG (e.g. 2560x1600)
        ├── screenshot-4k.png        # True 4K lossless PNG (3840px wide via Chromium HiDPI rasterization)
        ├── screenshot-full.png      # Full scrollable page lossless PNG (capped at 16,384px)
        ├── screenshot.jpg           # High-quality q92 JPEG
        ├── screenshot-annotated.png # Set-of-Marks @eN boxes + bitmap labels
        ├── screenshot-WxH[@Sx][-mobile][-full].{png,jpg}  # Dynamic on-the-fly custom size (not listed in ls)
        ├── video.mp4                # Latest H.264 MP4 recorded via `record start` / `record stop`
        ├── video.json               # Live recording status (recording, fps, frames_written, unique_frames, skipped_frames, plugin, encoder)
        ├── video-timeline.json      # Video-synced event log (clicks, keys, shortcuts, cues) for post-processing plugins
        ├── video.vtt                # Optional WebVTT captions emitted by a recording plugin
        ├── video-<N>s[-<fps>fps][-WxH[@Sx]].mp4           # Dynamic on-demand MP4 clip (not listed in ls)
        ├── ctl                      # click, dblclick, hover, fill, type, select, upload, viewport, record, shortcut, key, goto, goto-now, clear-origin, gc, scroll, wait, back, forward, reload, focus, close
        ├── last_result.json         # ok/error, duration_ms, url/title/a11y diff
        └── eval                     # write JS expression, read result
```

## Agent system-prompt snippet

Drop this into `CLAUDE.md`, `AGENTS.md`, or a coding agent's system prompt to replace Playwright MCP tool schemas with plain shell commands:

```markdown
Live browsers are mounted at `~/tabs/` via `tab-fs`. Use bash tools instead of browser MCP tools:
- Inspect tabs: `ls ~/tabs/` or `cat ~/tabs/browsers.json`. The active tab is `~/tabs/active/`.
- Read interactive elements (`@eN` refs, Shadow DOM + iframes): `cat ~/tabs/active/a11y.txt`.
- Read page content: `cat ~/tabs/active/dom.md` or `cat ~/tabs/active/text.txt`.
- Drive the page: write commands to `~/tabs/active/ctl` (`click @e1`, `fill @e2 text`, `select @e3 val`, `upload "input[type=file]" /path/file.pdf`, `viewport 1440 900 2`, `viewport reset`, `record start [fps=60] [1440x900@2x] [cursor] [skip-loading] [skip-idle[=450ms]] [plugin=<name> key=val]`, `record pause|resume|ff 8x|normal|cue ...|stop`, `shortcut Cmd+K`, `key Enter`, `goto https://...`, `scroll down 600 [500ms]`, `scroll instant down 600`, `wait text Ready`, `reload`, `close`), then check `cat ~/tabs/active/last_result.json`.
- Debug runtime errors & API calls: `cat ~/tabs/active/errors.log`, `tail -n 50 ~/tabs/active/console.log`, `grep -r "500" ~/tabs/*/network/`.
- Run JS: `echo "expression" > ~/tabs/active/eval && cat ~/tabs/active/eval`.
- Capture visuals & video: `cp ~/tabs/active/screenshot.png /tmp/shot.png`, `screenshot-1920x1080.png`, `screenshot-390x844@3x-mobile.png`, `screenshot-annotated.png`, or `video.mp4` / `video-3s-1280x720-30fps.mp4`.
- Open a tab: `echo "https://..." > ~/tabs/chrome/new`.
```

## Browser support & honest capabilities

Every connected browser exposes exact capability flags in `<browser>/capabilities.json`.

| Browser | Protocol | Auto-discovery | Console & network push | Network bodies | Screenshots | Notes |
| :--- | :--- | :--- | :---: | :---: | :---: | :--- |
| Chrome / Canary / Brave / Edge / Chromium | CDP (multiplexed WS) | Ports `9222, 9225, 9226` + `DevToolsActivePort` | Yes | Yes | Yes (compositor screencast + `optimizeForSpeed`) | Chrome 136+ requires a non-default `--user-data-dir` (handled by `tab-fs launch`). |
| Helium | CDP (multiplexed WS) | Port `9223` + `DevToolsActivePort` + `lsof`/`ps` binary detection | Yes | Yes | Yes | Identified under `~/tabs/helium/` rather than colliding with `chrome/`. |
| Firefox / Developer Edition | Native WebDriver BiDi (`ws://127.0.0.1:<port>/session`) | Port `9224` (`--remote-debugging-port`) | Yes | No | Yes | Direct BiDi without `geckodriver`. Current Firefox BiDi does not expose response body retrieval. |
| Safari | AppleScript/JXA + `screencapture -l <wid>`, or `safaridriver` (`--safari-webdriver-port`) | Running Safari.app | No | No | Yes (requires Screen Recording) | Apple Events JS (`a11y.txt`, `dom.md`, `eval`, clicks) requires **Safari > Develop > Developer Settings > Allow JavaScript from Apple Events**. Safari does not expose network interception without an extension. |

## Caching & freshness

macOS NFS clients cache file attributes and data aggressively by default. `tab-fs` avoids stale reads in three layers:

1. Mounts with `-o noac,dumbtimer,timeo=300,vers=3,tcp,rsize=131072,wsize=131072` (`dumbtimer` prevents macOS's adaptive NFS RTT estimator from collapsing timeouts on sub-millisecond localhost metadata replies).
2. Assigns every mutation, console/network event, and materialized snapshot a strictly monotonic nanosecond `mtime` so the kernel UBC invalidates cached pages even when byte length is unchanged.
3. Materializes dynamic files on `GETATTR` into a short coherent per-file snapshot (80–100 ms) so paired `stat()` + multi-chunk `read()` calls agree byte-for-byte without double-capturing, while any `ctl`, `eval`, navigation, or compositor frame invalidates immediately. For CDP screencast frames, `metadata.timestamp` is verified strictly after the last mutation timestamp so pre-click in-flight frames are never returned after a click.

## Benchmarks (macOS Apple Silicon, Chrome 162, 1280x800)

Measured via `cargo test --release --test bench_compare -- --nocapture` (60-element dashboard, `N = 20`) and `cargo test --release --test perf_profile -- --nocapture` (1,600+ DOM nodes, 400 `@eN` refs, 508 KB console log, 400 network requests, `N = 15`, 5-round interleaved A/B):

### Latency (60-element dashboard, `N = 20`)

| Operation | p50 | p95 | Notes |
| :--- | ---: | ---: | :--- |
| `cat console.log` | 0.115 ms | 0.135 ms | Zero-copy push ring buffer |
| `cat network/summary.tsv` | 0.115 ms | 0.147 ms | O(1) lazy-dirty push table |
| `cat a11y.txt` (warm) | 0.115 ms | 0.129 ms | Coherent snapshot |
| `cat a11y.txt` (cold) | 0.85 ms | 1.32 ms | Resident JIT `window.__tabfs` vs 16.07 ms raw CDP `getFullAXTree` (18.9x faster) |
| `cat dom.md` (cold) | 0.50 ms | 0.93 ms | Resident JIT single-pass DOM/Shadow walk |
| `echo "click @eN" > ctl` | 2.01 ms | 6.90 ms | 1-RTT cached viewport coords + pipelined CDP mouse + lazy `last_result.json` diff |
| `screenshot.png` (warm) | 0.26 ms | 1.14 ms | Coherent snapshot cache |
| `screenshot.png` (cold post-mutation) | 33.66 ms | 51.13 ms | Zero-`Value` binary CDP `Page.captureScreenshot(optimizeForSpeed=true)` |

### Heavy workload (1,600+ DOM nodes, 400 `@eN` refs, 508 KB console, 400 network requests)

Measured across `3cdbf24` baseline → Wave 3 (`N = 15` per run, 15/15 consecutive dark/light pixel-flips verified):

| Operation | Initial (`3cdbf24`) | Optimized | Speedup |
| :--- | ---: | ---: | ---: |
| Network ingest (400 reqs × 2 events) | 46.02 ms | 0.46 ms | **100x** |
| `cat dom.md` (cold, 1,600+ nodes) | 7.94 ms | 3.21 ms | **2.47x** |
| `cat a11y.txt` (cold, 1,600+ nodes) | 10.92 ms | 4.48 ms | **2.44x** |
| `echo "click @eN" > ctl` (full-page theme toggle) | 26.75 ms | 12.61 ms | **2.12x** |
| `cp screenshot-2x.png` (2560x1600 Retina HiDPI PNG) | — | 44.16 ms | Crisp 2x lossless PNG |
| `cp screenshot-4k.png` (3840px true 4K PNG) | — | 73.23 ms | Crisp 4K lossless PNG |
| `cat console.log` (508 KB) | 0.59 ms | 0.50 ms | ~1 GB/s localhost TCP floor |

### Screenshot strategy comparison (`N = 15`, 1280x800)

| Strategy | p50 | p95 |
| :--- | ---: | ---: |
| CDP `Page.captureScreenshot` PNG (default) | 70.73 ms | 75.69 ms |
| CDP `Page.captureScreenshot` PNG (`optimizeForSpeed: true`) | 31.12 ms | 35.93 ms |
| CDP `Page.captureScreenshot` JPEG (q88, `optimizeForSpeed: true`) | 31.30 ms | 44.97 ms |
| CDP `Page.captureScreenshot` WebP (q85) | 50.08 ms | 62.25 ms |
| `tab-fs` `screenshot.png` (warm cache over NFSv3) | 0.29 ms | 0.39 ms |

Note: `--screencast off` is the default because always-on `Page.startScreencast` emits 3–6 redundant PNG frames per click over the single CDP WebSocket, causing head-of-line blocking on `a11y.txt` and `dom.md` p95 latencies. Enable `--screencast png` or `--screencast jpeg` when monitoring autonomously animating pages without `ctl` writes.

### Payload & token size (60-element dashboard)

| Representation | Size | Est. tokens (~4 B/tok) | Ratio vs `a11y.txt` |
| :--- | ---: | ---: | ---: |
| `tab-fs` `a11y.txt` | 1,729 B | ~432 | 1.0x |
| `tab-fs` `dom.md` | 2,187 B | ~546 | 1.3x |
| Raw `outerHTML` | 5,834 B | ~1,458 | 3.4x |
| CDP `Accessibility.getFullAXTree` (compact JSON) | 156,385 B | ~39,096 | 90.4x |
| CDP `Accessibility.getFullAXTree` (pretty JSON) | 288,221 B | ~72,055 | 166.7x |

## Plugins & custom wrappers

Core `tab-fs` handles mounting, driving, screenshots, and raw 60fps Retina capture. Post-processing (framing, captions, zoom, audio, watermarks, branding) is decoupled into an open executable plugin contract so anyone can extend `tab-fs` or build a private CLI wrapper on top of the exact same native binary.

```bash
# Scaffold and link a starter plugin (node | sh | python | rust)
tab-fs plugin init watermark --lang node --link
tab-fs plugin list
tab-fs plugin spec

# Run a recording through any installed plugin
echo "record start 1440x900@2x cursor skip-loading plugin=watermark pad=48" > ~/tabs/active/ctl
# ...drive the page...
echo "record stop" > ~/tabs/active/ctl
cp ~/tabs/active/video.mp4 /tmp/out.mp4
cat ~/tabs/active/video.vtt
```

To build a custom Node/TS wrapper package around `tab-fs` with your own pre-registered plugins (`TAB_FS_PLUGINS_DIR`) or author a plugin using `@cristicretu/tab-fs/plugin`, see [PLUGINS.md](PLUGINS.md).

## CLI options

```text
tab-fs [OPTIONS] [MOUNTPOINT]
tab-fs launch <chrome|helium|firefox|safari|headless-shell> [--port PORT] [--headless] [--fast] [--renderer-limit N] [--url URL]
tab-fs probe [--cdp-port PORT]... [--bidi-port PORT]...
tab-fs plugin list [--json]
tab-fs plugin init <NAME> [--lang node|sh|python|rust] [--dir DIR] [--link]
tab-fs plugin link <NAME> <PATH> [--force]
tab-fs plugin remove <NAME>
tab-fs plugin spec

Options:
      --cdp-port <PORT>               Extra CDP debug ports to attach (repeatable)
      --bidi-port <PORT>              Extra Firefox WebDriver BiDi ports (default checks 9224)
      --safari-webdriver-port <PORT>  Connect to a running safaridriver port
      --no-safari                     Disable automatic Safari AppleScript detection
      --no-network                    Skip CDP Network.enable & response buffering for high-throughput E2E
      --screencast <off|jpeg|png>     CDP compositor frame buffer mode [default: off]
      --port <PORT>                   Localhost NFSv3 TCP port (0 = ephemeral) [default: 0]
      --no-mount                      Run NFSv3 server without calling /sbin/mount_nfs
  -v, --verbose                       Enable debug logging
```

## Platform caveats

- **macOS Network Volumes permission (TCC):** macOS classifies localhost NFSv3 mounts as Network Volumes. The first time an app (Terminal, Ghostty, iTerm2, VS Code, etc.) reads `~/tabs`, macOS prompts to grant **Files & Folders -> Network Volumes** access. Headless sub-shells without that grant receive `Operation not permitted` on POSIX reads of the mountpoint until granted in System Settings.
- **Cross-origin iframes:** Open Shadow DOM and same-origin iframes work across all supported browsers. Cross-origin OOPIFs are discovered via CDP `Target.setAutoAttach` on Chromium-family browsers.

## Tests

```bash
cargo test --release -- --nocapture
```

Runs unit tests, live Chrome (NFSv3 + macOS `mount_nfs` + zero-stale-cache screenshot pixel-diff + 8-client concurrency), live Helium (process-detected `helium/`), live Firefox WebDriver BiDi, mock BiDi protocol lifecycle, Safari capability checks, and the benchmark suite.

## Curly Stack

tab-fs is one of the five small dev tools in [Curly Stack](https://stack.cretu.dev). These are the others:

<a href="https://github.com/cristicretu/wt-host"><img src="https://raw.githubusercontent.com/cristicretu/wt-host/main/.github/figure.webp" alt="wt-host" width="150"></a>
<a href="https://github.com/cristicretu/gh-mount"><img src="https://raw.githubusercontent.com/cristicretu/gh-mount/main/.github/figure.webp" alt="gh-mount" width="150"></a>
<a href="https://github.com/cristicretu/npm-mount"><img src="https://raw.githubusercontent.com/cristicretu/npm-mount/main/.github/figure.webp" alt="npm-mount" width="150"></a>
<a href="https://github.com/cristicretu/p2p-localhost"><img src="https://raw.githubusercontent.com/cristicretu/p2p-localhost/main/.github/figure.webp" alt="p2p-localhost" width="150"></a>

To install all five:

```bash
curl -fsSL https://stack.cretu.dev/install.sh | sh
```

## License

MIT
