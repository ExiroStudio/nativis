# Per-Frame Memory & Timing Trace Schema (`NATIVIS_FRAME_TRACE`)

> **Status:** Schema v1 (`# schema=1`) — opt-in diagnostic trace for attributing per-frame CPU/GPU memory holders (`PlanarSlot`, `transferred`, decoder pool slices, sink upload/staging, renderer textures) against OS process memory (`WorkingSetSize`, `PrivateUsage`, `PrivateWorkingSetSize`, `IDXGIAdapter3::QueryVideoMemoryInfo`).

---

## 1. Activation & Overhead Rules

- **Opt-in env var:** `NATIVIS_FRAME_TRACE=<path.csv>`
- **Zero cost when disabled:** Checked once via `OnceLock` / `AtomicBool::load(Ordering::Relaxed)`. When unset, zero heap allocations, zero syscalls, and zero locks occur in the decode, runtime, or sink loops.
- **Optional OS sampling interval:** `NATIVIS_FRAME_TRACE_OS_INTERVAL=<N>` (default `1` — sample OS process/DXGI memory every `N` frames; recorded in header `# os_sample_interval=<N>`).
- **Non-blocking bounded ring:** Frame events are sent over a bounded lock-free channel (`capacity = 4096`) to a dedicated writer thread (`nativis-frame-trace`). If the ring is full, new records are dropped and `dropped_records` is incremented (never blocks decoding or rendering; never emits per-frame `tracing` logs).
- **High-resolution clock + UTC anchor:**
  - **Windows:** `QueryPerformanceCounter` / `QueryPerformanceFrequency` (`kernel32.dll`).
  - **Linux:** `clock_gettime(CLOCK_MONOTONIC)` in nanoseconds (`counter_freq_hz=1000000000`).
  - The header records `# anchor_utc_ms=<epoch_ms>` and `# anchor_counter_ticks=<ticks>` captured together at trace startup so external samplers (e.g. `scripts/win-evidence.ps1`) can align timestamps cleanly.

---

## 2. Architecture & D1/D3 Compliance

- `nativis-core` ([`nativis-core/core/src/frame_trace.rs`](file:///home/exiro/Workspace/nativis/nativis-core/core/src/frame_trace.rs)) provides a purely platform-neutral event recorder (`u64` timestamps, byte counts, and `ResourceHandle` IDs). **No D3D11, DXGI, or platform-specific types appear in `nativis-core`** (D1/D3).
- `VideoBackend`, `FrameSink` (`WindowsDirectSink`, `ShmSink`), and `ResourceManager::free` emit stage events keyed by `ResourceHandle.0` without changing `MediaBackend`, `FrameSink`, `Platform`, or `Frame` ABI contracts.
- The writer thread joins decode, sink, and release stages for each `resource_id` (bounded in-flight table of 64 entries) and writes one complete CSV row upon release (or eviction/shutdown).

---

## 3. Header Comment Lines (`# ...`)

Lines starting with `#` precede CSV rows (and stream metadata lines may be emitted when a stream opens):

| Line Prefix | Source / Meaning |
|---|---|
| `# schema=1` | Fixed schema version |
| `# git_commit=<sha>` | Build commit (`VERGEN` / `NATIVIS_GIT_SHA` / `unknown` if unavailable at compile time) |
| `# platform=<windows\|linux\|other>` | Target OS |
| `# anchor_utc_ms=<ms>` | UTC Unix epoch milliseconds at trace initialization |
| `# anchor_counter_ticks=<ticks>` | Monotonic counter ticks captured alongside `anchor_utc_ms` |
| `# counter_freq_hz=<hz>` | `QueryPerformanceFrequency` (Windows) or `1000000000` (Linux) |
| `# os_sample_interval=<N>` | OS memory sampling cadence in frames |
| `# env_decode=... env_downscale=... env_target_res=... env_d3d11_zero_copy=... env_d3d11_gpu_pref=...` | Relevant `NATIVIS_*` env var values at startup |
| `# ffmpeg_avutil=<major.minor.micro>` | Linked FFmpeg `avutil_version()` |
| `# dxgi_adapter name=... vendor_id=... device_id=... dedicated_vram_bytes=... shared_sys_bytes=...` | Windows DXGI adapter descriptor (`IDXGIAdapter1::GetDesc1`) |
| `# stream_meta decode_mode=... src=WxH target=WxH pix_fmt=... hw_pool_initial_size=... hw_pool_w=... hw_pool_h=... hw_pool_sw_format=...` | `AVHWFramesContext` pool metadata (empty fields if software decode) |
| `# d3d11_decoder_tex width=... height=... format=... array_size=... bind_flags=... usage=...` | `D3D11_TEXTURE2D_DESC` from the active FFmpeg `AV_PIX_FMT_D3D11` decoder texture (`ID3D11Texture2D::GetDesc`) |
| `# dropped_records=<N>` | Emitted on trace shutdown if any ring sends were dropped |

---

## 4. Fixed CSV Columns (`schema=1`)

*Rule: If a column cannot be obtained on the active OS or decode path, it is emitted as **empty** (`""`), never a fabricated placeholder.*

| # | Column | Unit / Type | Source & Semantics | When Empty |
|---|---|---|---|---|
| 1 | `frame_idx` | `u64` | 0-based decoded frame counter in `VideoBackend` | Never |
| 2 | `pts_us` | `i64` | Frame PTS in microseconds (`pts * tb_num / tb_den * 1e6`) | Never |
| 3 | `resource_id` | `u64` | `ResourceHandle.0` registered in `ResourceManager` | Never (only registered frames emit decode-stage link) |
| 4 | `t_decode_done_ticks` | `u64` | Monotonic counter right after `decoder.receive_frame` | Never |
| 5 | `t_transfer_done_ticks` | `u64` | Monotonic counter right after `av_hwframe_transfer_data` (or `= t_decode_done_ticks` on SW/zero-copy) | Never |
| 6 | `t_submit_ticks` | `u64` | Monotonic counter at entry to `FrameSink::submit` | If frame was dropped in `VideoBackend::update()` before `submit()` |
| 7 | `t_present_ticks` | `u64` | Monotonic counter after `IDXGISwapChain1::Present` (Windows) or SHM publish (Linux) | If throttled/paused or `submit()` skipped |
| 8 | `t_release_ticks` | `u64` | Monotonic counter when `ResourceManager::free(handle)` removes the resource | If still live when process exits/flushes |
| 9 | `decoder_slice_idx` | `u32` | D3D11 array slice index (`AVFrame.data[1] as usize as u32` per `<libavutil/hwcontext_d3d11va.h>`) | Software decode or non-D3D11VA |
| 10 | `decoder_slice_bytes` | `u64` | Computed size of 1 slice from `D3D11_TEXTURE2D_DESC` (`W*H*3/2` for NV12, `W*H*3` for P010) or `AVHWFramesContext` | Software decode or unsupported format |
| 11 | `decoder_pool_bytes` | `u64` | `ArraySize * decoder_slice_bytes` (or `initial_pool_size * slice_bytes`) | Software decode |
| 12 | `transfer_buf_bytes` | `u64` | Sum of `transferred` `AVFrame` buffer plane sizes (`stride * plane_h`) | Software decode (`0`) or zero-copy (`0`) |
| 13 | `slot_idx` | `u32` | Index (`0..3`) in `VideoBackend` 4-slot `PlanarSlot` pool | `d3d11va+zero_copy` |
| 14 | `slot_hit` | `0 \| 1` | `1` if `Arc::get_mut` reused existing slot, `0` if reallocated | `d3d11va+zero_copy` |
| 15 | `slot_strong_count` | `u32` | `Arc::strong_count(&slot.y)` checked before reuse attempt (`0` if slot was `None`) | `d3d11va+zero_copy` |
| 16 | `slot_bytes` | `u64` | `y_plane.len() + uv_plane.len()` bytes for this frame | `d3d11va+zero_copy` (`0`) |
| 17 | `pool_total_bytes` | `u64` | Sum of `y.len() + uv.len()` currently allocated across all 4 `PlanarSlot` entries | `0` on `d3d11va+zero_copy` |
| 18 | `sink_upload_bytes` | `u64` | Sink CPU-accessible upload/staging allocation (`D3D11Renderer` dynamic Y/UV/RGBA textures; Linux `ShmSurface::size`) | If not submitted |
| 19 | `renderer_live_bytes` | `u64` | Persistent GPU renderer textures + swapchain backbuffers (`D3D11Renderer`: `nv12_gpu_texture` + `sum(w*h*4*2)`) | On Linux (`0`, renderer is in `plasmashell`) or if not submitted |
| 20 | `live_frames` | `u32` | Count of currently live frames held outside the pool (`pool` slots with `strong_count > 1` + active zero-copy `AvFrameKeeper` count) | Never |
| 21 | `accounted_live_bytes` | `u64` | Attributed host/sink allocation bytes: `pool_total_bytes + transfer_buf_bytes + sink_upload_bytes` | Never |
| 22 | `os_working_set_bytes` | `u64` | Windows: `PROCESS_MEMORY_COUNTERS_EX/EX2::WorkingSetSize`; Linux: `/proc/self/statm` `resident * page_size` | On non-sampled frames (`N > 1`) or OS error |
| 23 | `os_private_bytes` | `u64` | Windows: `PROCESS_MEMORY_COUNTERS_EX/EX2::PrivateUsage` (Commit); Linux: `/proc/self/statm` `(resident - shared) * page_size` | On non-sampled frames or OS error |
| 24 | `os_private_ws_bytes` | `u64` | Windows: `PROCESS_MEMORY_COUNTERS_EX2::PrivateWorkingSetSize` (requires Win10 22H2 / Win11 22H2 Sept 2023 CU [DOC]) | Windows `< 22H2` or Linux (not in `statm`) |
| 25 | `gpu_local_bytes` | `u64` | Windows: `IDXGIAdapter3::QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL).CurrentUsage` | Linux or if `IDXGIAdapter3` unavailable |
| 26 | `gpu_nonlocal_bytes` | `u64` | Windows: `IDXGIAdapter3::QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL).CurrentUsage` (UMA Shared GPU memory) | Linux or if `IDXGIAdapter3` unavailable |

---

## 5. OS Memory Cost & Minimum OS Versions [DOC + PROVEN]

- **Windows `PROCESS_MEMORY_COUNTERS_EX2` [DOC]:** Minimum supported client is **Windows 10 version 22H2** or **Windows 11 version 22H2** (with Sept 2023 CU) per Microsoft Learn (`GetProcessMemoryInfo` / `PROCESS_MEMORY_COUNTERS_EX2`). If `GetProcessMemoryInfo` fails with `cb = sizeof(PROCESS_MEMORY_COUNTERS_EX2)`, the tracer automatically retries with `PROCESS_MEMORY_COUNTERS_EX` (`WorkingSetSize`, `PrivateUsage`) and leaves `os_private_ws_bytes` empty.
- **Windows `IDXGIAdapter3::QueryVideoMemoryInfo` [DOC]:** Available since Windows 10 (WDDM 2.0, DXGI 1.4). Queried on the active renderer adapter for `DXGI_MEMORY_SEGMENT_GROUP_LOCAL` and `DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL`.
- **Linux `/proc/self/statm` [PROVEN]:** Measured `~35.8 µs/read` in Python (`~10–30 µs` in Rust), vs `190.9 µs/read` for `/proc/self/smaps_rollup`. `statm` is used by default (`os_sample_interval=1`) so per-frame overhead stays well below `0.3 pp` CPU.
