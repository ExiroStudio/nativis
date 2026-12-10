# Windows Frame Evidence Instrumentation & Collector Report (`feat/frame-evidence`)

## TL;DR
1. Implemented **E1 (`NATIVIS_FRAME_TRACE=<path.csv>`)** across `nativis-core`, `plugins/video_backend`, `nativis-core/transport-shm`, `nativis-platform/windows`, and `src/main.rs` (`# schema=1`, 26 columns + `# stream_meta` / `# d3d11_decoder_tex` / `# dxgi_adapter` headers).
2. `nativis-core` remains 100% platform-neutral (D1/D3/D4): zero D3D11/DXGI types in core; bounded 4096-event lock-free ring + background join/writer thread never blocks decode or rendering.
3. **E1 Linux overhead (`N=5` alternating on 4K30 VAAPI decode, `OS_INTERVAL=1`):** `+0.033 pp` `cpu_total_pct` (`5.844% -> 5.877%`, `< 0.3 pp` target), `+0.62 MiB` RSS (`172.04 -> 172.66 MiB`), `0` dropped frames/records (`PROVEN`).
4. Implemented **E2 (`scripts/win-evidence.ps1` + `scripts/win-evidence-analyze.ps1`)** in pure ASCII targeting Windows PowerShell 5.1 (English PDH counters via `PdhAddEnglishCounterW`, `PROCESS_MEMORY_COUNTERS_EX2`/`EX`, `VirtualQueryEx` 3-checkpoint snapshots, WER/TDR events, default redaction, `-SelfTest`, `-DryRun`).
5. **Host gaps:** Neither `pwsh` nor Windows `FFMPEG_DIR` is installed on this Linux host, so PowerShell execution (`-SelfTest`, synthetic analyzer test) and Windows `--features video` compilation/runtime are explicitly **`UNVERIFIED`**; no claims are made about Windows D3D11VA/UMA memory behavior.

---

## Commit Table

| Hash | Tujuan | Label Bukti | Cara Revert |
|---|---|---|---|
| `0320cb5` | `docs/FRAME_TRACE.md`: spesifikasi `# schema=1`, jangkar waktu, 26 kolom, aturan nol-overhead | `PROVEN` (file committed) | `git revert 0320cb5` |
| `90b8450` | E1 implementasi trace per-frame (`frame_trace.rs`, `build.rs`, `VideoBackend`, `ShmSink`, `WindowsDirectSink`/`D3D11Renderer`, `ResourceManager::free`, `main.rs`, `downscale_bench.rs`) | `PROVEN` (Linux tests, VAAPI CSV smoke test, N=5 overhead bench, Windows `--no-default-features` check) | `git revert 90b8450` |
| `4ad07ea` | E2 `scripts/win-evidence.ps1` dan `scripts/win-evidence-analyze.ps1` (PS 5.1, P/Invoke PDH/mem/regions, redaksi, cross-check analyzer) | `TRACED` (pure ASCII / zero PS7 operators verified mechanically; runtime `UNVERIFIED`) | `git revert 4ad07ea` |

---

## Skema Trace (`# schema=1`) & Sumber Tiap Kolom

Header lines ([`nativis-core/core/src/frame_trace.rs`](file:///home/exiro/Workspace/nativis/nativis-core/core/src/frame_trace.rs), [`docs/FRAME_TRACE.md`](file:///home/exiro/Workspace/nativis/docs/FRAME_TRACE.md)):
- `# schema=1`, `# git_commit=<sha>` (via `nativis-core/core/build.rs`), `# platform=windows|linux|other`
- `# anchor_utc_ms=...`, `# anchor_counter_ticks=...`, `# counter_freq_hz=...` (`QueryPerformanceFrequency` on Windows [`DOC`]; `1000000000` `CLOCK_MONOTONIC` ns on Linux [`TRACED`])
- `# os_sample_interval=...`, `# env_decode=... env_downscale=... env_target_res=... env_d3d11_zero_copy=... env_d3d11_gpu_pref=...`
- `# dxgi_adapter ...` (`IDXGIAdapter1::GetDesc1`, `nativis-platform/windows/src/d3d11_renderer.rs:587-612`)
- `# stream_meta ...` & `# d3d11_decoder_tex ...` (`AVHWFramesContext` + `ID3D11Texture2D::GetDesc`, `plugins/video_backend/src/lib.rs:1198-1291`)
- `# dropped_records=<N>` (only emitted on shutdown if ring sends dropped > 0)

### Fixed 26 CSV Columns (`frame_trace::CSV_HEADER`)

| Col # | Nama Kolom | Sumber Kode / Dokumen | Label | Kapan Kosong (`""`) & Alasan |
|---|---|---|---|---|
| 1 | `frame_idx` | `VideoBackend` counter (`plugins/video_backend/src/lib.rs:1659, 2165`) | `TRACED` | Tidak pernah |
| 2 | `pts_us` | `(pts * tb_num / tb_den) * 1e6` | `TRACED` | Tidak pernah |
| 3 | `resource_id` | `ResourceHandle.0` (`plugins/video_backend/src/lib.rs:1036, 1104`) | `TRACED` | Frame yang di-drop di `VideoBackend::update()` sebelum registrasi |
| 4 | `t_decode_done_ticks` | `now_ticks()` tepat setelah `receive_frame` (`lib.rs:1579-1581`) | `TRACED` | Tidak pernah |
| 5 | `t_transfer_done_ticks` | `now_ticks()` tepat setelah `av_hwframe_transfer_data` (`lib.rs:1887`) | `TRACED` | Tidak pernah (sama dengan `t_decode_done_ticks` pada SW/zero-copy) |
| 6 | `t_submit_ticks` | `ShmSink::submit` (`transport-shm/src/lib.rs:264-265`) / `WindowsDirectSink::submit` (`windows/src/sink.rs:157-159`) | `TRACED` | Jika frame di-drop sebelum `submit()` |
| 7 | `t_present_ticks` | Setelah publish SHM (`transport-shm/src/lib.rs:534-535`) / setelah `Present` (`windows/src/sink.rs:261`) | `TRACED` | Jika di-drop sebelum present / throttled |
| 8 | `t_release_ticks` | `ResourceManager::free` (`core/src/resource.rs:200`) | `TRACED` | Frame masih live saat shutdown/flush atau ter-evict dari join table (`MAX_INFLIGHT_JOIN=64`) |
| 9 | `decoder_slice_idx` | `AVFrame.data[1] as usize as u32` pada D3D11VA (`libavutil/hwcontext_d3d11va.h`) | `DOC` + `TRACED` | Software decode atau non-D3D11VA (VAAPI opaque surface handle bukan array index) |
| 10 | `decoder_slice_bytes` | D3D11: dari `D3D11_TEXTURE2D_DESC` (`W*H*3/2` NV12, `W*H*3` P010); VAAPI: `hw_transferred_bytes` | `TRACED` | Software decode |
| 11 | `decoder_pool_bytes` | D3D11: `ArraySize * slice_bytes`; VAAPI/HW fallback: `initial_pool_size.max(1) * slice_bytes` | `TRACED` | Software decode |
| 12 | `transfer_buf_bytes` | `hw_transferred_bytes(&transferred)` (`lib.rs:1293-1312`) | `TRACED` | Software decode (`0`) atau `d3d11va+zero_copy` (`0`) |
| 13 | `slot_idx` | Indeks `0..3` pool `PlanarSlot` | `TRACED` | `d3d11va+zero_copy` |
| 14 | `slot_hit` | `1` reuse via `Arc::get_mut`, `0` alokasi baru | `TRACED` | `d3d11va+zero_copy` |
| 15 | `slot_strong_count` | `Arc::strong_count` sebelum reuse (`0` jika slot `None`) | `TRACED` | `d3d11va+zero_copy` |
| 16 | `slot_bytes` | `y_plane.len() + uv_plane.len()` | `TRACED` | `0` pada `d3d11va+zero_copy` |
| 17 | `pool_total_bytes` | Jumlah byte seluruh 4 slot `PlanarSlot` aktif | `TRACED` | `0` pada `d3d11va+zero_copy` |
| 18 | `sink_upload_bytes` | `ShmSink`: `frame_size_bytes`; `D3D11Renderer`: ukuran staging/dynamic upload textures | `TRACED` | Jika tidak masuk sink |
| 19 | `renderer_live_bytes` | `D3D11Renderer`: `nv12_gpu_texture` + swapchain backbuffers (`0` di Linux `ShmSink`) | `TRACED` | Jika tidak masuk sink |
| 20 | `live_frames` | Slot dengan `strong_count > 1` + keeper zero-copy aktif | `TRACED` | Tidak pernah |
| 21 | `accounted_live_bytes` | `pool_total_bytes + transfer_buf_bytes + sink_upload_bytes` (`frame_trace.rs:386-389`) | `TRACED` | Tidak pernah |
| 22 | `os_working_set_bytes` | Linux: `/proc/self/statm` resident * `page_size`; Windows: `PROCESS_MEMORY_COUNTERS_EX/EX2::WorkingSetSize` (`sink.rs:100`) | `TRACED` / `DOC` | Jika `OS_INTERVAL > 1` (frame non-sampling) atau gagal query |
| 23 | `os_private_bytes` | Linux: `(resident - shared) * page_size`; Windows: `PrivateUsage` | `TRACED` / `DOC` | Jika `OS_INTERVAL > 1` atau gagal query |
| 24 | `os_private_ws_bytes` | Windows: `PROCESS_MEMORY_COUNTERS_EX2::PrivateWorkingSetSize` (Win10/11 22H2+ `DOC`) | `DOC` | Linux (tidak tersedia di `statm`), Windows `< 22H2`, atau frame non-sampling |
| 25 | `gpu_local_bytes` | Windows: `IDXGIAdapter3::QueryVideoMemoryInfo(0, LOCAL).CurrentUsage` (`d3d11_renderer.rs:614`) | `DOC` + `TRACED` | Linux (`ShmSink` tidak pegang DXGI) atau tanpa `IDXGIAdapter3` |
| 26 | `gpu_nonlocal_bytes` | Windows: `IDXGIAdapter3::QueryVideoMemoryInfo(0, NON_LOCAL).CurrentUsage` (`d3d11_renderer.rs:614`) | `DOC` + `TRACED` | Linux atau tanpa `IDXGIAdapter3` |

---

## Overhead E1 ON vs OFF (`N=5` Bergantian di Linux)

Konfigurasi pengukuran:
- Harness: `downscale_bench` release (`system-dynamic`, `avutil 60.26.103`), `/nativis_bench_shm_<pid>` privat (`/dev/shm/nativis_shm` tidak disentuh).
- Klip: `vp9_4k30.mp4` (`3840x2160` 30fps VP9, `NATIVIS_DECODE=auto` -> `vaapi+cpu_readback`, `NATIVIS_VIDEO_DOWNSCALE=off`).
- Jadwal: `N=5` ronde bergantian `off/on` (ganjil) dan `on/off` (genap), `5s` warmup + `30s` measure + `10s` cooldown. Trace ON memakai `NATIVIS_FRAME_TRACE_OS_INTERVAL=1` (terpadat).

| Kondisi | N | FPS (`median [min-max]`) | CPU Total % (`median [min-max]`) | CPU 1-Core % (`median [min-max]`) | RSS MiB (`median [min-max]`) | Dropped Frames / Trace Drops |
|---|---|---|---|---|---|---|
| `trace_off` | 5 | `20.93 [17.20-22.93]` | `5.844 [5.767-6.039]` | `93.50 [92.27-96.63]` | `172.04 [171.97-172.20]` | `0` / N/A |
| `trace_on` (`OS_INTERVAL=1`) | 5 | `20.30 [18.30-21.93]` | `5.877 [5.737-6.000]` | `94.03 [91.80-96.00]` | `172.66 [172.46-172.91]` | `0` / `0` |
| **Delta (ON − OFF)** | 5 | `-0.63 fps` (within VAAPI thermal variance `[17.2-22.9]`; R1 ON `21.93` > OFF `19.60`) | **`+0.033 pp`** (`< 0.3 pp`) | `+0.53 pp` | **`+0.62 MiB`** (4096-slot ring + thread) | `0` |

Kesimpulan `PROVEN` di Linux: Overhead CPU total per-frame dengan `/proc/self/statm` setiap frame (`OS_INTERVAL=1`) hanya **`+0.033 pp`**, jauh di bawah batas `0.3 pp`. Default `NATIVIS_FRAME_TRACE_OS_INTERVAL=1` aman dipertahankan.

---

## Hasil Compile-Check & Test

- `cargo fmt --check`: `PASS` (exit 0) — `PROVEN`
- `cargo clippy --workspace --all-targets -- -D warnings`: `PASS` (exit 0) — `PROVEN`
- `cargo test --workspace`: `90 passed, 0 failed, 2 ignored` (termasuk 3 unit test baru di `nativis-core::frame_trace::tests`: `disabled_trace_performs_no_io_and_reports_false`, `ring_drops_without_blocking_when_full_and_counts_drops`, `writer_joins_decode_sink_release_into_schema1_csv`) — `PROVEN`
- `cargo check --target x86_64-pc-windows-gnu -p nativis --no-default-features`: `PASS` (exit 0; memeriksa `nativis-core`, `nativis-platform-windows` termasuk `QueryVideoMemoryInfo`, `GetProcessMemoryInfo` EX2/EX, `QueryPerformanceCounter`) — `PROVEN`
- `cargo check --target x86_64-pc-windows-gnu -p nativis --features video`: **`UNVERIFIED` (blocked)** — `ffmpeg-sys-next` gagal karena `FFMPEG_DIR` / Windows cross-libav tidak terpasang di host Linux.

---

## Prosedur Uji Pemilik di VM / Mesin Windows (≤ 10 Langkah)

1. Salin `target\release\nativis.exe`, seluruh DLL FFmpeg (`avcodec*.dll`, `avutil*.dll`, `swscale*.dll`, ...), klip 4K uji (disarankan H.264 + HEVC), dan folder `scripts\` ke mesin Windows.
2. Buka PowerShell biasa (tidak perlu Admin kecuali memakai `-Etl`). Masuk ke folder root proyek.
3. Jalankan preflight **SelfTest** (tidak menjalankan aplikasi, tidak mengubah ExecutionPolicy global):
   `powershell -ExecutionPolicy Bypass -File scripts\win-evidence.ps1 -SelfTest -NativisExe .\nativis.exe`
4. Periksa output SelfTest: pastikan `P/Invoke loaded: True`, status `GPU Process Memory` PDH counter, dan apakah adapter terdeteksi sebagai fisik atau virtual.
5. Verifikasi urutan matriks dengan `-DryRun` (mis. 1 klip, 2 mode, 1 ulangan):
   `powershell -ExecutionPolicy Bypass -File scripts\win-evidence.ps1 -DryRun -NativisExe .\nativis.exe -Clips .\clip_4k.mp4 -DownscaleModes off,cpu -ZeroCopyModes 0 -GpuPreferences auto -Repeats 1`
6. Jalankan **mini-run smoke** (1 klip, `off` vs `cpu`, `1` ulangan, durasi `30s`) untuk memverifikasi `trace-frames.csv`, `sampler.csv`, dan `summary.md`:
   `powershell -ExecutionPolicy Bypass -File scripts\win-evidence.ps1 -NativisExe .\nativis.exe -Clips .\clip_4k.mp4 -DownscaleModes off,cpu -ZeroCopyModes 0 -GpuPreferences auto -Repeats 1 -DurationSec 30`
7. Periksa blok **"Environment & Validity Verdict"** di `evidence-*\summary.md`. Jika tertulis **virtual display adapter** atau **decode bukan `d3d11va`**, hasil VM tersebut hanya valid untuk memverifikasi tooling/skema — **harus diulang di mesin Windows fisik ber-GPU hardware untuk kesimpulan D3D11VA/UMA**.
8. Untuk matriks penuh default (2 klip × 4 downscale × 2 zero_copy × 3 gpu_pref × 3 ulangan = **144 run** × `(10s + 60s + 15s) = 85s/run` ≈ **3,4 jam**; disarankan mempersempit dulu mis. `-Clips clip_h264.mp4 -DownscaleModes off,cpu,gpu -ZeroCopyModes 0,1 -GpuPreferences minimum_power,high_performance -Repeats 3` = 36 run ≈ **51 menit**):
   `powershell -ExecutionPolicy Bypass -File scripts\win-evidence.ps1 -NativisExe .\nativis.exe -Clips .\clip_h264.mp4 -DownscaleModes off,cpu,gpu -ZeroCopyModes 0,1 -GpuPreferences minimum_power,high_performance -Repeats 3`
9. Kirim file `evidence-<timestamp>.zip` + `SHA256SUMS` (nama komputer, username, dan `%USERPROFILE%` sudah di-redaksi secara default).

---

## Daftar `UNVERIFIED` Lengkap

1. **Kompilasi `plugins/video_backend` target Windows (`--features video`)** (pemanggilan `AVHWFramesContext` & `ID3D11Texture2D::GetDesc` pada `AV_PIX_FMT_D3D11`):
   - Perintah verifikasi di Windows / MSYS2 dengan FFmpeg dev terpasang: `cargo check -p nativis --features video` atau `cargo build --release --features video`
2. **Runtime Windows E1 (`QueryPerformanceCounter`, `PROCESS_MEMORY_COUNTERS_EX2`, `IDXGIAdapter3::QueryVideoMemoryInfo`, `# d3d11_decoder_tex`, `decoder_slice_idx`)**:
   - Verifikasi: jalankan `NATIVIS_FRAME_TRACE=trace.csv .\nativis.exe <clip.mp4>` selama ~15 detik lalu cek kolom 9–11 & 22–26.
3. **Eksekusi `scripts/win-evidence.ps1` & `scripts/win-evidence-analyze.ps1` (`pwsh` tidak terpasang di host Linux ini)**:
   - Verifikasi di Windows PowerShell 5.1: `-SelfTest`, `-DryRun`, serta menjalankan `win-evidence-analyze.ps1` terhadap folder data uji sintetis atau hasil `-DurationSec 30`.
4. **Kesesuaian nilai OS internal (`trace-frames.csv`) vs external (`sampler.csv`) & sumber sebenarnya "400 MB" di D3D11VA/UMA Windows**:
   - Verifikasi: periksa `summary.md` tabel steady-state `unaccounted_mib`, `decoder_pool_mib`, dan `gpu_nonlocal_bytes` dari run hardware fisik Windows.

---

## Keputusan yang Diparkir & Ketidakpastian
- **Diparkir:** Perubahan ukuran pool decoder FFmpeg, `extra_hw_frames`, jumlah `PlanarSlot` (4), dan default `auto` / `NATIVIS_D3D11_ZERO_COPY` sengaja **tidak disentuh** sampai data Windows E1+E2 memberi angka pasti pemilik memori.
- **Ketidakpastian:**
  1. Pada beberapa driver WDDM Windows 10/11 UMA (Intel/AMD), apakah `PrivateUsage` bertambah seiring alokasi `ID3D11Texture2D` D3D11VA atau hanya muncul di `Shared GPU Memory` (`DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL`) + kernel pool — hanya bisa dijawab di mesin Windows fisik.
  2. Apakah `GetProcessMemoryInfo(..., PROCESS_MEMORY_COUNTERS_EX2)` mengembalikan `TRUE` pada semua build Windows 10/11 target, atau jatuh ke fallback `PROCESS_MEMORY_COUNTERS_EX` (dalam hal ini `os_private_ws_bytes` dari dalam proses kosong, namun masih dapat di-cross-check lewat P/Invoke `win-evidence.ps1` bila EX2 didukung di mesin sampling).
  3. Karena `pwsh` tidak tersedia di host ini, sintaks PS 5.1 kedua skrip telah diaudit secara mekanis (pure ASCII, 0 operator PS7), tetapi belum pernah dieksekusi oleh parser PowerShell sungguhan.
