# Plugins & Custom Wrappers

`tab-fs` keeps core browser mounting, driving, screenshots, and 60fps capture open and minimal. Anyone can extend it with recording post-processing plugins (in Node, Rust, Python, or shell) or ship their own private/public CLI wrapper package on top of the exact same `tab-fs` binary underneath.

## 1. Quick start: create a plugin

```bash
tab-fs plugin init watermark --lang node --link
tab-fs plugin list
```

Templates exist for `--lang node`, `--lang sh`, `--lang python`, and `--lang rust`.

Run a recording through your plugin:

```bash
echo "record start 1440x900@2x cursor skip-loading plugin=watermark pad=48 bg=0x111111" > ~/tabs/active/ctl
# ...drive the page...
echo "record stop" > ~/tabs/active/ctl
cp ~/tabs/active/video.mp4 /tmp/out.mp4
cat ~/tabs/active/video.vtt
```

To link an existing compiled binary or script:

```bash
tab-fs plugin link my-post ./target/release/my-post
tab-fs plugin remove my-post
```

## 2. Plugin discovery order

When `record start ... plugin=<name>` finishes on `record stop`, `tab-fs` resolves `<name>` in order:

1. Explicit path if `<name>` contains `/` (e.g. `plugin=/usr/local/bin/my-plugin`)
2. Each `:`-separated directory in `$TAB_FS_PLUGINS_DIR` (`<dir>/<name>` or `<dir>/tab-fs-<name>`)
3. `~/.tab-fs/plugins/<name>` or `~/.tab-fs/plugins/tab-fs-<name>`
4. `tab-fs-plugin-<name>` on `$PATH`

Because `$PATH` lookup checks `tab-fs-plugin-<name>`, any globally installed npm package with `"bin": { "tab-fs-plugin-foo": "index.mjs" }` or Cargo binary named `tab-fs-plugin-foo` works immediately as `plugin=foo` without linking.

## 3. CLI contract

`tab-fs` invokes the resolved executable with:

```text
<plugin> \
  --input <raw.mp4> \
  --timeline <video-timeline.json> \
  --output <final.mp4> \
  --captions <optional-out.vtt> \
  [--opt key=value ...]
```

- Exit code `0`: `tab-fs` loads `--output` into `~/tabs/<tab>/video.mp4`. If the plugin wrote `--captions`, `tab-fs` serves it at `~/tabs/<tab>/video.vtt`.
- Non-zero exit code: `stderr` is surfaced in `~/tabs/<tab>/last_result.json`.

Print the full machine-readable contract (including `video-timeline.json` fields) at any time:

```bash
tab-fs plugin spec
```

### `video-timeline.json`

Every timestamp (`t_ms`) is already synced to the output video clock (`frames_written * 1000 / fps`), accounting for `skip-loading`, `skip-idle`, `record pause`, and `record ff`.

```json
{
  "width": 2880,
  "height": 1800,
  "css_width": 1440,
  "css_height": 900,
  "dpr": 2.0,
  "fps": 60,
  "duration_ms": 4200,
  "frames_written": 252,
  "unique_frames": 188,
  "skipped_frames": 14,
  "cursor": true,
  "clicks": [{ "t_ms": 620, "x": 412.5, "y": 218.0, "target": "@e4", "button": "left" }],
  "keys": [{ "t_ms": 1180, "key": "Enter", "chars": 1 }],
  "shortcuts": [{ "t_ms": 1850, "keys": ["Cmd", "K"] }],
  "cues": [
    { "t_ms": 300, "kind": "speak", "value": "Open the command palette." },
    { "t_ms": 620, "kind": "zoom", "value": "1.35", "x": 412.5, "y": 218.0 }
  ]
}
```

## 4. Authoring a plugin in Node / TypeScript

Install `@cristicretu/tab-fs` as a dependency and import `@cristicretu/tab-fs/plugin`:

```js
#!/usr/bin/env node
import fs from "node:fs";
import { buildWebVtt, runRecordingPlugin } from "@cristicretu/tab-fs/plugin";

await runRecordingPlugin(async ({ input, output, timeline, opts }) => {
  // Run ffmpeg, Canvas/Skia compositing, TTS narration, branding, etc.
  fs.copyFileSync(input, output);

  const speaks = (timeline.cues || []).filter((c) => c.kind === "speak");
  if (speaks.length > 0) {
    return buildWebVtt(
      speaks.map((c, i) => ({
        startMs: c.t_ms,
        endMs: speaks[i + 1] ? Math.min(speaks[i + 1].t_ms, c.t_ms + 4000) : c.t_ms + 3000,
        text: c.value,
      }))
    );
  }
});
```

## 5. Building your own wrapper CLI on top of `tab-fs`

To keep proprietary post-processing, presets, or branding in a separate private repo while reusing the exact same native `tab-fs` binary underneath:

```json
{
  "name": "@acme/my-recorder",
  "type": "module",
  "dependencies": {
    "@cristicretu/tab-fs": "^0.1.1"
  },
  "bin": {
    "my-recorder": "bin/cli.mjs"
  }
}
```

```js
#!/usr/bin/env node
import path from "node:path";
import { fileURLToPath } from "node:url";
import { mount, ctl, spawn } from "@cristicretu/tab-fs";

const pluginsDir = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../plugins");

// Runs the exact same prebuilt tab-fs binary, with your private plugins pre-registered:
spawn(process.argv.slice(2), { pluginsDir, stdio: "inherit" });
```

Pass `pluginsDir` to `mount()`, `run()`, or `spawn()` to inject your wrapper's bundled plugins via `TAB_FS_PLUGINS_DIR` without mutating the user's `~/.tab-fs/plugins/`.
