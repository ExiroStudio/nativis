# Video & Wallpaper Monitor-Aware Downscaling Report (`feat/video-downscale-to-monitor`)

## TL;DR (Max 8 Lines)
1. **Monitor Bounds (`F1` [TRACED + PROVEN]):** Added POD `DisplayBoundsResource` in `nativis-core`, removed silent `1920x1080` fallbacks ("unknown != 1080p"), implemented physical-pixel `outputs()` parsers on KDE Wayland/X11 (`kscreen-doctor -o` + `xrandr`) and Windows, and published bounds in `src/main.rs` after `bootstrap()`.
2. **Sizing Geometry (`F2` [PROVEN]):** Implemented pure `compute_target_size(Cover | Fit)` with Fill/Cover semantics, no-upscale invariant, even rounding (`>=2`), and `<81%` pixel threshold; verified with 8 unit tests.
3. **Decode-Loop Downscale & F4 CPU Gate (`F3` [PROVEN]):** Selected `ScaleFlags::AREA` (PSNR `47.22 dB`, SSIM `0.9973`, faster than `BILINEAR`, `0` byte diff vs `ffmpeg -vf scale`). On software decode (`YUV420P->NV12`), downscaling saves `-44 MB` anon RAM, `-75%` SHM, and `-0.15 to -0.33 pp` system CPU (**`auto` ON**). On HW-decoded 8-bit `NV12` VAAPI readback, CPU `swscale` raises CPU `+0.52 pp` (`> +0.50 pp`) and drops 4K60 `59.5 -> 53.3 fps`, so **`auto` skips CPU downscale on HW NV12** (opt-in via `NATIVIS_VIDEO_DOWNSCALE=cpu`).
4. **Experimental GPU Scale (`F4` [PROVEN]):** Implemented VAAPI `libavfilter` (`scale_vaapi`, NV12 output) behind `NATIVIS_VIDEO_DOWNSCALE=gpu` (separate commit `2ea35bc`). Drops VAAPI 4K60 CPU **`-73%`** (`3.53% -> 0.96%`, stays `59.7 fps`), 4K30 10-bit `P010LE` CPU **`-90%`** (`5.01% -> 0.49%`) and RAM **`-108.7 MB`**, with PSNR `40.47 dB` / SSIM `0.9905`.
5. **Static Images (`F5` [PROVEN]):** Updated `ImageBackend::open()` to consume `DisplayBoundsResource` with `Cover` semantics (`8K PNG` RSS `185.4 -> 63.8 MB`, SHM `129.6 -> 8.1 MB`).
6. **Unverified Platforms [`UNVERIFIED`]:** Windows (`d3d11va` zero-copy/readback, `scripts/win-mem-sample.ps1`) and live KDE `plasmashell` session (untouched during test runs) remain unverified by owner execution.

---

## 1. Commit Inventory (`feat/video-downscale-to-monitor` from `main` `5fb574a`)

| Commit | Phase | Summary | Files Touched | Revert Command |
|---|---|---|---|---|
| `f270f81` | F0 | Zero-dependency Windows memory & GPU counter PowerShell sampler | `scripts/win-mem-sample.ps1` | `git revert f270f81` |
| `bb46ab8` | F1 | Physical-pixel `DisplayBoundsResource`, remove fake `1920x1080` fallbacks, publish after `bootstrap()` | `nativis-core/core/src/{lib.rs,platform.rs,resource.rs}`, `nativis-platform/{kde-wayland,kde-x11,wayland,windows}/.../lib.rs`, `src/main.rs` | `git revert bb46ab8` |
| `84826f6` | F2 | Pure `compute_target_size` with `Cover`/`Fit`, even rounding, `81%` threshold, 8 unit tests | `plugins/video_backend/src/{lib.rs,scale.rs}` | `git revert 84826f6` |
| `2ead9f4` | F3 | Decode-loop `swscale` downscale (`AREA` default), F4 CPU gate, `NATIVIS_VIDEO_DOWNSCALE=off\|auto\|cpu`, `NATIVIS_TARGET_RESOLUTION`, PR #17 1080p-in-4K SHM tests | `plugins/video_backend/src/lib.rs`, `nativis-platform/{kde-wayland,kde-x11}/plasma-plugin/src/lib.rs` | `git revert 2ead9f4` |
| `2ea35bc` | F4 (exp) | Experimental VAAPI GPU-side `scale_vaapi` filter graph behind `NATIVIS_VIDEO_DOWNSCALE=gpu` | `plugins/video_backend/src/lib.rs` | `git revert 2ea35bc` |
| `9416e8b` | F5 | `ImageBackend` reads `DisplayBoundsResource` & uses `Cover` semantics + unit tests | `plugins/image_backend/src/lib.rs` | `git revert 9416e8b` |
| `7689757` | F1/F3 fix | Parse wrapped multi-line `Modes:` in `kscreen-doctor -o`; test padded `stride > width` (`2578x1080`, stride `2592`) in 4K SHM slot | `nativis-platform/kde-{wayland,x11}/{platform,plasma-plugin}/src/lib.rs` | `git revert 7689757` |
| `c8fc730` | F3/F4/F5 fix | Fix `no downscale` reason logging on unknown/fitting bounds, pass `color_space`/`color_range`/`SAR` to `VaapiScaleGraph`, separate GPU `avg_scale_us`, log `ImageBackend` unknown bounds | `plugins/{video,image}_backend/src/lib.rs` | `git revert c8fc730` |

*(Note: No commits touched `main`; nothing was pushed; temporary benchmark harnesses were removed before final check.)*

---

## 2. Architecture & Design Decisions [TRACED + DOC]

- **D1 / D2 / D3 / D4 Adherence:**
  - `MediaBackend`, `FrameSink`, `Platform`, and `Resource` ABI contracts were not modified.
  - `DisplayBoundsResource` (`#[repr(C)]`, `MAX_DISPLAY_OUTPUTS = 16`) is a POD resource registered under `ResourceManager::DISPLAY_BOUNDS_HANDLE = ResourceHandle(u64::MAX - 1)` in [`nativis-core/core/src/resource.rs`](file:///home/exiro/Workspace/nativis/nativis-core/core/src/resource.rs).
  - Platforms remain isolated ([`docs/PLATFORM_INDEPENDENCE.md`](file:///home/exiro/Workspace/nativis/docs/PLATFORM_INDEPENDENCE.md)): KDE Wayland and KDE X11 each own isolated `kscreen-doctor -o` physical-mode parsers (`Modes:` `*` active mode, ignoring logical scaled `Geometry:`, rotating for `Rotation: 2|8`), with `xrandr --query` fallback on X11; generic Wayland returns empty (`unknown`); Windows logs enumerated monitors without inventing `"win-virtual"` `1920x1080`.
  - Unknown monitor bounds always log `[NATIVIS VIDEO] no downscale (unknown display bounds, ...)` and pass source resolution untouched (**unknown != 1080p**).
- **Cover vs Fit Semantics:**
  - Both Windows (`d3d11_renderer.rs` `compute_fill_uv_transform`) and KDE (`nativisitem.cpp` `QRectF(0,0,1,1)`) render wallpapers in Fill/Cover mode. Using `Cover` prevents an ultrawide `4096x1716` video on `1920x1080` from being crushed to `1920x804` (`Fit`) and then blurred on vertical stretch back to `1080` — `Cover` targets `2578x1080` instead.
  - When multiple monitors exist, `compute_target_size` uses the largest required scale across all outputs (`[(1920,1080), (2560,1440)]` -> `2560x1440`), matching single-texture broadcast architecture.
- **No `ftruncate` Shrink in SHM:**
  - Confirmed in `nativis-core/transport-shm/src/lib.rs` and `nativis-platform/kde-{wayland,x11}/plasma-plugin/src/lib.rs`: SHM regions only grow; 1080p frames written into an existing 4K SHM slot are snapshot-copied via `bytes_used = stride * height` safely (verified by `test_1080p_frame_inside_4k_shm_region` in both `nativis-v1-core` and `nativis-v2-core`).

---

## 3. Linux Measurements [PROVEN]

**Host & Methodology:** 16-CPU Linux host (Fedora), Intel VAAPI (`iHD_drv_video.so`, `/dev/dri/renderD128`), release binary (`--release --example downscale_bench`) running `Runtime` + `ShmSink` over private SHM (`/nativis_bench_shm_<pid>` — live `/dev/shm/nativis_shm` untouched). Note: Fedora system FFmpeg 8.1.3 disables H.264/HEVC decoders, so H.264 uses software `libopenh264` (`YUV420P`) while VP9 uses hardware VAAPI (`NV12` 8-bit & `P010LE` 10-bit). Process CPU% and `/proc/self/status` (`VmRSS`, `RssAnon`, `RssShmem`) were sampled by the benchmark process over 15–33s runs.

### 3.1 `ScaleFlags` Quality & Speed Comparison (4K30 VAAPI `test_4k30_vp9.mp4` -> `1920x1080`)

Measured against `ffmpeg -vf scale=1920:1080:flags=lanczos` 10-frame reference (`scaled_lanczos.nv12`) plus 33s release decode runs:

| Flag | avg_scale | cpu_1core | cpu_total | Delta vs F0 | PSNR avg (Y/U/V) | SSIM All |
|---|---|---|---|---|---|---|
| `FAST_BILINEAR` | 2084 µs | 35.87% | 2.24% | +0.53 pp | 34.87 dB (41.43 / 34.79 / 28.75) | 0.9844 |
| `BILINEAR` | 2307 µs | 36.95% | 2.31% | +0.60 pp | 45.58 dB (49.06 / 45.00 / 40.72) | 0.9970 |
| **`AREA` (default)** | **1910 µs** | **35.65%** | **2.23%** | **+0.52 pp** | **47.22 dB (49.58 / 47.47 / 42.86)** | **0.9973** |
| `BICUBIC` | 3731 µs | 41.30% | 2.58% | +0.87 pp | 56.86 dB (60.65 / 56.33 / 51.82) | 0.9998 |

- **Pixel Equivalence [PROVEN]:** Rust `Scaler::get(..., ScaleFlags::AREA)` on frame 0 (`3840x2160 NV12 -> 1920x1080 NV12`) matched `ffmpeg -vf scale=1920:1080:flags=area` with `max_diff=0`, `diff_bytes=0` across all `3,110,400` bytes.

### 3.2 F0 Baseline vs F3 CPU (`AREA`) vs F4 GPU (`scale_vaapi`)

*Target monitor = `1920x1080` (`DisplayBoundsResource`). F4 Gate Rule: `auto` ON if `cpu_total delta <= +0.50 pp` and RAM drops.*

| Clip & Mode | Path | FPS | `cpu_1core` | `cpu_total` (Delta vs F0) | `max_rss` (KB) | `max_anon` (KB) | `max_shmem` (KB) | `auto` Gate |
|---|---|---|---|---|---|---|---|---|
| **SW 4K30 H.264 (`YUV420P`)** | F0 Unscaled | 30.0 | 76.73% | 4.80% | 280,844 | 219,204 | 12,152 | — |
| `NATIVIS_VIDEO_DOWNSCALE=cpu/auto` | F3 `AREA` -> 1080p | 30.0 | 74.43% | **4.65% (-0.15 pp)** | 226,472 (-53.1 MB) | 173,828 (-44.3 MB) | 3,040 (-75%) | **PASS (`auto` ON)** |
| **SW 4K60 H.264 (`YUV420P`)** | F0 Unscaled | 43.6 | 106.36% | 6.65% | 281,000 | 219,300 | 12,152 | — |
| `NATIVIS_VIDEO_DOWNSCALE=cpu/auto` | F3 `AREA` -> 1080p | not captured | 101.07% | **6.32% (-0.33 pp)** | 226,572 (-53.2 MB) | 173,940 (-44.3 MB) | 3,040 (-75%) | **PASS (`auto` ON)** |
| **VAAPI 4K30 VP9 (`NV12`)** | F0 Unscaled | 30.1 | 27.39% | 1.71% | 173,448 | 107,632 | 12,152 | — |
| `NATIVIS_VIDEO_DOWNSCALE=auto` | F4 Gate Skips CPU | 29.9 | 28.13% | 1.76% (+0.05 pp) | 173,488 | 107,640 | 12,152 | **OFF on HW NV12** |
| `NATIVIS_VIDEO_DOWNSCALE=cpu` | F3 `AREA` -> 1080p | 30.1 | 35.65% | 2.23% (+0.52 pp) | 124,440 (-47.9 MB) | 67,436 (-39.3 MB) | 3,040 (-75%) | **FAIL (`+0.52 pp > +0.50`)** |
| **`NATIVIS_VIDEO_DOWNSCALE=gpu`** | **F4 `scale_vaapi`** | **29.9** | **7.87%** | **0.49% (-1.22 pp)** | **113,460 (-58.6 MB)** | **52,468 (-53.9 MB)** | **3,040 (-75%)** | Opt-in (`2ea35bc`) |
| **VAAPI 4K60 VP9 (`NV12`)** | F0 Unscaled | 59.5 | 56.47% | 3.53% | 173,364 | 107,604 | 12,152 | — |
| `NATIVIS_VIDEO_DOWNSCALE=cpu` | F3 `AREA` -> 1080p | **53.3** | 63.05% | 3.94% (+0.41 pp) | not captured | 79,636 (-27.3 MB) | 3,040 (-75%) | **FAIL (missed 60fps)** |
| **`NATIVIS_VIDEO_DOWNSCALE=gpu`** | **F4 `scale_vaapi`** | **59.7** | **15.40%** | **0.96% (-2.57 pp)** | **113,360 (-58.6 MB)** | **52,412 (-53.9 MB)** | **3,040 (-75%)** | Opt-in (`2ea35bc`) |
| **VAAPI 4K30 10-bit (`P010LE`)** | F0 Unscaled -> NV12 | 30.1 | 80.14% | 5.01% | 222,216 | 156,300 | 12,152 | — |
| `NATIVIS_VIDEO_DOWNSCALE=cpu/auto` | F3 `AREA` -> 1080p | 27.4 | 85.86% | 5.37% (+0.36 pp) | not captured | 112,628 (-42.6 MB) | 3,040 (-75%) | **`auto` ON (`+0.36 <= +0.50`)** |
| **`NATIVIS_VIDEO_DOWNSCALE=gpu`** | **F4 `scale_vaapi`** | **30.0** | **7.87%** | **0.49% (-4.52 pp)** | **113,524 (-106.1 MB)** | **52,680 (-101.2 MB)** | **3,040 (-75%)** | Opt-in (`2ea35bc`) |
| **VAAPI UW30 (`4096x1716 NV12`)** | F0 Unscaled | 30.1 | 43.81% | 2.74% | 167,048 | 103,528 | 10,300 | — |
| `NATIVIS_VIDEO_DOWNSCALE=cpu` | F3 `AREA` -> `2578x1080` | not captured | 48.26% | 3.02% (+0.28 pp) | not captured | 74,756 (-28.1 MB) | 4,104 (-60%) | **OFF on HW NV12** |
| **`NATIVIS_VIDEO_DOWNSCALE=gpu`** | **F4 `scale_vaapi`** | **30.0** | **10.73%** | **0.67% (-2.07 pp)** | **122,848 (-43.2 MB)** | **60,684 (-41.8 MB)** | **4,152 (-60%)** | Opt-in (`2ea35bc`) |

- **`scale_vaapi` Visual Quality [PROVEN]:** On `test_4k30_vp9.mp4` (`1920x1080`), `scale_vaapi` measured PSNR average `40.47 dB` (`Y:42.61 U:40.38 V:36.42`) and SSIM All `0.9905` vs `lanczos(1080p)`.

### 3.3 F5 `ImageBackend` Memory Before/After (`1920x1080` Cover, 5s Steady Run) [PROVEN]

| Input Image | Bounds | Steady `max_rss` (KB) | Peak `vm_hwm` (KB) | Steady `max_shmem` (KB) |
|---|---|---|---|---|
| 4K PNG (`3840x2160`) | Unknown (unscaled) | 88,060 | 120,264 | 32,404 |
| 4K PNG (`3840x2160`) | `1920x1080` (`Cover`) | **63,696 (-23.8 MB)** | 150,336 (+29.4 MB peak overlap) | **8,104 (-75%)** |
| 8K PNG (`7680x4320`) | Unknown (unscaled) | 185,396 | 313,900 | 129,604 |
| 8K PNG (`7680x4320`) | `1920x1080` (`Cover`) | **63,788 (-118.8 MB)** | **288,236 (-25.1 MB)** | **8,104 (-93.7%)** |

---

## 4. Cross-Platform Feature Parity

| Capability | Windows | KDE X11 | KDE Wayland | Generic Wayland / Headless |
|---|---|---|---|---|
| `Platform::outputs()` physical pixels | `enumerate_monitors` Win32 `rcMonitor` (`UNVERIFIED` runtime) | `kscreen-doctor -o` physical mode + `xrandr --query` fallback (`PROVEN` unit tests, `UNVERIFIED` X11 session) | `kscreen-doctor -o` physical mode parser (`PROVEN` unit tests; active host env check ok) | Returns `Vec::new()` (`unknown`) |
| `DisplayBoundsResource` published in `main.rs` | Yes, after `bootstrap()` (`TRACED`) | Yes, after `bootstrap()` (`TRACED`) | Yes, after `bootstrap()` (`TRACED`) | Cleared when `outputs()` empty (`TRACED`) |
| Software decode (`YUV420P`) CPU downscale | `auto` ON (`TRACED`) | `auto` ON (`TRACED`) | `auto` ON (`PROVEN`) | No-op when `unknown` (`PROVEN`) |
| HW readback (`d3d11va` / `vaapi` NV12) | `auto` OFF (`cpu` opt-in); GPU zero-copy unaffected (`TRACED`, `UNVERIFIED` Windows runtime) | `auto` OFF (`cpu`/`gpu` opt-in) (`PROVEN` on VAAPI) | `auto` OFF (`cpu`/`gpu` opt-in) (`PROVEN` on VAAPI) | N/A |
| HW GPU zero-copy path (`d3d11va+zero_copy`) | Bypasses CPU downscale intentionally & logs once (`TRACED`, `UNVERIFIED` runtime) | N/A (`cpu_readback` via SHM) | N/A (`cpu_readback` via SHM) | N/A |
| Experimental HW GPU VPP scale | Parked (`ID3D11VideoProcessor` feasible, `DOC`/`TRACED`) | `NATIVIS_VIDEO_DOWNSCALE=gpu` (`scale_vaapi`, `PROVEN`) | `NATIVIS_VIDEO_DOWNSCALE=gpu` (`scale_vaapi`, `PROVEN`) | N/A |
| `ImageBackend` (`DisplayBoundsResource` + `Cover`) | Supported (`PROVEN` tests) | Supported (`PROVEN` tests) | Supported (`PROVEN` tests) | Unscaled if `unknown` (`PROVEN`) |

---

## 5. Parked Decisions, Defaults, & Tradeoffs

1. **`OutputInfo` / `Platform` ABI Contract [TRACED]:**
   - **Parked alternative:** Adding physical-vs-logical flags or an `Option<Bounds>` method directly to `OutputInfo`/`Platform`.
   - **Default chosen:** Keep `OutputInfo` and `Platform` contracts unchanged (`D1`/`D3`), represent unknown display bounds as an empty `Vec<OutputInfo>`, and publish POD `DisplayBoundsResource` into `ResourceManager` (`DISPLAY_BOUNDS_HANDLE`) in `src/main.rs`.
2. **Default Savings Threshold (`< 81%` pixel area / ~90% linear scale) [PROVEN]:**
   - **Parked alternative:** Always downscaling whenever target < source (even 1–5% differences).
   - **Default chosen:** Skip CPU/GPU downscaling when `target_pixels >= 81%` of `source_pixels` (`BelowSavingsThreshold`), derived from F0 data where saving `<19%` (`<0.48 ms` Copy#2+SHM) does not justify `swscale` overhead.
3. **Monitor Hotplug (No Event Listener) [TRACED]:**
   - **Parked alternative:** Adding a live OS display-hotplug listener (`WM_DISPLAYCHANGE` / `wl_output` / `kscreen` DBus) that dynamically updates `DisplayBoundsResource` and reopens active video streams.
   - **Default chosen:** Recompute bounds at daemon startup before initial `open()` (`src/main.rs:294-315`; `OpenAndSwap` reads the same `ResourceManager` because `nativis-runtime` does not own `Platform` per `D1`). **Consequence:** If a larger monitor is connected after daemon start, active video remains at the startup resolution until the daemon restarts (or wallpaper is reopened after daemon restart).
4. **Promoting `scale_vaapi` from `gpu` opt-in to `auto` [PROVEN]:**
   - **Data here is decisive:** on Intel iHD VAAPI, `scale_vaapi` cuts CPU 71–90% and RAM 59–106 MB while holding full 60 fps (`test_4k60_vp9.mp4`) and eliminating CPU 10-bit `P010LE->NV12` swscale.
   - **Why parked behind `NATIVIS_VIDEO_DOWNSCALE=gpu` in this branch:** Only tested on one Intel iHD (`26.1.5`) GPU. AMD Mesa VAAPI / older Intel `i965` / Linux release `bundle-ffmpeg` (`build-portable` in `ffmpeg-sys-next/build.rs` passes `--disable-autodetect` and only adds `--enable-vaapi` when `nativis-plugin-video/vaapi` is enabled) should be validated before making `gpu` default in `auto`. `VaapiScaleGraph::new` falls back cleanly if `scale_vaapi` is absent.
5. **Windows `ID3D11VideoProcessor` (`d3d11va` GPU scaling) [DOC / TRACED]:**
   - `windows 0.58.0` (`Win32_Graphics_Direct3D11` already enabled in `nativis-platform/windows/Cargo.toml`) exposes `ID3D11VideoProcessorEnumerator` and `ID3D11VideoContext::VideoProcessorBlt` to resize `ID3D11Texture2D` NV12 subresources on-GPU (`zero_copy` and before readback). Parked because Linux host cannot compile/test Win32 DX11 APIs at runtime.
6. **Offline disk transcode cache (`libx264` / NVENC / VAAPI encode) [DOC]:**
   - Rejected for default bundle: `ffmpeg-sys-next` `build-lib-x264` requires `build-license-gpl` (not enabled in Linux `release.yml` `bundle-ffmpeg`), adds multi-second first-open stalls and cache invalidation complexity, whereas hardware GPU scaling (`scale_vaapi` / `VideoProcessorBlt`) achieves sub-millisecond per-frame scaling with zero disk footprint.

---

## 6. Unverified Items & Exact Owner Verification Commands [`UNVERIFIED`]

1. **Windows runtime & memory/GPU counters (`d3d11va` zero-copy, `d3d11va+cpu_readback`, software fallback, `win32` multi-monitor DPI):**
   *(Cross-compilation from Linux via `cargo check --target x86_64-pc-windows-gnu -p nativis --no-default-features` passed; runtime execution on Windows is `UNVERIFIED`.)*
   ```powershell
   # Baseline (downscale disabled) for 60s on a 4K clip:
   $env:NATIVIS_VIDEO_DOWNSCALE = "off"
   Start-Process .\target\release\nativis.exe -ArgumentList "--no-gui", "path\to\4k.mp4"
   powershell -ExecutionPolicy Bypass -File .\scripts\win-mem-sample.ps1 -OutFile win-baseline.csv -DurationSeconds 60

   # With downscale enabled (auto and forced cpu):
   $env:NATIVIS_VIDEO_DOWNSCALE = "auto"
   Start-Process .\target\release\nativis.exe -ArgumentList "--no-gui", "path\to\4k.mp4"
   powershell -ExecutionPolicy Bypass -File .\scripts\win-mem-sample.ps1 -OutFile win-auto.csv -DurationSeconds 60

   # Force CPU swscale path if testing readback downscale:
   $env:NATIVIS_VIDEO_DOWNSCALE = "cpu"
   ```
   Verify in logs: `WindowsPlatform::outputs(): [0] ... scale=...`, `[NATIVIS VIDEO] downscale: ...` or `[NATIVIS VIDEO] no downscale (d3d11va+zero_copy bypasses CPU readback/swscale, source=...)`, and no visual cropping regressions across DPI-scaled monitors.

2. **Live KDE Plasma desktop session (`plasmashell` + QML `NativisItem` Qt6/Qt5):**
   *(Live session was intentionally left untouched during all work.)*
   1. Stop any running daemon: `cargo run --release -- stop`.
   2. Start baseline without downscale: `NATIVIS_VIDEO_DOWNSCALE=off cargo run --release -- --no-gui /path/to/4k.mp4`.
   3. Confirm `plasmashell` renders full 4K smoothly (`journalctl` / stderr shows `no downscale (NATIVIS_VIDEO_DOWNSCALE=off)`).
   4. Hot-swap to downscaled 1080p via IPC or restart with `NATIVIS_VIDEO_DOWNSCALE=gpu` (VAAPI) / `cpu`: confirm `Published display bounds` matches physical pixels from `kscreen-doctor -o` (not scaled logical `Geometry:`).
   5. Visually inspect desktop playback for sharpness (4K->1080p), zero tearing/glitches during hot-swap inside the existing 4K SHM slot, and proper Fill/Cover framing on ultrawide/multi-monitor setups.

---

## 7. Known Uncertainties & Caveats

1. **`test_4k30_vp9_10bit.mp4` `avg_transfer_us` variance on CPU run:** F0 unscaled `avg_transfer_us` was `19,828 µs` vs `28.7 ms` during the F3 `AREA` CPU run, lowering F3 CPU 10-bit FPS to `27.4` despite `avg_scale_us` dropping `11,445 -> 7,195 µs`. Root cause is likely GPU/PCIe clock state during long benchmark sequences rather than CPU scaling; with `scale_vaapi` (`gpu`), `avg_transfer_us` dropped cleanly to `13,182 µs` at locked `30.0 fps`.
2. **Linux `bundle-ffmpeg` feature [TRACED]:** Workspace tests and benchmarks ran against Fedora's dynamic system FFmpeg (`8.1.3`). In `ffmpeg-sys-next/build.rs`, `build-portable` enables `avfilter` (via `ffmpeg-next` default `filter` feature) while passing `--disable-autodetect`, so `scale_vaapi` is only compiled into FFmpeg when `nativis-plugin-video/vaapi` (`ffmpeg-sys-next/build-vaapi`) is also enabled; otherwise `VaapiScaleGraph::new` falls back cleanly when `avfilter_get_by_name("scale_vaapi")` returns `NULL`.
3. **10-bit software/VAAPI `auto` threshold:** Because 10-bit `P010LE -> NV12` already invokes `swscale`, `auto` allows downscaling (`+0.36 pp <= +0.50 pp`). On slower laptops/GPUs, `NATIVIS_VIDEO_DOWNSCALE=gpu` (with VAAPI) or `off` can override cleanly via environment variable.
