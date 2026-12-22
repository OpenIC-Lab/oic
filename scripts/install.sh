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
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi
URL="${BASE_URL}/${ASSET}"
SUMS_URL="${BASE_URL}/SHA256SUMS"

mkdir -p "$INSTALL_DIR"
TMP_BIN="$(mktemp "${INSTALL_DIR}/.oic.install.XXXXXX")"
TMP_SUMS="$(mktemp "${INSTALL_DIR}/.oic.sums.XXXXXX")"
trap 'rm -f "$TMP_BIN" "$TMP_SUMS"' EXIT

echo "Downloading ${URL} ..." >&2
curl -fsSL "$URL" -o "$TMP_BIN"

if curl -fsSL "$SUMS_URL" -o "$TMP_SUMS" 2>/dev/null; then
  EXPECTED="$(awk -v f="$ASSET" '{gsub(/^\*/, "", $2); if ($2 == f || $2 ~ "/" f "$") { print tolower($1); exit }}' "$TMP_SUMS")"
  if [ -n "$EXPECTED" ]; then
    ACTUAL=""
    if command -v sha256sum >/dev/null 2>&1; then
      ACTUAL="$(sha256sum "$TMP_BIN" | awk '{print tolower($1)}')"
    elif command -v shasum >/dev/null 2>&1; then
      ACTUAL="$(shasum -a 256 "$TMP_BIN" | awk '{print tolower($1)}')"
    fi
    if [ -n "$ACTUAL" ] && [ "$ACTUAL" != "$EXPECTED" ]; then
      echo "oic-install: SHA-256 verification failed for ${ASSET} (expected ${EXPECTED}, got ${ACTUAL})" >&2
      exit 1
    fi
  fi
fi

chmod +x "$TMP_BIN"
mv -f "$TMP_BIN" "${INSTALL_DIR}/oic"

# Best-effort sync of user-global OpenIC Agent Skill (~/.agents/skills/openic/SKILL.md)
# so AI Agents in any folder immediately know `oic schematic` and `oic design`.
"${INSTALL_DIR}/oic" agent setup --global --quiet >/dev/null 2>&1 || true

echo "Installed oic -> ${INSTALL_DIR}/oic" >&2
echo "Ensure ${INSTALL_DIR} is in your PATH, then run: oic version" >&2
