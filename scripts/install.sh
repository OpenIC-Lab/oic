#!/usr/bin/env sh
set -eu

REPO="${OIC_GITHUB_REPO:-OpenIC-Lab/oic}"
INSTALL_DIR="${OIC_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${OIC_VERSION:-latest}"

OS="$(uname -s)"
ARCH_RAW="$(uname -m)"

case "$ARCH_RAW" in
  x86_64|amd64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  *)
    echo "oic-install: unsupported architecture: $ARCH_RAW" >&2
    exit 1
    ;;
esac

case "$OS" in
  Darwin)
    ASSET="oic-darwin-${ARCH}"
    ;;
  Linux)
    LIBC="musl"
    if command -v ldd >/dev/null 2>&1; then
      if ldd --version 2>&1 | grep -qi "glibc\|gnu libc"; then
        LIBC="gnu"
      fi
    fi
    ASSET="oic-linux-${ARCH}-${LIBC}"
    ;;
  *)
    echo "oic-install: unsupported OS: $OS (use install.ps1 on Windows)" >&2
    exit 1
    ;;
esac

if [ "$VERSION" = "latest" ]; then
  URL="https://github.com/${REPO}/releases/latest/download/${ASSET}"
else
  URL="https://github.com/${REPO}/releases/download/${VERSION}/${ASSET}"
fi

mkdir -p "$INSTALL_DIR"
TMP_BIN="$(mktemp)"
trap 'rm -f "$TMP_BIN"' EXIT

echo "Downloading ${URL} ..." >&2
curl -fsSL "$URL" -o "$TMP_BIN"
chmod +x "$TMP_BIN"
mv "$TMP_BIN" "${INSTALL_DIR}/oic"

echo "Installed oic -> ${INSTALL_DIR}/oic" >&2
echo "Ensure ${INSTALL_DIR} is in your PATH, then run: oic version" >&2
