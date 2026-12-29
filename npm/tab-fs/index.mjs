import { execFileSync, spawn as nodeSpawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { resolveBinaryPath } from "./bin/tab-fs.js";

export { resolveBinaryPath };

function mergeEnv(opts = {}) {
  const base = opts.env ? { ...opts.env } : { ...process.env };
  if (opts.pluginsDir) {
    const extra = Array.isArray(opts.pluginsDir)
      ? opts.pluginsDir.join(path.delimiter)
      : opts.pluginsDir;
    base.TAB_FS_PLUGINS_DIR = base.TAB_FS_PLUGINS_DIR
      ? `${extra}${path.delimiter}${base.TAB_FS_PLUGINS_DIR}`
      : extra;
  }
  return base;
}

export function run(args, opts = {}) {
  const bin = resolveBinaryPath();
  return execFileSync(bin, args, {
    cwd: opts.cwd,
    env: mergeEnv(opts),
    encoding: "utf8",
    stdio: opts.stdio || "pipe",
  });
}

export function spawn(args, opts = {}) {
  const bin = resolveBinaryPath();
  return nodeSpawn(bin, args, {
    cwd: opts.cwd,
    env: mergeEnv(opts),
    stdio: opts.stdio || "inherit",
  });
}

export function launch(browser, opts = {}) {
  const args = ["launch", browser];
  if (opts.port != null) args.push("--port", String(opts.port));
  if (opts.headless) args.push("--headless");
  if (opts.url) args.push("--url", opts.url);
  return run(args, opts);
}

export function probe(opts = {}) {
  const args = ["probe"];
  for (const p of opts.cdpPorts || []) args.push("--cdp-port", String(p));
  for (const p of opts.bidiPorts || []) args.push("--bidi-port", String(p));
  const out = run(args, opts);
  return JSON.parse(out);
}

export function mount(mountpoint = "~/tabs", opts = {}) {
  const args = [];
  for (const p of opts.cdpPorts || []) args.push("--cdp-port", String(p));
  for (const p of opts.bidiPorts || []) args.push("--bidi-port", String(p));
  if (opts.safariWebdriverPort != null) {
    args.push("--safari-webdriver-port", String(opts.safariWebdriverPort));
  }
  if (opts.noSafari) args.push("--no-safari");
  if (opts.screencast) args.push("--screencast", opts.screencast);
  if (opts.port != null) args.push("--port", String(opts.port));
  if (opts.noMount) args.push("--no-mount");
  if (opts.verbose) args.push("--verbose");
  if (mountpoint) args.push(mountpoint);
  return spawn(args, opts);
}

export function listPlugins(opts = {}) {
  return JSON.parse(run(["plugin", "list", "--json"], opts));
}

export function initPlugin(name, opts = {}) {
  const args = ["plugin", "init", name];
  if (opts.lang) args.push("--lang", opts.lang);
  if (opts.dir) args.push("--dir", opts.dir);
  if (opts.link) args.push("--link");
  return run(args, opts);
}

export function linkPlugin(name, binPath, opts = {}) {
  const args = ["plugin", "link", name, binPath];
  if (opts.force) args.push("--force");
  return run(args, opts);
}

export function removePlugin(name, opts = {}) {
  return run(["plugin", "remove", name], opts);
}

export function pluginSpec(opts = {}) {
  return JSON.parse(run(["plugin", "spec"], opts));
}

export function ctl(tabDir, command) {
  const line = command.endsWith("\n") ? command : `${command}\n`;
  fs.writeFileSync(path.join(tabDir, "ctl"), line);
  const resPath = path.join(tabDir, "last_result.json");
  return JSON.parse(fs.readFileSync(resPath, "utf8"));
}
