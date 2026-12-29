//! Extensible recording plugin discovery, management, and scaffolding.
//!
//! Any executable that speaks the `tab-fs` recording plugin CLI contract can
//! post-process recordings via `record start ... plugin=<name> [key=val ...]`.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginLang {
    Node,
    Sh,
    Python,
    Rust,
}

impl PluginLang {
    pub fn parse(s: &str) -> Result<Self> {
        match s.to_ascii_lowercase().as_str() {
            "node" | "js" | "mjs" => Ok(Self::Node),
            "sh" | "bash" | "shell" => Ok(Self::Sh),
            "py" | "python" | "python3" => Ok(Self::Python),
            "rs" | "rust" => Ok(Self::Rust),
            other => bail!("unsupported plugin language '{other}' (expected: node, sh, python, rust)"),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredPlugin {
    pub name: String,
    pub path: String,
    pub source: String,
    pub executable: bool,
}

pub fn default_plugins_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".tab-fs").join("plugins"))
}

pub fn validate_plugin_name(name: &str) -> Result<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("plugin name cannot be empty");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!(
            "invalid plugin name '{trimmed}': use ASCII letters, digits, '-' or '_'"
        );
    }
    Ok(trimmed)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    (meta.permissions().mode() & 0o111) != 0
}

/// Resolves an executable post-processing video plugin by name or explicit path.
/// Search order:
/// 1. Explicit path if `name` contains `/`
/// 2. Each `:`-separated dir in `$TAB_FS_PLUGINS_DIR` (`<dir>/<name>` or `<dir>/tab-fs-<name>`)
/// 3. `~/.tab-fs/plugins/<name>` or `~/.tab-fs/plugins/tab-fs-<name>`
/// 4. `tab-fs-plugin-<name>` on `$PATH`
pub fn resolve_plugin_path(name: &str) -> Result<PathBuf> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("empty plugin name");
    }
    if trimmed.contains('/') {
        let p = PathBuf::from(trimmed);
        if p.is_file() {
            return Ok(p);
        }
        bail!("recording plugin not found at {}", p.display());
    }
    if let Ok(dirs_raw) = std::env::var("TAB_FS_PLUGINS_DIR") {
        for dir in std::env::split_paths(&dirs_raw) {
            for fname in [trimmed.to_string(), format!("tab-fs-{trimmed}")] {
                let cand = dir.join(&fname);
                if cand.is_file() {
                    return Ok(cand);
                }
            }
        }
    }
    if let Some(base) = default_plugins_dir() {
        for fname in [trimmed.to_string(), format!("tab-fs-{trimmed}")] {
            let cand = base.join(&fname);
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }
    let path_bin = format!("tab-fs-plugin-{trimmed}");
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(&path_bin);
            if is_executable_file(&cand) {
                return Ok(cand);
            }
        }
    }
    bail!(
        "recording plugin '{trimmed}' not found (checked $TAB_FS_PLUGINS_DIR, ~/.tab-fs/plugins/{trimmed}, and PATH {path_bin})"
    )
}

/// Discovers all installed plugins in precedence order (`env` -> `user` -> `path`).
pub fn discover_plugins() -> Vec<DiscoveredPlugin> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    if let Ok(dirs_raw) = std::env::var("TAB_FS_PLUGINS_DIR") {
        for dir in std::env::split_paths(&dirs_raw) {
            scan_dir_plugins(&dir, "env", &mut seen, &mut out);
        }
    }
    if let Some(base) = default_plugins_dir() {
        scan_dir_plugins(&base, "user", &mut seen, &mut out);
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let fname = entry.file_name().to_string_lossy().to_string();
                let Some(short) = fname.strip_prefix("tab-fs-plugin-") else {
                    continue;
                };
                if short.is_empty() || seen.contains(short) {
                    continue;
                }
                let p = entry.path();
                if is_executable_file(&p) {
                    seen.insert(short.to_string());
                    out.push(DiscoveredPlugin {
                        name: short.to_string(),
                        path: p.display().to_string(),
                        source: "path".to_string(),
                        executable: true,
                    });
                }
            }
        }
    }

    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn scan_dir_plugins(
    dir: &Path,
    source: &str,
    seen: &mut HashSet<String>,
    out: &mut Vec<DiscoveredPlugin>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if fname.starts_with('.') {
            continue;
        }
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let short = fname.strip_prefix("tab-fs-").unwrap_or(&fname).to_string();
        if short.is_empty() || !seen.insert(short.clone()) {
            continue;
        }
        out.push(DiscoveredPlugin {
            name: short,
            path: p.display().to_string(),
            source: source.to_string(),
            executable: is_executable_file(&p),
        });
    }
}

/// Symlinks an existing executable into `~/.tab-fs/plugins/<name>`.
pub fn link_plugin(name: &str, target: &Path, force: bool) -> Result<PathBuf> {
    let name = validate_plugin_name(name)?;
    let canon = target
        .canonicalize()
        .with_context(|| format!("plugin target not found: {}", target.display()))?;
    if !canon.is_file() {
        bail!("plugin target is not a file: {}", canon.display());
    }
    let dir = default_plugins_dir().context("could not resolve home directory")?;
    fs::create_dir_all(&dir)?;
    let dest = dir.join(name);
    if dest.exists() || dest.symlink_metadata().is_ok() {
        if force {
            fs::remove_file(&dest)?;
        } else {
            bail!(
                "plugin '{}' already exists at {} (pass --force to replace)",
                name,
                dest.display()
            );
        }
    }
    std::os::unix::fs::symlink(&canon, &dest)
        .with_context(|| format!("symlink {} -> {}", dest.display(), canon.display()))?;
    Ok(dest)
}

/// Removes a plugin entry from `~/.tab-fs/plugins/<name>`.
pub fn remove_plugin(name: &str) -> Result<PathBuf> {
    let name = validate_plugin_name(name)?;
    let dir = default_plugins_dir().context("could not resolve home directory")?;
    let dest = dir.join(name);
    if dest.symlink_metadata().is_err() {
        bail!("plugin '{}' is not installed in {}", name, dir.display());
    }
    fs::remove_file(&dest)?;
    Ok(dest)
}

/// Scaffolds a runnable starter recording plugin.
pub fn init_plugin(
    name: &str,
    lang: PluginLang,
    out_dir: Option<&Path>,
    link: bool,
) -> Result<(PathBuf, Option<PathBuf>)> {
    let name = validate_plugin_name(name)?;
    let base = match out_dir {
        Some(d) => d.to_path_buf(),
        None => std::env::current_dir()?.join(format!("tab-fs-plugin-{name}")),
    };
    fs::create_dir_all(&base)?;

    let entry_path = match lang {
        PluginLang::Node => {
            let pkg = serde_json::json!({
                "name": format!("tab-fs-plugin-{name}"),
                "version": "0.1.0",
                "type": "module",
                "bin": {
                    format!("tab-fs-plugin-{name}"): "index.mjs"
                }
            });
            fs::write(
                base.join("package.json"),
                serde_json::to_string_pretty(&pkg)? + "\n",
            )?;
            let script = format!(
                r#"#!/usr/bin/env node
import {{ execFileSync }} from "node:child_process";
import fs from "node:fs";

function parseArgs(argv) {{
  const out = {{ opts: {{}} }};
  for (let i = 0; i < argv.length; i++) {{
    const a = argv[i];
    if (a === "--input") out.input = argv[++i];
    else if (a === "--timeline") out.timeline = argv[++i];
    else if (a === "--output") out.output = argv[++i];
    else if (a === "--captions") out.captions = argv[++i];
    else if (a === "--opt") {{
      const kv = argv[++i] || "";
      const eq = kv.indexOf("=");
      if (eq > 0) out.opts[kv.slice(0, eq)] = kv.slice(eq + 1);
      else if (kv) out.opts[kv] = "true";
    }}
  }}
  return out;
}}

const args = parseArgs(process.argv.slice(2));
if (!args.input || !args.output) {{
  console.error("tab-fs-plugin-{name}: missing --input or --output");
  process.exit(2);
}}

const timeline = args.timeline ? JSON.parse(fs.readFileSync(args.timeline, "utf8")) : {{}};
const pad = Number(args.opts.pad ?? 0);

if (pad > 0) {{
  const bg = args.opts.bg || "0x111111";
  execFileSync(
    "ffmpeg",
    [
      "-hide_banner", "-loglevel", "error", "-y",
      "-i", args.input,
      "-vf", `pad=iw+${{pad * 2}}:ih+${{pad * 2}}:${{pad}}:${{pad}}:color=${{bg}}`,
      "-c:v", "libx264", "-crf", "16", "-preset", "veryfast",
      "-pix_fmt", "yuv420p", "-movflags", "+faststart",
      args.output,
    ],
    {{ stdio: "inherit" }}
  );
}} else {{
  fs.copyFileSync(args.input, args.output);
}}

// Emit WebVTT captions from any `record cue speak "..."` entries
if (args.captions && Array.isArray(timeline.cues)) {{
  const cues = timeline.cues.filter((c) => c.kind === "speak" && c.value);
  if (cues.length > 0) {{
    const fmt = (ms) => {{
      const h = String(Math.floor(ms / 3600000)).padStart(2, "0");
      const m = String(Math.floor((ms % 3600000) / 60000)).padStart(2, "0");
      const s = String(Math.floor((ms % 60000) / 1000)).padStart(2, "0");
      const rem = String(ms % 1000).padStart(3, "0");
      return `${{h}}:${{m}}:${{s}}.${{rem}}`;
    }};
    const lines = ["WEBVTT", ""];
    for (let i = 0; i < cues.length; i++) {{
      const start = cues[i].t_ms;
      const end = cues[i + 1] ? Math.min(cues[i + 1].t_ms, start + 4000) : start + 3000;
      lines.push(`${{fmt(start)}} --> ${{fmt(end)}}`, cues[i].value, "");
    }}
    fs.writeFileSync(args.captions, lines.join("\n"));
  }}
}}
"#
            );
            let p = base.join("index.mjs");
            fs::write(&p, script)?;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
            p
        }
        PluginLang::Sh => {
            let script = format!(
                r#"#!/usr/bin/env sh
set -eu

INPUT=""
TIMELINE=""
OUTPUT=""
CAPTIONS=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --input) INPUT="$2"; shift 2 ;;
    --timeline) TIMELINE="$2"; shift 2 ;;
    --output) OUTPUT="$2"; shift 2 ;;
    --captions) CAPTIONS="$2"; shift 2 ;;
    --opt) shift 2 ;;
    *) shift ;;
  esac
done

[ -n "$INPUT" ] && [ -n "$OUTPUT" ] || {{
  echo "tab-fs-plugin-{name}: missing --input or --output" >&2
  exit 2
}}

# Replace with your own ffmpeg filtergraph or post-processor:
cp "$INPUT" "$OUTPUT"
"#
            );
            let p = base.join(format!("tab-fs-plugin-{name}"));
            fs::write(&p, script)?;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
            p
        }
        PluginLang::Python => {
            let script = format!(
                r#"#!/usr/bin/env python3
import argparse
import json
import shutil
import sys

def main() -> int:
    parser = argparse.ArgumentParser(prog="tab-fs-plugin-{name}")
    parser.add_argument("--input", required=True)
    parser.add_argument("--timeline", required=True)
    parser.add_argument("--output", required=True)
    parser.add_argument("--captions")
    parser.add_argument("--opt", action="append", default=[])
    args = parser.parse_args()

    opts = {{}}
    for item in args.opt:
        if "=" in item:
            k, v = item.split("=", 1)
            opts[k] = v
        elif item:
            opts[item] = "true"

    with open(args.timeline, "r", encoding="utf-8") as f:
        timeline = json.load(f)

    # Replace with your own post-processing pipeline (ffmpeg, OpenCV, Pillow, TTS, etc.)
    shutil.copyfile(args.input, args.output)
    _ = (opts, timeline)
    return 0

if __name__ == "__main__":
    sys.exit(main())
"#
            );
            let p = base.join(format!("tab-fs-plugin-{name}"));
            fs::write(&p, script)?;
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755))?;
            p
        }
        PluginLang::Rust => {
            let cargo = format!(
                r#"[package]
name = "tab-fs-plugin-{name}"
version = "0.1.0"
edition = "2024"

[dependencies]
anyhow = "1"
serde = {{ version = "1", features = ["derive"] }}
serde_json = "1"
"#
            );
            fs::write(base.join("Cargo.toml"), cargo)?;
            fs::create_dir_all(base.join("src"))?;
            let main_rs = r#"use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::PathBuf;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mut input: Option<PathBuf> = None;
    let mut timeline: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut captions: Option<PathBuf> = None;
    let mut opts: BTreeMap<String, String> = BTreeMap::new();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--input" => input = args.next().map(PathBuf::from),
            "--timeline" => timeline = args.next().map(PathBuf::from),
            "--output" => output = args.next().map(PathBuf::from),
            "--captions" => captions = args.next().map(PathBuf::from),
            "--opt" => {
                if let Some(kv) = args.next() {
                    if let Some((k, v)) = kv.split_once('=') {
                        opts.insert(k.to_string(), v.to_string());
                    } else if !kv.is_empty() {
                        opts.insert(kv, "true".to_string());
                    }
                }
            }
            _ => {}
        }
    }

    let input = input.context("missing --input")?;
    let output = output.context("missing --output")?;
    if let Some(tl_path) = timeline {
        let _tl: serde_json::Value = serde_json::from_slice(&std::fs::read(&tl_path)?)?;
    }
    let _ = (captions, opts);
    if !input.exists() {
        bail!("input MP4 not found: {}", input.display());
    }
    std::fs::copy(&input, &output)?;
    Ok(())
}
"#;
            let p = base.join("src/main.rs");
            fs::write(&p, main_rs)?;
            p
        }
    };

    let linked = if link && lang != PluginLang::Rust {
        Some(link_plugin(name, &entry_path, true)?)
    } else {
        None
    };

    Ok((entry_path, linked))
}

/// Machine-readable specification of the `tab-fs` recording plugin protocol.
pub fn plugin_spec_json() -> String {
    let spec = serde_json::json!({
        "contract_version": 1,
        "trigger": "echo \"record start [fps] [WxH[@Sx]] [cursor] [skip-loading] [skip-idle[=450ms]] plugin=<name> [key=val ...]\" > ~/tabs/active/ctl",
        "resolution_order": [
            "explicit path when <name> contains '/'",
            "$TAB_FS_PLUGINS_DIR/<name> (colon-separated dirs; also tab-fs-<name>)",
            "~/.tab-fs/plugins/<name> (also tab-fs-<name>)",
            "tab-fs-plugin-<name> on $PATH (e.g. installed via npm i -g or cargo install)"
        ],
        "invocation": {
            "argv": [
                "--input", "<raw.mp4>",
                "--timeline", "<video-timeline.json>",
                "--output", "<final.mp4>",
                "--captions", "<optional-output.vtt>",
                "--opt", "key=value"
            ],
            "exit_code_zero": "Required. tab-fs reads --output into ~/tabs/<tab>/video.mp4 and (if created) --captions into ~/tabs/<tab>/video.vtt.",
            "exit_code_nonzero": "Stderr is surfaced in ~/tabs/<tab>/last_result.json."
        },
        "timeline_schema": {
            "width": "u32 (video pixel width)",
            "height": "u32 (video pixel height)",
            "css_width": "f64 (viewport CSS width)",
            "css_height": "f64 (viewport CSS height)",
            "dpr": "f64 (device pixel ratio)",
            "fps": "u32",
            "duration_ms": "u64",
            "frames_written": "u64",
            "unique_frames": "u64",
            "skipped_frames": "u64",
            "cursor": "bool",
            "clicks": [{ "t_ms": "u64", "x": "f64 (CSS px)", "y": "f64 (CSS px)", "target": "string", "button": "string" }],
            "keys": [{ "t_ms": "u64", "key": "string", "chars": "u32" }],
            "shortcuts": [{ "t_ms": "u64", "keys": ["string"] }],
            "cues": [{ "t_ms": "u64", "kind": "string (zoom|speak|custom)", "value": "string", "x": "f64?", "y": "f64?" }]
        }
    });
    serde_json::to_string_pretty(&spec).unwrap_or_else(|_| "{}".to_string()) + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn validate_plugin_name_rejects_bad_chars() {
        assert!(validate_plugin_name("watermark").is_ok());
        assert!(validate_plugin_name("my_plugin-2").is_ok());
        assert!(validate_plugin_name("").is_err());
        assert!(validate_plugin_name("../evil").is_err());
        assert!(validate_plugin_name("a b").is_err());
    }

    #[test]
    fn init_and_run_sh_plugin_contract() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("demo");
        let (bin, linked) = init_plugin("demo", PluginLang::Sh, Some(&dir), false).unwrap();
        assert!(linked.is_none());
        assert!(is_executable_file(&bin));

        let in_mp4 = tmp.path().join("in.mp4");
        let in_tl = tmp.path().join("tl.json");
        let out_mp4 = tmp.path().join("out.mp4");
        let out_vtt = tmp.path().join("out.vtt");
        fs::write(&in_mp4, b"fake-mp4-payload").unwrap();
        fs::write(&in_tl, br#"{"width":1280,"height":720,"cues":[]}"#).unwrap();

        let status = Command::new(&bin)
            .args(["--input"])
            .arg(&in_mp4)
            .args(["--timeline"])
            .arg(&in_tl)
            .args(["--output"])
            .arg(&out_mp4)
            .args(["--captions"])
            .arg(&out_vtt)
            .args(["--opt", "pad=40"])
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(fs::read(&out_mp4).unwrap(), b"fake-mp4-payload");
    }

    #[test]
    fn init_and_run_node_plugin_emits_vtt() {
        if Command::new("node").arg("--version").output().is_err() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("vttdemo");
        let (bin, _) = init_plugin("vttdemo", PluginLang::Node, Some(&dir), false).unwrap();
        let in_mp4 = tmp.path().join("in.mp4");
        let in_tl = tmp.path().join("tl.json");
        let out_mp4 = tmp.path().join("out.mp4");
        let out_vtt = tmp.path().join("out.vtt");
        fs::write(&in_mp4, b"raw-bytes").unwrap();
        fs::write(
            &in_tl,
            br#"{"width":1280,"height":720,"cues":[{"t_ms":500,"kind":"speak","value":"Hello world"}]}"#,
        )
        .unwrap();

        let status = Command::new(&bin)
            .args(["--input"])
            .arg(&in_mp4)
            .args(["--timeline"])
            .arg(&in_tl)
            .args(["--output"])
            .arg(&out_mp4)
            .args(["--captions"])
            .arg(&out_vtt)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(fs::read(&out_mp4).unwrap(), b"raw-bytes");
        let vtt = fs::read_to_string(&out_vtt).unwrap();
        assert!(vtt.starts_with("WEBVTT"));
        assert!(vtt.contains("Hello world"));
    }

    #[test]
    fn resolve_explicit_path_works() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("custom-plugin");
        fs::write(&bin, b"#!/bin/sh\n").unwrap();
        let found = resolve_plugin_path(bin.to_str().unwrap()).unwrap();
        assert_eq!(found, bin);
    }
}
