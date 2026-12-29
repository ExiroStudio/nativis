# Nativis Sample Assets

This directory contains original sample wallpaper assets generated procedurally by [`generate.py`](generate.py) for Nativis.

## Files

- `generate.py`: Pure-Python procedural generator script (uses only Python standard library math/zlib for the PNG and pipes procedural frames to `ffmpeg` `libvpx-vp9` for the WebM loop). No downloaded media, no fonts, no third-party assets, and no AI-generated images are used.
- `nativis-sample.png`: 1920x1080 static fallback image.
- `nativis-sample.webm`: 1920x1080, 30 fps, 2-second seamless-loop VP9 video without audio.

## License

To the extent possible under law, the Nativis Contributors have dedicated all copyright and related and neighboring rights to the files in `assets/samples/` to the public domain worldwide under **CC0 1.0 Universal (`CC0-1.0`)**.

See <https://creativecommons.org/publicdomain/zero/1.0/> for the full CC0 1.0 legal code.

## Regenerating

```bash
python3 assets/samples/generate.py
```
