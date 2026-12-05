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
  SHADER_REPLACE_DIR=/path/to/dir      Precompiled shader-replace dir when dxc is unavailable
  DXC=/path/to/dxc                     Explicit DXC compiler path
  PROFILE=release|diag                 Build profile (default: release)
EOF
}

PROFILE="${PROFILE:-release}"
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
    [ -d "$MSVC_SDK" ] && (cd "$MSVC_SDK" && pwd)
    return 0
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

SDK="$(find_sdk || true)"
if [ -z "$SDK" ] || [ ! -d "$SDK" ]; then
  echo "error: could not find MSVC/Windows SDK sysroot. Set MSVC_SDK=/path/to/msvc (e.g. xwin)." >&2
  exit 1
fi

TARGET_DIR="${CARGO_TARGET_DIR:-$HERE/target}"
export CARGO_TARGET_DIR="$TARGET_DIR"
SHADER_OUT="$HERE/target/shader-replace"

# Seed precompiled replacement shaders when native dxc is not installed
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
  elif [ ! -d "$SHADER_OUT" ] || ! ls "$SHADER_OUT"/*.dxil >/dev/null 2>&1; then
    echo "error: dxc is not installed and no precompiled shader-replace directory was found." >&2
    echo "Set DXC=/path/to/dxc or SHADER_REPLACE_DIR=/path/to/shader-replace." >&2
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
