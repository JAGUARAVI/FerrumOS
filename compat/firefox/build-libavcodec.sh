#!/bin/sh
# Build the real FFmpeg DSOs Firefox's media utility process dlopens.
#
# Firefox 160's FFmpegRuntimeLinker accepts libavcodec major versions 53..63
# and requires the core API symbols.  FerrumOS's Firefox media child may read
# /disk/firefox, /disk/lib and /disk/lib64 only, so a host /usr/lib libavcodec
# is not usable inside the sandbox.  This script builds a small, real FFmpeg
# 7.1 (libavcodec.so.61) from the pinned upstream tarball with the PCM/PCM-WAV
# decoders the audio gate needs, common audio decoders, and the video decoders
# (H.264/AAC MP4 plus VP8/VP9/AV1) the YouTube/media playback path uses, and
# stages the three resulting DSOs.
#
# It is deliberately *not* a Firefox-specific codec reimplementation: the
# libraries are unmodified upstream FFmpeg, built for x86_64-linux-gnu.  The
# audio evidence reports the exact versions and hashes.
#
# Usage:
#   compat/firefox/build-libavcodec.sh [--force]
#
# Outputs (git-ignored):
#   compat/firefox/stage/ffmpeg/libavcodec.so.61
#   compat/firefox/stage/ffmpeg/libavutil.so.59
#   compat/firefox/stage/ffmpeg/libswresample.so.5
#   compat/firefox/stage/ffmpeg/manifest.json
set -eu

VERSION=7.1
SHA256=40973d44970dbc83ef302b0609f2e74982be2d85916dd2ee7472d30678a7abe6
URL="https://ffmpeg.org/releases/ffmpeg-${VERSION}.tar.xz"

HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT=$(CDPATH= cd -- "$HERE/../.." && pwd)
CACHE="$HERE/cache/ffmpeg"
DEST="$HERE/stage/ffmpeg"
WORK="$CACHE/ffmpeg-${VERSION}"
FORCE=0
[ "${1:-}" = "--force" ] && FORCE=1

mkdir -p "$CACHE" "$DEST"

# The required runtimes and their exact names are the contract the image
# builder checks; a manifest keeps a partial/stale tree from being reused.
if [ "$FORCE" -eq 0 ] && [ -f "$DEST/manifest.json" ] &&
   [ -f "$DEST/libavcodec.so.61" ] &&
   [ -f "$DEST/libavutil.so.59" ] &&
   [ -f "$DEST/libswresample.so.5" ]; then
    echo "build-libavcodec: staged tree already present; use --force to rebuild"
    exit 0
fi

if [ ! -f "$CACHE/ffmpeg-${VERSION}.tar.xz" ]; then
    echo "build-libavcodec: downloading $URL"
    curl -fL --retry 3 --connect-timeout 30 \
         -o "$CACHE/ffmpeg-${VERSION}.tar.xz.part" "$URL"
    mv "$CACHE/ffmpeg-${VERSION}.tar.xz.part" "$CACHE/ffmpeg-${VERSION}.tar.xz"
fi

echo "$SHA256  $CACHE/ffmpeg-${VERSION}.tar.xz" | sha256sum -c - >/dev/null

if [ ! -d "$WORK" ]; then
    tar -C "$CACHE" -xf "$CACHE/ffmpeg-${VERSION}.tar.xz"
fi

# Keep the build freestanding: no external codec libraries, no network, no
# programs.  --disable-everything leaves the core API and only the decoders
# named here.  x86 asm is off because nasm is not a FerrumOS build
# prerequisite; the C paths are the same FFmpeg code.
cd "$WORK"
./configure \
    --prefix="$CACHE/install" \
    --disable-programs --disable-doc --disable-avdevice \
    --disable-avfilter --disable-postproc --disable-swscale \
    --disable-network --disable-everything --disable-x86asm \
    --disable-autodetect --disable-libdrm --disable-vaapi \
    --disable-vdpau --disable-vulkan \
    --enable-decoder=pcm_s16le,pcm_u8,pcm_s24le,pcm_s32le,pcm_f32le,pcm_f64le,mp3,flac,vorbis,opus,h264,aac,vp8,vp9,av1 \
    --enable-parser=h264,aac,av1 \
    --enable-swresample --enable-shared --disable-static --enable-pic \
    > "$CACHE/configure.log" 2>&1
make -j"$(nproc)" > "$CACHE/make.log" 2>&1

cp -f libavcodec/libavcodec.so.61 "$DEST/"
cp -f libavutil/libavutil.so.59 "$DEST/"
cp -f libswresample/libswresample.so.5 "$DEST/"
chmod 0755 "$DEST"/*.so.*

python3 - "$DEST" "$CACHE" "$VERSION" <<'PY'
import hashlib, json, os, subprocess, sys
dest, cache, version = sys.argv[1], sys.argv[2], sys.argv[3]
libs = {}
for name in ("libavcodec.so.61", "libavutil.so.59", "libswresample.so.5"):
    path = os.path.join(dest, name)
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    libs[name] = {"bytes": os.path.getsize(path), "sha256": h.hexdigest()}
manifest = {
    "source": f"ffmpeg-{version}.tar.xz",
    "source_sha256":
        "40973d44970dbc83ef302b0609f2e74982be2d85916dd2ee7472d30678a7abe6",
    "configure": (
        "--disable-programs --disable-doc --disable-avdevice "
        "--disable-avfilter --disable-postproc --disable-swscale "
        "--disable-network --disable-everything --disable-x86asm "
        "--disable-autodetect --disable-libdrm --disable-vaapi "
        "--disable-vdpau --disable-vulkan "
        "--enable-decoder=pcm_s16le,pcm_u8,pcm_s24le,pcm_s32le,pcm_f32le,"
        "pcm_f64le,mp3,flac,vorbis,opus,h264,aac,vp8,vp9,av1 "
        "--enable-parser=h264,aac,av1 --enable-swresample --enable-shared "
        "--disable-static --enable-pic"),
    "libs": libs,
    "why": (
        "Firefox 160 media utility process dlopens libavcodec from "
        "/disk/lib; upstream FFmpeg 7.1 (avcodec 61) is inside its accepted "
        "53..63 range and exports the required core symbols."),
}
with open(os.path.join(dest, "manifest.json"), "w") as f:
    json.dump(manifest, f, indent=2, sort_keys=True)
    f.write("\n")
print("build-libavcodec: staged", ", ".join(sorted(libs)))
PY
