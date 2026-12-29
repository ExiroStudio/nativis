#!/usr/bin/env python3
"""Generate CC0-1.0 procedural sample wallpaper assets for Nativis.

Produces:
  - nativis-sample.png  (1920x1080 static PNG)
  - nativis-sample.webm (1920x1080, 30 fps, 2s seamless-loop VP9 WebM, no audio)

Uses only mathematical color gradients and interference waves with zero
external images, fonts, or AI models.
"""

from __future__ import annotations

import math
import os
import struct
import subprocess
import sys
import zlib
from pathlib import Path

WIDTH = 1920
HEIGHT = 1080
FPS = 30
DURATION_SECS = 2
TOTAL_FRAMES = FPS * DURATION_SECS

# Render low-res procedural field and upscale smoothly, or compute vectorized
# row patterns directly in pure Python so PNG + WebM stay crisp, fast, and small.
GRID_W = 480
GRID_H = 270


def eval_palette(u: float, v: float, phase: float) -> tuple[int, int, int]:
    """Compute an aurora-inspired dark slate/teal/indigo gradient pixel."""
    # Seamless looping waves across time phase in [0, 2*pi)
    w1 = math.sin(u * 4.2 + phase + 0.6 * math.cos(v * 3.1 - phase))
    w2 = math.cos(v * 5.0 - phase + 0.7 * math.sin(u * 3.5 + phase))
    ribbon = math.exp(-4.5 * ((v - 0.52) + 0.16 * w1) ** 2)
    glow = 0.5 + 0.5 * math.sin(u * 2.4 + v * 1.8 + w2 * 0.6)

    # Dark desktop-friendly base + subtle teal/cyan/indigo accents
    r = 12.0 + 18.0 * glow + 26.0 * ribbon * (0.4 + 0.6 * (1.0 - u))
    g = 18.0 + 38.0 * glow + 115.0 * ribbon
    b = 34.0 + 54.0 * (1.0 - v * 0.5) + 145.0 * ribbon * (0.5 + 0.5 * u)

    return (
        max(0, min(255, int(r))),
        max(0, min(255, int(g))),
        max(0, min(255, int(b))),
    )


def render_grid_rgb(phase: float) -> bytes:
    """Render a GRID_W x GRID_H RGB24 buffer for a given loop phase."""
    buf = bytearray(GRID_W * GRID_H * 3)
    idx = 0
    for y in range(GRID_H):
        v = y / (GRID_H - 1)
        for x in range(GRID_W):
            u = x / (GRID_W - 1)
            r, g, b = eval_palette(u, v, phase)
            buf[idx] = r
            buf[idx + 1] = g
            buf[idx + 2] = b
            idx += 3
    return bytes(buf)


def upscale_bilinear_rgb(src: bytes, sw: int, sh: int, dw: int, dh: int) -> bytes:
    """Bilinearly upscale RGB24 buffer in pure Python for smooth 1080p PNG."""
    out = bytearray(dw * dh * 3)
    x_ratio = (sw - 1) / (dw - 1)
    y_ratio = (sh - 1) / (dh - 1)

    xs = [x * x_ratio for x in range(dw)]
    x0s = [int(v) for v in xs]
    x1s = [min(sw - 1, v + 1) for v in x0s]
    dxs = [xs[i] - x0s[i] for i in range(dw)]

    for y in range(dh):
        fy = y * y_ratio
        y0 = int(fy)
        y1 = min(sh - 1, y0 + 1)
        dy = fy - y0
        idy = 1.0 - dy

        row0 = y0 * sw * 3
        row1 = y1 * sw * 3
        dst = y * dw * 3

        for x in range(dw):
            dx = dxs[x]
            idx_val = 1.0 - dx
            o00 = row0 + x0s[x] * 3
            o10 = row0 + x1s[x] * 3
            o01 = row1 + x0s[x] * 3
            o11 = row1 + x1s[x] * 3

            w00 = idx_val * idy
            w10 = dx * idy
            w01 = idx_val * dy
            w11 = dx * dy

            out[dst] = int(src[o00] * w00 + src[o10] * w10 + src[o01] * w01 + src[o11] * w11)
            out[dst + 1] = int(
                src[o00 + 1] * w00 + src[o10 + 1] * w10 + src[o01 + 1] * w01 + src[o11 + 1] * w11
            )
            out[dst + 2] = int(
                src[o00 + 2] * w00 + src[o10 + 2] * w10 + src[o01 + 2] * w01 + src[o11 + 2] * w11
            )
            dst += 3
    return bytes(out)


def write_png(path: Path, width: int, height: int, rgb: bytes) -> None:
    """Write an RGB24 PNG using Sub scanline filter + maximum zlib compression."""
    stride = width * 3
    raw = bytearray((stride + 1) * height)
    pos = 0
    for y in range(height):
        raw[pos] = 1  # Sub filter for smooth horizontal gradients
        pos += 1
        row_start = y * stride
        raw[pos : pos + 3] = rgb[row_start : row_start + 3]
        for i in range(3, stride):
            raw[pos + i] = (rgb[row_start + i] - rgb[row_start + i - 3]) & 0xFF
        pos += stride

    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    idat = zlib.compress(bytes(raw), level=9)
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")
    path.write_bytes(png)


def generate_webm(path: Path, ffmpeg_bin: str) -> None:
    """Encode seamless 1920x1080 30fps VP9 WebM (no audio) via ffmpeg."""
    cmd = [
        ffmpeg_bin,
        "-v",
        "error",
        "-y",
        "-f",
        "rawvideo",
        "-pixel_format",
        "rgb24",
        "-video_size",
        f"{GRID_W}x{GRID_H}",
        "-framerate",
        str(FPS),
        "-i",
        "pipe:0",
        "-vf",
        f"scale={WIDTH}:{HEIGHT}:flags=bicubic,format=yuv420p",
        "-an",
        "-c:v",
        "libvpx-vp9",
        "-crf",
        "32",
        "-b:v",
        "0",
        "-deadline",
        "good",
        "-cpu-used",
        "2",
        "-row-mt",
        "1",
        "-g",
        str(TOTAL_FRAMES),
        str(path),
    ]
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE)
    assert proc.stdin is not None
    try:
        for i in range(TOTAL_FRAMES):
            phase = 2.0 * math.pi * (i / TOTAL_FRAMES)
            proc.stdin.write(render_grid_rgb(phase))
        proc.stdin.close()
    except BrokenPipeError:
        pass
    rc = proc.wait()
    if rc != 0:
        raise RuntimeError(f"ffmpeg exited with code {rc}")


def main() -> int:
    out_dir = Path(__file__).resolve().parent
    png_path = out_dir / "nativis-sample.png"
    webm_path = out_dir / "nativis-sample.webm"

    print(f"Generating {png_path} ({WIDTH}x{HEIGHT})...")
    grid0 = render_grid_rgb(0.0)
    rgb_1080p = upscale_bilinear_rgb(grid0, GRID_W, GRID_H, WIDTH, HEIGHT)
    write_png(png_path, WIDTH, HEIGHT, rgb_1080p)

    ffmpeg_bin = os.environ.get("FFMPEG_BIN", "ffmpeg")
    print(f"Generating {webm_path} ({WIDTH}x{HEIGHT} @ {FPS}fps VP9, no audio)...")
    generate_webm(webm_path, ffmpeg_bin)

    print(f"Done:")
    print(f"  {png_path.name}: {png_path.stat().st_size} bytes")
    print(f"  {webm_path.name}: {webm_path.stat().st_size} bytes")
    return 0


if __name__ == "__main__":
    sys.exit(main())
