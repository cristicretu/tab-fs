---
name: tab-fs
description: Drive, inspect, screenshot, and record live Chrome, Helium, Firefox, and Safari tabs as a mounted macOS directory (~/tabs/) over zero-kext localhost NFSv3. Use instead of Playwright MCP when automating browsers, debugging runtime errors/network calls, taking Retina/4K/custom-size screenshots, or recording smooth 60fps MP4 videos (with optional cursor, click ripples, loading/idle skipping, and recording plugins).
---

# tab-fs

`tab-fs` mounts live browsers at `~/tabs/` so you drive them with plain shell commands (`ls`, `cat`, `grep`, `echo`, `cp`) instead of Playwright MCP tool schemas.

## 1. Ensure a browser & mount are running

Install once via `npm install -g @cristicretu/tab-fs` (or use `npx @cristicretu/tab-fs` / `scripts/install.sh`).

```bash
# Check if already mounted
ls ~/tabs/ 2>/dev/null || {
  # Launch headless (2x Retina backing store), --fast (low-memory E2E), or headed Chrome/Helium/Firefox
  tab-fs launch chrome --headless --url https://example.com
  # Mount in background (pass --no-network for high-throughput E2E runs; unmounts cleanly on SIGINT/SIGTERM)
  tab-fs ~/tabs &
}
```

Inspect connected browsers and tabs:
```bash
ls ~/tabs/
cat ~/tabs/browsers.json
```

## 2. Read page state (token-minimal)

`~/tabs/active/` points to the active tab (or address `~/tabs/<browser>/<index>-<slug>/`):

```bash
cat ~/tabs/active/url
cat ~/tabs/active/a11y.txt          # compact @eN interactive tree (light DOM, Shadow DOM, iframes)
cat ~/tabs/active/dom.md            # readable visible markdown
cat ~/tabs/active/text.txt          # visible innerText
cat ~/tabs/active/errors.log        # push-streamed JS exceptions & console errors (<0.2 ms)
tail -n 50 ~/tabs/active/console.log
cat ~/tabs/active/network/summary.tsv
grep -E "\t5[0-9]{2}\t" ~/tabs/active/network/summary.tsv
```

## 3. Drive the browser (`ctl` & `eval`)

Write one or more commands to `~/tabs/active/ctl`, then inspect `cat ~/tabs/active/last_result.json` (returns `ok`, `duration_ms`, `url_after`, and `a11y_added`/`a11y_removed` diff):

```bash
echo "click @e5" > ~/tabs/active/ctl
echo "fill @e2 user@example.com" > ~/tabs/active/ctl
echo "type Hello world" > ~/tabs/active/ctl
echo "key Enter" > ~/tabs/active/ctl
echo "select @e3 pro" > ~/tabs/active/ctl
echo 'upload "input[type=file]" "/abs/path/paper.pdf"' > ~/tabs/active/ctl
echo "goto https://localhost:3000" > ~/tabs/active/ctl
echo "scroll down 600" > ~/tabs/active/ctl          # smooth 60Hz eased wheel scroll (exact px)
echo "scroll down 800 700ms" > ~/tabs/active/ctl    # explicit duration
echo "scroll instant down 600" > ~/tabs/active/ctl  # single-frame jump when speed > visuals
echo "wait text Dashboard" > ~/tabs/active/ctl
echo "viewport 1440 900 2" > ~/tabs/active/ctl      # persistent viewport (also: viewport 390x844@3x mobile)
echo "viewport reset" > ~/tabs/active/ctl
echo "gc" > ~/tabs/active/ctl                       # safe V8 major GC between long test batches
```

Run JS or open/close tabs:
```bash
echo "document.title" > ~/tabs/active/eval && cat ~/tabs/active/eval
echo "https://example.com" > ~/tabs/chrome/new
echo "close" > ~/tabs/active/ctl
```

## 4. Screenshots (any size, lossless Retina/4K)

Presets:
```bash
cp ~/tabs/active/screenshot.png /tmp/1x.png
cp ~/tabs/active/screenshot-2x.png /tmp/retina.png      # 2x HiDPI lossless PNG
cp ~/tabs/active/screenshot-4k.png /tmp/4k.png          # 3840px wide
cp ~/tabs/active/screenshot-full.png /tmp/full.png      # full scrollable page
cp ~/tabs/active/screenshot-annotated.png /tmp/som.png  # @eN Set-of-Marks boxes
cp ~/tabs/active/screenshot.jpg /tmp/shot.jpg           # q92 JPEG
```

Arbitrary on-the-fly sizes (resolved dynamically on lookup; automatically restores previous viewport):
```bash
cp ~/tabs/active/screenshot-1920x1080.png /tmp/hd.png
cp ~/tabs/active/screenshot-1440x900@2x.png /tmp/retina.png
cp ~/tabs/active/screenshot-390x844@3x-mobile.png /tmp/mobile.png
cp ~/tabs/active/screenshot-1440x900-full.png /tmp/full-1440.png
cp ~/tabs/active/screenshot-800x600.jpg /tmp/thumb.jpg
```

## 5. Video recording (60fps Retina H.264 MP4)

Raw 60fps capture is the default (lossless PNG frames -> `libx264` High CRF 15 BT.709 `+faststart`; finalizes in ~70–170 ms). **All polish features (`cursor`, `skip-loading`, `skip-idle`, `pause`/`resume`, `ff`, `plugin=`) are strictly optional** — omit them for raw untouched capture.

```bash
# Raw recording (no cursor overlay, no frame skipping)
echo "record start 1440x900@2x" > ~/tabs/active/ctl
# ...drive the tab...
echo "record stop" > ~/tabs/active/ctl
cp ~/tabs/active/video.mp4 /tmp/demo.mp4
cat ~/tabs/active/video.json
```

Optional flags on `record start` (any order):
- `[fps]` (default `60`, range `5..60`, e.g. `30` or `60fps`)
- `[WxH[@Sx]]` (e.g. `1440x900@2x` -> `2880x1800` Retina when Chrome runs on a 2x display or `--force-device-scale-factor=2`)
- `cursor` — GPU glass pointer orb, curved Bezier glide on `click`/`hover`/`fill`, motion trails, spring press, and expanding blue click ripple (invisible to `a11y.txt`, removed cleanly on `record stop`)
- `skip-loading` — skips frames while the main frame is loading
- `skip-idle` or `skip-idle=<ms>` (default `450ms`) — caps unchanged static waits

Optional mid-recording `ctl` commands:
- `record pause` / `record resume` — skip off-timeline waits cleanly
- `record ff <N>x` / `record normal` — fast-forward slow streaming/loading (e.g. `record ff 8x`) with a top-right monochrome `8x` pill badge
- `record cue zoom <factor> [@eN|x,y]` / `record cue speak "<text>"` / `record cue <kind> "<value>"` — log video-synced cues into `video-timeline.json`
- `shortcut <Cmd+K>` — send modifier shortcut and record it in `video-timeline.json`

Optional recording plugins (`plugin=<name> [key=val ...]`):
- Manage plugins with `tab-fs plugin list`, `tab-fs plugin init <name> --link`, `tab-fs plugin link <name> <path>`, and `tab-fs plugin spec`.
- `tab-fs` searches explicit path, `$TAB_FS_PLUGINS_DIR`, `~/.tab-fs/plugins/<name>`, and `tab-fs-plugin-<name>` on `$PATH`.
- On `record stop`, `tab-fs` invokes `<plugin> --input <raw.mp4> --timeline <timeline.json> --output <final.mp4> --captions <out.vtt> [--opt key=val ...]` and serves results at `~/tabs/active/video.mp4`, `video-timeline.json`, and `video.vtt`.

Example polished workflow recording:
```bash
echo "record start 1440x900@2x cursor skip-loading skip-idle=400ms" > ~/tabs/active/ctl
echo "scroll down 1200 1000ms" > ~/tabs/active/ctl
echo "click @e4" > ~/tabs/active/ctl
echo "record ff 8x" > ~/tabs/active/ctl
echo "wait text Summary" > ~/tabs/active/ctl
echo "record normal" > ~/tabs/active/ctl
echo "record stop" > ~/tabs/active/ctl
cp ~/tabs/active/video.mp4 /tmp/demo.mp4
```

Example with an installed post-processing plugin:
```bash
echo "record start 1440x900@2x cursor skip-loading plugin=watermark pad=48" > ~/tabs/active/ctl
echo 'record cue speak "Click Pricing to compare plans."' > ~/tabs/active/ctl
echo "click @e4" > ~/tabs/active/ctl
echo "shortcut Cmd+K" > ~/tabs/active/ctl
echo "record stop" > ~/tabs/active/ctl
cp ~/tabs/active/video.mp4 /tmp/final.mp4
cat ~/tabs/active/video.vtt
```

Quick fixed-duration clip (dynamic filename):
```bash
cp ~/tabs/active/video-3s.mp4 /tmp/clip.mp4
cp ~/tabs/active/video-5s-60fps-1440x900@2x.mp4 /tmp/clip-retina.mp4
```
