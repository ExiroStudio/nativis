# Windows GPU Downscale Design (`D3D11VideoProcessor`)

> **Status:** Design document (**B1**) verified against repository sources (`TRACED`), FFmpeg 9.0 headers (`DOC`), `windows 0.58.0` bindings (`DOC`), and Microsoft Learn (`DOC`) prior to implementing **B2** on branch `feat/win-gpu-downscale`.
> **Windows runtime behavior:** `UNVERIFIED` (authored and compile-checked on Linux).

---

## 1. Problem & Goal

On Windows, the default decode path is **D3D11VA + CPU readback** (`NATIVIS_D3D11_ZERO_COPY=0`, `plugins/video_backend/src/lib.rs:631-633, 705-707`), and `NATIVIS_VIDEO_DOWNSCALE=auto` intentionally skips CPU `swscale` for hardware `NV12` frames (`should_enable_cpu_downscale` -> `Auto => hw_device.is_none()`, `plugins/video_backend/src/lib.rs:240-260`). Consequently, a 4K stream on a 1080p monitor currently performs full `3840x2160` GPU->CPU readback (`12.44 MB/frame`; owner log: `avg_transfer_us=5753`, `avg_copy_us=1014`), keeps four `12.44 MB` `PlanarSlot` buffers (`49.8 MB`), and uploads `3840x2160` Y/UV dynamic textures in `D3D11Renderer`.

Goal: behind opt-in **`NATIVIS_VIDEO_DOWNSCALE=gpu`**, downscale `AV_PIX_FMT_D3D11` surfaces **on the GPU via `ID3D11VideoProcessor`** to the target monitor Cover size (`compute_target_size`) **before** CPU staging readback into the 4-slot `PlanarSlot` pool.
- **Out of scope:** resizing FFmpeg's decoder output texture array, changing `extra_hw_frames`, changing `4`-slot `PlanarSlot`, changing `auto` defaults, or altering `d3d11va+zero_copy`.

---

## 2. Verified Facts (§2)

### 2.1 `AV_PIX_FMT_D3D11` Frame Representation [`DOC` + `TRACED`]
- Installed header `<libavutil/hwcontext_d3d11va.h>` (`ffmpeg-9.0/libavutil/hwcontext_d3d11va.h:123-140`) and `d3d11va_transfer_data` (`hwcontext_d3d11va.c:437-438`):
  - `AVFrame.data[0]` holds `ID3D11Texture2D *texture` (typically a single `D3D11_BIND_DECODER` `Texture2DArray` allocated by FFmpeg's fixed `AVHWFramesContext` pool).
  - **`AVFrame.data[1]`** (not `data[3]`) holds `(intptr_t)index` (cast to `u32`), the array slice index within that texture (`plugins/video_backend/src/lib.rs:1258, 1644-1647`).

### 2.2 Device & Context Ownership in `nativis` [`TRACED` + `DOC`]
- Default CPU readback path (`NATIVIS_D3D11_ZERO_COPY=0`, `plugins/video_backend/src/lib.rs:705-812`): `VideoBackend` calls `ffi::av_hwdevice_ctx_create(&mut device, AV_HWDEVICE_TYPE_D3D11VA, NULL, NULL, 0)`, creating an **independent** D3D11 device completely separate from `D3D11Renderer`'s device.
- FFmpeg's `d3d11va_device_create` (`hwcontext_d3d11va.c:626, 687-691`) passes **`D3D11_CREATE_DEVICE_VIDEO_SUPPORT`** and enables `ID3D10Multithread::SetMultithreadProtected(TRUE)`.
- FFmpeg's `d3d11va_device_init` (`hwcontext_d3d11va.c:508-544`) populates `AVD3D11VADeviceContext` (`device`, `device_context`, `video_device`, `video_context`, `lock`, `unlock`, `lock_ctx`), installing a Win32 recursive mutex (`CreateMutex` -> `d3d11va_default_lock`/`unlock`) if `lock` is null.
- `GpuDeviceResource` (`plugins/video_backend/src/lib.rs:630-686`, `nativis-platform/windows/src/workerw.rs:648-655`) carries `device_ptr`, `device_context_ptr`, and monotonic `generation` (used when `NATIVIS_D3D11_ZERO_COPY=1` to share `D3D11Renderer`'s device, which also creates the device with `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` and calls `ID3D11Multithread::SetMultithreadProtected(true)` at `d3d11_renderer.rs:294, 372-375`).

### 2.3 Immediate Context Synchronization Proof [`DOC` + `TRACED`]
`ID3D11DeviceContext` / `ID3D11VideoContext` are not inherently free-threaded. Calling `ID3D11VideoContext` on `decoder_thread` is safe because:
1. On the target `d3d11va+cpu_readback` path (`state.is_shared_device == false`), `D3D11Renderer` never accesses FFmpeg's `ID3D11Device` or immediate context — only `decoder_thread` uses it (sequentially: `avcodec_receive_frame` -> `D3D11VideoScaler`).
2. Even if FFmpeg worker threads or device-sharing (`generation` mismatch fallback) touch the `AVD3D11VADeviceContext`, `<libavutil/hwcontext_d3d11va.h:82-96>` specifies the `lock(lock_ctx)` / `unlock(lock_ctx)` contract explicitly to *"protect accesses to `device_context` and `video_context` calls"*, and `hwcontext_d3d11va.c:452, 499` wraps `CopySubresourceRegion`/`Map`/`Unmap` with `device_hwctx->lock` / `unlock`. Additionally, `ID3D10Multithread::SetMultithreadProtected(TRUE)` / `ID3D11Multithread::SetMultithreadProtected(true)` is enabled (`hwcontext_d3d11va.c:687-691`, `d3d11_renderer.rs:372-375`).
3. Every `ID3D11VideoContext` and `ID3D11DeviceContext` operation in `D3D11VideoScaler` will acquire an RAII `D3D11ContextLockGuard` calling `(d3d11_ctx.lock)(d3d11_ctx.lock_ctx)` on entry and `(d3d11_ctx.unlock)(d3d11_ctx.lock_ctx)` on drop.
   - **Verdict:** Immediate context synchronization is **SAFE** for CPU readback when guarded by `AVD3D11VADeviceContext.lock`/`unlock` and `SetMultithreadProtected(TRUE)`.

### 2.4 Format Support, Bind Flags, & WARP [`DOC`]
- **Input views on decoder surfaces (`D3D11_BIND_DECODER`):** Microsoft Learn (`ID3D11VideoDevice::CreateVideoProcessorInputView`) explicitly allows `D3D11_BIND_DECODER` (and any combination containing it, `D3D11_BIND_RENDER_TARGET`, etc.) on `D3D11_USAGE_DEFAULT`, non-MSAA `Texture2D` / `Texture2DArray` resources with `D3D11_VPIV_DIMENSION_TEXTURE2D` + `ArraySlice`.
- **Format capability queries:** Before creating textures/views, query:
  - `ID3D11VideoProcessorEnumerator::CheckVideoProcessorFormat(in_fmt)` -> must include `D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT` (`0x1`).
  - `ID3D11VideoProcessorEnumerator::CheckVideoProcessorFormat(DXGI_FORMAT_NV12)` -> must include `D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT` (`0x2`).
  - `ID3D11Device::CheckFormatSupport(DXGI_FORMAT_NV12)` -> queried for `D3D11_FORMAT_SUPPORT_TEXTURE2D` (`0x20`). Per Microsoft Learn (`CreateVideoProcessorOutputView`), YUV output textures MUST specify `D3D11_BIND_RENDER_TARGET` (`0x20`) even if `D3D11_FORMAT_SUPPORT_RENDER_TARGET` is unset for 3D shaders; `CreateVideoProcessorOutputView` is the authoritative driver check.
- **Quality & driver defaults (`DOC`):** Microsoft Learn (`ID3D11VideoContext::VideoProcessorSetStreamAutoProcessingMode`) states that drivers may apply proprietary automatic filtering (sharpening/denoise/heuristic scaling) by default unless disabled via `VideoProcessorSetStreamAutoProcessingMode(..., FALSE)`. Hardware scaling algorithm quality is governed by `D3D11_VIDEO_USAGE` (`D3D11_VIDEO_USAGE_PLAYBACK_NORMAL`) and the driver's Video Processor caps (`GetVideoProcessorCaps`), not user-selectable Lanczos/Bicubic enums. We disable auto-processing (`FALSE`) to avoid unintended sharpening/halo artifacts and set `VideoProcessorSetStreamColorSpace` + `VideoProcessorSetOutputColorSpace` from the `AVFrame` matrix/range (`BT.709` vs `BT.601`, nominal range `16-235` vs `0-255`).
- **WARP Video Processor (`DOC`):** Microsoft Learn explicitly documents that `D3D_DRIVER_TYPE_WARP` and the reference rasterizer do **not** implement `ID3D11VideoDevice` (`QueryInterface` returns `E_NOINTERFACE`). Therefore headless/CI WARP unit tests cannot exercise `VideoProcessorBlt`; any D3D11 hardware device test must be `#[cfg(windows)] #[ignore]` and run on hardware WDDM.

### 2.5 Renderer Mid-Stream Dimension Changes [`TRACED`]
- `nativis-platform/windows/src/d3d11_renderer.rs:829-884`: `D3D11Renderer::draw_nv12` checks `if self.last_video_w != y_w || self.last_video_h != y_h || self.y_texture.is_none()`, automatically recreating `y_texture`, `y_srv`, `uv_texture`, `uv_srv` and updating `last_video_w`/`last_video_h`. Thus falling back mid-stream from `1080p` GPU-scaled frames back to `4K` unscaled readback frames is already handled cleanly by `D3D11Renderer`.

---

## 3. Architecture & Lifecycle (**B1**)

### 3.1 Placement (D1 / D3 Compliance)
- Zero D3D11/DXGI types in `nativis-core`.
- All D3D11 Video Processor code lives inside [`plugins/video_backend`](file:///home/exiro/Workspace/nativis/plugins/video_backend) (Windows-only module `#[cfg(target_os = "windows")]`), parallel to `VaapiScaleGraph` on Linux, using `windows 0.58.0` (`ID3D11VideoDevice`, `ID3D11VideoContext`, `ID3D11VideoProcessorEnumerator`, `ID3D11VideoProcessor`, `ID3D11Texture2D`, `ID3D11Resource`).
- Pure format/stride/fallback-state-machine logic lives in platform-independent pure Rust so unit tests run on both Linux and Windows.

### 3.2 Owned Objects (`D3D11VideoScaler`)
Cached per stream inside `decoder_thread`:
- Borrowed COM interfaces (`FromRawCom::from_raw_borrowed`, `ManuallyDrop` or `clone()` + `AddRef` on Windows `Interface`): `device: ID3D11Device`, `context: ID3D11DeviceContext`, `video_device: ID3D11VideoDevice`, `video_context: ID3D11VideoContext`, plus `lock`/`unlock`/`lock_ctx` pointers from `AVD3D11VADeviceContext`.
- Pipeline objects: `enumerator: ID3D11VideoProcessorEnumerator`, `processor: ID3D11VideoProcessor`.
- Target-sized GPU surfaces (`dst_w x dst_h`, `DXGI_FORMAT_NV12`, both `u32` even):
  - `output_tex: ID3D11Texture2D` (`Usage=D3D11_USAGE_DEFAULT`, `BindFlags=D3D11_BIND_RENDER_TARGET`, `SampleDesc={1,0}`, `ArraySize=1`, `MipLevels=1`).
  - `output_view: ID3D11VideoProcessorOutputView` (`ViewDimension=D3D11_VPOV_DIMENSION_TEXTURE2D`, `MipSlice=0`).
  - `staging_tex: ID3D11Texture2D` (`Usage=D3D11_USAGE_STAGING`, `CPUAccessFlags=D3D11_CPU_ACCESS_READ`, `BindFlags=0`).
- Input view cache: `HashMap<(usize, u32), ID3D11VideoProcessorInputView>` keyed by `(texture_ptr, array_slice)` (bounded <= 64 slices; `MAX_ARRAY_SIZE = 64` per `hwcontext_d3d11va.c:45`), cleared on recreation.
- Cache key (`VppCacheKey`): `(src_w, src_h, dst_w, dst_h, dxgi_input_format, hw_frames_data_ptr, device_generation)`.

### 3.3 Recreation Triggers
Recreate `D3D11VideoScaler` whenever any key component changes:
1. Source video dimensions `(src_w, src_h)` or pixel format (`DXGI_FORMAT`) changes.
2. Target size `(dst_w, dst_h)` changes (Cover size from `compute_target_size`).
3. `raw.hw_frames_ctx->data` pointer changes (new decoder pool / stream reset).
4. `resources.gpu_device().map_or(0, |g| g.generation)` changes relative to `state.generation` (re-checked before reuse; Note: on independent readback device `state.generation == 0`, so key detects `resources.gpu_device()` generation changes if ever shared/recreated).

### 3.4 Per-Frame Pipeline Sequence
1. **Gates:** `downscale_pref == DownscalePreference::Gpu`, `state.device_name == "d3d11va"`, `!state.is_shared_device` (zero-copy is bypassed cleanly before this point when active), `!d3d11_scale_failed`, `raw.format() == AV_PIX_FMT_D3D11`.
2. **Target decision:** `gpu_decision = scale::compute_target_size(raw_w, raw_h, &monitor_bounds, TargetSizeMode::Cover)`. If `!gpu_decision.should_downscale`, skip VPP and use unscaled readback.
3. **Init / Recreate:** On first use or key mismatch, inspect input `ID3D11Texture2D::GetDesc` -> `in_desc.Format` -> check `CheckVideoProcessorFormat(in_fmt)` (`INPUT`) and `CheckVideoProcessorFormat(NV12)` (`OUTPUT`) -> create enumerator/processor/output/staging -> emit single `info!("[NATIVIS VIDEO] d3d11 video processor scale: {}x{} -> {}x{} (adapter={}, format={:?}, reason={:?})", ...)`.
4. **Input View:** Look up or create `ID3D11VideoProcessorInputView` for `(in_tex_ptr, slice_idx)`.
5. **GPU Scale + Staging Copy + Map directly into `PlanarSlot`** (under `D3D11ContextLockGuard`):
   - `VideoProcessorSetStreamFrameFormat(PROGRESSIVE)`
   - `VideoProcessorSetStreamAutoProcessingMode(FALSE)`
   - `VideoProcessorSetStreamSourceRect` `(0, 0, src_w, src_h)`, `VideoProcessorSetStreamDestRect` `(0, 0, dst_w, dst_h)`, `VideoProcessorSetOutputTargetRect` `(0, 0, dst_w, dst_h)`
   - `VideoProcessorSetStreamColorSpace` / `VideoProcessorSetOutputColorSpace`
   - `VideoProcessorBlt(&vp, &output_view, 0, &[stream])`
   - `CopyResource(&staging_tex, &output_tex)`
   - `Map(&staging_tex, 0, D3D11_MAP_READ, 0)` -> read `mapped.RowPitch`:
     - **Y plane (`dst_h` rows, `dst_w` bytes/row):** copy directly into `PlanarSlot::y_plane` (reused `Arc<[u8]>`).
     - **UV plane (`dst_h.div_ceil(2)` rows, `dst_w` bytes/row):** starting at `mapped.pData + (dst_h * mapped.RowPitch)` (`hwcontext_d3d11va.c:421-425` / NV12 layout), copy directly into `PlanarSlot::uv_plane`.
     - Note: Validate `mapped.RowPitch >= dst_w` and non-null `mapped.pData` before copying; always `Unmap` before returning!
   - This **replaces both** `av_hwframe_transfer_data` (eliminating 4K->RAM staging copy) **and** Copy #2 into `PlanarSlot` (direct `Mapped` -> `PlanarSlot`).

### 3.5 Error Handling & Fallback (D7)
Any failure in `QueryInterface`, `CheckVideoProcessorFormat`, `CreateVideoProcessor*`, `CreateTexture2D`, `CreateVideoProcessor*View`, `VideoProcessorBlt`, or `Map`:
- Releases partial state, drops `d3d11_scaler = None`, sets `d3d11_scale_failed = true` for the remainder of the stream,
- Emits one explicit `warn!("[NATIVIS VIDEO] d3d11 video processor {} failed (hr=0x{:08X}); falling back to unscaled D3D11VA readback for this stream", step, hr)`,
- Immediately falls through on the same frame to the existing `av_hwframe_transfer_data` readback path without dropping the frame or tearing down decode.

---

## 4. Inferred Impact (`INFERRED` — Unverified on Windows)

Assuming 4K (`3840x2160`) NV12 stream targeting a `1920x1080` monitor:
- **GPU->CPU transfer volume:** `12,441,600 B/frame -> 3,110,400 B/frame` (`4x` reduction) [`INFERRED`].
- **`PlanarSlot` CPU pool (4 slots):** `~49.77 MB -> ~12.44 MB` (`-37.3 MB`) [`INFERRED`].
- **`D3D11Renderer` dynamic upload textures (`y_tex` + `uv_tex`):** `~12.44 MB -> ~3.11 MB` (`-9.3 MB`), plus `4x` smaller `Map(WRITE_DISCARD)` per frame [`INFERRED`].
- **Staging allocation:** FFmpeg's internal 4K `D3D11VAFramesContext::staging_texture` (`12.44 MB`, allocated lazily on first `av_hwframe_transfer_data` at `hwcontext_d3d11va.c:454`) is **never allocated** while VPP succeeds, replaced by our single `1080p` staging + `1080p` output texture (`6.22 MB` total) [`INFERRED`].
- **Note:** Decoder pool (`Texture2DArray` at `3840x2160`) remains unchanged (~200-300 MB depending on DPB/surface count) and will be verified independently using Prompt E telemetry.
