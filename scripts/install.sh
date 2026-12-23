#!/usr/bin/env sh
set -eu

REPO="${OIC_GITHUB_REPO:-OpenIC-Lab/oic}"
INSTALL_DIR="${OIC_INSTALL_DIR:-$HOME/.local/bin}"
VERSION_REQ="${OIC_VERSION:-latest}"
DOWNLOAD_SOURCE="${OIC_DOWNLOAD_SOURCE:-auto}"
NPM_REGISTRY="${OIC_NPM_REGISTRY:-https://registry.npmmirror.com}"
NPM_CDN_BASE="${OIC_NPM_CDN_BASE:-https://cdn.jsdelivr.net/npm}"
API_HOST="${OIC_API_HOST:-https://api.openic.tech}"

NPM_REGISTRY="${NPM_REGISTRY%/}"
NPM_CDN_BASE="${NPM_CDN_BASE%/}"
API_HOST="${API_HOST%/}"

OS="$(uname -s)"
ARCH_RAW="$(uname -m)"

case "$ARCH_RAW" in
  x86_64|amd64)
    ARCH="x86_64"
    NPM_ARCH="x64"
    ;;
  aarch64|arm64)
    ARCH="aarch64"
    NPM_ARCH="arm64"
    ;;
  *)
    echo "oic-install: unsupported architecture: $ARCH_RAW" >&2
    exit 1
    ;;
esac

case "$OS" in
  Darwin)
    ASSET="oic-darwin-${ARCH}"
    NPM_PKG_SHORT="oic-darwin-${NPM_ARCH}"
    ;;
  Linux)
    LIBC="musl"
    if command -v ldd >/dev/null 2>&1; then
      if ldd --version 2>&1 | grep -qi "glibc\|gnu libc"; then
        LIBC="gnu"
      fi
    fi
    ASSET="oic-linux-${ARCH}-${LIBC}"
    NPM_PKG_SHORT="oic-linux-${NPM_ARCH}-${LIBC}"
    ;;
  *)
    echo "oic-install: unsupported OS: $OS (use install.ps1 on Windows)" >&2
    exit 1
    ;;
esac

NPM_PKG="@openic/${NPM_PKG_SHORT}"
MAIN_NPM_PKG="@openic/oic"

mkdir -p "$INSTALL_DIR"
TMP_DIR="$(mktemp -d "${INSTALL_DIR}/.oic.install.XXXXXX")"
trap 'rm -rf "$TMP_DIR"' EXIT

json_extract_str() {
  # Extract first JSON string value for key "$1" from stdin (POSIX sed/tr, no jq/node required).
  key="$1"
  tr -d '\r\n' | sed -n "s/.*\"${key}\"[[:space:]]*:[[:space:]]*\"\([^\"]*\)\".*/\1/p"
}

semver_gt() {
  # Returns 0 if semver $1 > $2 (numeric X.Y.Z core comparison).
  v1="$(printf '%s' "$1" | sed 's/^v//; s/[-+].*$//')"
  v2="$(printf '%s' "$2" | sed 's/^v//; s/[-+].*$//')"
  [ -n "$v1" ] && [ -n "$v2" ] || return 1
  awk -v a="$v1" -v b="$v2" '
    BEGIN {
      na = split(a, pa, "."); nb = split(b, pb, ".");
      for (i = 1; i <= 3; i++) {
        va = (i <= na) ? pa[i] + 0 : 0;
        vb = (i <= nb) ? pb[i] + 0 : 0;
        if (va != vb) exit (va > vb ? 0 : 1);
      }
      exit 1;
    }
  '
}

sha256_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print tolower($1)}'
  else
    echo ""
  fi
}

sha1_file() {
  if command -v sha1sum >/dev/null 2>&1; then
    sha1sum "$1" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 1 "$1" | awk '{print tolower($1)}'
  else
    echo ""
  fi
}

smoke_test_candidate() {
  bin="$1"
  chmod +x "$bin"
  out="$(OIC_AUTO_UPDATED=1 "$bin" --version 2>/dev/null || true)"
  case "$out" in
    "oic "*) return 0 ;;
    *)
      echo "oic-install: downloaded binary failed --version check (output: ${out:-<empty>})" >&2
      return 1
      ;;
  esac
}

verify_sha256sums() {
  bin="$1"
  sums_file="$2"
  expected="$(awk -v f="$ASSET" '{gsub(/^\*/, "", $2); if ($2 == f || $2 ~ "/" f "$") { print tolower($1); exit }}' "$sums_file")"
  if [ -z "$expected" ]; then
    return 0
  fi
  actual="$(sha256_file "$bin")"
  if [ -n "$actual" ] && [ "$actual" != "$expected" ]; then
    echo "oic-install: SHA-256 verification failed for ${ASSET} (expected ${expected}, got ${actual})" >&2
    return 1
  fi
  return 0
}

resolve_version() {
  if [ "$VERSION_REQ" != "latest" ]; then
    printf '%s' "${VERSION_REQ#v}"
    return 0
  fi

  api_ver=""
  if api_json="$(curl -fsSL --connect-timeout 5 --max-time 8 "${API_HOST}/oic/version" 2>/dev/null)"; then
    api_ver="$(printf '%s' "$api_json" | json_extract_str "latest")"
    api_ver="${api_ver#v}"
  fi

  mirror_ver=""
  if mirror_json="$(curl -fsSL --connect-timeout 5 --max-time 8 "${NPM_REGISTRY}/${NPM_PKG}/latest" 2>/dev/null)"; then
    mirror_ver="$(printf '%s' "$mirror_json" | json_extract_str "version")"
    mirror_ver="${mirror_ver#v}"
  fi

  if [ -n "$api_ver" ] && [ -n "$mirror_ver" ]; then
    if semver_gt "$api_ver" "$mirror_ver"; then
      printf '%s' "$api_ver"
    else
      printf '%s' "$mirror_ver"
    fi
  elif [ -n "$mirror_ver" ]; then
    printf '%s' "$mirror_ver"
  elif [ -n "$api_ver" ]; then
    printf '%s' "$api_ver"
  else
    printf '%s' "latest"
  fi
}

try_npmmirror() {
  ver="$1"
  out_bin="$2"

  if ! command -v tar >/dev/null 2>&1; then
    return 1
  fi

  meta_url="${NPM_REGISTRY}/${NPM_PKG}/${ver}"
  meta_json="$(curl -fsSL --connect-timeout 6 --max-time 12 "$meta_url" 2>/dev/null || true)"
  if [ -z "$meta_json" ]; then
    return 1
  fi

  resolved_ver="$(printf '%s' "$meta_json" | json_extract_str "version")"
  [ -n "$resolved_ver" ] || return 1
  tarball_url="$(printf '%s' "$meta_json" | json_extract_str "tarball")"
  if [ -z "$tarball_url" ]; then
    tarball_url="${NPM_REGISTRY}/${NPM_PKG}/-/${NPM_PKG_SHORT}-${resolved_ver}.tgz"
  fi
  expected_shasum="$(printf '%s' "$meta_json" | json_extract_str "shasum" | tr 'A-F' 'a-f')"

  tgz_path="${TMP_DIR}/pkg.tgz"
  extract_dir="${TMP_DIR}/extract"
  rm -rf "$tgz_path" "$extract_dir"
  mkdir -p "$extract_dir"

  echo "Downloading ${NPM_PKG}@${resolved_ver} via npmmirror CDN (${tarball_url}) ..." >&2
  curl -fsSL --connect-timeout 8 --max-time 60 "$tarball_url" -o "$tgz_path" || return 1

  if [ -n "$expected_shasum" ]; then
    actual_shasum="$(sha1_file "$tgz_path")"
    if [ -n "$actual_shasum" ] && [ "$actual_shasum" != "$expected_shasum" ]; then
      echo "oic-install: npmmirror tarball SHA-1 mismatch (expected ${expected_shasum}, got ${actual_shasum})" >&2
      return 1
    fi
  fi

  tar -xzf "$tgz_path" -C "$extract_dir" "package/bin/oic" 2>/dev/null || return 1
  [ -f "${extract_dir}/package/bin/oic" ] || return 1
  cp "${extract_dir}/package/bin/oic" "$out_bin"
  smoke_test_candidate "$out_bin" || return 1
  INSTALLED_SOURCE="npmmirror CDN (${NPM_PKG}@${resolved_ver})"
  return 0
}

try_jsdelivr() {
  ver="$1"
  out_bin="$2"

  tag_ver="$ver"
  [ -n "$tag_ver" ] || tag_ver="latest"
  bin_url="${NPM_CDN_BASE}/${NPM_PKG}@${tag_ver}/bin/oic"
  sums_url="${NPM_CDN_BASE}/${MAIN_NPM_PKG}@${tag_ver}/SHA256SUMS"
  sums_file="${TMP_DIR}/SHA256SUMS.jsdelivr"

  echo "Downloading ${NPM_PKG}@${tag_ver} via jsDelivr npm CDN (${bin_url}) ..." >&2
  curl -fsSL --connect-timeout 8 --max-time 60 "$bin_url" -o "$out_bin" || return 1

  if curl -fsSL --connect-timeout 5 --max-time 10 "$sums_url" -o "$sums_file" 2>/dev/null; then
    verify_sha256sums "$out_bin" "$sums_file" || return 1
  fi

  smoke_test_candidate "$out_bin" || return 1
  INSTALLED_SOURCE="jsDelivr npm CDN (${NPM_PKG}@${tag_ver})"
  return 0
}

try_github() {
  ver="$1"
  out_bin="$2"

  if [ "$ver" = "latest" ]; then
    base_url="https://github.com/${REPO}/releases/latest/download"
  else
    base_url="https://github.com/${REPO}/releases/download/v${ver#v}"
  fi
  bin_url="${base_url}/${ASSET}"
  sums_url="${base_url}/SHA256SUMS"
  sums_file="${TMP_DIR}/SHA256SUMS.github"

  echo "Downloading ${bin_url} ..." >&2
  curl -fsSL --connect-timeout 8 --max-time 60 "$bin_url" -o "$out_bin" || return 1

  if curl -fsSL --connect-timeout 6 --max-time 15 "$sums_url" -o "$sums_file" 2>/dev/null; then
    verify_sha256sums "$out_bin" "$sums_file" || return 1
  fi

  smoke_test_candidate "$out_bin" || return 1
  INSTALLED_SOURCE="GitHub Releases (${ASSET})"
  return 0
}

TARGET_VER="$(resolve_version)"
TMP_BIN="${TMP_DIR}/oic"
INSTALLED_SOURCE=""

case "$DOWNLOAD_SOURCE" in
  npmmirror)
    try_npmmirror "$TARGET_VER" "$TMP_BIN" || {
      if [ "$VERSION_REQ" = "latest" ] && [ "$TARGET_VER" != "latest" ]; then
        try_npmmirror "latest" "$TMP_BIN"
      else
        false
      fi
    }
    ;;
  jsdelivr)
    try_jsdelivr "$TARGET_VER" "$TMP_BIN"
    ;;
  github)
    try_github "$TARGET_VER" "$TMP_BIN"
    ;;
  auto|"")
    if ! try_npmmirror "$TARGET_VER" "$TMP_BIN"; then
      if ! try_jsdelivr "$TARGET_VER" "$TMP_BIN"; then
        if ! try_github "$TARGET_VER" "$TMP_BIN"; then
          if [ "$VERSION_REQ" = "latest" ] && [ "$TARGET_VER" != "latest" ]; then
            try_npmmirror "latest" "$TMP_BIN" || try_jsdelivr "latest" "$TMP_BIN" || {
              echo "oic-install: failed to download oic from npmmirror CDN, jsDelivr CDN, and GitHub Releases." >&2
              echo "oic-install: if npm is installed, try: npm i -g @openic/oic --registry=https://registry.npmmirror.com" >&2
              exit 1
            }
          else
            echo "oic-install: failed to download oic v${TARGET_VER} from npmmirror CDN, jsDelivr CDN, and GitHub Releases." >&2
            echo "oic-install: if npm is installed, try: npm i -g @openic/oic --registry=https://registry.npmmirror.com" >&2
            exit 1
          fi
        fi
      fi
    fi
    ;;
  *)
    echo "oic-install: unknown OIC_DOWNLOAD_SOURCE='${DOWNLOAD_SOURCE}' (expected: auto, npmmirror, jsdelivr, github)" >&2
    exit 1
    ;;
esac

chmod +x "$TMP_BIN"
mv -f "$TMP_BIN" "${INSTALL_DIR}/oic"

# Best-effort sync of user-global OpenIC Agent Skill (~/.agents/skills/openic/SKILL.md)
# so AI Agents in any folder immediately know `oic schematic` and `oic design`.
"${INSTALL_DIR}/oic" agent setup --global --quiet >/dev/null 2>&1 || true

echo "Installed oic -> ${INSTALL_DIR}/oic (via ${INSTALLED_SOURCE})" >&2
echo "Ensure ${INSTALL_DIR} is in your PATH, then run: oic version" >&2
