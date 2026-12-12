#!/usr/bin/env bash
# ==============================================================================
#  oic Cross-Platform Release Build Script (Linux glibc/musl, macOS, Windows)
#  Usage:
#    ./scripts/build.sh                 # Build native host release binary
#    ./scripts/build.sh --all           # Cross-compile all 8 target triples
#    ./scripts/build.sh --target <TRIPLE>
# ==============================================================================
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

DIST_DIR="${OIC_DIST_DIR:-$ROOT_DIR/dist}"
mkdir -p "$DIST_DIR"

MODE="native"
SINGLE_TARGET=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --all|-a)
      MODE="all"
      shift
      ;;
    --target|-t)
      MODE="single"
      SINGLE_TARGET="${2:-}"
      if [[ -z "$SINGLE_TARGET" ]]; then
        echo "error: --target requires a Rust target triple" >&2
        exit 2
      fi
      shift 2
      ;;
    --help|-h)
      sed -n '2,8p' "${BASH_SOURCE[0]}"
      exit 0
      ;;
    *)
      echo "error: unknown flag '$1'" >&2
      exit 2
      ;;
  esac
done

artifact_name_for_target() {
  case "$1" in
    x86_64-unknown-linux-gnu*)    echo "oic-linux-x86_64-gnu" ;;
    aarch64-unknown-linux-gnu*)   echo "oic-linux-aarch64-gnu" ;;
    x86_64-unknown-linux-musl)    echo "oic-linux-x86_64-musl" ;;
    aarch64-unknown-linux-musl)   echo "oic-linux-aarch64-musl" ;;
    x86_64-apple-darwin)          echo "oic-darwin-x86_64" ;;
    aarch64-apple-darwin)         echo "oic-darwin-aarch64" ;;
    x86_64-pc-windows-msvc|x86_64-pc-windows-gnu)   echo "oic-windows-x86_64.exe" ;;
    aarch64-pc-windows-msvc|aarch64-pc-windows-gnu) echo "oic-windows-aarch64.exe" ;;
    *)                            echo "oic-$1" ;;
  esac
}

build_target() {
  local rust_target="$1"
  local zig_target="${2:-$1}"
  local out_name
  out_name="$(artifact_name_for_target "$rust_target")"

  echo "==> Building ${out_name} (target=${rust_target}) ..." >&2
  rustup target add "$rust_target" >/dev/null 2>&1 || true

  if [[ "$rust_target" == *"-linux-"* ]] && command -v cargo-zigbuild >/dev/null 2>&1; then
    cargo zigbuild --release --target "$zig_target"
  elif command -v cross >/dev/null 2>&1 && [[ "$rust_target" != "$(rustc -vV | awk '/^host:/ {print $2}')" ]]; then
    cross build --release --target "$rust_target"
  else
    cargo build --release --target "$rust_target"
  fi

  local bin_ext=""
  if [[ "$rust_target" == *"-windows-"* ]]; then
    bin_ext=".exe"
  fi

  cp "target/${rust_target}/release/oic${bin_ext}" "${DIST_DIR}/${out_name}"
  if [[ -z "$bin_ext" ]]; then
    chmod +x "${DIST_DIR}/${out_name}"
  fi
  echo "    Saved -> ${DIST_DIR}/${out_name}" >&2
}

if [[ "$MODE" == "native" ]]; then
  HOST_TRIPLE="$(rustc -vV | awk '/^host:/ {print $2}')"
  build_target "$HOST_TRIPLE" "$HOST_TRIPLE"
elif [[ "$MODE" == "single" ]]; then
  build_target "$SINGLE_TARGET" "$SINGLE_TARGET"
else
  # All 8 canonical targets (glibc pinned to >= 2.17 when cargo-zigbuild is available)
  build_target "x86_64-unknown-linux-gnu"   "x86_64-unknown-linux-gnu.2.17"
  build_target "aarch64-unknown-linux-gnu"  "aarch64-unknown-linux-gnu.2.17"
  build_target "x86_64-unknown-linux-musl"  "x86_64-unknown-linux-musl"
  build_target "aarch64-unknown-linux-musl" "aarch64-unknown-linux-musl"
  build_target "x86_64-apple-darwin"        "x86_64-apple-darwin"
  build_target "aarch64-apple-darwin"       "aarch64-apple-darwin"
  build_target "x86_64-pc-windows-msvc"     "x86_64-pc-windows-msvc"
  build_target "aarch64-pc-windows-msvc"    "aarch64-pc-windows-msvc"
fi

# Generate SHA-256 checksum manifest
(
  cd "$DIST_DIR"
  rm -f SHA256SUMS
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum oic-* > SHA256SUMS
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 oic-* > SHA256SUMS
  fi
)

echo "==> Build complete. Artifacts in ${DIST_DIR}:" >&2
ls -lh "$DIST_DIR" >&2
