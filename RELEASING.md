# Releasing tab-fs

`tab-fs` ships as a single native macOS binary (`aarch64-apple-darwin` and `x86_64-apple-darwin`) distributed via:

1. **npm** (`npx @cristicretu/tab-fs` / `npm install -g @cristicretu/tab-fs`) with prebuilt platform packages (`tab-fs-darwin-arm64`, `tab-fs-darwin-x64`).
2. **GitHub Releases + `scripts/install.sh`** — direct tarball downloads with SHA-256 verification.

## One-Time Setup Before First Release

1. Add `NPM_TOKEN` (an npm granular access token with publish permission for `@cristicretu/tab-fs` and `tab-fs-darwin-*`) to `cristicretu/tab-fs` GitHub Actions secrets:
   ```bash
   gh secret set NPM_TOKEN --repo cristicretu/tab-fs
   ```
2. Root package is `@cristicretu/tab-fs` (unscoped `tab-fs` is rejected by npm as too close to `tar-fs`), with unscoped platform packages `tab-fs-darwin-arm64` and `tab-fs-darwin-x64`.
3. Once the first release exists on npm, you can configure npm Trusted Publishing (OIDC) on each package (`release.yml` already sets `permissions: id-token: write`).

## Publishing a New Version

1. Bump `version` in `Cargo.toml` and sync npm manifests:
   ```bash
   node scripts/stage-npm.mjs --sync-only
   git commit -am "release: v0.1.0"
   ```
2. Tag and push:
   ```bash
   git tag v0.1.0
   git push origin main --tags
   ```
3. `.github/workflows/release.yml` compiles both macOS architectures, publishes the GitHub Release tarballs and `.sha256` files, publishes the platform packages, and publishes `tab-fs`.

## Local Packaging Check

```bash
cargo build --release
node scripts/stage-npm.mjs
(cd npm/tab-fs && npm pack --dry-run)
(cd npm/platforms/darwin-arm64 && npm pack --dry-run)
```
