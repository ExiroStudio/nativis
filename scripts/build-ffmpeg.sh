#!/usr/bin/env bash
set -euo pipefail

# Build minimal LGPL-2.1-or-later FFmpeg + static dav1d for Nativis release and CI builds.
#
# Usage:
#   scripts/build-ffmpeg.sh [OPTIONS]
#
# Options:
#   --target <linux|windows>   Target platform (default: auto-detected from uname -s)
#   --prefix <dir>             Install prefix (default: target/ffmpeg-install)
#   --work-dir <dir>           Source & build scratch dir (default: target/ffmpeg-build)
#   --sources-out <dir>        Write pinned source tarballs + manifest for release publishing
#   --sources-only             Fetch, verify commits, write --sources-out, and exit without building
#   -h, --help                 Show this help

FFMPEG_REPO="https://github.com/FFmpeg/FFmpeg.git"
FFMPEG_VERSION="n9.1"
FFMPEG_COMMIT="74e4393595cf2b5857f0da925c4e0dd74ea306e5"

DAV1D_REPO="https://code.videolan.org/videolan/dav1d.git"
DAV1D_VERSION="1.6.0"
DAV1D_COMMIT="fea5342874fecce9020b0580073962b1e4999b15"

TARGET=""
PREFIX=""
WORK_DIR=""
SOURCES_OUT=""
SOURCES_ONLY=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --target)
      TARGET="$2"
      shift 2
      ;;
    --prefix)
      PREFIX="$2"
      shift 2
      ;;
    --work-dir)
      WORK_DIR="$2"
      shift 2
      ;;
    --sources-out)
      SOURCES_OUT="$2"
      shift 2
      ;;
    --sources-only)
      SOURCES_ONLY=1
      shift
      ;;
    -h|--help)
      sed -n '2,18p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

if [[ -z "$TARGET" ]]; then
  case "$(uname -s)" in
    Linux*) TARGET="linux" ;;
    MINGW*|MSYS*|CYGWIN*) TARGET="windows" ;;
    *)
      echo "Unsupported host OS '$(uname -s)'; pass --target linux|windows" >&2
      exit 1
      ;;
  esac
fi

if [[ "$TARGET" != "linux" && "$TARGET" != "windows" ]]; then
  echo "Invalid --target '$TARGET' (expected linux or windows)" >&2
  exit 1
fi

WORK_DIR="${WORK_DIR:-$REPO_ROOT/target/ffmpeg-build-$TARGET}"
PREFIX="${PREFIX:-$REPO_ROOT/target/ffmpeg-install-$TARGET}"

mkdir -p "$WORK_DIR" "$PREFIX"
WORK_DIR="$(cd "$WORK_DIR" && pwd)"
PREFIX="$(cd "$PREFIX" && pwd)"

# Convert Windows-style MSYS paths when running under MSYS2/Git Bash
to_native_path() {
  if command -v cygpath >/dev/null 2>&1; then
    cygpath -m "$1"
  else
    printf '%s\n' "$1"
  fi
}

PREFIX_NATIVE="$(to_native_path "$PREFIX")"

fetch_pinned_repo() {
  local name="$1"
  local repo="$2"
  local ref="$3"
  local commit="$4"
  local dest="$5"

  if [[ -d "$dest/.git" ]]; then
    local head
    head="$(git -C "$dest" rev-parse HEAD 2>/dev/null || true)"
    if [[ "$head" == "$commit" ]]; then
      echo "[$name] Reusing verified checkout at $commit"
      return 0
    fi
    rm -rf "$dest"
  fi

  echo "[$name] Cloning $repo ($ref @ $commit)..."
  git clone --depth 1 --branch "$ref" "$repo" "$dest"
  local actual
  actual="$(git -C "$dest" rev-parse HEAD)"
  if [[ "$actual" != "$commit" ]]; then
    echo "[$name] ERROR: commit mismatch! Expected $commit, got $actual" >&2
    exit 1
  fi
  echo "[$name] Verified commit $actual"
}

DAV1D_SRC="$WORK_DIR/dav1d-src"
FFMPEG_SRC="$WORK_DIR/ffmpeg-src"

fetch_pinned_repo "dav1d" "$DAV1D_REPO" "$DAV1D_VERSION" "$DAV1D_COMMIT" "$DAV1D_SRC"
fetch_pinned_repo "ffmpeg" "$FFMPEG_REPO" "$FFMPEG_VERSION" "$FFMPEG_COMMIT" "$FFMPEG_SRC"

if [[ -n "$SOURCES_OUT" ]]; then
  mkdir -p "$SOURCES_OUT"
  SOURCES_OUT="$(cd "$SOURCES_OUT" && pwd)"
  dav1d_tar="dav1d-${DAV1D_VERSION}-${DAV1D_COMMIT:0:12}-src.tar.gz"
  ffmpeg_tar="ffmpeg-${FFMPEG_VERSION}-${FFMPEG_COMMIT:0:12}-src.tar.gz"
  echo "[sources] Exporting $dav1d_tar and $ffmpeg_tar..."
  git -C "$DAV1D_SRC" archive --format=tar.gz --prefix="dav1d-${DAV1D_VERSION}/" "$DAV1D_COMMIT" -o "$SOURCES_OUT/$dav1d_tar"
  git -C "$FFMPEG_SRC" archive --format=tar.gz --prefix="ffmpeg-${FFMPEG_VERSION}/" "$FFMPEG_COMMIT" -o "$SOURCES_OUT/$ffmpeg_tar"
  cat > "$SOURCES_OUT/FFMPEG_SOURCES.txt" <<EOF
Nativis Minimal LGPL-2.1 FFmpeg + dav1d Source Manifest
=======================================================
Build script: scripts/build-ffmpeg.sh
FFmpeg repo:  $FFMPEG_REPO
FFmpeg tag:   $FFMPEG_VERSION
FFmpeg SHA:   $FFMPEG_COMMIT
dav1d repo:   $DAV1D_REPO
dav1d tag:    $DAV1D_VERSION
dav1d SHA:    $DAV1D_COMMIT

To rebuild on Linux (and relink nativis against a custom FFmpeg):
  bash scripts/build-ffmpeg.sh --target linux --prefix /path/to/ffmpeg-prefix
  PKG_CONFIG_PATH="/path/to/ffmpeg-prefix/lib/pkgconfig" \\
    cargo build --release --bin nativis --target x86_64-unknown-linux-gnu --features nativis-plugin-video/bundle-ffmpeg,nativis-plugin-video/vaapi
EOF
  (
    cd "$SOURCES_OUT"
    sha256sum "$dav1d_tar" "$ffmpeg_tar" > FFMPEG_SOURCES.sha256
  )
fi

if [[ "$SOURCES_ONLY" -eq 1 ]]; then
  echo "[sources-only] Done."
  exit 0
fi

# Determine parallelism
JOBS="$(nproc 2>/dev/null || echo 4)"

# ---------------------------------------------------------------------------
# 1. Build static dav1d (BSD-2-Clause)
# ---------------------------------------------------------------------------
DAV1D_BUILD="$WORK_DIR/dav1d-build"
rm -rf "$DAV1D_BUILD"

echo "[dav1d] Configuring static library..."
meson setup "$DAV1D_BUILD" "$DAV1D_SRC" \
  --prefix="$PREFIX_NATIVE" \
  --libdir=lib \
  --buildtype=release \
  --default-library=static \
  -Denable_tools=false \
  -Denable_tests=false \
  -Denable_examples=false \
  -Denable_asm=true

echo "[dav1d] Building and installing..."
ninja -C "$DAV1D_BUILD" -j"$JOBS"
ninja -C "$DAV1D_BUILD" install

# ---------------------------------------------------------------------------
# 2. Build minimal LGPL-2.1-or-later FFmpeg
# ---------------------------------------------------------------------------
FFMPEG_BUILD="$WORK_DIR/ffmpeg-obj"
rm -rf "$FFMPEG_BUILD"
mkdir -p "$FFMPEG_BUILD"

export PKG_CONFIG_PATH="$PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"

FFMPEG_MARCH="${FFMPEG_MARCH:-x86-64}"
FFMPEG_MTUNE="${FFMPEG_MTUNE:-generic}"

COMMON_FLAGS=(
  "--prefix=$PREFIX_NATIVE"
  "--libdir=$PREFIX_NATIVE/lib"
  --disable-gpl
  --disable-version3
  --disable-nonfree
  --disable-everything
  --disable-programs
  --disable-doc
  --disable-debug
  --disable-autodetect
  --disable-avdevice
  --disable-swresample
  --enable-avutil
  --enable-avcodec
  --enable-avformat
  --enable-avfilter
  --enable-swscale
  --enable-libdav1d
  --enable-decoder=vp8,vp9,av1,libdav1d
  --enable-parser=vp8,vp9,av1
  --enable-demuxer=matroska,mov
  --enable-protocol=file
)

if [[ "$TARGET" == "linux" ]]; then
  TARGET_FLAGS=(
    --enable-static
    --disable-shared
    --enable-pic
    --enable-vaapi
    --enable-hwaccel=vp8_vaapi,vp9_vaapi,av1_vaapi
    --enable-filter=buffer,scale_vaapi,buffersink
    "--extra-cflags=-O2 -march=$FFMPEG_MARCH -mtune=$FFMPEG_MTUNE -fPIC -I$PREFIX_NATIVE/include"
    "--extra-ldflags=-L$PREFIX_NATIVE/lib"
  )
else
  TARGET_FLAGS=(
    --enable-shared
    --disable-static
    --enable-w32threads
    --enable-d3d11va
    --enable-hwaccel=vp9_d3d11va,vp9_d3d11va2,av1_d3d11va,av1_d3d11va2
    "--extra-cflags=-O2 -march=$FFMPEG_MARCH -mtune=$FFMPEG_MTUNE -I$PREFIX_NATIVE/include"
    "--extra-ldflags=-L$PREFIX_NATIVE/lib -static-libgcc"
  )
fi

echo "[ffmpeg] Configuring minimal LGPL-2.1 build for $TARGET..."
(
  cd "$FFMPEG_BUILD"
  "$FFMPEG_SRC/configure" "${COMMON_FLAGS[@]}" "${TARGET_FLAGS[@]}"
)

echo "[ffmpeg] Compiling..."
make -C "$FFMPEG_BUILD" -j"$JOBS"
echo "[ffmpeg] Installing to $PREFIX..."
make -C "$FFMPEG_BUILD" install

# Keep a copy of configure summary / enabled component verification
cp "$FFMPEG_BUILD/config.h" "$PREFIX/ffbuild-config.h"

if [[ "$TARGET" == "windows" ]]; then
  # Ensure MSVC-compatible .lib import libraries (and .def files) exist in $PREFIX/lib/
  mkdir -p "$PREFIX/lib"
  cp -f "$FFMPEG_BUILD"/lib*/*.def "$PREFIX/lib/" 2>/dev/null || true
  if ls "$PREFIX/bin"/*.lib >/dev/null 2>&1; then
    cp -f "$PREFIX/bin"/*.lib "$PREFIX/lib/"
  fi
  for base in avcodec avfilter avformat avutil swscale; do
    if [[ ! -f "$PREFIX/lib/${base}.lib" ]]; then
      def_file="$(find "$PREFIX/lib" "$FFMPEG_BUILD" -name "${base}*.def" | head -n 1 || true)"
      if [[ -n "$def_file" ]] && command -v lib.exe >/dev/null 2>&1; then
        lib.exe /nologo /machine:x64 "/def:$(cygpath -w "$def_file")" "/out:$(cygpath -w "$PREFIX/lib/${base}.lib")"
      elif [[ -n "$def_file" ]] && command -v dlltool >/dev/null 2>&1; then
        dlltool -d "$def_file" -l "$PREFIX/lib/${base}.lib" -D "$(basename "$def_file" .def).dll"
      fi
    fi
  done
fi

# Avoid bindgen failing on optional CUDA header (CUarray) in FFmpeg n9.1 without CUDA SDK
rm -f "$PREFIX/include/libavutil/hwcontext_cuda.h"

echo "[ffmpeg] Inspecting built config.h flags and component lists:"
grep -E '#define CONFIG_(GPL|NONFREE|VERSION3|LIBDAV1D|VAAPI|D3D11VA) ' "$PREFIX/ffbuild-config.h" || true
cat "$FFMPEG_BUILD/libavcodec/codec_list.c" || true
cat "$FFMPEG_BUILD/libavcodec/parser_list.c" || true
cat "$FFMPEG_BUILD/libavformat/demuxer_list.c" || true
cat "$FFMPEG_BUILD/libavfilter/filter_list.c" || true

echo "[ffmpeg] Done! Prefix: $PREFIX"
