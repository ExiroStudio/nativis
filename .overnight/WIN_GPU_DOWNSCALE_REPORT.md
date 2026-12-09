# Windows GPU Downscale (`D3D11VideoProcessor`) Report (`feat/win-gpu-downscale`)

## TL;DR
1. Verified §2 facts from installed FFmpeg 9.0 (`hwcontext_d3d11va.h/.c`), `windows 0.58.0`, Microsoft Learn (`DOC`), and repo code (`TRACED`): `AV_PIX_FMT_D3D11` stores `ID3D11Texture2D*` in `data[0]` and slice index in `data[1]` (not `data[3]`), and readback mode owns an independent D3D11 device protected by `SetMultithreadProtected(TRUE)` + `AVD3D11VADeviceContext::lock/unlock`.
2. Committed **B1 design** ([`docs/WIN_GPU_DOWNSCALE_DESIGN.md`](file:///home/exiro/Workspace/nativis/docs/WIN_GPU_DOWNSCALE_DESIGN.md)) prior to code.
3. Implemented **B2** (`D3D11VideoScaler` in [`plugins/video_backend/src/d3d11_scale.rs`](file:///home/exiro/Workspace/nativis/plugins/video_backend/src/d3d11_scale.rs) + `PlanarPool` integration in [`plugins/video_backend/src/lib.rs`](file:///home/exiro/Workspace/nativis/plugins/video_backend/src/lib.rs)) behind **`NATIVIS_VIDEO_DOWNSCALE=gpu`**: `VideoProcessorBlt -> CopyResource -> Map(RowPitch) -> PlanarSlot`. `auto` policy, decoder pool, `4` slots, and zero-copy are unchanged.
4. Any failure logs one `warn!` (with step + `HRESULT`) and permanently disables VPP for that stream, falling back to `av_hwframe_transfer_data` without dropping frames (D7).
5. Pure-logic unit tests (`21` in `nativis-plugin-video`, `95` total workspace) and Linux checks pass, and `cargo check --target x86_64-pc-windows-gnu -p nativis --no-default-features` compiles; **Windows `--features video` compilation and Windows runtime behavior remain `UNVERIFIED`**.

---

## Commit Table

| Hash | Tujuan | Label Bukti | Cara Revert |
|---|---|---|---|
| `6ad6074` | B1 desain tertulis `docs/WIN_GPU_DOWNSCALE_DESIGN.md` & verifikasi fakta §2 (`DOC` / `TRACED`) | `DOC` + `TRACED` | `git revert 6ad6074` |
| `e285f63` | B2/B3 implementasi `D3D11VideoScaler` (`NATIVIS_VIDEO_DOWNSCALE=gpu`), `PlanarPool`, 5 test logika murni + 1 test `#[ignore]` hardware, ekstensi `win-mem-sample.ps1`, dan `win-compare-quality.ps1` | `PROVEN` (compile/test logika murni & `--no-default-features`); Windows `#[cfg(target_os="windows")]` + runtime `UNVERIFIED` | `git revert e285f63` |

---

## Fakta Terverifikasi (§2 & B1)

| Topik | Fakta & Bukti | Sumber | Label |
|---|---|---|---|
| Frame `AV_PIX_FMT_D3D11` | `data[0]` = `ID3D11Texture2D*`, **`data[1]`** = `(intptr_t)index` (koreksi atas wording `data[3]` pada prompt) | `libavutil/hwcontext_d3d11va.h:123-140`, `hwcontext_d3d11va.c:437-438`, `plugins/video_backend/src/lib.rs:1644-1647` | `DOC` + `TRACED` |
| Kepemilikan device pada CPU readback | Saat `NATIVIS_D3D11_ZERO_COPY=0`, `VideoBackend` memanggil `av_hwdevice_ctx_create(AV_HWDEVICE_TYPE_D3D11VA)` — device terpisah dari `D3D11Renderer` | `plugins/video_backend/src/lib.rs:705-812` | `TRACED` |
| Sinkronisasi `ID3D11DeviceContext` / `ID3D11VideoContext` | FFmpeg membuat device dgn `D3D11_CREATE_DEVICE_VIDEO_SUPPORT`, memanggil `ID3D10Multithread::SetMultithreadProtected(TRUE)`, serta memasang `AVD3D11VADeviceContext::lock/unlock` (`CreateMutex`); `D3D11Renderer` juga memanggil `SetMultithreadProtected(true)`. `D3D11VideoScaler` mengunci `D3D11ContextLockGuard` di setiap akses `video_context`/`device_context`. | `hwcontext_d3d11va.h:82-96`, `hwcontext_d3d11va.c:452,499,513-544,626,687-691`, `d3d11_renderer.rs:294,372-375` | `DOC` + `TRACED` |
| `CreateVideoProcessorInputView` pada `D3D11_BIND_DECODER` | Diperbolehkan selama resource `D3D11_USAGE_DEFAULT`, non-MSAA (`Count=1`), `D3D11_VPIV_DIMENSION_TEXTURE2D` + `ArraySlice` | Microsoft Learn `ID3D11VideoDevice::CreateVideoProcessorInputView` | `DOC` |
| Format & output bind flag | `CheckVideoProcessorFormat(in_fmt)` butuh `INPUT` (`0x1`); `CheckVideoProcessorFormat(NV12)` butuh `OUTPUT` (`0x2`); tekstur output YUV wajib `D3D11_BIND_RENDER_TARGET` (`0x20`) meski `CheckFormatSupport` 3D kadang meniadakan `RENDER_TARGET` | Microsoft Learn `CheckVideoProcessorFormat` & `CreateVideoProcessorOutputView`, `windows 0.58.0` `Direct3D11/mod.rs` | `DOC` |
| Kualitas & auto-processing driver | Driver dapat mengaktifkan filter otomatis bawaan kecuali dimatikan lewat `VideoProcessorSetStreamAutoProcessingMode(FALSE)`; algoritma scale ditentukan oleh `D3D11_VIDEO_USAGE_PLAYBACK_NORMAL` & driver. Color space diset eksplisit (`BT.709`/`BT.601`, studio `16-235` / full `0-255`). | Microsoft Learn `VideoProcessorSetStreamAutoProcessingMode` & `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` | `DOC` |
| WARP tidak mendukung Video Processor | `D3D_DRIVER_TYPE_WARP` mengembalikan `E_NOINTERFACE` pada `QueryInterface(ID3D11VideoDevice)` | Microsoft Learn Direct3D 11 Video / WARP | `DOC` |
| Perubahan dimensi mid-stream | `D3D11Renderer::draw_nv12` otomatis merealokasi `y_texture`, `uv_texture`, & SRV saat `y_w`/`y_h` berubah (mis. `1080p` jatuh kembali ke `4K`) | `nativis-platform/windows/src/d3d11_renderer.rs:829-884` | `TRACED` |

---

## Hasil Verifikasi (Linux Host)

- `cargo fmt --check`: `PASS` (`PROVEN`)
- `cargo clippy --workspace --all-targets -- -D warnings`: `PASS` (`PROVEN`)
- `cargo test --workspace`: `95 passed, 0 failed, 2 ignored` — termasuk 5 test logika murni baru di `plugins/video_backend/src/d3d11_scale.rs` (`format_selection_accepts_nv12_and_p010_inputs_with_nv12_output`, `format_selection_rejects_missing_input_or_output_support`, `mapped_nv12_copy_handles_padded_gpu_row_pitch_and_rejects_bad_dims`, `failure_state_machine_disables_permanently_after_first_error`, `color_space_word_matches_d3d11_bitfields`) (`PROVEN`)
- `cargo check --target x86_64-pc-windows-gnu -p nativis --no-default-features`: `PASS` (`PROVEN`)
- `scripts/win-mem-sample.ps1` & `scripts/win-compare-quality.ps1`: lulus audit ASCII murni & bebas operator PS7 (`PROVEN`); eksekusi di Windows/PS 5.1 **`UNVERIFIED`**
- `cargo check --target x86_64-pc-windows-gnu -p nativis --features video`: **`UNVERIFIED` (blocked)** — `FFMPEG_DIR` / Windows cross-libav tidak terpasang di host Linux sehingga modul `win_vpp` (`#[cfg(target_os = "windows")]`) **belum pernah dikompilasi oleh `rustc`**.

**Ringkas status:** kode **lolos test logika murni dan compile-check `--no-default-features`; perilaku compile `--features video` serta runtime Windows belum diuji.**

---

## Prosedur Uji Pemilik di Windows (≤ 10 Langkah — B4)

1. Build di mesin Windows (yang memiliki FFmpeg dev / MSVC):
   `cargo build --release --features video` dan jalankan test hardware: `cargo test -p nativis-plugin-video -- --ignored`
2. Siapkan 2 klip uji di monitor fisik **`1920x1080`** (Windows scaling normal, adapter fisik WDDM — bukan adapter virtual VM):
   - Klip A: **4K H.264 (`3840x2160`)**, durasi >= 60s
   - Klip B: **4K HEVC (`3840x2160`)**, durasi >= 60s
3. Pastikan default readback aktif (`$env:NATIVIS_D3D11_ZERO_COPY = "0"`, `$env:NATIVIS_METRICS_INTERVAL = "60"` atau default 300).
4. Untuk setiap klip (H.264 dan HEVC), jalankan **3 ulangan × 60 detik** secara bergantian (`off`, `cpu`, `gpu`, `off`, `cpu`, `gpu`, ...) memakai `scripts\win-mem-sample.ps1` (atau `scripts\win-evidence.ps1` bila ingin trace per-frame sekaligus):
   ```powershell
   $env:NATIVIS_VIDEO_DOWNSCALE = "gpu"   # ulangi untuk "off" dan "cpu"
   $p = Start-Process .\target\release\nativis.exe -ArgumentList "path\to\4k_clip.mp4" -RedirectStandardError run_gpu_1.log -PassThru
   powershell -ExecutionPolicy Bypass -File .\scripts\win-mem-sample.ps1 -DownscaleMode gpu -IntervalSeconds 2 -DurationSeconds 60 -OutFile mem_gpu_1.csv
   Stop-Process -Id $p.Id -Force
   ```
5. Cek log `[NATIVIS VIDEO] d3d11 video processor scale: 3840x2160 -> 1920x1080 ...` pada mode `gpu`, dan pastikan tidak muncul `[NATIVIS VIDEO] d3d11 video processor ... failed`.
6. Bandingkan kualitas visual & PSNR/SSIM terhadap `swscale AREA` pada klip statis / berulang 4K:
   `powershell -ExecutionPolicy Bypass -File .\scripts\win-compare-quality.ps1 -NativisExe .\target\release\nativis.exe -Clip path\to\static_4k.mp4`
7. **Cara membaca kolom Windows Task Manager & CSV:**
   - **Task Manager -> Processes -> *Memory*** = **Private Working Set** (RAM fisik eksklusif milik proses; tidak termasuk DLL/shared).
   - **Task Manager -> Details -> *Working set (memory)*** = `working_set_bytes` (`WorkingSet64` di CSV).
   - **Task Manager -> Details -> *Commit size*** = `private_bytes` (`PrivateMemorySize64` di CSV — total commit virtual privat proses, paling sensitif terhadap `PlanarSlot` & buffer alokasi).
   - **Task Manager -> Details / Performance -> *Shared GPU memory* vs *Dedicated GPU memory*** = `gpu_shared_bytes` vs `gpu_dedicated_bytes` di CSV (`GPU Process Memory`). Di laptop UMA Intel/AMD, permukaan decode D3D11VA & staging biasanya tampak di **Shared GPU memory** (bukan Dedicated).
8. **Kriteria Lolos / Gagal untuk mempromosikan `gpu`:**
   - **LOLOS:** `decode_fps >= 98%` fps sumber (mis. >= 29.4 untuk 30fps / >= 58.8 untuk 60fps), `dropped` frame runtime = 0, tidak ada artefak visual/chroma shift pada screenshot `gpu` vs `cpu`, `private_bytes` & `working_set_bytes` turun nyata vs `off` (karena 4 slot `1080p` + staging + renderer tekstur), CPU total proses <= mode `off` (dan jauh lebih rendah dari `cpu`), `avg_transfer_us` & `avg_copy_us` turun signifikan dibanding `off`.
   - **GAGAL:** Jika muncul TDR (Event ID 4101), artefak warna/hijau/strip/hijau miring (indikasi mismatch `RowPitch`/colorspace), fps turun, atau `VideoProcessorBlt` jatuh kembali ke `av_hwframe_transfer_data`.

---

## Daftar `UNVERIFIED` Lengkap

1. **Kompilasi crate Windows `win_vpp` (`plugins/video_backend/src/d3d11_scale.rs`) dengan `ffmpeg-next` + `windows 0.58.0`:**
   - Perintah: `cargo check -p nativis --features video` (dan `cargo build --release --features video`)
2. **Test perangkat keras D3D11 (`hardware_d3d11_video_processor_smoke`):**
   - Perintah: `cargo test -p nativis-plugin-video -- --ignored`
3. **Semua eksekusi runtime `VideoProcessorBlt` (`NV12`/`P010` input -> `NV12` output), `RowPitch` stride driver nyata, colorspace (`BT.709`/`BT.601`), performa `avg_transfer_us`/`avg_copy_us`, serta `win-mem-sample.ps1` & `win-compare-quality.ps1`:**
   - Perintah: lihat langkah 4–6 prosedur pemilik di atas.

---

## Keputusan yang Diparkir & Ketidakpastian

- **Diparkir (tidak diubah di branch ini):**
  1. **Promosi `NATIVIS_VIDEO_DOWNSCALE=gpu` ke kebijakan `auto` Windows:** diparkir sampai pemilik menjalankan B4 dan membuktikan kriteria lolos terpenuhi pada GPU target (Intel/AMD/NVIDIA).
  2. **Opsi filter kualitas driver / `ID3D11VideoProcessorEnumerator1` colorspace:** sementara memakai `VideoProcessorSetStreamAutoProcessingMode(FALSE)` + BT.709/BT.601 color space agar konsisten dan bebas oversharpening.
  3. **Memakai `ID3D11VideoProcessor` di jalur `NATIVIS_D3D11_ZERO_COPY=1`:** diparkir karena zero-copy merender langsung dari decoder texture array via HLSL `pixel_shader_nv12` di `D3D11Renderer` (tidak ada transfer CPU); mengubahnya membutuhkan pengujian sinkronisasi device bersama `render_thread` vs `decoder_thread`.
- **Ketidakpastian:**
  1. Di sebagian driver WDDM lama, `CreateTexture2D(NV12, D3D11_BIND_RENDER_TARGET)` + `CreateVideoProcessorOutputView` pada `P010 -> NV12` atau 8K->1080p bisa berbeda dukungan antar vendor (Intel vs AMD vs NVIDIA); bila gagal, state machine kami menjamin 1x `warn!` dan fallback aman ke readback tanpa crash.
  2. Jika driver `ID3D11DeviceContext::Map(D3D11_MAP_READ)` mengembalikan `RowPitch` > `width` (sangat umum untuk alignment GPU), `copy_nv12_mapped_planes` sudah diuji lewat unit test sintetis, namun belum diuji pada driver D3D11 asli.
  3. Kode Windows `#[cfg(target_os = "windows")] mod win_vpp` ditulis memakai signature persis `windows 0.58.0` yang terpasang di cargo cache, namun baru terverifikasi kompilasinya saat `FFMPEG_DIR` Windows tersedia.
