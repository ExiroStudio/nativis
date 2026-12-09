//! Windows D3D11 Video Processor (`ID3D11VideoProcessor`) GPU downscaling prior to CPU readback.
//!
//! Pure format-selection, pitched-NV12 readback copy, color-space word encoding, and
//! failure-gate state machine logic live at module top so unit tests run on both Linux and
//! Windows. Actual COM / Direct3D 11 execution lives under `#[cfg(target_os = "windows")]`
//! (verified by design in `docs/WIN_GPU_DOWNSCALE_DESIGN.md`).

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const VP_FMT_SUPPORT_INPUT: u32 = 0x1;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const VP_FMT_SUPPORT_OUTPUT: u32 = 0x2;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const D3D_FMT_SUPPORT_TEXTURE2D: u32 = 0x20;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const D3D_FMT_SUPPORT_RENDER_TARGET: u32 = 0x4000;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const D3D_BIND_RENDER_TARGET: u32 = 0x20;

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const DXGI_FMT_NV12: u32 = 103;
#[allow(dead_code)]
pub const DXGI_FMT_P010: u32 = 104;

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatSupportQuery {
    pub input_format: u32,
    pub input_vp_flags: u32,
    pub nv12_vp_flags: u32,
    pub nv12_d3d_format_support: u32,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VppFormatPlan {
    pub input_format: u32,
    pub output_format: u32,
    pub output_bind_flags: u32,
    pub has_d3d_texture2d: bool,
    pub has_d3d_render_target: bool,
}

/// Validates queried Video Processor input/output capabilities and chooses output bind flags.
///
/// Per Microsoft Learn (`ID3D11VideoDevice::CreateVideoProcessorOutputView`), YUV output surfaces
/// require `D3D11_BIND_RENDER_TARGET` even when 3D `CheckFormatSupport` omits
/// `D3D11_FORMAT_SUPPORT_RENDER_TARGET`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn select_vpp_format_plan(query: FormatSupportQuery) -> Result<VppFormatPlan, &'static str> {
    if (query.input_vp_flags & VP_FMT_SUPPORT_INPUT) == 0 {
        return Err("input DXGI_FORMAT lacks D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT");
    }
    if (query.nv12_vp_flags & VP_FMT_SUPPORT_OUTPUT) == 0 {
        return Err("DXGI_FORMAT_NV12 lacks D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT");
    }

    Ok(VppFormatPlan {
        input_format: query.input_format,
        output_format: DXGI_FMT_NV12,
        output_bind_flags: D3D_BIND_RENDER_TARGET,
        has_d3d_texture2d: (query.nv12_d3d_format_support & D3D_FMT_SUPPORT_TEXTURE2D) != 0,
        has_d3d_render_target: (query.nv12_d3d_format_support & D3D_FMT_SUPPORT_RENDER_TARGET) != 0,
    })
}

/// Copies a pitched single-allocation D3D11 `DXGI_FORMAT_NV12` staging buffer into tight planar Y/UV slices.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn copy_nv12_mapped_planes(
    mapped: &[u8],
    row_pitch: u32,
    width: u32,
    height: u32,
    dst_y: &mut [u8],
    dst_uv: &mut [u8],
) -> Result<(), String> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(format!(
            "invalid NV12 target dimensions {}x{} (must be non-zero even)",
            width, height
        ));
    }
    if row_pitch < width {
        return Err(format!(
            "mapped RowPitch {} is smaller than NV12 width {}",
            row_pitch, width
        ));
    }
    let w = width as usize;
    let h = height as usize;
    let uv_h = height.div_ceil(2) as usize;
    let pitch = row_pitch as usize;

    let expected_y = w * h;
    let expected_uv = w * uv_h;
    if dst_y.len() != expected_y || dst_uv.len() != expected_uv {
        return Err(format!(
            "destination plane length mismatch: got Y={} UV={}, expected Y={} UV={}",
            dst_y.len(),
            dst_uv.len(),
            expected_y,
            expected_uv
        ));
    }

    let required_src_bytes = pitch
        .checked_mul(h + uv_h.saturating_sub(1))
        .and_then(|base| base.checked_add(w))
        .ok_or_else(|| "NV12 mapped size overflow".to_string())?;
    if mapped.len() < required_src_bytes {
        return Err(format!(
            "mapped slice length {} < required {} bytes (pitch={}, w={}, h={})",
            mapped.len(),
            required_src_bytes,
            pitch,
            w,
            h
        ));
    }

    if pitch == w {
        dst_y.copy_from_slice(&mapped[..expected_y]);
        let uv_start = pitch * h;
        dst_uv.copy_from_slice(&mapped[uv_start..uv_start + expected_uv]);
    } else {
        for row in 0..h {
            let src_off = row * pitch;
            let dst_off = row * w;
            dst_y[dst_off..dst_off + w].copy_from_slice(&mapped[src_off..src_off + w]);
        }
        let uv_base = h * pitch;
        for row in 0..uv_h {
            let src_off = uv_base + row * pitch;
            let dst_off = row * w;
            dst_uv[dst_off..dst_off + w].copy_from_slice(&mapped[src_off..src_off + w]);
        }
    }
    Ok(())
}

/// Encodes `D3D11_VIDEO_PROCESSOR_COLOR_SPACE` bitfields per `<d3d11.h>`:
/// bit 0: Usage (0=playback), bit 1: RGB_Range (0=full), bit 2: YCbCr_Matrix (0=BT.601, 1=BT.709),
/// bit 3: YCbCr_xvYCC (0), bits 4..=5: Nominal_Range (1=16..235 studio, 2=0..255 full).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[inline]
pub const fn make_vpp_color_space_word(is_bt709: bool, is_full_range: bool) -> u32 {
    let matrix = if is_bt709 { 1u32 } else { 0u32 };
    let nominal_range = if is_full_range { 2u32 } else { 1u32 };
    (matrix << 2) | (nominal_range << 4)
}

/// Stream-level circuit breaker: once D3D11 Video Processor fails, permanently disables GPU
/// downscaling for the current stream so per-frame retries/log spam never occur.
#[derive(Clone, Debug, Default)]
pub struct VppFailureStateMachine {
    disabled_for_stream: bool,
    #[allow(dead_code)]
    failure_count: u32,
    #[allow(dead_code)]
    last_error: Option<String>,
}

impl VppFailureStateMachine {
    pub fn is_active(&self) -> bool {
        !self.disabled_for_stream
    }

    #[cfg(test)]
    pub fn failure_count(&self) -> u32 {
        self.failure_count
    }

    /// Records a failure and returns `true` only on the first transition to disabled.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn record_failure(&mut self, error: impl Into<String>) -> bool {
        self.failure_count = self.failure_count.saturating_add(1);
        self.last_error = Some(error.into());
        if self.disabled_for_stream {
            false
        } else {
            self.disabled_for_stream = true;
            true
        }
    }
}

#[cfg(target_os = "windows")]
pub mod win_vpp {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;

    use ffmpeg_next::ffi;
    use tracing::info;
    use windows::core::{Interface, HRESULT};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource, ID3D11Texture2D,
        ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
        ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
        ID3D11VideoProcessorOutputView, D3D11_BIND_FLAG, D3D11_CPU_ACCESS_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
        D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
        D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
        D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
        D3D11_VPOV_DIMENSION_TEXTURE2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;

    use super::{
        copy_nv12_mapped_planes, make_vpp_color_space_word, select_vpp_format_plan,
        FormatSupportQuery,
    };

    #[derive(Debug)]
    pub struct VppError {
        pub step: &'static str,
        pub hresult: i32,
        pub detail: String,
    }

    impl std::fmt::Display for VppError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "{} failed (hr=0x{:08X}: {})",
                self.step, self.hresult as u32, self.detail
            )
        }
    }

    fn map_win_err(step: &'static str, err: windows::core::Error) -> VppError {
        VppError {
            step,
            hresult: err.code().0,
            detail: err.message(),
        }
    }

    /// Mirrors `<libavutil/hwcontext_d3d11va.h>` `AVD3D11VADeviceContext`.
    #[repr(C)]
    struct FfmpegD3D11DeviceCtx {
        device: *mut c_void,
        device_context: *mut c_void,
        video_device: *mut c_void,
        video_context: *mut c_void,
        lock: Option<unsafe extern "C" fn(*mut c_void)>,
        unlock: Option<unsafe extern "C" fn(*mut c_void)>,
        lock_ctx: *mut c_void,
        bind_flags: u32,
        misc_flags: u32,
    }

    struct D3D11ContextLockGuard {
        unlock: Option<unsafe extern "C" fn(*mut c_void)>,
        lock_ctx: *mut c_void,
    }

    impl D3D11ContextLockGuard {
        unsafe fn acquire(
            lock: Option<unsafe extern "C" fn(*mut c_void)>,
            unlock: Option<unsafe extern "C" fn(*mut c_void)>,
            lock_ctx: *mut c_void,
        ) -> Self {
            if let Some(lock_fn) = lock {
                lock_fn(lock_ctx);
            }
            Self { unlock, lock_ctx }
        }
    }

    impl Drop for D3D11ContextLockGuard {
        fn drop(&mut self) {
            if let Some(unlock_fn) = self.unlock {
                unsafe { unlock_fn(self.lock_ctx) };
            }
        }
    }

    struct StagingMapGuard<'a> {
        context: &'a ID3D11DeviceContext,
        resource: &'a ID3D11Resource,
    }

    impl<'a> Drop for StagingMapGuard<'a> {
        fn drop(&mut self) {
            unsafe {
                self.context.Unmap(self.resource, 0);
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct VppKey {
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        in_format: i32,
        hw_frames_data: usize,
        gpu_generation: u64,
    }

    pub struct D3D11VideoScaler {
        key: VppKey,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        video_device: ID3D11VideoDevice,
        video_context: ID3D11VideoContext,
        lock_fn: Option<unsafe extern "C" fn(*mut c_void)>,
        unlock_fn: Option<unsafe extern "C" fn(*mut c_void)>,
        lock_ctx: *mut c_void,
        enumerator: ID3D11VideoProcessorEnumerator,
        processor: ID3D11VideoProcessor,
        output_tex: ID3D11Texture2D,
        output_res: ID3D11Resource,
        output_view: ID3D11VideoProcessorOutputView,
        staging_tex: ID3D11Texture2D,
        staging_res: ID3D11Resource,
        input_views: HashMap<(usize, u32), ID3D11VideoProcessorInputView>,
    }

    // SAFETY: `D3D11VideoScaler` stays exclusively on `decoder_thread` (Send/Sync never shared),
    // and immediate context calls are serialized by `AVD3D11VADeviceContext::lock/unlock` + `ID3D11Multithread`.
    unsafe impl Send for D3D11VideoScaler {}

    impl D3D11VideoScaler {
        pub fn matches(
            &self,
            src_w: u32,
            src_h: u32,
            dst_w: u32,
            dst_h: u32,
            in_format: i32,
            hw_frames_data: usize,
            gpu_generation: u64,
        ) -> bool {
            self.key
                == VppKey {
                    src_w,
                    src_h,
                    dst_w,
                    dst_h,
                    in_format,
                    hw_frames_data,
                    gpu_generation,
                }
        }

        pub unsafe fn inspect_input_format(
            raw_frame: *const ffi::AVFrame,
        ) -> Result<i32, VppError> {
            if raw_frame.is_null() || (*raw_frame).data[0].is_null() {
                return Err(VppError {
                    step: "inspect_input_texture",
                    hresult: HRESULT(-1).0,
                    detail: "AVFrame.data[0] is null".to_string(),
                });
            }
            let raw_tex_ptr = (*raw_frame).data[0] as *mut c_void;
            let tex_ref =
                ID3D11Texture2D::from_raw_borrowed(&raw_tex_ptr).ok_or_else(|| VppError {
                    step: "inspect_input_texture",
                    hresult: HRESULT(-1).0,
                    detail: "invalid ID3D11Texture2D pointer".to_string(),
                })?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex_ref.GetDesc(&mut desc);
            Ok(desc.Format.0)
        }

        #[allow(clippy::too_many_arguments)]
        pub unsafe fn new(
            raw_frame: *const ffi::AVFrame,
            src_w: u32,
            src_h: u32,
            dst_w: u32,
            dst_h: u32,
            gpu_generation: u64,
            reason_label: &str,
        ) -> Result<Self, VppError> {
            if raw_frame.is_null() || (*raw_frame).hw_frames_ctx.is_null() {
                return Err(VppError {
                    step: "init_hw_frames_ctx",
                    hresult: HRESULT(-1).0,
                    detail: "AVFrame.hw_frames_ctx is null".to_string(),
                });
            }
            let hw_frames_data = (*(*raw_frame).hw_frames_ctx).data as usize;
            let frames_ctx = (*(*raw_frame).hw_frames_ctx).data as *const ffi::AVHWFramesContext;
            if frames_ctx.is_null() || (*frames_ctx).device_ctx.is_null() {
                return Err(VppError {
                    step: "init_device_ctx",
                    hresult: HRESULT(-1).0,
                    detail: "AVHWFramesContext.device_ctx is null".to_string(),
                });
            }
            let dev_ctx = (*frames_ctx).device_ctx;
            let d3d_hwctx = (*dev_ctx).hwctx as *const FfmpegD3D11DeviceCtx;
            if d3d_hwctx.is_null() {
                return Err(VppError {
                    step: "init_d3d11_hwctx",
                    hresult: HRESULT(-1).0,
                    detail: "AVD3D11VADeviceContext is null".to_string(),
                });
            }

            let d3d_ref = &*d3d_hwctx;
            let device = ID3D11Device::from_raw_borrowed(&d3d_ref.device)
                .ok_or_else(|| VppError {
                    step: "borrow_device",
                    hresult: HRESULT(-1).0,
                    detail: "AVD3D11VADeviceContext.device is null".to_string(),
                })?
                .clone();

            let context = ID3D11DeviceContext::from_raw_borrowed(&d3d_ref.device_context)
                .ok_or_else(|| VppError {
                    step: "borrow_device_context",
                    hresult: HRESULT(-1).0,
                    detail: "AVD3D11VADeviceContext.device_context is null".to_string(),
                })?
                .clone();

            let video_device: ID3D11VideoDevice =
                if let Some(vd) = ID3D11VideoDevice::from_raw_borrowed(&d3d_ref.video_device) {
                    vd.clone()
                } else {
                    device
                        .cast::<ID3D11VideoDevice>()
                        .map_err(|e| map_win_err("qi_video_device", e))?
                };

            let video_context: ID3D11VideoContext =
                if let Some(vc) = ID3D11VideoContext::from_raw_borrowed(&d3d_ref.video_context) {
                    vc.clone()
                } else {
                    context
                        .cast::<ID3D11VideoContext>()
                        .map_err(|e| map_win_err("qi_video_context", e))?
                };

            // Belt-and-suspenders alongside FFmpeg's d3d11va_device_create
            if let Ok(mt) = context.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }

            let in_fmt = Self::inspect_input_format(raw_frame)?;

            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: src_w,
                InputHeight: src_h,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: dst_w,
                OutputHeight: dst_h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };

            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .map_err(|e| map_win_err("CreateVideoProcessorEnumerator", e))?;

            let in_vp_flags = enumerator
                .CheckVideoProcessorFormat(DXGI_FORMAT(in_fmt))
                .map_err(|e| map_win_err("CheckVideoProcessorFormat(input)", e))?;
            let nv12_vp_flags = enumerator
                .CheckVideoProcessorFormat(DXGI_FORMAT_NV12)
                .map_err(|e| map_win_err("CheckVideoProcessorFormat(NV12)", e))?;
            let nv12_d3d_support = device.CheckFormatSupport(DXGI_FORMAT_NV12).unwrap_or(0);

            let plan = select_vpp_format_plan(FormatSupportQuery {
                input_format: in_fmt as u32,
                input_vp_flags: in_vp_flags,
                nv12_vp_flags,
                nv12_d3d_format_support: nv12_d3d_support,
            })
            .map_err(|msg| VppError {
                step: "select_vpp_format_plan",
                hresult: HRESULT(-2147024809).0, // E_INVALIDARG / unsupported
                detail: format!(
                    "{msg} (in_fmt={in_fmt}, in_vp=0x{in_vp_flags:x}, nv12_vp=0x{nv12_vp_flags:x}, d3d=0x{nv12_d3d_support:x})"
                ),
            })?;

            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(|e| map_win_err("CreateVideoProcessor", e))?;

            let output_desc = D3D11_TEXTURE2D_DESC {
                Width: dst_w,
                Height: dst_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: plan.output_bind_flags,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut out_tex_opt: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&output_desc, None, Some(&mut out_tex_opt))
                .map_err(|e| map_win_err("CreateTexture2D(output_nv12)", e))?;
            let output_tex = out_tex_opt.ok_or_else(|| VppError {
                step: "CreateTexture2D(output_nv12)",
                hresult: HRESULT(-1).0,
                detail: "CreateTexture2D returned null".to_string(),
            })?;
            let output_res: ID3D11Resource = output_tex
                .cast()
                .map_err(|e| map_win_err("cast_output_resource", e))?;

            let mut out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut out_view_opt: Option<ID3D11VideoProcessorOutputView> = None;
            video_device
                .CreateVideoProcessorOutputView(
                    &output_res,
                    &enumerator,
                    &mut out_view_desc,
                    Some(&mut out_view_opt),
                )
                .map_err(|e| map_win_err("CreateVideoProcessorOutputView", e))?;
            let output_view = out_view_opt.ok_or_else(|| VppError {
                step: "CreateVideoProcessorOutputView",
                hresult: HRESULT(-1).0,
                detail: "CreateVideoProcessorOutputView returned null".to_string(),
            })?;

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: dst_w,
                Height: dst_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: D3D11_BIND_FLAG(0).0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging_opt: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_opt))
                .map_err(|e| map_win_err("CreateTexture2D(staging_nv12)", e))?;
            let staging_tex = staging_opt.ok_or_else(|| VppError {
                step: "CreateTexture2D(staging_nv12)",
                hresult: HRESULT(-1).0,
                detail: "CreateTexture2D(staging) returned null".to_string(),
            })?;
            let staging_res: ID3D11Resource = staging_tex
                .cast()
                .map_err(|e| map_win_err("cast_staging_resource", e))?;

            let adapter_name = device
                .cast::<IDXGIDevice>()
                .ok()
                .and_then(|dxgi_dev| dxgi_dev.GetAdapter().ok())
                .and_then(|adp| adp.GetDesc().ok())
                .map(|d| {
                    String::from_utf16_lossy(&d.Description)
                        .trim_matches('\0')
                        .to_string()
                })
                .unwrap_or_else(|_| "unknown".to_string());

            info!(
                "[NATIVIS VIDEO] d3d11 video processor scale: {}x{} -> {}x{} (adapter={}, format=dxgi({})->NV12, d3d_tex2d={}, d3d_rtv={}, reason={})",
                src_w,
                src_h,
                dst_w,
                dst_h,
                adapter_name,
                in_fmt,
                plan.has_d3d_texture2d,
                plan.has_d3d_render_target,
                reason_label
            );

            Ok(Self {
                key: VppKey {
                    src_w,
                    src_h,
                    dst_w,
                    dst_h,
                    in_format: in_fmt,
                    hw_frames_data,
                    gpu_generation,
                },
                device,
                context,
                video_device,
                video_context,
                lock_fn: d3d_ref.lock,
                unlock_fn: d3d_ref.unlock,
                lock_ctx: d3d_ref.lock_ctx,
                enumerator,
                processor,
                output_tex,
                output_res,
                output_view,
                staging_tex,
                staging_res,
                input_views: HashMap::new(),
            })
        }

        /// Executes `VideoProcessorBlt` -> `CopyResource` -> `Map(D3D11_MAP_READ)` and invokes
        /// `on_mapped(mapped_bytes, row_pitch, dst_w, dst_h, blt_done)` while staging is mapped.
        #[allow(clippy::too_many_arguments)]
        pub unsafe fn scale_and_map<F>(
            &mut self,
            raw_frame: *const ffi::AVFrame,
            is_bt709: bool,
            is_full_range: bool,
            mut on_mapped: F,
        ) -> Result<std::time::Instant, VppError>
        where
            F: FnMut(&[u8], u32, u32, u32) -> Result<(), String>,
        {
            if raw_frame.is_null() || (*raw_frame).data[0].is_null() {
                return Err(VppError {
                    step: "frame_ptr",
                    hresult: HRESULT(-1).0,
                    detail: "AVFrame.data[0] is null".to_string(),
                });
            }
            let raw_tex_ptr = (*raw_frame).data[0] as *mut c_void;
            let tex_key = raw_tex_ptr as usize;
            let slice_idx = (*raw_frame).data[1] as usize as u32;

            if !self.input_views.contains_key(&(tex_key, slice_idx)) {
                let in_tex =
                    ID3D11Texture2D::from_raw_borrowed(&raw_tex_ptr).ok_or_else(|| VppError {
                        step: "borrow_input_tex",
                        hresult: HRESULT(-1).0,
                        detail: "invalid ID3D11Texture2D pointer".to_string(),
                    })?;
                let in_res: ID3D11Resource = in_tex
                    .cast()
                    .map_err(|e| map_win_err("cast_input_resource", e))?;

                let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: slice_idx,
                        },
                    },
                };
                let mut iv_opt: Option<ID3D11VideoProcessorInputView> = None;
                self.video_device
                    .CreateVideoProcessorInputView(
                        &in_res,
                        &self.enumerator,
                        &iv_desc,
                        Some(&mut iv_opt),
                    )
                    .map_err(|e| map_win_err("CreateVideoProcessorInputView", e))?;
                let iv = iv_opt.ok_or_else(|| VppError {
                    step: "CreateVideoProcessorInputView",
                    hresult: HRESULT(-1).0,
                    detail: "CreateVideoProcessorInputView returned null".to_string(),
                })?;
                if self.input_views.len() >= 128 {
                    self.input_views.clear();
                }
                self.input_views.insert((tex_key, slice_idx), iv);
            }

            let iv_clone = self
                .input_views
                .get(&(tex_key, slice_idx))
                .expect("just inserted")
                .clone();

            let src_rect = RECT {
                left: 0,
                top: 0,
                right: self.key.src_w as i32,
                bottom: self.key.src_h as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: self.key.dst_w as i32,
                bottom: self.key.dst_h as i32,
            };
            let csp = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: make_vpp_color_space_word(is_bt709, is_full_range),
            };

            let _ctx_lock =
                D3D11ContextLockGuard::acquire(self.lock_fn, self.unlock_fn, self.lock_ctx);

            self.video_context.VideoProcessorSetStreamFrameFormat(
                &self.processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // Disable heuristic driver auto-processing (edge enhancement / denoise)
            self.video_context
                .VideoProcessorSetStreamAutoProcessingMode(&self.processor, 0, false);
            self.video_context.VideoProcessorSetStreamSourceRect(
                &self.processor,
                0,
                true,
                Some(&src_rect),
            );
            self.video_context.VideoProcessorSetStreamDestRect(
                &self.processor,
                0,
                true,
                Some(&dst_rect),
            );
            self.video_context.VideoProcessorSetOutputTargetRect(
                &self.processor,
                true,
                Some(&dst_rect),
            );
            self.video_context
                .VideoProcessorSetStreamColorSpace(&self.processor, 0, &csp);
            self.video_context
                .VideoProcessorSetOutputColorSpace(&self.processor, &csp);

            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: ManuallyDrop::new(Some(iv_clone)),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            };

            let blt_res = self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.output_view,
                0,
                std::slice::from_ref(&stream),
            );
            // Release ManuallyDrop clone regardless of Blt outcome
            let mut stream_drop = stream;
            ManuallyDrop::drop(&mut stream_drop.pInputSurface);
            ManuallyDrop::drop(&mut stream_drop.pInputSurfaceRight);

            blt_res.map_err(|e| map_win_err("VideoProcessorBlt", e))?;
            let blt_done = std::time::Instant::now();

            self.context
                .CopyResource(&self.staging_res, &self.output_res);

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.staging_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| map_win_err("Map(staging_nv12)", e))?;
            let _map_guard = StagingMapGuard {
                context: &self.context,
                resource: &self.staging_res,
            };

            if mapped.pData.is_null() {
                return Err(VppError {
                    step: "Map(staging_nv12)",
                    hresult: HRESULT(-1).0,
                    detail: "mapped.pData is null".to_string(),
                });
            }

            let uv_rows = self.key.dst_h.div_ceil(2) as usize;
            let total_rows = self.key.dst_h as usize + uv_rows;
            let total_bytes = (mapped.RowPitch as usize)
                .checked_mul(total_rows)
                .ok_or_else(|| VppError {
                    step: "Map(staging_nv12)",
                    hresult: HRESULT(-1).0,
                    detail: "mapped byte length overflow".to_string(),
                })?;
            let mapped_slice = std::slice::from_raw_parts(mapped.pData as *const u8, total_bytes);

            on_mapped(
                mapped_slice,
                mapped.RowPitch,
                self.key.dst_w,
                self.key.dst_h,
            )
            .map_err(|detail| VppError {
                step: "copy_nv12_mapped_planes",
                hresult: HRESULT(-1).0,
                detail,
            })?;

            Ok(blt_done)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_selection_accepts_nv12_and_p010_inputs_with_nv12_output() {
        let nv12_plan = select_vpp_format_plan(FormatSupportQuery {
            input_format: DXGI_FMT_NV12,
            input_vp_flags: VP_FMT_SUPPORT_INPUT | VP_FMT_SUPPORT_OUTPUT,
            nv12_vp_flags: VP_FMT_SUPPORT_INPUT | VP_FMT_SUPPORT_OUTPUT,
            nv12_d3d_format_support: D3D_FMT_SUPPORT_TEXTURE2D | D3D_FMT_SUPPORT_RENDER_TARGET,
        })
        .expect("NV12 -> NV12 supported");
        assert_eq!(nv12_plan.output_format, DXGI_FMT_NV12);
        assert_eq!(nv12_plan.output_bind_flags, D3D_BIND_RENDER_TARGET);
        assert!(nv12_plan.has_d3d_texture2d);
        assert!(nv12_plan.has_d3d_render_target);

        let p010_plan = select_vpp_format_plan(FormatSupportQuery {
            input_format: DXGI_FMT_P010,
            input_vp_flags: VP_FMT_SUPPORT_INPUT,
            nv12_vp_flags: VP_FMT_SUPPORT_OUTPUT,
            nv12_d3d_format_support: 0, // YUV VPOV can omit 3D RTV flag
        })
        .expect("P010 -> NV12 supported even when 3D RTV flag unset");
        assert_eq!(p010_plan.input_format, DXGI_FMT_P010);
        assert_eq!(p010_plan.output_format, DXGI_FMT_NV12);
        assert_eq!(p010_plan.output_bind_flags, D3D_BIND_RENDER_TARGET);
        assert!(!p010_plan.has_d3d_render_target);
    }

    #[test]
    fn format_selection_rejects_missing_input_or_output_support() {
        let err_in = select_vpp_format_plan(FormatSupportQuery {
            input_format: DXGI_FMT_P010,
            input_vp_flags: 0,
            nv12_vp_flags: VP_FMT_SUPPORT_OUTPUT,
            nv12_d3d_format_support: D3D_FMT_SUPPORT_TEXTURE2D,
        })
        .unwrap_err();
        assert!(err_in.contains("INPUT"));

        let err_out = select_vpp_format_plan(FormatSupportQuery {
            input_format: DXGI_FMT_NV12,
            input_vp_flags: VP_FMT_SUPPORT_INPUT,
            nv12_vp_flags: VP_FMT_SUPPORT_INPUT, // missing OUTPUT bit
            nv12_d3d_format_support: D3D_FMT_SUPPORT_TEXTURE2D,
        })
        .unwrap_err();
        assert!(err_out.contains("OUTPUT"));
    }

    #[test]
    fn mapped_nv12_copy_handles_padded_gpu_row_pitch_and_rejects_bad_dims() {
        let w = 4u32;
        let h = 4u32;
        let pitch = 8u32; // padded beyond width=4
        let mut src = vec![0xAAu8; (pitch as usize) * (h as usize + (h / 2) as usize)];
        for r in 0..h as usize {
            for c in 0..w as usize {
                src[r * (pitch as usize) + c] = (r * 10 + c) as u8;
            }
        }
        for r in 0..(h / 2) as usize {
            for c in 0..w as usize {
                src[(h as usize + r) * (pitch as usize) + c] = (100 + r * 10 + c) as u8;
            }
        }

        let mut dst_y = vec![0u8; (w * h) as usize];
        let mut dst_uv = vec![0u8; (w * (h / 2)) as usize];
        copy_nv12_mapped_planes(&src, pitch, w, h, &mut dst_y, &mut dst_uv).unwrap();

        assert_eq!(&dst_y[0..4], &[0, 1, 2, 3]);
        assert_eq!(&dst_y[12..16], &[30, 31, 32, 33]);
        assert_eq!(&dst_uv[0..4], &[100, 101, 102, 103]);
        assert_eq!(&dst_uv[4..8], &[110, 111, 112, 113]);

        // Reject pitch < width and odd heights
        assert!(copy_nv12_mapped_planes(&src, 2, w, h, &mut dst_y, &mut dst_uv).is_err());
        assert!(copy_nv12_mapped_planes(&src, pitch, 3, h, &mut dst_y, &mut dst_uv).is_err());
    }

    #[test]
    fn failure_state_machine_disables_permanently_after_first_error() {
        let mut gate = VppFailureStateMachine::default();
        assert!(gate.is_active());
        assert!(gate.record_failure("VideoProcessorBlt failed (hr=0x887A0005)"));
        assert!(!gate.is_active());
        assert_eq!(gate.failure_count(), 1);
        // Subsequent errors stay disabled without emitting a second transition
        assert!(!gate.record_failure("second"));
        assert!(!gate.is_active());
        assert_eq!(gate.failure_count(), 2);
    }

    #[test]
    fn color_space_word_matches_d3d11_bitfields() {
        // BT.709 (bit 2 = 1 -> 4), studio 16..235 (bits 4..=5 = 1 -> 16) => 20
        assert_eq!(make_vpp_color_space_word(true, false), 0x14);
        // BT.601 (bit 2 = 0), full 0..255 (bits 4..=5 = 2 -> 32) => 0x20
        assert_eq!(make_vpp_color_space_word(false, true), 0x20);
    }

    #[cfg(target_os = "windows")]
    #[ignore = "Requires hardware WDDM D3D11 device (WARP returns E_NOINTERFACE for ID3D11VideoDevice); run on Windows with: cargo test -p nativis-plugin-video -- --ignored"]
    #[test]
    fn hardware_d3d11_video_processor_smoke() {
        use windows::core::Interface;
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::{
            D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, ID3D11Device, ID3D11VideoDevice, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            D3D11_SDK_VERSION, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL};
        use windows::Win32::Graphics::Dxgi::IDXGIAdapter;

        unsafe {
            let mut dev_opt: Option<ID3D11Device> = None;
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut dev_opt),
                None,
                None,
            )
            .expect("create hardware D3D11 device with VIDEO_SUPPORT");
            let dev = dev_opt.unwrap();
            let video_dev: ID3D11VideoDevice = dev
                .cast()
                .expect("QueryInterface(ID3D11VideoDevice) on hardware WDDM GPU");
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: 3840,
                InputHeight: 2160,
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: 1920,
                OutputHeight: 1080,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = video_dev
                .CreateVideoProcessorEnumerator(&content)
                .expect("CreateVideoProcessorEnumerator");
            let in_flags = enumerator
                .CheckVideoProcessorFormat(DXGI_FORMAT_NV12)
                .expect("CheckVideoProcessorFormat(NV12)");
            let d3d_support = dev.CheckFormatSupport(DXGI_FORMAT_NV12).unwrap_or(0);
            let plan = select_vpp_format_plan(FormatSupportQuery {
                input_format: DXGI_FMT_NV12,
                input_vp_flags: in_flags,
                nv12_vp_flags: in_flags,
                nv12_d3d_format_support: d3d_support,
            })
            .expect("hardware GPU must support NV12 -> NV12 VideoProcessor");
            assert_eq!(plan.output_format, DXGI_FMT_NV12);
        }
    }
}
