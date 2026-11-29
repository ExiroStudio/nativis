# Roadmap Optimasi Memori, Transfer Frame, & High Refresh Rate (120/144 FPS)

- **Tanggal:** 2026-11-29
- **Konteks kode:** branch `fix/windows-multimonitor-and-perf` (basis `main` `591e800`)
- **Prinsip acuan:** [`DECISIONS.md`](DECISIONS.md) (D1–D7: plugin-first, C ABI, CPU/RAM mengungguli single-binary purity, CPU baseline wajib tetap jalan, no silent fallback, evidence before fixes).
- **Dokumen terkait:** [`MEMORY_ALLOCATION.md`](MEMORY_ALLOCATION.md) (hasil pengukuran dasar 2026-11-10) dan [`ARCHITECTURE_REVIEW_2026-11.md`](ARCHITECTURE_REVIEW_2026-11.md).

> **Catatan label:** Fakta arsitektur saat ini ditandai **`[TRACED]`** berdasarkan kode sumber; angka penghematan / desain mendatang ditandai **`[PROPOSAL]`**.

---

## 1. Perjalanan Memori (Memory Flow) per Frame Saat Ini

Patokan ukuran frame mentah:
- **4K (`3840×2160`) NV12** = $3840 \times 2160 \times 1.5 \approx \mathbf{12.44\text{ MB}}$ | **RGBA** = $\mathbf{33.18\text{ MB}}$
- **1080p (`1920×1080`) NV12** = $\mathbf{3.11\text{ MB}}$ | **RGBA** = $\mathbf{8.29\text{ MB}}$

### 1.1 Windows Multi-Monitor (1 Proses: `nativis.exe` + Direct3D 11)

1. **`d3d11va+zero_copy` (`NATIVIS_D3D11_ZERO_COPY=1`) — `[TRACED]`**
   - `D3D11Renderer` memilih adapter `DXGI_GPU_PREFERENCE_MINIMUM_POWER` (mis. Intel UHD Graphics `DedicatedVRAM=128 MB`) kecuali di-override `NATIVIS_D3D11_GPU_PREFERENCE` ([`d3d11_renderer.rs`](../nativis-platform/windows/src/d3d11_renderer.rs)).
   - FFmpeg D3D11VA (`threads=1`, `extra_hw_frames=3`) mengalokasi `ID3D11Texture2D` Array (`D3D11_BIND_DECODER | D3D11_BIND_SHADER_RESOURCE`): ~16–19 slice × 12.44 MB (+ alignment driver). Pada iGPU UMA, seluruh pool di atas 128 MB berada di **Shared System RAM**.
   - Jalur frame Rust (`av_frame_clone` → `bounded(1)` → `cached_frame` → `last_handle` via `GpuTextureResource` + `AvFrameKeeper`) melakukan **0 byte copy CPU**.
   - `WindowsDirectSink::submit` memanggil `draw_d3d11_texture` → `CopySubresourceRegion` GPU-to-GPU ke `self.nv12_gpu_texture` (**12.44 MB** @ 4K).
   - `draw_pipeline()` me-render **1 `nv12_gpu_texture` yang sama** ke N swapchain per monitor (`BufferCount: 2` Flip Discard; mis. `1920×1080` ≈ 16.6 MB + `1280×720` ≈ 7.4 MB).

2. **`d3d11va+cpu_readback` (`NATIVIS_D3D11_ZERO_COPY=0`) — `[TRACED]`**
   - `av_hwdevice_ctx_create(..., NULL)` membuat device D3D11VA terpisah (`D3D11_BIND_DECODER` saja, `extra_hw_frames=0`).
   - **Copy #1 (GPU → CPU):** `av_hwframe_transfer_data` → `transferred` (`Video`, **12.44 MB** + staging internal FFmpeg **12.44 MB**).
   - **Konversi opsional (jika bukan NV12):** `swscale` → `nv12` (`Video`, **+12.44 MB**).
   - **Copy #2 (CPU → Pool):** `copy_from_slice` → `pool: [Option<PlanarSlot>; 4]` (**~49.8 MB** @ 4K, untuk 4 frame hidup bersamaan: `last_handle`, `cached_frame`, `bounded(1)`, dan slot aktif decoder).
   - **Copy #3 (CPU → GPU):** `Map(D3D11_MAP_WRITE_DISCARD)` ke `y_texture` + `uv_texture` (`D3D11_USAGE_DYNAMIC`, 12.44 MB + driver rename ring 2–3× ≈ 25–37 MB) → digambar ke tiap monitor.

3. **`software` Decode & Static Image (`image_backend`) — `[TRACED]`**
   - Software decode (`threads=4` `FF_THREAD_FRAME` untuk 4K): RAM internal `libavcodec` ±183 MB + `nv12` `swscale` (12.44 MB) + `PlanarSlot` 4 slot (49.8 MB) + D3D11 `DYNAMIC` textures.
   - `ImageBackend` membebaskan `CpuBuffer` pada tick kedua via `free_on_next_update` ([`plugins/image_backend/src/lib.rs`](../plugins/image_backend/src/lib.rs)), tetapi `rgba_texture` di `D3D11Renderer` belum di-drop saat wallpaper berganti ke video.

### 1.2 Linux Multi-Monitor (2 Proses: `nativis` daemon + `plasmashell` via `/dev/shm`)

1. **`vaapi+cpu_readback` / `software` → KDE Plasma (`kde-wayland` & `kde-x11`) — `[TRACED]`**
   - **Proses daemon:** menghasilkan `transferred` (12.44 MB) + *(opsional)* `nv12` `swscale` (12.44 MB) + `PlanarSlot` 4 slot (49.8 MB), lalu **Copy #3** ke `/dev/shm/nativis_shm` via `ShmSink`.
   - `detect_initial_shm_size()` di KDE X11/Wayland mengalokasi `(w * h * 4) + 4096` (ukuran RGBA: **33.2 MB** di monitor 4K) walau video NV12 hanya butuh **12.44 MB**, dan `ShmSurface::resize()` belum mendukung `shrink()`.
   - **Proses `plasmashell` (multi-monitor):** tiap monitor memiliki 1 instance QML [`NativisItem`](../nativis-platform/kde-wayland/plasma-plugin-qml/nativisitem.cpp) & `NativisConsumer`.
     - `/dev/shm/nativis_shm` di-`mmap` bersama (halaman fisik kernel terbagi), **tetapi di OpenGL tiap monitor mengalokasikan `m_yTex` + `m_uvTex` sendiri (`12.44 MB × N monitor`)** dan menjalankan `glTexSubImage2D` terpisah N kali per frame.
     - Jika jalur `nativis_get_pixels` pernah terpanggil (mis. cold frame atau `NATIVIS_DEBUG_FORCE_RGBA`), `fallback_buffer` RGBA (**33.2 MB × N monitor**) bertahan di memori tanpa di-shrink saat kembali ke NV12.

2. **Standalone Wayland (`nativis-platform/wayland`) — `[TRACED]`**
   - 1 proses via `wgpu` (`WaylandWgpuRenderer`), masih menanggung `transferred` + `PlanarSlot` 4 slot + `queue.write_texture`. Saat ini baru membuat 1 `wl_surface` di [`shell.rs`](../nativis-platform/wayland/src/shell.rs).

---

## 2. Daftar Peluang Pemangkasan RAM Ekstrem `[PROPOSAL]`

Diurutkan dari dampak penghematan terbesar hingga pembersihan kecil:

| # | Optimasi | Target Platform | Estimasi Hemat (4K) | Catatan Teknis & Kepatuhan D1–D7 |
|---|---|---|---|---|
| 1 | **Pre-compiled Whole Video Background Cache** *(lihat §3)* | Windows & Linux | **~150–300+ MB** (DPB 4K ikut menyusut ke 1080p!) | Mengganti video 4K → resolusi `max(monitor)` di cache disk lalu di-swap via `RuntimeCommand::OpenAndSwap`. Satu-satunya metode yang mengecilkan pool DPB GPU 4K di Intel UHD UMA (~240 MB → ~60 MB) sekaligus menurunkan CPU & SHM 4×. |
| 2 | **Downscale GPU sebelum Readback** (`ID3D11VideoProcessorBlt` / `scale_vaapi`) | Windows (`cpu_readback`) & Linux (`vaapi+cpu_readback`) | **~75% buffer CPU/SHM/GL** (`PlanarSlot` `50 → 12.4 MB`, SHM `33 → 3.1 MB`) | Saat video lebih besar dari resolusi `max(monitor)`, lakukan resize di media engine GPU *sebelum* `av_hwframe_transfer_data`. Juga memangkas CPU readback & bandwidth transfer ~4× (dari ~6% ke ~1.5% CPU). |
| 3 | **Hapus Copy #2 & buffer `transferred`/`nv12` via `av_buffer_create`** | Windows & Linux (`cpu_readback` & `software`) | **12.4–24.9 MB** | Sesuai catatan R6b di [`plugins/video_backend/src/lib.rs`](../plugins/video_backend/src/lib.rs): bungkus slot `PlanarSlot` menjadi `AVBufferRef` untuk `dst->buf[0]` pada `av_hwframe_transfer_data`, atau langsung jadi target `swscale`. |
| 4 | **Linux KDE Zero-Copy via VAAPI DMA-BUF** (`AV_PIX_FMT_DRM_PRIME`) | Linux (KDE Wayland/X11 & `wgpu`) | **~82–100 MB** + hapus 4× salinan frame | Ekspor prime FD ke `EGLImage` / `wgpu` dengan fallback otomatis tercatat (`info!`/`warn!`) ke jalur SHM baseline (D6, D7). |
| 5 | **Kurangi `PlanarSlot` 4 → 3 slot (lepas `PlanarBuffer` pasca-`submit`)** | Windows (`cpu_readback`) & Linux (`ShmSink`) | **~12.44 MB** | GPU texture / `/dev/shm` sudah memegang salinan frame setelah `submit()`; `last_handle` tidak wajib terus menahan `Arc<[u8]>` CPU selama jeda 33 ms (`Redraw` dapat me-re-present tekstur/SHM yang sudah ada). |
| 6 | **Linux SHM: ukuran awal hemat + `ShmSurface::shrink()`** | Linux KDE (`kde-wayland`, `kde-x11`, `transport-shm`) | **20.7 MB** (4K) s.d. **~100 MB** (pasca-8K image) | Inisialisasi SHM seukuran NV12 atau minimal (jangan selalu `w*h*4`), dan izinkan `resize()` menyusutkan `/dev/shm` saat ukuran frame turun permanen. |
| 7 | **Bersihkan `fallback_buffer` per-monitor & share GL texture antar monitor** | Linux KDE (`plasma-plugin`, `nativisitem.cpp`) | **33.2 MB × N** (jika pernah fallback) + **12.44 MB × (N-1)** | Shrink `fallback_buffer` ke 0 saat NV12 aktif; jika monitor berada dalam context GL bersama (X11/shared QSG), pertimbangkan berbagi 1 set `m_yTex`/`m_uvTex`. |
| 8 | **Bebaskan tekstur mode sebelumnya saat swap format (`Video ↔ Image`)** | Windows (`D3D11Renderer`) & Linux KDE (`NativisItem`) | **12.4–33.2 MB** per swap | Saat pindah ke `Rgba`, drop `y_texture`/`uv_texture`/`nv12_gpu_texture`; saat pindah ke `Nv12`/`ZeroCopy`, drop `rgba_texture` (hal sama untuk `m_rgbaTex` vs `m_yTex`/`m_uvTex`). |
| 9 | **Windows `zero_copy`: `extra_hw_frames` 3 → 2 atau SRV langsung `TEXTURE2DARRAY`** | Windows (`zero_copy`) | **~12.4–15 MB** | Jika `CopySubresourceRegion` ke `nv12_gpu_texture` tetap dipakai, `last_handle` cukup dilepas pasca-`submit` (`extra_hw_frames = 2`); atau langsung buat `ID3D11ShaderResourceView` (`TEXTURE2DARRAY`, `FirstArraySlice = subresource_index`) tanpa `nv12_gpu_texture` (wajib clear SRV saat `close()`). |
| 10 | **`ImageBackend` auto-target monitor resolution** | Windows & Linux (`image_backend`) | **25–100+ MB** pada gambar 4K/8K | Otomatis baca resolusi max monitor (seperti sekarang baru via `NATIVIS_TARGET_RESOLUTION` manual) agar gambar 8K tidak mengisi GPU/SHM hingga 132 MB. |

---

## 3. Desain "Pre-Compiled Whole Video" (Background Optimization) `[PROPOSAL]`

### 3.1 Mengapa Tidak Cukup Downscale Per-Frame Saja?
Pada codec H.264/HEVC 4K, decoder GPU (maupun software) **wajib menyimpan 16–19 reference frame resolusi 4K** (`~200–250 MB` pada iGPU Intel UHD UMA). Mengubah ukuran frame *setelah* decode tidak mengurangi ukuran pool reference frame tersebut.

Dengan men-transcode file sumber ke resolusi monitor terbesar sekali saja dan menukarnya lewat `RuntimeCommand::OpenAndSwap`, **seluruh rantai (DPB decoder GPU + readback + SHM + GPU upload)** ikut mengecil 4× (dari 4K → 1080p: RAM turun ke level ~80–110 MB).

### 3.2 Alur Bertahap Tanpa Memblokir User
1. **Saat `Open` video baru (`T = 0`):**
   - Hitung target resolusi: `target = max_monitor_bounds()` (pada setup `1920×1080` + `1280×720`, target = `1920×1080`, bukan monitor terkecil agar layar utama tetap tajam).
   - Jika sumber $\le$ `target`, langsung putar file asli (tanpa transcode).
   - Cek cache disk (`%LOCALAPPDATA%\nativis\cache\video\` di Windows, `$XDG_CACHE_HOME/nativis/video/` di Linux) berdasarkan key `(canonical_path, file_size, mtime, target_w, target_h)`.
   - Jika cache valid sudah ada → langsung buka file cache. Jika belum ada → **tetap putar video asli seketika** agar desktop tidak blank/menunggu.
2. **Background Transcode Worker (prioritas rendah):**
   - Jalankan di thread/subproses dengan CPU priority rendah (`BELOW_NORMAL_PRIORITY_CLASS` di Windows, `nice` di Linux) dan dukungan cancelation (`AtomicBool`) jika user mengganti wallpaper sebelum selesai.
   - Prioritaskan **hardware encoder + hardware scaler** (`h264_qsv` / `h264_vaapi` / `h264_nvenc` / `h264_amf`) agar proses cepat dan CPU tetap dingin; fallback tercatat ke `libx264 -preset veryfast -crf 18` bila tidak tersedia.
   - Tulis ke `*.tmp.mp4` lalu `rename` atomik saat selesai 100%.
3. **Swap Atomik:**
   - Worker mengirim `RuntimeCommand::OpenAndSwap` ke file cache 1080p; `video_backend` menutup stream 4K lama (melepas pool 200+ MB) dan memutar versi teroptimasi secara mulus.
4. **Kebijakan Pengaman:**
   - Jangan hapus file asli user; simpan cache di direktori cache OS dengan **LRU cap** (mis. `512 MB` – `1 GB`).
   - Tambah guard durasi/ukuran maksimal atau opsi `UserConfig` (mis. `auto_optimize_resolution`) agar video berdurasi puluhan menit tidak diam-diam memenuhi disk/CPU.
   - Jika user menyambungkan monitor 4K di kemudian hari, cache 1080p di-bypass dan kembali memakai sumber asli 4K.

---

## 4. Evaluasi Kompresi Buffer (`LZ4` / `Zstd` vs GPU `BCn`) `[ANALYSIS]`

| Pendekatan | Cocok untuk Video (30–144 FPS)? | Cocok untuk Gambar Statis (`ImageBackend`)? | Penjelasan |
|---|---|---|---|
| **CPU Lossless (`LZ4` / `Zstd`)** | **Tidak (kontraproduktif)** | Tidak perlu (`CpuBuffer` sudah di-`free` di tick ke-2) | Pada 4K @ 30 fps (`373 MB/s`), `LZ4` hanya menghemat ~10–15 MB di pool (rasio video natural ~1.2–1.5×), tetap butuh buffer dekompresi 12.4 MB untuk upload GPU, dan membebani CPU terus-menerus. |
| **GPU Block Compression (`BC4`/`BC5` untuk NV12, `BC1`/`BC7` untuk RGBA)** | **Tidak** (encoding realtime terlalu mahal) | **Sangat cocok** (hemat **4×–8×** VRAM tekstur: 4K RGBA `33.2 MB → 4.15–8.3 MB`) | GPU men-decompress `BCn` di hardware sampler secara gratis (0 buffer sementara), tetapi encoding `BC4`/`BC5`/`BC7` per frame jauh lebih berat daripada NV12 biasa. Untuk gambar statis, encode dilakukan **1× saat load** saja. |
| **Hardware Compression (`Intel CCS` / `NVIDIA DCC`)** | **Ya (otomatis jika tekstur `USAGE_DEFAULT`)** | Ya | Driver GPU otomatis mengompresi tekstur `DEFAULT` (tidak aktif penuh pada `D3D11_USAGE_DYNAMIC` + `WRITE_DISCARD`). |

---

## 5. Kesiapan Arsitektur untuk >60 FPS (`120` / `144 FPS`)

### 5.1 Yang Sudah Siap `[TRACED]`
- [`VideoBackend::next_deadline()`](../plugins/video_backend/src/lib.rs) memakai delta PTS (`~8.33 ms` @ 120 fps, `~6.94 ms` @ 144 fps), tidak mengunci frame rate ke 60 Hz.
- `RuntimeCommand::SetFps(fps)` di [`conductor.rs`](../nativis-core/runtime/src/conductor.rs) mendukung target FPS dinamis.
- Windows memakai `Present(1, 0)` di output 0 (mengikuti refresh rate monitor utama, mis. 144 Hz); Linux KDE memakai `FUTEX_WAKE` event-driven; standalone Wayland memakai `PresentMode::AutoVsync`.

### 5.2 5 Bottleneck yang Harus Diselesaikan Sebelum 120/144 FPS Stabil `[TRACED]`
1. **Resolusi timer Windows `15.6 ms` (Kritis):** `conductor.rs` tidur lewat `command_rx.recv_timeout(capped)`. Tanpa `timeBeginPeriod(1)` atau Waitable Timer presisi tinggi (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) di Windows, tidur `6.9 ms` (`144 fps`) akan oversleep ke `~15.6 ms` (~64 FPS).
2. **Bandwidth `cpu_readback` pada 4K:** Dari pengukuran Windows 4K (`avg_transfer_us=5753µs + avg_copy_us=1014µs ≈ 6.77 ms`), jalur readback 4K hampir menghabiskan budget `6.94 ms` (144 FPS) sebelum render. **4K 120/144 FPS butuh jalur GPU Zero-Copy** (`d3d11va+zero_copy` / VAAPI DMA-BUF) atau downscale ke 1080p terlebih dahulu.
3. **Monitor refresh campuran (60 Hz + 144 Hz) di Windows:** [`d3d11_renderer.rs`](../nativis-platform/windows/src/d3d11_renderer.rs) menyinkronkan `Present(1, 0)` pada output `0` (`Primary` monitor); jika monitor utama 60 Hz dan sekunder 144 Hz, seluruh loop tetap tertahan 60 Hz.
4. **Hardcoded `target_fps: 60` di [`src/main.rs`](../src/main.rs#L335) & `bounded(1)`:** `RuntimeConfig` awal belum membaca `UserConfig.target_fps` dan tidak otomatis menyamakan dengan refresh rate output tertinggi; sementara `bounded(1)` sensitif terhadap jitter sub-7 ms pada 144 FPS (perlu dipertimbangkan `bounded(2)` khusus mode zero-copy/120+ Hz dengan bukti pengukuran).
5. **Overhead GUI thread `plasmashell` (`Qt::QueuedConnection`):** Pada KDE X11/Wayland, notifikasi tiap frame melewati Main GUI thread `plasmashell` + `glTexSubImage2D` × N monitor (`1.79 GB/s` per salinan pada 4K 144 Hz).
