#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const __dirname = path.dirname(fileURLToPath(import.meta.url));

const PLATFORM_PACKAGES = {
  "darwin-arm64": "tab-fs-darwin-arm64",
  "darwin-x64": "tab-fs-darwin-x64",
};

export function resolveBinaryPath() {
  if (process.env.TAB_FS_BIN && fs.existsSync(process.env.TAB_FS_BIN)) {
    return process.env.TAB_FS_BIN;
  }

  const key = `${process.platform}-${process.arch}`;
  const pkg = PLATFORM_PACKAGES[key];
  if (pkg) {
    try {
      return require.resolve(`${pkg}/bin/tab-fs`);
    } catch {
      // Fall through to local/workspace fallback paths below.
    }
    const localPlatformBin = path.resolve(
      __dirname,
      "../../platforms",
      pkg.replace(/^tab-fs-/, ""),
      "bin/tab-fs"
    );
    if (fs.existsSync(localPlatformBin)) {
      return localPlatformBin;
    }
  }

  const cargoRelease = path.resolve(__dirname, "../../../target/release/tab-fs");
  if (fs.existsSync(cargoRelease)) {
    return cargoRelease;
  }

  throw new Error(
    `tab-fs native binary not found for ${key}. ` +
      (pkg
        ? `Expected optional dependency ${pkg} to be installed.`
        : "tab-fs currently supports macOS (darwin-arm64, darwin-x64) only.")
  );
}

const isDirect =
  process.argv[1] &&
  fs.realpathSync(process.argv[1]) === fs.realpathSync(fileURLToPath(import.meta.url));

if (isDirect) {
  let binPath;
  try {
    binPath = resolveBinaryPath();
  } catch (err) {
    console.error(`tab-fs: ${err.message}`);
    process.exit(1);
  }

  const res = spawnSync(binPath, process.argv.slice(2), {
    stdio: "inherit",
    env: process.env,
  });

  if (res.signal) {
    process.kill(process.pid, res.signal);
  }
  process.exit(res.status == null ? 1 : res.status);
}
