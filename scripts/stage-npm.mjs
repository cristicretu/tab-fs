#!/usr/bin/env node
/**
 * Stages a compiled tab-fs binary into its matching npm platform package and
 * syncs the version from Cargo.toml across npm/tab-fs and platform packages.
 *
 * Usage:
 *   node scripts/stage-npm.mjs [--target darwin-arm64] [--bin target/release/tab-fs] [--sync-only]
 */
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "..");

const TARGET_MAP = {
  "darwin-arm64": "darwin-arm64",
  "aarch64-apple-darwin": "darwin-arm64",
  "darwin-x64": "darwin-x64",
  "x86_64-apple-darwin": "darwin-x64",
};

const PLAT_DIRS = ["darwin-arm64", "darwin-x64"];

function readCargoVersion() {
  const cargoToml = fs.readFileSync(path.join(ROOT, "Cargo.toml"), "utf8");
  const match = cargoToml.match(/^version\s*=\s*"([^"]+)"/m);
  if (!match) throw new Error("could not find version in Cargo.toml");
  return match[1];
}

function syncPackageVersions(version) {
  const rootPkgPath = path.join(ROOT, "npm/tab-fs/package.json");
  const rootPkg = JSON.parse(fs.readFileSync(rootPkgPath, "utf8"));
  rootPkg.version = version;
  for (const dep of Object.keys(rootPkg.optionalDependencies || {})) {
    rootPkg.optionalDependencies[dep] = version;
  }
  fs.writeFileSync(rootPkgPath, JSON.stringify(rootPkg, null, 2) + "\n");

  for (const dir of PLAT_DIRS) {
    const p = path.join(ROOT, "npm/platforms", dir, "package.json");
    const pkg = JSON.parse(fs.readFileSync(p, "utf8"));
    pkg.version = version;
    fs.writeFileSync(p, JSON.stringify(pkg, null, 2) + "\n");
  }

  fs.copyFileSync(path.join(ROOT, "README.md"), path.join(ROOT, "npm/tab-fs/README.md"));
  fs.copyFileSync(path.join(ROOT, "PLUGINS.md"), path.join(ROOT, "npm/tab-fs/PLUGINS.md"));
  fs.copyFileSync(path.join(ROOT, "LICENSE"), path.join(ROOT, "npm/tab-fs/LICENSE"));
  fs.copyFileSync(path.join(ROOT, "SKILL.md"), path.join(ROOT, "npm/tab-fs/SKILL.md"));
  fs.mkdirSync(path.join(ROOT, "skills/tab-fs"), { recursive: true });
  fs.copyFileSync(path.join(ROOT, "SKILL.md"), path.join(ROOT, "skills/tab-fs/SKILL.md"));
  for (const dir of PLAT_DIRS) {
    fs.copyFileSync(path.join(ROOT, "LICENSE"), path.join(ROOT, "npm/platforms", dir, "LICENSE"));
  }
}

function parseArgs(argv) {
  const out = { syncOnly: false, target: null, bin: null };
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--sync-only") out.syncOnly = true;
    else if (argv[i] === "--target") out.target = argv[++i];
    else if (argv[i] === "--bin") out.bin = argv[++i];
  }
  return out;
}

const args = parseArgs(process.argv.slice(2));
const version = readCargoVersion();
syncPackageVersions(version);
console.log(`Synced npm package versions to ${version}`);

if (!args.syncOnly) {
  const defaultKey = `${process.platform}-${process.arch}`;
  const platDir = TARGET_MAP[args.target || defaultKey];
  if (!platDir) {
    throw new Error(`unsupported target: ${args.target || defaultKey}`);
  }
  const srcBin = path.resolve(ROOT, args.bin || "target/release/tab-fs");
  if (!fs.existsSync(srcBin)) {
    throw new Error(`compiled binary not found at ${srcBin}; run cargo build --release first`);
  }
  const destDir = path.join(ROOT, "npm/platforms", platDir, "bin");
  fs.mkdirSync(destDir, { recursive: true });
  const destBin = path.join(destDir, "tab-fs");
  fs.copyFileSync(srcBin, destBin);
  fs.chmodSync(destBin, 0o755);
  console.log(`Staged ${srcBin} -> ${destBin}`);
}
