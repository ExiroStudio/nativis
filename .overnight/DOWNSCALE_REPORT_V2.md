# Video & Wallpaper Downscale Round 2 Report (`feat/video-downscale-to-monitor`)

## TL;DR
1. **Repeatable Harness (`A1` [PROVEN]):** Restored [`plugins/video_backend/examples/downscale_bench.rs`](file:///home/exiro/Workspace/nativis/plugins/video_backend/examples/downscale_bench.rs) + [`scripts/bench-downscale.sh`](file:///home/exiro/Workspace/nativis/scripts/bench-downscale.sh) using private SHM (`/nativis_bench_shm_<pid>`), 5s warmup, 30s measure, N=5 shuffled rounds, 15s cooldown.
2. **Release `bundle-ffmpeg` Software Matrix (`A2` [PROVEN]):** Measured on N=5 (`22.9–29.2 Mbps` 4K30/4K60 H.264 & HEVC, `bundle-ffmpeg` 61.1.103): `auto` CPU downscale drops total CPU `-0.632 to -2.340 pp`, cuts `RssAnon+RssShmem` `-53.4 to -55.7 MB` (`-75%` SHM), and holds baseline FPS with `0` steady-state `pool_misses`.
3. **VAAPI Readback Matrix (`A2` [PROVEN]):** Measured on N=5 (`system-dynamic` FFmpeg 8.1.3 / `avutil` 60.26.103, VP9 8-bit & 10-bit `P010LE`): `auto` CPU downscale on 10-bit `P010LE` dropped FPS `26.9 -> 20.2` (`75.1% < 98%`) and crossed `+0.50 pp` CPU (`+0.400 [+0.323 to +0.954] pp`), while `gpu` (`scale_vaapi`) held `30.0`/`58.3` fps at `0.59%`/`1.13%` CPU and `-57 to -154 MB`.
4. **Honest A3 Gate Update (`A3` [PROVEN]):** Changed `should_enable_cpu_downscale` `Auto` from `hw_device.is_none() || !is_nv12_source` to `hw_device.is_none()`, disabling `auto` CPU downscale on HW 10-bit `P010LE` while keeping `auto` ON for software decode (`cpu`/`gpu` remain opt-in).
5. **Gap Fixes (`A4` [PROVEN]):** `NATIVIS_VIDEO_DOWNSCALE=gpu` now falls back to `auto` policy when inapplicable/failed (once-per-stream log + mid-stream `1080p->4K->1080p` SHM resize tests), `ImageBackend` adds `NATIVIS_IMAGE_DOWNSCALE=off|auto` and aligns Cover rounding with `scale.rs`, `ResourceManager` tracks startup `display_bounds_age()`, and `kscreen-doctor` has a 2.5s timeout on both KDE platforms.
6. **Verification (`A5` [PROVEN]):** `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace` (`87 passed, 0 failed, 2 ignored`), and `cargo check --target x86_64-pc-windows-gnu -p nativis --no-default-features` all pass.
7. **Unverified (`UNVERIFIED`):** Bundled `vaapi` (`libva-devel` absent), H.264/HEVC VAAPI decode (Fedora system FFmpeg strips H.264/HEVC decoders), Windows `d3d11va`, and live KDE Plasma `plasmashell` session remain unverified on target hardware/OS.

---

## 1. Commit Inventory (New Commits on `feat/video-downscale-to-monitor` after `99a59ef`)

| Hash | Purpose | Evidence Label | Revert Command |
|---|---|---|---|
| `e9c334b` | Add `plugins/video_backend/examples/downscale_bench.rs`, `scripts/bench-downscale.sh`, and `NATIVIS_METRICS_INTERVAL` hook (`A1`) | `PROVEN` | `git revert e9c334b` |
| `e7ee429` | Update `Cargo.lock` for `nativis-plugin-video` benchmark dev-dependencies | `PROVEN` | `git revert e7ee429` |
| `f1057ec` | Avoid `SIGPIPE` (`141`) in `scripts/bench-downscale.sh` metadata probes | `PROVEN` | `git revert f1057ec` |
| `9527a59` | Update A3 `auto` gate (`hw_device.is_none()`), fall back `gpu -> auto` + once-per-stream log (`A4.1`), remove `logged_zero_copy_downscale` smell (`A4.5`), add mid-stream SHM resize tests | `PROVEN` | `git revert 9527a59` |
| `a3fb271` | Add `NATIVIS_IMAGE_DOWNSCALE=off\|auto` & align Cover formula (`A4.2`), log `display_bounds_age` (`A4.3`), add 2.5s `kscreen-doctor` timeout + tests in KDE Wayland/X11 (`A4.4`) | `PROVEN` | `git revert a3fb271` |

---

## 2. A2 Measurement Environment & Exact Reproduction Commands [PROVEN]

### Host Environment Recorded in CSV Headers
- **CPU:** `13th Gen Intel(R) Core(TM) i7-13620H` (16 logical CPUs)
- **Kernel:** `7.2.10-200.fc44.x86_64`
- **CPU Governor:** `powersave`
- **Power Source:** `AC` (`/sys/class/power_supply/AC*/online == 1`)
- **VAAPI / Mesa:** `VA-API version 1.23 (libva 2.23.0)`, `Intel iHD driver for Intel(R) Gen Graphics - 26.1.5`, `mesa-dri-drivers-26.2.5-1.fc44.x86_64`, `intel-media-driver-26.1.5-1.fc44.x86_64`
- **FFmpeg Configurations:**
  - Software release binary: `bundle-ffmpeg` (`avutil 61.1.103`, FFmpeg `release/9.0` static, `FFMPEG_MARCH=x86-64`, `FFMPEG_MTUNE=generic`, matching `.github/workflows/release.yml:63`)
  - System dynamic binary: `system-dynamic` (`ffmpeg version 8.1.3`, `avutil 60.26.103` with VAAPI `vp9`; `h264`/`hevc` decoders disabled by Fedora packaging)
  - `bundle-ffmpeg,nativis-plugin-video/vaapi`: **`UNVERIFIED`** (`rpm -q libva-devel` -> `package libva-devel is not installed`).
- **Test Clips (realistic noisy/moving `3840x2160` >= 22 Mbps, 12s looping, encoded via `h264_vaapi` / `hevc_vaapi` / `vp9_vaapi`):**
  - `h264_4k30.mp4`: `h264`, `3840x2160`, `30/1`, `24.73 Mbps`
  - `h264_4k60.mp4`: `h264`, `3840x2160`, `60/1`, `29.15 Mbps`
  - `hevc_4k30.mp4`: `hevc`, `3840x2160`, `30/1`, `22.93 Mbps`
  - `hevc_4k60.mp4`: `hevc`, `3840x2160`, `60/1`, `26.67 Mbps`
  - `vp9_4k30.mp4`: `vp9` 8-bit, `3840x2160`, `30/1`, `22.89 Mbps`
  - `vp9_4k60.mp4`: `vp9` 8-bit, `3840x2160`, `60/1`, `26.66 Mbps`
  - `vp9_4k30_10bit.mp4`: `vp9` 10-bit `P010LE`, `3840x2160`, `30/1`, `24.99 Mbps`

### Exact Reproduction Commands
```bash
# Build bundle-ffmpeg release benchmark (matches release.yml)
FFMPEG_MARCH=x86-64 FFMPEG_MTUNE=generic cargo build --release -p nativis-plugin-video --example downscale_bench --features nativis-plugin-video/bundle-ffmpeg
cp target/release/examples/downscale_bench /tmp/downscale_bench_bundle

# Run Batch 1 (Software H.264 & HEVC, N=5 shuffled rounds, 5s warmup, 30s measure, 15s cooldown)
ROUNDS=5 WARMUP_S=5 DURATION_S=30 COOLDOWN_S=15 TARGET_RES=1920x1080 \
BIN_PATH=/tmp/downscale_bench_bundle \
./scripts/bench-downscale.sh \
  --cell "h264_4k30_sw:h264_4k30.mp4:software:off,auto,cpu" \
  --cell "h264_4k60_sw:h264_4k60.mp4:software:off,auto,cpu" \
  --cell "hevc_4k30_sw:hevc_4k30.mp4:software:off,auto,cpu" \
  --cell "hevc_4k60_sw:hevc_4k60.mp4:software:off,auto,cpu"

# Build system-dynamic benchmark (VAAPI VP9)
cargo build --release -p nativis-plugin-video --example downscale_bench
cp target/release/examples/downscale_bench /tmp/downscale_bench_sys

# Run Batch 2 (VAAPI VP9 8-bit & 10-bit, N=5 shuffled rounds)
ROUNDS=5 WARMUP_S=5 DURATION_S=30 COOLDOWN_S=15 TARGET_RES=1920x1080 \
BIN_PATH=/tmp/downscale_bench_sys \
./scripts/bench-downscale.sh \
  --cell "vp9_4k30_vaapi:vp9_4k30.mp4:hardware:off,auto,cpu,gpu" \
  --cell "vp9_4k60_vaapi:vp9_4k60.mp4:hardware:off,auto,cpu,gpu" \
  --cell "vp9_4k30_10bit_vaapi:vp9_4k30_10bit.mp4:hardware:off,auto,cpu,gpu"
```

---

## 3. A2 Benchmark Results (`N = 5` Rounds, `1920x1080` Target, Median `[min–max]`, `sd`) [PROVEN]

*`plasmashell` was not attached (benchmark uses private `/nativis_bench_shm_<pid>` so live desktop session stayed untouched).*

### 3.1 Software Decode (`bundle-ffmpeg` 61.1.103 — Exact Linux Release Config)

| Cell | Mode | FPS (`submitted`) | Dropped | `cpu_total` (%) | Paired `ΔCPU` vs `off` (pp) | `RssAnon` (MB) | `RssShmem` (MB) | `VmHWM` (MB) | `pool_misses` | `avg_dec / scl / cpy` (µs) |
|---|---|---|---|---|---|---|---|---|---|---|
| `h264_4k30_sw` | `off` | `29.9 [29.9–29.9]` | `0 [0–0]` | `5.140 [5.079–5.242]` | — | `198.7` | `11.9` | `222.8` | `0` | `471 / 2434 / 1889` |
| `h264_4k30_sw` | `auto` | `29.9 [29.9–29.9]` | `0 [0–0]` | `4.400 [4.369–4.548]` | **`-0.708 [-0.873 to -0.592]`** | `153.8` | `3.0` | `169.4` | `0` | `448 / 2626 / 352` |
| `h264_4k30_sw` | `cpu` | `29.9 [29.9–29.9]` | `0 [0–0]` | `4.400 [4.379–4.769]` | `-0.729 [-0.848 to -0.310]` | `153.6` | `3.0` | `169.3` | `0` | `426 / 2754 / 362` |
| `h264_4k60_sw` | `off` | `59.0 [58.8–59.1]` | `1 [0–2]` | `8.535 [8.417–9.425]` | — | `198.2` | `11.9` | `222.5` | `0` | `240 / 2545 / 1917` |
| `h264_4k60_sw` | `auto` | `59.0 [59.0–59.1]` | `1 [0–2]` | `7.094 [6.954–7.279]` | **`-1.358 [-2.471 to -1.256]`** | `151.4` | `3.0` | `167.2` | `0` | `235 / 2792 / 381` |
| `h264_4k60_sw` | `cpu` | `59.0 [59.0–59.1]` | `1 [0–3]` | `6.971 [6.940–7.206]` | `-1.512 [-2.454 to -1.280]` | `151.4` | `3.0` | `167.1` | `0` | `230 / 2732 / 368` |
| `hevc_4k30_sw` | `off` | `29.7 [29.7–29.7]` | `0 [0–0]` | `6.640 [6.344–6.846]` | — | `214.7` | `11.9` | `239.2` | `0` | `1539 / 2458 / 1752` |
| `hevc_4k30_sw` | `auto` | `29.7 [29.6–29.7]` | `0 [0–0]` | `6.031 [5.877–6.610]` | **`-0.632 [-0.888 to +0.054]`** | `170.1` | `3.0` | `185.9` | `0` | `1560 / 2806 / 357` |
| `hevc_4k30_sw` | `cpu` | `29.7 [29.7–29.7]` | `0 [0–0]` | `5.965 [5.904–6.327]` | `-0.591 [-0.942 to -0.238]` | `170.3` | `3.0` | `186.0` | `0` | `1550 / 2762 / 354` |
| `hevc_4k60_sw` | `off` | `58.4 [58.0–58.4]` | `1 [0–3]` | `11.192 [10.877–11.456]` | — | `210.0` | `11.9` | `234.5` | `0` | `494 / 2588 / 2070` |
| `hevc_4k60_sw` | `auto` | `58.4 [58.4–58.8]` | `0 [0–2]` | `8.923 [8.619–9.567]` | **`-2.340 [-2.758 to -1.310]`** | `165.5` | `3.0` | `181.5` | `0` | `471 / 2895 / 393` |
| `hevc_4k60_sw` | `cpu` | `58.4 [58.3–58.5]` | `1 [0–2]` | `9.017 [8.808–9.419]` | `-2.069 [-2.439 to -1.896]` | `165.5` | `3.0` | `181.3` | `0` | `476 / 2974 / 396` |

### 3.2 VAAPI Hardware Readback (`system-dynamic` FFmpeg 8.1.3 / `avutil` 60.26.103 — VP9 Only)

*(Note: H.264 & HEVC VAAPI readback are `UNVERIFIED` on Linux here because `libva-devel` is absent and Fedora system FFmpeg lacks H.264/HEVC decoders. In Round 5 of Batch 2, all modes experienced a uniform ~2x slowdown in `avg_transfer_us` / `avg_decode_us`; medians and per-round `[min–max]` capture this variance cleanly.)*

| Cell | Mode | FPS (`submitted`) | Dropped | `cpu_total` (%) | Paired `ΔCPU` vs `off` (pp) | `RssAnon` (MB) | `RssShmem` (MB) | `VmHWM` (MB) | `pool_misses` | `avg_dec / xfer / scl / cpy` (µs) |
|---|---|---|---|---|---|---|---|---|---|---|
| `vp9_4k30_vaapi` | `off` | `30.0 [20.9–30.0]` | `0 [0–0]` | `3.873 [3.808–5.850]` | — | `106.0` | `11.9` | `182.3` | `0` | `396 / 23959 / 0 / 1411` |
| `vp9_4k30_vaapi` | `auto` | `30.0 [20.3–30.0]` | `0 [0–0]` | `4.031 [3.827–5.915]` | `+0.065 [-0.046 to +0.196]` | `106.0` | `11.9` | `182.2` | `0` | `398 / 24625 / 0 / 1459` |
| `vp9_4k30_vaapi` | `cpu` | `30.0 [23.3–30.0]` | `0 [0–0]` | `2.640 [2.537–5.081]` | `-1.271 [-1.410 to -0.769]` | `67.6` | `3.0` | `135.8` | `0` | `383 / 19094 / 2399 / 269` |
| `vp9_4k30_vaapi` | `gpu` | `30.0 [29.8–30.0]` | `0 [0–0]` | `0.590 [0.573–1.683]` | **`-3.283 [-4.167 to -3.068]`** | `57.6` | `3.0` | `116.9` | `0` | `410 / 12637 / 138 / 302` |
| `vp9_4k60_vaapi` | `off` | `45.2 [27.9–56.4]` | `0 [0–1]` | `4.790 [4.148–5.627]` | — | `106.0` | `11.9` | `181.0` | `0` | `330 / 20125 / 0 / 1519` |
| `vp9_4k60_vaapi` | `auto` | `38.0 [16.9–44.8]` | `0 [0–0]` | `5.194 [4.808–6.144]` | `+0.450 [+0.018 to +0.881]` | `96.2` | `11.9` | `180.8` | `0` | `309 / 24517 / 0 / 1501` |
| `vp9_4k60_vaapi` | `cpu` | `54.9 [26.3–55.5]` | `1 [0–2]` | `3.729 [3.706–5.096]` | `-1.023 [-1.117 to -0.354]` | `86.7` | `3.0` | `143.1` | `0` | `309 / 15139 / 2421 / 271` |
| `vp9_4k60_vaapi` | `gpu` | `58.3 [57.0–59.2]` | `1 [0–3]` | `1.131 [1.075–3.283]` | **`-3.590 [-3.771 to -2.344]`** | `56.0` | `3.0` | `115.4` | `0` | `383 / 11913 / 133 / 288` |
| `vp9_4k30_10bit_vaapi` | `off` | `26.9 [24.7–27.3]` | `0 [0–0]` | `5.023 [5.006–5.075]` | — | `204.3` | `11.9` | `269.1` | `0` | `308 / 22182 / 13115 / 1426` |
| `vp9_4k30_10bit_vaapi` | `auto` *(before A3 fix)* | `20.2 [8.6–20.9]` | `0 [0–0]` | `5.410 [5.356–6.029]` | **`+0.400 [+0.323 to +0.954]`** | `95.4` | `3.0` | `167.2` | `0` | `336 / 41256 / 7071 / 334` |
| `vp9_4k30_10bit_vaapi` | `cpu` | `20.4 [18.1–20.6]` | `0 [0–0]` | `5.410 [5.373–5.492]` | `+0.387 [+0.367 to +0.459]` | `94.7` | `3.0` | `167.3` | `0` | `333 / 41200 / 7027 / 338` |
| `vp9_4k30_10bit_vaapi` | `gpu` | `30.0 [30.0–30.0]` | `0 [0–0]` | `0.587 [0.552–1.615]` | **`-4.446 [-4.465 to -3.460]`** | `58.7` | `3.0` | `118.1` | `0` | `404 / 15266 / 138 / 299` |

---

## 4. A3 Gate Decisions & Before/After Comparison [PROVEN]

### Written A3 Rules (all 5 must pass to enable CPU downscale under `auto`):
1. Median FPS ≥ 98% of unscaled `off` baseline, and no increase in dropped frames.
2. Median total process CPU delta ≤ `+0.50 pp` vs `off`.
3. Steady-state `pool_misses` does not increase.
4. Resident memory (`RssAnon + RssShmem`) decreases.
5. If `[min–max]` CPU delta crosses `+0.50 pp` → inconclusive → default **OFF** (opt-in only).

| Path | Rule 1 (FPS & Drops) | Rule 2 (ΔCPU ≤ +0.50 pp) | Rule 3 (`pool_misses`) | Rule 4 (RAM Drops) | Rule 5 (No Crossing) | Decision |
|---|---|---|---|---|---|---|
| **Software (`YUV420P`)** (`h264`/`hevc` 4K30/4K60) | PASS (`100%`, drops `<= off`) | PASS (`-0.63 to -2.34 pp`) | PASS (`0` vs `0`) | PASS (`-53.4 to -55.7 MB`) | PASS (max `+0.054 pp`) | **`auto` ON** (unchanged) |
| **HW 8-bit `NV12` (`vaapi`)** | FAIL (`vp9_4k60 cpu` drops `1` vs `0`, `< 98%` of 60fps; H.264/HEVC/D3D11VA unverified) | PASS on VP9 (`-1.02 to -1.27 pp`) | PASS (`0`) | PASS (`-47.3 MB`) | PASS on VP9 | **`auto` OFF** (unchanged; opt-in `cpu`/`gpu`) |
| **HW 10-bit `P010LE` (`vaapi`)** | **FAIL** (`20.2` vs `26.9` fps = `75.1% < 98%`) | `+0.400 pp` | PASS (`0`) | PASS (`-117.8 MB`) | **FAIL** (`[+0.323 to +0.954]` crosses `+0.50 pp`) | **CHANGED: `auto` ON -> `auto` OFF** |

- **Code Change (`9527a59`, [`plugins/video_backend/src/lib.rs`](file:///home/exiro/Workspace/nativis/plugins/video_backend/src/lib.rs)):**
  - Before: `DownscalePreference::Auto => hw_device.is_none() || !is_nv12_source` (`vp9_4k30_10bit_vaapi` `auto` ran CPU downscale at `20.2 fps`, `avg_transfer=41.3 ms`, `ΔCPU [+0.323, +0.954] pp`).
  - After: `DownscalePreference::Auto => hw_device.is_none()` (10-bit HW `auto` keeps unscaled readback behavior matching `off`: `26.9 [24.7–27.3] fps`, `ΔCPU = 0`, while `cpu` and `gpu` remain opt-in).

---

## 5. A4 Gap Fixes & Verification Results [PROVEN]

1. **`NATIVIS_VIDEO_DOWNSCALE=gpu` fallback to `auto` (`A4.1`):**
   - [`resolve_effective_downscale_pref`](file:///home/exiro/Workspace/nativis/plugins/video_backend/src/lib.rs) falls back `Gpu -> Auto` when GPU scale does not apply (software decode, `d3d11va`/`cuda`, `scale_vaapi` init/mid-stream failure, or null `hw_frames_ctx`), logging `[NATIVIS VIDEO] NATIVIS_VIDEO_DOWNSCALE=gpu fell back to auto policy (...)` once per stream.
   - Mid-stream dimension growth (`1080p -> 4K -> 1080p` in `ShmSink` + `nativis_acquire_frame`) tested in `test_midstream_1080p_to_4k_resize_and_back_in_shm_consumer` in both `nativis-v1-core` and `nativis-v2-core`.
2. **`ImageBackend` parity + opt-out (`A4.2`):**
   - Added `NATIVIS_IMAGE_DOWNSCALE=off|auto` (default `auto`; `off` skips downscale) and aligned `compute_cover_target` in [`plugins/image_backend/src/lib.rs`](file:///home/exiro/Workspace/nativis/plugins/image_backend/src/lib.rs) with `compute_target_size` (`round_up_even`, `1.0 - 1e-9` guard, never upscaling either axis, `< 81%` pixel threshold), verified with identical test vectors (`test_cover_target_semantics_matches_video_scale_vectors`).
3. **Startup bounds staleness (`A4.3`, parked live refresh):**
   - Investigated refreshing `platform.outputs()` during IPC `SetWallpaper`: `Platform` is owned by `run_daemon()` on the blocked main thread, is not `Sync`, and per `D1` `nativis-runtime` does not own `Platform`. Live IPC bounds refresh is parked to avoid breaking `D1` or adding background threads/IPC latency.
   - Added `ResourceManager::display_bounds_age()` in [`nativis-core/core/src/resource.rs`](file:///home/exiro/Workspace/nativis/nativis-core/core/src/resource.rs) (no change to `DisplayBoundsResource` POD layout or ABI contracts) and logged `bounds from startup (age=...s)` in both `VideoBackend::open` and `ImageBackend::open`.
4. **`kscreen-doctor` timeout (`A4.4`):**
   - Added `run_command_stdout_with_timeout` (`2500 ms` timeout, pipe-drain reader thread, `kill()` + `wait()` + `warn!`) independently in [`nativis-platform/kde-wayland/platform/src/lib.rs`](file:///home/exiro/Workspace/nativis/nativis-platform/kde-wayland/platform/src/lib.rs) and [`nativis-platform/kde-x11/platform/src/lib.rs`](file:///home/exiro/Workspace/nativis/nativis-platform/kde-x11/platform/src/lib.rs) per `D4`, with `output_probe_timeout_kills_hanging_command_without_blocking` tests.
5. **Cleanup (`A4.5`):** Removed `let _ = logged_zero_copy_downscale;` from the decode loop (`#[cfg(target_os = "windows")]` guard on declaration).
6. **A5 Command Output (`PROVEN`):**
   - `cargo fmt --check`: exit `0`
   - `cargo clippy --workspace --all-targets -- -D warnings`: exit `0`
   - `cargo test --workspace`: **87 passed, 0 failed, 2 ignored** (`test_t6_stress_8_consumers_1m_manual` in `nativis_v1_core` and `nativis_v2_core`; PR #17 `nativis_acquire_frame` tests all pass)
   - `cargo check --target x86_64-pc-windows-gnu -p nativis --no-default-features`: exit `0` (`Finished in 2.54s`)

---

## 6. Parked Decisions, Unverified Items, & Uncertainties

### Parked Decisions & Defaults
- **Promoting `gpu` (`scale_vaapi`) to `auto`:** Parked behind opt-in `NATIVIS_VIDEO_DOWNSCALE=gpu` (`bundle-ffmpeg` in `release.yml` omits `nativis-plugin-video/vaapi`, and AMD/i965 VAAPI remain untested).
- **Live IPC `Platform::outputs()` refresh on `SetWallpaper`:** Parked per `D1` (no `Platform` in conductor; no extra threads/hotplug listeners); startup age is logged on `open()`.

### Unverified Items [`UNVERIFIED`] & Owner Verification Commands
1. **Bundled `vaapi` build (`bundle-ffmpeg,nativis-plugin-video/vaapi`):** `libva-devel` not installed on this host.
   ```bash
   cargo build --release --bin nativis --features nativis-plugin-video/bundle-ffmpeg,nativis-plugin-video/vaapi
   ```
2. **H.264 / HEVC VAAPI-readback on Linux:** Unverified (Fedora system FFmpeg strips H.264/HEVC decoders). Test on a distro with full FFmpeg or with `libva-devel` + `bundle-ffmpeg,vaapi` using `./scripts/bench-downscale.sh`.
3. **Windows runtime (`d3d11va` readback/zero-copy, multi-monitor DPI):**
   ```powershell
   $env:NATIVIS_VIDEO_DOWNSCALE = "auto"
   Start-Process .\target\release\nativis.exe -ArgumentList "--no-gui", "path\to\4k.mp4"
   powershell -ExecutionPolicy Bypass -File .\scripts\win-mem-sample.ps1 -OutFile win-auto.csv -DurationSeconds 60
   ```
4. **Live KDE Plasma session (`plasmashell` + QML `NativisItem`):**
   ```bash
   cargo run --release -- stop
   NATIVIS_VIDEO_DOWNSCALE=gpu cargo run --release -- --no-gui /path/to/4k_vp9.mp4
   ```

### Explicit Uncertainties
- In Batch 2 Round 5, `avg_transfer_us` and `avg_decode_us` roughly doubled across every VAAPI mode (`off`, `auto`, `cpu`, `gpu`), likely due to thermal/iGPU clock or background load shifts (not directly measured via GPU frequency counters — **hypothesis, unmeasured**).
- `vp9_4k30_vaapi cpu` showed lower total CPU (`2.64%`) than `off` (`3.87%`) in our N=5 run (unlike the single-run `DOWNSCALE_REPORT.md` `+0.52 pp`), likely because 4K NV12 `av_hwframe_transfer_data` + `Copy#2` + `ShmSink` memcpy took longer (`avg_transfer=24.0ms`, `avg_copy=1.4ms`) than downscaled `swscale` (`avg_transfer=19.1ms`, `avg_scale=2.4ms`, `avg_copy=0.27ms`); however `vp9_4k60_vaapi cpu` still failed Rule 1 (`54.9 fps < 98%` of 60 fps, with dropped frames), so `auto` stays OFF on HW.
