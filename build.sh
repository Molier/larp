#!/usr/bin/env bash
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

usage() {
  cat <<'EOF' >&2
Usage:
  ./build.sh [--diag] [--deploy /path/to/larp/bin]

Cross-compiles larp.exe for x86_64-pc-windows-msvc from Linux using
clang-cl, lld-link, llvm-lib, and a Windows/MSVC SDK sysroot.

Environment variables:
  MSVC_SDK=/path/to/msvc               Path to MSVC + Windows SDK sysroot
  MSVC_SDK_FETCH=0                     Disable automatic SDK download (default: 1)
  XWIN=/path/to/xwin                   Use an existing xwin binary
  XWIN_VERSION=0.10.0                  xwin release to download
  XWIN_CACHE_DIR=/path/to/cache        xwin download/cache directory
  SHADER_REPLACE_DIR=/path/to/dir      Precompiled shader-replace dir when dxc is unavailable
  DXC=/path/to/dxc                     Explicit DXC compiler path
  DXC_FETCH=0                          Disable automatic DXC download (default: 1)
  DXC_DIR=/path/to/dxc                 Directory for downloaded DXC (default: ./deps/dxc)
  PROFILE=release|diag                 Build profile (default: release)
EOF
}

PROFILE="${PROFILE:-release}"
XWIN_VERSION="${XWIN_VERSION:-0.10.0}"
DXC_DIR="${DXC_DIR:-$HERE/deps/dxc}"
DEPLOY_DIR=""

while [ $# -gt 0 ]; do
  case "$1" in
    --diag)
      PROFILE="diag"
      shift
      ;;
    --deploy)
      [ $# -ge 2 ] || { echo "error: --deploy requires a directory path" >&2; exit 1; }
      DEPLOY_DIR="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage
      exit 1
      ;;
  esac
done

for tool in cargo clang-cl lld-link llvm-lib; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    echo "error: required build tool '$tool' not found in PATH" >&2
    exit 1
  fi
done

find_sdk() {
  if [ -n "${MSVC_SDK:-}" ]; then
    if [ -d "$MSVC_SDK" ]; then
      (cd "$MSVC_SDK" && pwd)
      return 0
    fi
    return 1
  fi
  for cand in \
    "$HERE/deps/msvc" \
    "$HERE/../deps/msvc" \
    "$HERE/../../deps/msvc"; do
    if [ -d "$cand/crt" ] || [ -d "$cand/VC" ] || [ -d "$cand/sdk" ]; then
      (cd "$cand" && pwd)
      return 0
    fi
  done
  return 1
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    return 1
  fi
}

download() {
  local url="$1" out="$2" part="$2.part.$$"
  mkdir -p "$(dirname "$out")"
  rm -f "$part"
  if command -v curl >/dev/null 2>&1; then
    curl -fL --retry 3 --connect-timeout 20 -o "$part" "$url" || { rm -f "$part"; return 1; }
  elif command -v wget >/dev/null 2>&1; then
    wget -O "$part" "$url" || { rm -f "$part"; return 1; }
  else
    echo "error: curl or wget is required to fetch the MSVC/Windows SDK" >&2
    return 1
  fi
  mv "$part" "$out"
}

fetch_sdk() {
  if [ "${MSVC_SDK_FETCH:-1}" = "0" ]; then
    return 1
  fi
  if ! command -v tar >/dev/null 2>&1; then
    echo "error: tar is required to unpack xwin" >&2
    return 1
  fi

  local arch xwin_arch want url archive actual xwin_bin out tmp
  arch="$(uname -m)"
  case "$arch" in
    x86_64|amd64)
      xwin_arch="x86_64-unknown-linux-musl"
      want="${XWIN_SHA256:-d870eb4b2f390878af6da1ccd3cf321d22fcb72720984853b4be732ae597fc88}"
      ;;
    aarch64|arm64)
      xwin_arch="aarch64-unknown-linux-musl"
      want="${XWIN_SHA256:-6d56d28537a86f37aa3d041318898f25ee3100c6b6ec332ad873c28faf37be23}"
      ;;
    *)
      echo "error: no xwin build for '$arch'; set MSVC_SDK=/path/to/msvc" >&2
      return 1
      ;;
  esac

  XWIN_CACHE_DIR="${XWIN_CACHE_DIR:-$HERE/cache/xwin}"
  mkdir -p "$XWIN_CACHE_DIR/bin" "$XWIN_CACHE_DIR/downloads"

  xwin_bin="${XWIN:-$XWIN_CACHE_DIR/bin/xwin}"
  if [ ! -x "$xwin_bin" ]; then
    archive="$XWIN_CACHE_DIR/downloads/xwin-$XWIN_VERSION-$xwin_arch.tar.gz"
    url="https://github.com/Jake-Shadle/xwin/releases/download/$XWIN_VERSION/xwin-$XWIN_VERSION-$xwin_arch.tar.gz"
    if [ ! -f "$archive" ] || [ "$(sha256_of "$archive" 2>/dev/null || true)" != "$want" ]; then
      echo "Downloading xwin $XWIN_VERSION ($xwin_arch)..." >&2
      download "$url" "$archive" || {
        echo "error: failed to download $url" >&2
        return 1
      }
    fi
    actual="$(sha256_of "$archive" 2>/dev/null || true)"
    if [ "$actual" != "$want" ]; then
      rm -f "$archive"
      echo "error: xwin archive checksum mismatch (expected $want, got ${actual:-none})" >&2
      return 1
    fi
    echo "Extracting xwin..." >&2
    rm -rf "$XWIN_CACHE_DIR/bin"
    mkdir -p "$XWIN_CACHE_DIR/bin"
    tar -xzf "$archive" -C "$XWIN_CACHE_DIR/bin" --strip-components=1 || return 1
    xwin_bin="$XWIN_CACHE_DIR/bin/xwin"
  fi

  out="$HERE/deps/msvc"
  tmp="$HERE/deps/.msvc.partial.$$"
  mkdir -p "$HERE/deps"
  rm -rf "$tmp"
  echo "Fetching MSVC + Windows SDK into $out (first run downloads several hundred MB)..." >&2
  if ! "$xwin_bin" --accept-license \
      --cache-dir "$XWIN_CACHE_DIR/downloads" \
      splat --use-winsysroot-style --preserve-ms-arch-notation \
      --output "$tmp"; then
    rm -rf "$tmp"
    echo "error: xwin failed to prepare the MSVC/Windows SDK" >&2
    return 1
  fi
  rm -rf "$out"
  mv "$tmp" "$out"
}

fetch_dxc() {
  if [ "${DXC_FETCH:-1}" = "0" ]; then
    return 1
  fi
  if ! command -v tar >/dev/null 2>&1; then
    echo "error: tar is required to unpack DXC" >&2
    return 1
  fi

  local arch url sha asset archive actual dxc_bin
  arch="$(uname -m)"
  case "$arch" in
    x86_64|amd64) ;;
    *)
      echo "error: no prebuilt Linux DXC for '$arch'; set DXC=/path/to/dxc" >&2
      return 1
      ;;
  esac

  dxc_bin="$DXC_DIR/bin/dxc"
  if [ -x "$dxc_bin" ] && [ -f "$DXC_DIR/lib/libdxcompiler.so" ]; then
    printf '%s\n' "$dxc_bin"
    return 0
  fi

  asset="${DXC_ASSET:-linux_dxc_2026_11_25.x86_x64.tar.gz}"
  sha="${DXC_SHA256:-71ee050836a94a9086dd8dfae37c7aa82e7bec55743f4601c3c38d6fb648f005}"
  url="${DXC_URL:-https://github.com/microsoft/DirectXShaderCompiler/releases/download/v1.10.2611/$asset}"
  archive="$HERE/cache/dxc/$asset"

  if [ ! -f "$archive" ] || [ "$(sha256_of "$archive" 2>/dev/null || true)" != "$sha" ]; then
    echo "Downloading DXC 1.10.2611..." >&2
    download "$url" "$archive" || {
      echo "error: failed to download $url" >&2
      return 1
    }
  fi
  actual="$(sha256_of "$archive" 2>/dev/null || true)"
  if [ "$actual" != "$sha" ]; then
    rm -f "$archive"
    echo "error: DXC archive checksum mismatch (expected $sha, got ${actual:-none})" >&2
    return 1
  fi

  echo "Extracting DXC into $DXC_DIR..." >&2
  rm -rf "$DXC_DIR"
  mkdir -p "$DXC_DIR"
  if ! tar -xzf "$archive" -C "$DXC_DIR"; then
    rm -rf "$DXC_DIR"
    echo "error: failed to unpack DXC" >&2
    return 1
  fi
  if [ ! -x "$dxc_bin" ] || [ ! -f "$DXC_DIR/lib/libdxcompiler.so" ]; then
    rm -rf "$DXC_DIR"
    echo "error: downloaded DXC is incomplete (missing bin/dxc or lib/libdxcompiler.so)" >&2
    return 1
  fi
  printf '%s\n' "$dxc_bin"
}

SDK="$(find_sdk || true)"
if [ -z "$SDK" ]; then
  if fetch_sdk; then
    SDK="$(find_sdk || true)"
  fi
fi
if [ -z "$SDK" ] || [ ! -d "$SDK" ]; then
  echo "error: could not find MSVC/Windows SDK sysroot. Set MSVC_SDK=/path/to/msvc, or allow automatic fetch with MSVC_SDK_FETCH=1." >&2
  exit 1
fi

TARGET_DIR="${CARGO_TARGET_DIR:-$HERE/target}"
export CARGO_TARGET_DIR="$TARGET_DIR"
SHADER_OUT="$HERE/target/shader-replace"

# Use an existing dxc when available; otherwise seed precompiled replacement
# shaders, and only download DXC when neither is available.
# (apps/larp/build.rs reads $HERE/target/shader-replace regardless of CARGO_TARGET_DIR)
if [ -z "${DXC:-}" ] && ! command -v dxc >/dev/null 2>&1; then
  SHADERS_SRC=""
  for cand in \
    "${SHADER_REPLACE_DIR:-}" \
    "$HERE/shader-replace" \
    "$HERE/../bin/shader-replace"; do
    if [ -n "$cand" ] && [ -d "$cand" ] && ls "$cand"/*.dxil >/dev/null 2>&1; then
      SHADERS_SRC="$cand"
      break
    fi
  done
  HLSL_DIRTY=0
  if command -v git >/dev/null 2>&1 && git -C "$HERE" rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    if [ -n "$(git -C "$HERE" status --porcelain -- shaders/replace 2>/dev/null || true)" ]; then
      HLSL_DIRTY=1
    fi
  fi
  if [ -n "$SHADERS_SRC" ]; then
    mkdir -p "$SHADER_OUT"
    NEWEST_HLSL=""
    if [ "$HLSL_DIRTY" -eq 0 ] && [ -d "$HERE/shaders/replace" ]; then
      NEWEST_HLSL="$(find "$HERE/shaders/replace" -type f -printf '%T@ %p\n' 2>/dev/null | sort -nr | head -n 1 | cut -d' ' -f2- || true)"
    fi
    shopt -s nullglob
    for f in "$SHADERS_SRC"/*; do
      [ -f "$f" ] || continue
      dst="$SHADER_OUT/$(basename "$f")"
      if [ ! -f "$dst" ] || ! cmp -s "$f" "$dst"; then
        cp "$f" "$dst"
      fi
      # Fresh git checkouts give shaders/replace/*.hlsl newer mtimes than precompiled
      # .dxil files; only refresh timestamps when shaders/replace is clean and newer.
      if [ "$HLSL_DIRTY" -eq 0 ] && [ -n "$NEWEST_HLSL" ] && [ "$NEWEST_HLSL" -nt "$dst" ]; then
        touch "$dst"
      fi
    done
    shopt -u nullglob
    if [ "$HLSL_DIRTY" -eq 1 ]; then
      echo "warning: shaders/replace has local edits and dxc is unavailable; install dxc to recompile modified shaders" >&2
    fi
  elif [ -d "$SHADER_OUT" ] && ls "$SHADER_OUT"/*.dxil >/dev/null 2>&1; then
    : # Existing compiled shaders are already present.
  elif FETCHED_DXC="$(fetch_dxc)"; then
    DXC="$FETCHED_DXC"
    export DXC
    echo "Using DXC: $DXC" >&2
  else
    echo "error: dxc is not installed, could not be downloaded, and no precompiled shader-replace directory was found." >&2
    echo "Set DXC=/path/to/dxc, SHADER_REPLACE_DIR=/path/to/shader-replace, or allow automatic fetch with DXC_FETCH=1." >&2
    exit 1
  fi
fi

unset RUSTFLAGS
export CARGO_BUILD_TARGET=x86_64-pc-windows-msvc
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=lld-link
export CC_x86_64_pc_windows_msvc=clang-cl
export CXX_x86_64_pc_windows_msvc=clang-cl
export AR_x86_64_pc_windows_msvc=llvm-lib
export CC_SHELL_ESCAPED_FLAGS=1
printf -v SDK_Q '%q' "/winsysroot$SDK"
export CFLAGS_x86_64_pc_windows_msvc="--target=x86_64-pc-windows-msvc -Wno-unused-command-line-argument -fuse-ld=lld-link $SDK_Q"
export CXXFLAGS_x86_64_pc_windows_msvc="$CFLAGS_x86_64_pc_windows_msvc"

SDK_TOML="${SDK//\\/\\\\}"
SDK_TOML="${SDK_TOML//\"/\\\"}"

cd "$HERE"
CARGO_ARGS=(
  build --locked -p larp
  --config "target.x86_64-pc-windows-msvc.rustflags=[\"-C\", \"target-cpu=x86-64-v3\", \"-Clink-arg=/winsysroot:${SDK_TOML}\"]"
)
case "$PROFILE" in
  release)
    CARGO_ARGS+=(--release)
    OUT_BIN="$TARGET_DIR/x86_64-pc-windows-msvc/release/larp.exe"
    ;;
  diag)
    CARGO_ARGS+=(--profile diag --features diagnostics)
    OUT_BIN="$TARGET_DIR/x86_64-pc-windows-msvc/diag/larp.exe"
    ;;
  *)
    echo "error: unknown PROFILE='$PROFILE' (expected release or diag)" >&2
    exit 1
    ;;
esac

echo "Building larp.exe (profile=$PROFILE, sdk=$SDK) ..."
cargo "${CARGO_ARGS[@]}"

if [ ! -f "$OUT_BIN" ]; then
  echo "error: expected output binary not found at $OUT_BIN" >&2
  exit 1
fi

echo "Built: $OUT_BIN ($(du -h "$OUT_BIN" | cut -f1))"

if [ -n "$DEPLOY_DIR" ]; then
  mkdir -p "$DEPLOY_DIR"
  install -m 0755 "$OUT_BIN" "$DEPLOY_DIR/larp.exe"
  echo "Deployed to: $DEPLOY_DIR/larp.exe"
fi
