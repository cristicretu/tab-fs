#!/usr/bin/env sh
set -eu

REPO="${TAB_FS_GITHUB_REPO:-cristicretu/tab-fs}"
VERSION="${TAB_FS_VERSION:-latest}"
INSTALL_DIR="${TAB_FS_INSTALL_DIR:-$HOME/.local/bin}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS-$ARCH" in
  Darwin-arm64)  TARGET="aarch64-apple-darwin" ;;
  Darwin-x86_64) TARGET="x86_64-apple-darwin" ;;
  *)
    echo "tab-fs: unsupported platform $OS-$ARCH (macOS arm64/x86_64 only)" >&2
    exit 1
    ;;
esac

ASSET="tab-fs-${TARGET}.tar.gz"
if [ "$VERSION" = "latest" ]; then
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  BASE_URL="https://github.com/${REPO}/releases/download/v${VERSION#v}"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "Downloading ${BASE_URL}/${ASSET}..."
curl -fsSL "${BASE_URL}/${ASSET}" -o "${TMP_DIR}/${ASSET}"
curl -fsSL "${BASE_URL}/${ASSET}.sha256" -o "${TMP_DIR}/${ASSET}.sha256"

(cd "$TMP_DIR" && shasum -a 256 -c "${ASSET}.sha256" >/dev/null)
tar -xzf "${TMP_DIR}/${ASSET}" -C "$TMP_DIR"

mkdir -p "$INSTALL_DIR"
install -m 755 "${TMP_DIR}/tab-fs" "${INSTALL_DIR}/tab-fs"

echo "Installed tab-fs to ${INSTALL_DIR}/tab-fs"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *) echo "Add ${INSTALL_DIR} to your PATH to run tab-fs directly." ;;
esac
