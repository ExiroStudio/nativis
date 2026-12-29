//! `nativis-plugin-video` — Production video frame producer for the Nativis Runtime.
//!
//! ## Architectural Invariants
//!
//! 1. **No backend may bypass the Runtime.**
//!    Frames flow: `Decode → Runtime → Transport (SHM) → Plugin → Desktop`.
//!    This crate holds zero knowledge of SHM, the KDE plugin, or any sink.
//!
//! 2. **A Backend is a Frame Producer, not a Player.**
//!    The Runtime is unaware of whether frames come from video, image, or camera.
//!    This backend's only obligation: produce `Frame`s conforming to `MediaBackend`.
//!
//! 3. **Decoder never knows where frames go.**
//!    The decoder thread builds `DecodedFrame`s and puts them in a bounded channel.
//!    It has zero reference to `ResourceManager`, `FrameSink`, or any runtime type.
//!
//! 4. **Decoded frames are immutable.**
//!    After a `DecodedFrame` exits the decoder, pixels live in `Arc<[u8]>`.
//!    The Runtime may clone the `Arc` but never mutates the data.
//!
//! ## Ownership
//! ```text
//! VideoBackend
//!   owns
//!     ├── ResourceManager clone  (shared with Runtime — registers PlanarBuffers)
//!     ├── Decoder thread         (background OS thread, exits when channel drops)
//!     └── Frame queue            (crossbeam bounded(1) Receiver<DecodedFrame>, A3a)
//!
//! Runtime
//!   owns
//!     └── ResourceManager  (authoritative instance; VideoBackend holds a clone)
//!
//! ResourceManager  (Arc<Mutex<...>>, shared via clone)
//!   owns
//!     └── PlanarBuffer per active frame  (freed on the next tick via resources.free())
//! ```
//! Dropping VideoBackend drops the Receiver, which signals the decoder thread to exit.

mod d3d11_scale;
mod frame;
pub mod scale;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, Receiver};
use tracing::{debug, error, info, warn};

use ffmpeg_next as ffmpeg;
use ffmpeg_next::codec::threading;
use ffmpeg_next::ffi;
use ffmpeg_next::format::Pixel;
use ffmpeg_next::media::Type as MediaType;
use ffmpeg_next::software::scaling::{Context as Scaler, Flags as ScaleFlags};

use nativis_asset::AssetPath;
use nativis_core::{
    clock::MediaClock,
    contract::{Frame, FrameStatus, MediaBackend, MediaCapability, MediaError, ResourceHandle},
    resource::{GpuTextureResource, PixelFormat, PlanarBuffer, PlaneDesc, ResourceManager},
};

pub use frame::DecodedFrame;

/// Audit report of the linked FFmpeg libraries at runtime.
#[derive(Debug, Clone)]
pub struct FfmpegAuditReport {
    pub avutil_license: String,
    pub avcodec_license: String,
    pub decoders: Vec<String>,
    pub parsers: Vec<String>,
}

/// Inspects the linked FFmpeg runtime license strings and registered decoders/parsers.
pub fn ffmpeg_build_audit() -> FfmpegAuditReport {
    let cstr_to_string = |ptr: *const std::os::raw::c_char| -> String {
        if ptr.is_null() {
            String::new()
        } else {
            unsafe { std::ffi::CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        }
    };

    let avutil_license = cstr_to_string(unsafe { ffi::avutil_license() });
    let avcodec_license = cstr_to_string(unsafe { ffi::avcodec_license() });

    let mut decoders = Vec::new();
    let mut opaque: *mut std::ffi::c_void = std::ptr::null_mut();
    loop {
        let codec = unsafe { ffi::av_codec_iterate(&mut opaque) };
        if codec.is_null() {
            break;
        }
        if unsafe { ffi::av_codec_is_decoder(codec) } != 0 {
            let name = cstr_to_string(unsafe { (*codec).name });
            if !name.is_empty() {
                decoders.push(name);
            }
        }
    }

    let mut desc_names: std::collections::HashMap<i32, String> = std::collections::HashMap::new();
    let mut desc = unsafe { ffi::avcodec_descriptor_next(std::ptr::null()) };
    while !desc.is_null() {
        let id = unsafe { (*desc).id as i32 };
        let name = cstr_to_string(unsafe { (*desc).name });
        if !name.is_empty() {
            desc_names.insert(id, name);
        }
        desc = unsafe { ffi::avcodec_descriptor_next(desc) };
    }

    let mut parsers = Vec::new();
    let mut parser_opaque: *mut std::ffi::c_void = std::ptr::null_mut();
    loop {
        let parser = unsafe { ffi::av_parser_iterate(&mut parser_opaque) };
        if parser.is_null() {
            break;
        }
        for &cid in unsafe { &(*parser).codec_ids } {
            // FFmpeg <= 8 defines codec_ids as int[7] while FFmpeg 9+ uses enum AVCodecID[7].
            #[allow(clippy::unnecessary_cast)]
            let cid_i32 = cid as i32;
            if cid_i32 != 0 {
                if let Some(cname) = desc_names.get(&cid_i32) {
                    if !parsers.contains(cname) {
                        parsers.push(cname.clone());
                    }
                }
            }
        }
    }

    FfmpegAuditReport {
        avutil_license,
        avcodec_license,
        decoders,
        parsers,
    }
}

/// Verifies that the linked FFmpeg is LGPL-2.1-or-later and contains no H.264/HEVC decoders or parsers.
pub fn verify_lgpl_minimal_ffmpeg() -> Result<FfmpegAuditReport, String> {
    let report = ffmpeg_build_audit();
    if !report.avutil_license.starts_with("LGPL version 2.1") {
        return Err(format!(
            "Expected LGPL version 2.1 from avutil_license(), got '{}'",
            report.avutil_license
        ));
    }
    if !report.avcodec_license.starts_with("LGPL version 2.1") {
        return Err(format!(
            "Expected LGPL version 2.1 from avcodec_license(), got '{}'",
            report.avcodec_license
        ));
    }

    for forbidden in ["h264", "hevc", "h265", "libx264", "libx265", "libopenh264"] {
        if report.decoders.iter().any(|d| {
            d.eq_ignore_ascii_case(forbidden) || d.to_ascii_lowercase().contains(forbidden)
        }) {
            return Err(format!(
                "Forbidden decoder '{}' found in FFmpeg build: {:?}",
                forbidden, report.decoders
            ));
        }
        if report.parsers.iter().any(|p| {
            p.eq_ignore_ascii_case(forbidden) || p.to_ascii_lowercase().contains(forbidden)
        }) {
            return Err(format!(
                "Forbidden parser '{}' found in FFmpeg build: {:?}",
                forbidden, report.parsers
            ));
        }
    }

    for required in ["vp8", "vp9", "av1", "libdav1d"] {
        if !report.decoders.iter().any(|d| d == required) {
            return Err(format!(
                "Required decoder '{}' missing from FFmpeg build: {:?}",
                required, report.decoders
            ));
        }
    }

    Ok(report)
}

fn codec_name_from_id(codec_id: ffi::AVCodecID) -> String {
    unsafe {
        let ptr = ffi::avcodec_get_name(codec_id);
        if !ptr.is_null() {
            std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
        } else {
            "unknown".to_string()
        }
    }
}

fn unsupported_codec_message(codec_name: &str) -> String {
    format!(
        "Unsupported video codec '{}': official Nativis releases bundle VP8, VP9, and AV1 decoders only (H.264/HEVC are not included). Convert the file to VP9 or AV1 (for example: ffmpeg -i input.mp4 -c:v libvpx-vp9 -crf 30 -b:v 0 -an output.webm) or build Nativis from source against system FFmpeg.",
        codec_name
    )
}

unsafe fn find_preferred_hw_codec(codec_id: ffi::AVCodecID) -> *const ffi::AVCodec {
    // When libdav1d and native av1 are both enabled, FFmpeg registers libdav1d
    // first; native `av1` carries the VAAPI / D3D11VA hw_configs.
    if codec_id == ffi::AVCodecID::AV_CODEC_ID_AV1 {
        let native_av1 = ffi::avcodec_find_decoder_by_name(c"av1".as_ptr());
        if !native_av1.is_null() {
            return native_av1;
        }
    }
    ffi::avcodec_find_decoder(codec_id)
}

fn open_hardware_video_decoder(
    context: ffmpeg::codec::context::Context,
    codec_id: ffi::AVCodecID,
) -> Result<ffmpeg::decoder::Video, ffmpeg::Error> {
    if codec_id == ffi::AVCodecID::AV_CODEC_ID_AV1 {
        if let Some(native_av1) = ffmpeg::codec::decoder::find_by_name("av1") {
            return context.decoder().open_as(native_av1)?.video();
        }
    }
    context.decoder().video()
}

fn open_software_video_decoder(
    context: ffmpeg::codec::context::Context,
    codec_id: ffi::AVCodecID,
) -> Result<ffmpeg::decoder::Video, ffmpeg::Error> {
    if codec_id == ffi::AVCodecID::AV_CODEC_ID_AV1 {
        if let Some(dav1d) = ffmpeg::codec::decoder::find_by_name("libdav1d") {
            return context.decoder().open_as(dav1d)?.video();
        }
    }
    context.decoder().video()
}

// ── Instrumentation ───────────────────────────────────────────────────────────
const METRICS_INTERVAL: u64 = 300; // log every N published frames

#[derive(Default)]
struct StreamTraceCounters {
    decoder_errors: AtomicU64,
    frames_dropped: AtomicU64,
    frames_skipped: AtomicU64,
    get_format_fallbacks: AtomicU64,
    max_simultaneous_slices_in_flight: AtomicU64,
}

impl StreamTraceCounters {
    fn update_max_slices_in_flight(&self, active: u64) {
        self.max_simultaneous_slices_in_flight
            .fetch_max(active, Ordering::Relaxed);
    }

    fn emit_trace_comment(&self) {
        if !nativis_core::frame_trace::is_enabled() {
            return;
        }
        nativis_core::frame_trace::record_comment(format!(
            "stream_counters decoder_errors={} frames_dropped={} frames_skipped={} get_format_fallbacks={} max_simultaneous_slices_in_flight={}",
            self.decoder_errors.load(Ordering::Relaxed),
            self.frames_dropped.load(Ordering::Relaxed),
            self.frames_skipped.load(Ordering::Relaxed),
            self.get_format_fallbacks.load(Ordering::Relaxed),
            self.max_simultaneous_slices_in_flight.load(Ordering::Relaxed),
        ));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodePreference {
    Auto,
    Hardware,
    Software,
}

impl DecodePreference {
    fn from_environment() -> Self {
        match std::env::var("NATIVIS_DECODE")
            .unwrap_or_else(|_| "auto".to_owned())
            .to_ascii_lowercase()
            .as_str()
        {
            "hardware" | "gpu" => Self::Hardware,
            "software" | "cpu" => Self::Software,
            value => {
                if value != "auto" {
                    warn!(
                        value,
                        "[NATIVIS DECODE] unknown NATIVIS_DECODE value; using auto"
                    );
                }
                Self::Auto
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DownscalePreference {
    Off,
    Auto,
    Cpu,
    Gpu,
}

impl DownscalePreference {
    fn from_environment() -> Self {
        let raw = std::env::var("NATIVIS_VIDEO_DOWNSCALE").unwrap_or_else(|_| "auto".to_owned());
        Self::parse(&raw)
    }

    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Self::Auto,
            "off" | "0" | "false" => Self::Off,
            "cpu" => Self::Cpu,
            "gpu" => Self::Gpu,
            value => {
                warn!(
                    value,
                    "[NATIVIS VIDEO] unknown NATIVIS_VIDEO_DOWNSCALE value; using auto"
                );
                Self::Auto
            }
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Cpu => "cpu",
            Self::Gpu => "gpu",
        }
    }
}

fn scale_flags_from_environment() -> ScaleFlags {
    match std::env::var("NATIVIS_VIDEO_SCALE_FLAGS")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "area" => ScaleFlags::AREA,
        "bilinear" => ScaleFlags::BILINEAR,
        "bicubic" => ScaleFlags::BICUBIC,
        "fast_bilinear" => ScaleFlags::FAST_BILINEAR,
        other => {
            warn!(
                value = other,
                "[NATIVIS VIDEO] unknown NATIVIS_VIDEO_SCALE_FLAGS; using AREA"
            );
            ScaleFlags::AREA
        }
    }
}

fn parse_target_resolution_str(val: &str) -> Option<(u32, u32)> {
    let mut parts = val.trim().split(['x', 'X']);
    let w: u32 = parts.next()?.trim().parse().ok()?;
    let h: u32 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() || w == 0 || h == 0 {
        return None;
    }
    Some((w, h))
}

fn resolve_target_monitors(resources: &ResourceManager) -> (Vec<(u32, u32)>, &'static str) {
    if let Ok(raw) = std::env::var("NATIVIS_TARGET_RESOLUTION") {
        if !raw.trim().is_empty() {
            if let Some((w, h)) = parse_target_resolution_str(&raw) {
                return (vec![(w, h)], "env:NATIVIS_TARGET_RESOLUTION");
            }
            warn!(
                value = %raw,
                "[NATIVIS VIDEO] invalid NATIVIS_TARGET_RESOLUTION (expected WxH); falling back to display bounds"
            );
        }
    }

    if let Some(bounds) = resources.display_bounds() {
        let list: Vec<(u32, u32)> = bounds
            .outputs()
            .iter()
            .map(|o| (o.width, o.height))
            .collect();
        if !list.is_empty() {
            return (list, "DisplayBoundsResource");
        }
    }

    (Vec::new(), "unknown")
}

/// Effective downscale policy when `NATIVIS_VIDEO_DOWNSCALE=gpu` does not apply
/// (e.g. software decode, D3D11VA/CUDA, or `scale_vaapi` init/mid-stream failure).
/// Falls back to `Auto` so A3 rules govern whether CPU downscale runs (A4.1).
fn resolve_effective_downscale_pref(
    pref: DownscalePreference,
    gpu_scale_active: bool,
) -> DownscalePreference {
    match pref {
        DownscalePreference::Gpu if !gpu_scale_active => DownscalePreference::Auto,
        other => other,
    }
}

/// A3 `auto` CPU downscale gate.
///
/// Written rules (all 5 must hold across N >= 5 interleaved rounds to enable CPU downscale by default):
/// 1. Median FPS >= 98% of unscaled `off` baseline, with no increase in dropped frames.
/// 2. Median total process CPU delta <= +0.50 pp vs `off`.
/// 3. Steady-state `pool_misses` does not increase.
/// 4. Resident memory (`RssAnon + RssShmem`) decreases.
/// 5. If `[min-max]` CPU delta crosses the +0.50 pp threshold -> inconclusive -> default OFF.
///
/// Measured N=5 results (`DOWNSCALE_REPORT_V2.md`):
/// - Software decode (`hw_device.is_none()`, H.264 & HEVC 4K30/4K60, `bundle-ffmpeg`):
///   PASS (delta CPU -0.63 to -2.34 pp, max <= +0.054 pp, RAM -53 to -56 MB, 0 misses) -> `auto` ON.
/// - Hardware decode (`vaapi` 8-bit NV12 & 10-bit P010LE):
///   FAIL on 4K60 8-bit (`fps` 54.9 < 98% of 60fps) and 4K30 10-bit P010LE (`fps` 26.9 -> 20.2,
///   delta CPU [+0.323, +0.954] crosses +0.50 pp) -> `auto` OFF (opt-in via `cpu` or `gpu`).
fn should_enable_cpu_downscale(
    pref: DownscalePreference,
    hw_device: Option<&str>,
    _is_nv12_source: bool,
) -> bool {
    match pref {
        DownscalePreference::Off | DownscalePreference::Gpu => false,
        DownscalePreference::Cpu => true,
        DownscalePreference::Auto => hw_device.is_none(),
    }
}

fn no_downscale_reason_label(
    downscale_pref: DownscalePreference,
    cpu_downscale_allowed: bool,
    raw_decision: scale::TargetSizeDecision,
    vaapi_scale_failed: bool,
) -> &'static str {
    if downscale_pref == DownscalePreference::Off {
        return "NATIVIS_VIDEO_DOWNSCALE=off";
    }
    match raw_decision.reason {
        scale::DownscaleDecisionReason::UnknownDisplayBounds => "unknown display bounds",
        scale::DownscaleDecisionReason::SourceFitsDisplay => "source fits display (no upscale)",
        scale::DownscaleDecisionReason::BelowSavingsThreshold => {
            "target >= 81% of source pixels (below threshold)"
        }
        scale::DownscaleDecisionReason::InvalidSourceDimensions => "invalid source dimensions",
        scale::DownscaleDecisionReason::Downscaled => {
            if downscale_pref == DownscalePreference::Gpu {
                if vaapi_scale_failed {
                    "GPU scale_vaapi failed; fell back to auto policy (CPU downscale off on HW)"
                } else {
                    "GPU scale_vaapi unavailable; fell back to auto policy (CPU downscale off on HW)"
                }
            } else if !cpu_downscale_allowed {
                "auto gate disabled CPU downscale on this path (opt-in via NATIVIS_VIDEO_DOWNSCALE=cpu)"
            } else {
                "downscale skipped"
            }
        }
    }
}

struct VaapiScaleGraph {
    graph: *mut ffi::AVFilterGraph,
    src_ctx: *mut ffi::AVFilterContext,
    sink_ctx: *mut ffi::AVFilterContext,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    hw_frames_ctx_ptr: usize,
    color_space: ffi::AVColorSpace,
    color_range: ffi::AVColorRange,
}

impl VaapiScaleGraph {
    #[allow(clippy::too_many_arguments)]
    unsafe fn new(
        hw_frames_ctx: *mut ffi::AVBufferRef,
        pix_fmt: ffi::AVPixelFormat,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        tb: ffmpeg::Rational,
        sar: ffi::AVRational,
        color_space: ffi::AVColorSpace,
        color_range: ffi::AVColorRange,
    ) -> std::result::Result<Self, String> {
        let mut graph = ffi::avfilter_graph_alloc();
        if graph.is_null() {
            return Err("avfilter_graph_alloc failed".to_owned());
        }

        let buf_filter = ffi::avfilter_get_by_name(c"buffer".as_ptr());
        let scale_filter = ffi::avfilter_get_by_name(c"scale_vaapi".as_ptr());
        let sink_filter = ffi::avfilter_get_by_name(c"buffersink".as_ptr());
        if buf_filter.is_null() || scale_filter.is_null() || sink_filter.is_null() {
            ffi::avfilter_graph_free(&mut graph);
            return Err(
                "required libavfilter filters (buffer/scale_vaapi/buffersink) unavailable"
                    .to_owned(),
            );
        }

        let src_ctx = ffi::avfilter_graph_alloc_filter(graph, buf_filter, c"in".as_ptr());
        if src_ctx.is_null() {
            ffi::avfilter_graph_free(&mut graph);
            return Err("avfilter_graph_alloc_filter(buffer) failed".to_owned());
        }

        let par = ffi::av_buffersrc_parameters_alloc();
        if par.is_null() {
            ffi::avfilter_graph_free(&mut graph);
            return Err("av_buffersrc_parameters_alloc failed".to_owned());
        }
        (*par).format = pix_fmt as i32;
        (*par).width = src_w as i32;
        (*par).height = src_h as i32;
        (*par).time_base = ffi::AVRational {
            num: if tb.numerator() > 0 {
                tb.numerator()
            } else {
                1
            },
            den: if tb.denominator() > 0 {
                tb.denominator()
            } else {
                1000
            },
        };
        if sar.num > 0 && sar.den > 0 {
            (*par).sample_aspect_ratio = sar;
        }
        (*par).color_space = color_space;
        (*par).color_range = color_range;
        (*par).hw_frames_ctx = hw_frames_ctx;
        let ret = ffi::av_buffersrc_parameters_set(src_ctx, par);
        ffi::av_free(par as *mut std::ffi::c_void);
        if ret < 0 {
            ffi::avfilter_graph_free(&mut graph);
            return Err(format!("av_buffersrc_parameters_set failed: {ret}"));
        }

        let ret = ffi::avfilter_init_str(src_ctx, std::ptr::null());
        if ret < 0 {
            ffi::avfilter_graph_free(&mut graph);
            return Err(format!("avfilter_init_str(buffer) failed: {ret}"));
        }

        let scale_args = std::ffi::CString::new(format!("w={dst_w}:h={dst_h}:format=nv12"))
            .map_err(|e| {
                ffi::avfilter_graph_free(&mut graph);
                format!("CString failed: {e}")
            })?;
        let mut scale_ctx: *mut ffi::AVFilterContext = std::ptr::null_mut();
        let ret = ffi::avfilter_graph_create_filter(
            &mut scale_ctx,
            scale_filter,
            c"scale".as_ptr(),
            scale_args.as_ptr(),
            std::ptr::null_mut(),
            graph,
        );
        if ret < 0 || scale_ctx.is_null() {
            ffi::avfilter_graph_free(&mut graph);
            return Err(format!(
                "avfilter_graph_create_filter(scale_vaapi) failed: {ret}"
            ));
        }

        let mut sink_ctx: *mut ffi::AVFilterContext = std::ptr::null_mut();
        let ret = ffi::avfilter_graph_create_filter(
            &mut sink_ctx,
            sink_filter,
            c"out".as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            graph,
        );
        if ret < 0 || sink_ctx.is_null() {
            ffi::avfilter_graph_free(&mut graph);
            return Err(format!(
                "avfilter_graph_create_filter(buffersink) failed: {ret}"
            ));
        }

        if ffi::avfilter_link(src_ctx, 0, scale_ctx, 0) < 0
            || ffi::avfilter_link(scale_ctx, 0, sink_ctx, 0) < 0
            || ffi::avfilter_graph_config(graph, std::ptr::null_mut()) < 0
        {
            ffi::avfilter_graph_free(&mut graph);
            return Err("avfilter link/config for scale_vaapi failed".to_owned());
        }

        Ok(Self {
            graph,
            src_ctx,
            sink_ctx,
            src_w,
            src_h,
            dst_w,
            dst_h,
            hw_frames_ctx_ptr: (*hw_frames_ctx).data as usize,
            color_space,
            color_range,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn matches(
        &self,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        hw_frames_ctx_ptr: usize,
        color_space: ffi::AVColorSpace,
        color_range: ffi::AVColorRange,
    ) -> bool {
        self.src_w == src_w
            && self.src_h == src_h
            && self.dst_w == dst_w
            && self.dst_h == dst_h
            && self.hw_frames_ctx_ptr == hw_frames_ctx_ptr
            && self.color_space == color_space
            && self.color_range == color_range
    }

    unsafe fn scale(
        &mut self,
        src_hw: &ffmpeg::util::frame::video::Video,
        dst_hw: &mut ffmpeg::util::frame::video::Video,
    ) -> std::result::Result<(), i32> {
        let ret = ffi::av_buffersrc_write_frame(self.src_ctx, src_hw.as_ptr());
        if ret < 0 {
            return Err(ret);
        }
        ffi::av_frame_unref(dst_hw.as_mut_ptr());
        let ret = ffi::av_buffersink_get_frame(self.sink_ctx, dst_hw.as_mut_ptr());
        if ret < 0 {
            return Err(ret);
        }
        Ok(())
    }
}

impl Drop for VaapiScaleGraph {
    fn drop(&mut self) {
        if !self.graph.is_null() {
            unsafe {
                ffi::avfilter_graph_free(&mut self.graph);
            }
        }
    }
}

fn parse_experiment_hw_pool_size(raw: Option<&str>) -> Option<usize> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val = trimmed.parse::<usize>().ok()?;
    if val == 0 {
        return None;
    }
    Some(val.min(127))
}

fn estimate_min_safe_hw_pool(refs: i32, has_b_frames: i32) -> usize {
    let r = refs.max(1) as usize;
    let b = if has_b_frames > 0 {
        has_b_frames as usize
    } else {
        0
    };
    (4 + r + b).max(6)
}

fn should_apply_experiment_pool_override(
    requested: Option<usize>,
    min_safe: usize,
    unsafe_allowed: bool,
) -> Option<usize> {
    let n = requested?;
    if n < min_safe && !unsafe_allowed {
        None
    } else {
        Some(n)
    }
}

fn experiment_hw_pool_config_from_env() -> (Option<usize>, bool) {
    let raw = std::env::var("NATIVIS_EXPERIMENT_HW_POOL_SIZE").ok();
    let size = parse_experiment_hw_pool_size(raw.as_deref());
    let unsafe_allowed = std::env::var("NATIVIS_EXPERIMENT_UNSAFE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    (size, unsafe_allowed)
}

struct HardwareDecodeState {
    device: *mut ffi::AVBufferRef,
    pixel_format: ffi::AVPixelFormat,
    device_name: &'static str,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    is_shared_device: bool,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    generation: u64,
    counters: Arc<StreamTraceCounters>,
    experiment_pool_size: Option<usize>,
    experiment_unsafe: bool,
}

impl Drop for HardwareDecodeState {
    fn drop(&mut self) {
        unsafe { ffi::av_buffer_unref(&mut self.device) };
    }
}

/// FFmpeg AVD3D11VADeviceContext layout from <libavutil/hwcontext_d3d11va.h>
#[allow(dead_code)]
#[repr(C)]
struct AVD3D11VADeviceContext {
    device: *mut std::ffi::c_void,
    device_context: *mut std::ffi::c_void,
    video_device: *mut std::ffi::c_void,
    video_context: *mut std::ffi::c_void,
    lock: Option<unsafe extern "C" fn(*mut std::ffi::c_void)>,
    unlock: Option<unsafe extern "C" fn(*mut std::ffi::c_void)>,
    lock_ctx: *mut std::ffi::c_void,
    bind_flags: u32,
    misc_flags: u32,
}

/// Calls COM IUnknown::AddRef (vtable slot 1) on raw COM pointer.
/// FFmpeg av_hwdevice_ctx_free will call Release on device deallocation.
#[allow(dead_code)]
unsafe fn com_add_ref(ptr: *mut std::ffi::c_void) -> u32 {
    if ptr.is_null() {
        return 0;
    }
    let vtable = *(ptr as *mut *const usize);
    let add_ref_fn: unsafe extern "system" fn(*mut std::ffi::c_void) -> u32 =
        std::mem::transmute(*vtable.add(1));
    add_ref_fn(ptr)
}

/// A3b: Determine software decode thread count based on video resolution.
/// Frame threading holds ~1.5× more frames per thread, so we cap threads
/// for small resolutions to avoid RAM waste. Formula from MEMORY_ALLOCATION.md:
/// RAM ≈ threads_held × W × H × 1.5 bytes for NV12.
///
/// - ≤720p  → 1 thread  (~19 MB anon)
/// - ≤1080p → 2 threads (~45 MB anon)
/// - ≤1440p → 3 threads (~67 MB anon)
/// - 4K+    → 4 threads (~183 MB anon, same as before but now explicit)
///
/// NATIVIS_DECODE_THREADS env var always overrides.
fn software_thread_count_for(width: u32, height: u32) -> usize {
    if let Some(count) = std::env::var("NATIVIS_DECODE_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|count| *count > 0)
    {
        return count;
    }

    let pixels = (width as u64) * (height as u64);
    let resolution_threads = if pixels == 0 {
        // Resolution unknown at the time of this call — use max available.
        std::thread::available_parallelism()
            .map(|p| p.get().saturating_sub(1).clamp(1, 4))
            .unwrap_or(1)
    } else if pixels <= 1280 * 720 {
        1 // ≤720p
    } else if pixels <= 1920 * 1080 {
        2 // ≤1080p
    } else if pixels <= 2560 * 1440 {
        3 // ≤1440p
    } else {
        4 // 4K and above
    };

    let available = std::thread::available_parallelism()
        .map(|p| p.get())
        .unwrap_or(1);

    resolution_threads.min(available.saturating_sub(1).max(1))
}

fn configure_software_threads(
    context: &mut ffmpeg::codec::context::Context,
    width: u32,
    height: u32,
) {
    let thread_count = software_thread_count_for(width, height);
    let mut config = threading::Config::count(thread_count);
    config.kind = threading::Type::Frame;
    context.set_threading(config);
}

fn preferred_hardware_devices() -> Vec<(ffi::AVHWDeviceType, &'static str)> {
    #[cfg(target_os = "linux")]
    {
        vec![
            (ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI, "vaapi"),
            (ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA, "cuda"),
        ]
    }

    #[cfg(target_os = "windows")]
    {
        vec![
            (ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA, "d3d11va"),
            (ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA, "cuda"),
        ]
    }

    #[cfg(target_os = "macos")]
    {
        vec![(
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
            "videotoolbox",
        )]
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Vec::new()
    }
}

unsafe extern "C" fn select_hardware_format(
    context: *mut ffi::AVCodecContext,
    formats: *const ffi::AVPixelFormat,
) -> ffi::AVPixelFormat {
    if context.is_null() || formats.is_null() {
        return ffi::AVPixelFormat::AV_PIX_FMT_NONE;
    }

    let state = ((*context).opaque as *const HardwareDecodeState).as_ref();
    if let Some(state) = state {
        let mut candidate = formats;
        while *candidate != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            if *candidate == state.pixel_format {
                if let Some(requested_pool) = state.experiment_pool_size {
                    let min_safe =
                        estimate_min_safe_hw_pool((*context).refs, (*context).has_b_frames);
                    if let Some(target_pool) = should_apply_experiment_pool_override(
                        Some(requested_pool),
                        min_safe,
                        state.experiment_unsafe,
                    ) {
                        if !(*context).hw_device_ctx.is_null() {
                            let mut frames_ref: *mut ffi::AVBufferRef = std::ptr::null_mut();
                            let rc = ffi::avcodec_get_hw_frames_parameters(
                                context,
                                (*context).hw_device_ctx,
                                state.pixel_format,
                                &mut frames_ref,
                            );
                            if rc == 0 && !frames_ref.is_null() {
                                let fc = (*frames_ref).data as *mut ffi::AVHWFramesContext;
                                if !fc.is_null() && (*fc).initial_pool_size > 0 {
                                    let default_pool = (*fc).initial_pool_size;
                                    (*fc).initial_pool_size = target_pool as std::os::raw::c_int;
                                    let init_rc = ffi::av_hwframe_ctx_init(frames_ref);
                                    if init_rc == 0 {
                                        warn!(
                                            "[NATIVIS EXPERIMENT] NATIVIS_EXPERIMENT_HW_POOL_SIZE={} overriding default initial_pool_size={} (min_safe_est={}, unsafe={}, shared={})",
                                            target_pool,
                                            default_pool,
                                            min_safe,
                                            state.experiment_unsafe,
                                            state.is_shared_device
                                        );
                                        if nativis_core::frame_trace::is_enabled() {
                                            nativis_core::frame_trace::record_comment(format!(
                                                "experiment_hw_pool_size requested={} applied={} default={} min_safe_est={} unsafe={}",
                                                requested_pool,
                                                target_pool,
                                                default_pool,
                                                min_safe,
                                                state.experiment_unsafe
                                            ));
                                        }
                                        ffi::av_buffer_unref(&mut (*context).hw_frames_ctx);
                                        (*context).hw_frames_ctx = frames_ref;
                                    } else {
                                        warn!(
                                            "[NATIVIS EXPERIMENT] av_hwframe_ctx_init failed for pool={} (code={}); falling back to default pool",
                                            target_pool, init_rc
                                        );
                                        state
                                            .counters
                                            .decoder_errors
                                            .fetch_add(1, Ordering::Relaxed);
                                        ffi::av_buffer_unref(&mut frames_ref);
                                    }
                                } else {
                                    warn!(
                                        "[NATIVIS EXPERIMENT] hw backend reports dynamic pool (initial_pool_size=0); pool override {} not applicable",
                                        target_pool
                                    );
                                    ffi::av_buffer_unref(&mut frames_ref);
                                }
                            } else {
                                warn!(
                                    "[NATIVIS EXPERIMENT] avcodec_get_hw_frames_parameters failed (code={}); falling back to default pool",
                                    rc
                                );
                            }
                        }
                    } else {
                        warn!(
                            "[NATIVIS EXPERIMENT] ignoring NATIVIS_EXPERIMENT_HW_POOL_SIZE={} (< estimated min_safe={}; set NATIVIS_EXPERIMENT_UNSAFE=1 to force)",
                            requested_pool, min_safe
                        );
                    }
                }
                return state.pixel_format;
            }
            candidate = candidate.add(1);
        }
        state
            .counters
            .get_format_fallbacks
            .fetch_add(1, Ordering::Relaxed);
    }

    ffi::avcodec_default_get_format(context, formats)
}

fn configure_hardware_decoder(
    context: &mut ffmpeg::codec::context::Context,
    preference: DecodePreference,
    _gpu_device: Option<nativis_core::resource::GpuDeviceResource>,
    counters: &Arc<StreamTraceCounters>,
) -> Result<Option<Box<HardwareDecodeState>>, String> {
    if preference == DecodePreference::Software {
        return Ok(None);
    }
    let (experiment_pool_size, experiment_unsafe) = experiment_hw_pool_config_from_env();

    unsafe {
        let codec = find_preferred_hw_codec((*context.as_ptr()).codec_id);
        if codec.is_null() {
            return Err("FFmpeg could not find a decoder for the stream".into());
        }

        // On Windows: Attempt shared D3D11VA device initialization first if platform published its device.
        #[cfg(target_os = "windows")]
        if let Some(gpu) = _gpu_device {
            let zero_copy_enabled = std::env::var("NATIVIS_D3D11_ZERO_COPY")
                .map(|v| v != "0" && v.to_lowercase() != "false")
                .unwrap_or(false);

            if zero_copy_enabled && gpu.device_ptr != 0 {
                let mut config_index = 0;
                let mut d3d11_config = None;
                loop {
                    let config = ffi::avcodec_get_hw_config(codec, config_index);
                    if config.is_null() {
                        break;
                    }
                    config_index += 1;
                    if (*config).device_type == ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA
                        && ((*config).methods & 1) != 0
                    {
                        d3d11_config = Some(config);
                        break;
                    }
                }

                if let Some(config) = d3d11_config {
                    let mut device_ref =
                        ffi::av_hwdevice_ctx_alloc(ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA);
                    if !device_ref.is_null() {
                        let hwctx = (*device_ref).data as *mut ffi::AVHWDeviceContext;
                        if !hwctx.is_null() {
                            let d3d11_ctx = (*hwctx).hwctx as *mut AVD3D11VADeviceContext;
                            if !d3d11_ctx.is_null() {
                                // AddRef device COM interface as FFmpeg calls Release on av_hwdevice_ctx_free
                                com_add_ref(gpu.device_ptr as *mut std::ffi::c_void);
                                (*d3d11_ctx).device = gpu.device_ptr as *mut std::ffi::c_void;
                                if gpu.device_context_ptr != 0 {
                                    com_add_ref(gpu.device_context_ptr as *mut std::ffi::c_void);
                                    (*d3d11_ctx).device_context =
                                        gpu.device_context_ptr as *mut std::ffi::c_void;
                                }
                                const D3D11_BIND_DECODER: u32 = 0x200;
                                const D3D11_BIND_SHADER_RESOURCE: u32 = 0x08;
                                (*d3d11_ctx).bind_flags =
                                    D3D11_BIND_DECODER | D3D11_BIND_SHADER_RESOURCE;

                                let init_err = ffi::av_hwdevice_ctx_init(device_ref);
                                if init_err == 0 {
                                    let decoder_device = ffi::av_buffer_ref(device_ref);
                                    if !decoder_device.is_null() {
                                        // 3 extra surfaces in pool (last_handle + cached_frame + bounded(1))
                                        (*context.as_mut_ptr()).extra_hw_frames = 3;

                                        let state = Box::new(HardwareDecodeState {
                                            device: device_ref,
                                            pixel_format: (*config).pix_fmt,
                                            device_name: "d3d11va",
                                            is_shared_device: true,
                                            generation: gpu.generation,
                                            counters: Arc::clone(counters),
                                            experiment_pool_size,
                                            experiment_unsafe,
                                        });
                                        let raw_context = context.as_mut_ptr();
                                        (*raw_context).hw_device_ctx = decoder_device;
                                        (*raw_context).opaque = (&*state
                                            as *const HardwareDecodeState)
                                            .cast_mut()
                                            .cast();
                                        (*raw_context).get_format = Some(select_hardware_format);
                                        info!("[NATIVIS DECODE] Initialized shared D3D11VA device context (zero-copy enabled)");
                                        return Ok(Some(state));
                                    }
                                } else {
                                    warn!("[NATIVIS DECODE] Shared D3D11VA device context init failed (code={}); falling back to independent device and CPU readback", init_err);
                                }
                            }
                        }
                        ffi::av_buffer_unref(&mut device_ref);
                    }
                }
            } else if !zero_copy_enabled {
                info!("[NATIVIS DECODE] NATIVIS_D3D11_ZERO_COPY is disabled; using independent device + CPU readback");
            }
        }

        for (device_type, device_name) in preferred_hardware_devices() {
            let mut config_index = 0;
            loop {
                let config = ffi::avcodec_get_hw_config(codec, config_index);
                if config.is_null() {
                    break;
                }
                config_index += 1;

                if (*config).device_type != device_type || ((*config).methods & 1) == 0 {
                    continue;
                }

                let mut device = std::ptr::null_mut();
                let mut created = false;

                #[cfg(target_os = "linux")]
                if device_type == ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI {
                    // Probe all /dev/dri/renderD* nodes in sorted order.
                    // Hard-coding renderD128/129 misses systems with renderD127,
                    // renderD130+, hybrid-GPU setups, or USB render nodes.
                    let mut render_nodes: Vec<std::path::PathBuf> = std::fs::read_dir("/dev/dri")
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| {
                            p.file_name()
                                .and_then(|n| n.to_str())
                                .map(|n| n.starts_with("renderD"))
                                .unwrap_or(false)
                        })
                        .collect();
                    render_nodes.sort();
                    for render_node in &render_nodes {
                        if let Some(node_str) = render_node.to_str() {
                            if let Ok(c_node) = std::ffi::CString::new(node_str) {
                                if ffi::av_hwdevice_ctx_create(
                                    &mut device,
                                    device_type,
                                    c_node.as_ptr(),
                                    std::ptr::null_mut(),
                                    0,
                                ) == 0
                                {
                                    info!(
                                        "[NATIVIS DECODE] Initialized VAAPI device context on {}",
                                        node_str
                                    );
                                    created = true;
                                    break;
                                } else {
                                    debug!(
                                        "[NATIVIS DECODE] VAAPI init failed on {}; trying next",
                                        node_str
                                    );
                                }
                            }
                        }
                    }
                    if !created {
                        debug!("[NATIVIS DECODE] No VAAPI render node succeeded; falling back to default av_hwdevice_ctx_create");
                    }
                }

                if !created
                    && ffi::av_hwdevice_ctx_create(
                        &mut device,
                        device_type,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        0,
                    ) == 0
                {
                    created = true;
                }

                if !created {
                    debug!(
                        "[NATIVIS DECODE] Hardware device context creation failed for {}",
                        device_name
                    );
                    continue;
                }

                let decoder_device = ffi::av_buffer_ref(device);
                if decoder_device.is_null() {
                    ffi::av_buffer_unref(&mut device);
                    continue;
                }

                let state = Box::new(HardwareDecodeState {
                    device,
                    pixel_format: (*config).pix_fmt,
                    device_name,
                    is_shared_device: false,
                    generation: 0,
                    counters: Arc::clone(counters),
                    experiment_pool_size,
                    experiment_unsafe,
                });
                let raw_context = context.as_mut_ptr();
                (*raw_context).hw_device_ctx = decoder_device;
                (*raw_context).opaque = (&*state as *const HardwareDecodeState).cast_mut().cast();
                (*raw_context).get_format = Some(select_hardware_format);
                return Ok(Some(state));
            }
        }
    }

    match preference {
        DecodePreference::Hardware => {
            Err("no supported hardware decoder device is available".into())
        }
        DecodePreference::Auto => {
            info!("[NATIVIS DECODE] Falling back to CPU software decode (no supported hardware decode device context succeeded)");
            Ok(None)
        }
        DecodePreference::Software => Ok(None),
    }
}

// ── VideoBackend ──────────────────────────────────────────────────────────────

pub struct VideoBackend {
    rx: Option<Receiver<DecodedFrame>>,
    stop_signal: Option<Arc<AtomicBool>>,
    decoder_handle: Option<std::thread::JoinHandle<()>>,
    /// ResourceManager clone — used to register/free PlanarBuffers each tick.
    /// ResourceManager is Arc-backed so clone is cheap.
    resources: Option<ResourceManager>,
    /// Handle of the frame registered in the last tick (freed next tick).
    last_handle: Option<ResourceHandle>,
    /// The Frame ready to present in this tick.
    pending: Option<Frame>,
    /// Accumulated playback time since open (driven by dt).
    accumulated_time: Duration,
    /// Frame popped from channel but not yet due to be presented.
    cached_frame: Option<DecodedFrame>,
    /// Track last seen PTS to detect loops
    last_pts: Duration,

    // Instrumentation
    publish_count: u64,
    skip_count: u64,
    total_publish_us: u64,
    zero_copy_frames: u64,
    readback_frames: u64,
    window_start: Instant,
    counters: Option<Arc<StreamTraceCounters>>,
}

impl VideoBackend {
    pub fn new() -> Self {
        Self {
            rx: None,
            stop_signal: None,
            decoder_handle: None,
            resources: None,
            last_handle: None,
            pending: None,
            accumulated_time: Duration::ZERO,
            cached_frame: None,
            last_pts: Duration::ZERO,
            publish_count: 0,
            skip_count: 0,
            total_publish_us: 0,
            zero_copy_frames: 0,
            readback_frames: 0,
            window_start: Instant::now(),
            counters: None,
        }
    }
}

impl Drop for VideoBackend {
    fn drop(&mut self) {
        self.close();
    }
}

impl Default for VideoBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaBackend for VideoBackend {
    fn name(&self) -> &'static str {
        "video_backend"
    }

    fn media_type(&self) -> &'static str {
        "video"
    }

    fn supports(&self, source: &AssetPath) -> bool {
        matches!(
            source.extension(),
            "mp4" | "mkv" | "webm" | "avi" | "mov" | "ts" | "flv" | "m4v" | "wmv"
        )
    }

    fn discover_wallpapers(
        &self,
        search_dirs: &[&std::path::Path],
    ) -> Vec<nativis_core::WallpaperEntry> {
        nativis_core::thumbnail::scan_dir_entries(self, search_dirs)
    }

    fn capabilities(&self) -> &[MediaCapability] {
        &[MediaCapability::Loop]
    }

    fn open(
        &mut self,
        source: &AssetPath,
        _clock: &MediaClock,
        resources: &ResourceManager,
    ) -> Result<(), MediaError> {
        let path = source.to_file_path().ok_or_else(|| {
            MediaError::Open(format!(
                "VideoBackend requires a local file path, got: {}",
                source.raw_uri()
            ))
        })?;
        let path_str = path.to_string_lossy().to_string();

        // Synchronous validation: verify file can be opened and decoder is available
        {
            let ictx = ffmpeg::format::input(&path).map_err(|e| {
                MediaError::Open(format!("Cannot open video file '{}': {}", path_str, e))
            })?;
            let video_stream = ictx.streams().best(MediaType::Video).ok_or_else(|| {
                MediaError::Open(format!("No video stream found in '{}'", path_str))
            })?;
            let codec_ctx =
                ffmpeg::codec::context::Context::from_parameters(video_stream.parameters())
                    .map_err(|e| {
                        MediaError::Open(format!("Failed to initialize codec context: {}", e))
                    })?;

            let codec_id = unsafe { (*codec_ctx.as_ptr()).codec_id };
            let decoder_available = unsafe { !ffi::avcodec_find_decoder(codec_id).is_null() };

            if !decoder_available {
                let codec_name = codec_name_from_id(codec_id);
                let msg = unsupported_codec_message(&codec_name);
                warn!("VideoBackend::open failed for '{}': {}", path_str, msg);
                return Err(MediaError::Open(msg));
            }
        }

        // Clone the shared ResourceManager — zero cost (Arc clone).
        // We use it in update() to register a CpuBuffer per decoded frame.
        self.resources = Some(resources.clone());
        self.accumulated_time = Duration::ZERO;
        self.last_pts = Duration::ZERO;

        // A3a: bounded(1) — only one decoded frame waits in the channel at a time.
        // This reduces in-flight frames from the previous bounded(2), saving ~12 MB
        // for 4K NV12 (W×H×1.5 bytes). The decoder still runs one frame ahead for
        // smooth playback with natural backpressure. See MEMORY_ALLOCATION.md §5.
        let (tx, rx) = bounded::<DecodedFrame>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let counters = Arc::new(StreamTraceCounters::default());

        self.rx = Some(rx);
        self.stop_signal = Some(Arc::clone(&stop));
        self.counters = Some(Arc::clone(&counters));
        self.window_start = Instant::now();

        nativis_core::frame_trace::init_from_env();

        let res_clone = resources.clone();
        let handle = std::thread::Builder::new()
            .name(format!("nativis-decode:{}", path_str))
            .spawn(move || decoder_thread(&path_str, tx, stop, res_clone, counters))
            .map_err(|e| MediaError::Open(format!("Failed to spawn decoder thread: {}", e)))?;
        self.decoder_handle = Some(handle);

        if let Some(age) = resources.display_bounds_age() {
            info!(
                "VideoBackend: opened '{}' (bounds from startup, age={:.1}s)",
                source.raw_uri(),
                age.as_secs_f64()
            );
        } else {
            info!(
                "VideoBackend: opened '{}' (startup bounds unset/unknown)",
                source.raw_uri()
            );
        }
        Ok(())
    }

    /// Advance the media clock — pick the newest decoded frame, register it.
    ///
    /// "Present the newest frame that is still valid for the current media clock."
    /// Older frames in the queue are counted as skipped. Never silent.
    fn update(&mut self, dt: Duration) -> Result<(), MediaError> {
        let rx = match &self.rx {
            Some(r) => r,
            None => return Ok(()),
        };
        let resources = match &self.resources {
            Some(r) => r.clone(),
            None => return Ok(()),
        };

        self.accumulated_time += dt;
        let mut current_pts = self.accumulated_time;
        let t0 = Instant::now();
        let mut selected: Option<DecodedFrame> = None;
        let mut drained = 0u32;

        // Drain the channel up to the current presentation time.
        loop {
            let f = if let Some(cached) = self.cached_frame.take() {
                cached
            } else {
                match rx.try_recv() {
                    Ok(frame) => {
                        drained += 1;
                        frame
                    }
                    Err(_) => break,
                }
            };

            let frame_pts = f.pts_duration();

            // Detect loop (PTS drops significantly, e.g. more than 1 second backwards)
            if self.last_pts > frame_pts + Duration::from_secs(1) {
                self.accumulated_time = frame_pts;
                current_pts = frame_pts;
            }
            self.last_pts = frame_pts;

            if frame_pts <= current_pts {
                if let Some(prev) = selected.replace(f) {
                    if let Some(ref c) = self.counters {
                        c.frames_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    if let Some(mut trace) = prev.trace_info {
                        trace.resource_id = None;
                        nativis_core::frame_trace::record_decode(trace);
                    }
                }
            } else {
                // Frame is in the future. Keep it for later.
                self.cached_frame = Some(f);
                break;
            }
        }

        if drained > 1 {
            let skipped = (drained - 1) as u64;
            self.skip_count += skipped;
            if let Some(ref c) = self.counters {
                c.frames_skipped.fetch_add(skipped, Ordering::Relaxed);
            }
            // Skipped frames are NEVER silent.
            warn!(
                skipped,
                total_skipped = self.skip_count,
                "VideoBackend: runtime behind decoder — {skipped} frame(s) skipped"
            );
        }

        self.pending = None;

        if let Some(mut df) = selected {
            // Free the PlanarBuffer from the previous tick.
            if let Some(old) = self.last_handle.take() {
                resources.free(old);
            }

            let pts = df.pts_duration();
            let width = df.width;
            let height = df.height;

            let handle = if let Some(gpu_frame) = &df.d3d11_texture {
                let buf = GpuTextureResource {
                    texture_ptr: gpu_frame.texture_ptr,
                    subresource_index: gpu_frame.subresource_index,
                    width,
                    height,
                    format: 103, // DXGI_FORMAT_NV12
                    generation: gpu_frame.generation,
                    keeper: gpu_frame.frame_ref.clone(),
                };
                self.zero_copy_frames += 1;
                resources.register(Box::new(buf))
            } else {
                // Register NV12 planar data — Arc::clone is refcount-only, NO memcpy.
                let buf = PlanarBuffer {
                    format: PixelFormat::Nv12,
                    width,
                    height,
                    planes: vec![
                        PlaneDesc {
                            data: df.y_plane.clone(),
                            stride: df.y_stride,
                        },
                        PlaneDesc {
                            data: df.uv_plane.clone(),
                            stride: df.uv_stride,
                        },
                    ],
                };
                self.readback_frames += 1;
                resources.register(Box::new(buf))
            };
            self.last_handle = Some(handle);
            if let Some(mut trace) = df.trace_info.take() {
                trace.resource_id = Some(handle.0);
                nativis_core::frame_trace::record_decode(trace);
            }

            self.pending = Some(Frame::new(handle, width, height, pts, true));

            let us = t0.elapsed().as_micros() as u64;
            self.total_publish_us += us;
            self.publish_count += 1;

            if self.publish_count.is_multiple_of(METRICS_INTERVAL) {
                let elapsed_s = self.window_start.elapsed().as_secs_f64();
                let fps = self.publish_count as f64 / elapsed_s.max(0.001);
                let avg_us = self.total_publish_us / self.publish_count.max(1);
                info!(
                    "[NATIVIS VIDEO] publish_fps={:.1} avg_publish_us={}µs zero_copy={} readback={} total_skipped={}",
                    fps, avg_us, self.zero_copy_frames, self.readback_frames, self.skip_count
                );
                // Reset window
                self.publish_count = 0;
                self.total_publish_us = 0;
                self.skip_count = 0;
                self.window_start = Instant::now();
            }
        }

        Ok(())
    }

    fn current_frame(&self) -> FrameStatus {
        match &self.pending {
            Some(f) => FrameStatus::Ready(f.clone()),
            None => FrameStatus::Unchanged,
        }
    }

    fn next_deadline(&self) -> Option<Duration> {
        // Items 6 & 8: If cached lookahead frame is waiting for its presentation PTS,
        // tell conductor the exact sleep duration needed instead of fixed 60 Hz polling.
        if let Some(ref cached) = self.cached_frame {
            let frame_pts = cached.pts_duration();
            if frame_pts > self.accumulated_time {
                Some(frame_pts - self.accumulated_time)
            } else {
                Some(Duration::ZERO)
            }
        } else {
            None
        }
    }

    fn close(&mut self) {
        let was_open =
            self.stop_signal.is_some() || self.rx.is_some() || self.decoder_handle.is_some();
        if let Some(stop) = self.stop_signal.take() {
            stop.store(true, Ordering::Release);
        }
        // Drop Receiver → Sender in decoder thread gets Err next send → thread exits.
        self.rx = None;

        // Drop any cached frame/resources held on the frontend side before joining.
        if let (Some(res), Some(handle)) = (&self.resources, self.last_handle.take()) {
            res.free(handle);
        }
        self.cached_frame = None;
        self.pending = None;
        self.resources = None;

        // Join the decoder thread before returning so libva/FFmpeg hw contexts
        // finish tearing down before process exit runs driver destructors.
        if let Some(handle) = self.decoder_handle.take() {
            let _ = handle.join();
        }

        if let Some(counters) = self.counters.take() {
            counters.emit_trace_comment();
        }

        if was_open {
            info!("VideoBackend: closed");
        }
    }

    fn thumbnail(
        &self,
        source: &AssetPath,
        width: u32,
        height: u32,
    ) -> Result<Option<nativis_core::Thumbnail>, MediaError> {
        let path = source.to_file_path().ok_or_else(|| {
            MediaError::Open(format!(
                "VideoBackend requires a local file path, got: {}",
                source.raw_uri()
            ))
        })?;

        let mut input = ffmpeg::format::input(&path)
            .map_err(|e| MediaError::Open(format!("Cannot open '{}': {}", path.display(), e)))?;
        let stream = input
            .streams()
            .best(MediaType::Video)
            .ok_or_else(|| MediaError::Open(format!("No video stream in '{}'", path.display())))?;
        let index = stream.index();
        let codec_ctx = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
            .map_err(|e| MediaError::Decode(format!("Codec context error: {}", e)))?;
        let codec_id = unsafe { (*codec_ctx.as_ptr()).codec_id };
        if unsafe { ffi::avcodec_find_decoder(codec_id).is_null() } {
            let codec_name = codec_name_from_id(codec_id);
            let msg = unsupported_codec_message(&codec_name);
            warn!(
                "VideoBackend::thumbnail skipped '{}': {}",
                path.display(),
                msg
            );
            return Err(MediaError::Decode(msg));
        }
        let mut decoder = open_software_video_decoder(codec_ctx, codec_id)
            .map_err(|e| MediaError::Decode(format!("Video decoder error: {}", e)))?;

        if input.duration() > 2_000_000 {
            let _ = input.seek(1_000_000, ..1_000_000);
        }

        let mut frame = ffmpeg::util::frame::video::Video::empty();
        let mut have_frame = false;
        for (pkt_stream, packet) in input.packets() {
            if pkt_stream.index() != index {
                continue;
            }
            if decoder.send_packet(&packet).is_err() {
                continue;
            }
            if decoder.receive_frame(&mut frame).is_ok() {
                have_frame = true;
                break;
            }
        }
        if !have_frame {
            decoder
                .send_eof()
                .map_err(|e| MediaError::Decode(format!("Decoder EOF error: {}", e)))?;
            decoder
                .receive_frame(&mut frame)
                .map_err(|e| MediaError::Decode(format!("No decodable video frame: {}", e)))?;
        }

        let (src_w, src_h) = (frame.width(), frame.height());
        let (sw, sh) = nativis_core::thumbnail::cover_scale_dimensions(src_w, src_h, width, height)
            .ok_or_else(|| MediaError::Decode("Invalid video or thumbnail dimensions".into()))?;

        let mut scaler = Scaler::get(
            frame.format(),
            src_w,
            src_h,
            Pixel::RGBA,
            sw,
            sh,
            ScaleFlags::FAST_BILINEAR,
        )
        .map_err(|e| MediaError::Decode(format!("Thumbnail scaler init failed: {}", e)))?;

        let mut rgba = ffmpeg::util::frame::video::Video::empty();
        scaler
            .run(&frame, &mut rgba)
            .map_err(|e| MediaError::Decode(format!("Thumbnail scale failed: {}", e)))?;

        Ok(nativis_core::thumbnail::center_crop_rgba(
            rgba.data(0),
            sw,
            sh,
            rgba.stride(0),
            width,
            height,
        ))
    }
}

pub fn determine_decode_mode(
    zero_copy_frames: u64,
    readback_frames: u64,
    hw_device: Option<&str>,
) -> &'static str {
    if zero_copy_frames > 0 && zero_copy_frames >= readback_frames {
        "d3d11va+zero_copy"
    } else if readback_frames > 0 {
        match hw_device {
            Some("d3d11va") => "d3d11va+cpu_readback",
            Some("vaapi") => "vaapi+cpu_readback",
            Some("cuda") => "cuda+cpu_readback",
            Some(_) => "hardware+cpu_readback",
            None => "software",
        }
    } else {
        "software"
    }
}

#[derive(Clone, Copy, Default)]
struct TraceHwPoolInfo {
    slice_bytes: Option<u64>,
    pool_bytes: Option<u64>,
}

struct StreamMetaExtras {
    device_model: String,
    fps: f64,
    container_bit_rate: i64,
}

unsafe fn emit_stream_trace_metadata(
    decoder_ctx: *const ffi::AVCodecContext,
    raw: &ffmpeg::util::frame::video::Video,
    decode_mode: &str,
    target_w: u32,
    target_h: u32,
    extras: &StreamMetaExtras,
) -> TraceHwPoolInfo {
    let avutil_ver = ffmpeg_next::util::version();
    let avutil_str = format!(
        "{}.{}.{}",
        (avutil_ver >> 16) & 0xff,
        (avutil_ver >> 8) & 0xff,
        avutil_ver & 0xff
    );
    let pix_fmt_name = format!("{:?}", raw.format());

    let (
        codec_name,
        profile_str,
        level,
        has_b_frames,
        refs,
        extra_hw_frames,
        dec_bit_rate,
        dec_bits_raw,
        sw_pix_fmt,
    ) = if !decoder_ctx.is_null() {
        let cid = (*decoder_ctx).codec_id;
        let prof = (*decoder_ctx).profile;
        let cname_ptr = ffi::avcodec_get_name(cid);
        let cname = if !cname_ptr.is_null() {
            std::ffi::CStr::from_ptr(cname_ptr)
                .to_string_lossy()
                .replace(' ', "_")
        } else {
            "unknown".to_string()
        };
        let pname_ptr = ffi::avcodec_profile_name(cid, prof);
        let pname = if !pname_ptr.is_null() {
            std::ffi::CStr::from_ptr(pname_ptr)
                .to_string_lossy()
                .replace(' ', "_")
        } else {
            prof.to_string()
        };
        (
            cname,
            pname,
            (*decoder_ctx).level,
            (*decoder_ctx).has_b_frames,
            (*decoder_ctx).refs,
            (*decoder_ctx).extra_hw_frames,
            (*decoder_ctx).bit_rate,
            (*decoder_ctx).bits_per_raw_sample,
            (*decoder_ctx).sw_pix_fmt,
        )
    } else {
        (
            "unknown".to_string(),
            "unknown".to_string(),
            -1,
            0,
            0,
            0,
            0,
            0,
            ffi::AVPixelFormat::AV_PIX_FMT_NONE,
        )
    };

    let mut bit_depth = if dec_bits_raw > 0 { dec_bits_raw } else { 0 };
    if bit_depth == 0 {
        let query_fmt = if sw_pix_fmt != ffi::AVPixelFormat::AV_PIX_FMT_NONE {
            sw_pix_fmt
        } else {
            raw.format().into()
        };
        let desc = ffi::av_pix_fmt_desc_get(query_fmt);
        if !desc.is_null() {
            bit_depth = (*desc).comp[0].depth;
        }
    }
    let bitrate = if dec_bit_rate > 0 {
        dec_bit_rate
    } else {
        extras.container_bit_rate.max(0)
    };
    let color_range = format!("{:?}", (*raw.as_ptr()).color_range);
    let color_space = format!("{:?}", (*raw.as_ptr()).colorspace);

    let hw_frames_ctx = (*raw.as_ptr()).hw_frames_ctx;
    let mut info_out = TraceHwPoolInfo::default();
    if !hw_frames_ctx.is_null() && !(*hw_frames_ctx).data.is_null() {
        let fc = (*hw_frames_ctx).data as *const ffi::AVHWFramesContext;
        let init_pool = (*fc).initial_pool_size;
        let pw = (*fc).width.max(0) as u64;
        let ph = (*fc).height.max(0) as u64;
        let sw_fmt = (*fc).sw_format;
        let sw_slice = match sw_fmt {
            ffi::AVPixelFormat::AV_PIX_FMT_NV12 | ffi::AVPixelFormat::AV_PIX_FMT_YUV420P => {
                Some((pw * ph * 3) / 2)
            }
            ffi::AVPixelFormat::AV_PIX_FMT_P010LE => Some(pw * ph * 3),
            _ => None,
        };
        if let Some(sb) = sw_slice {
            info_out.slice_bytes = Some(sb);
            if init_pool > 0 {
                info_out.pool_bytes = Some(sb * init_pool as u64);
            }
        }
        nativis_core::frame_trace::record_comment(format!(
            "stream_meta decode_mode={} device_model={} codec_name={} profile={} level={} bit_depth={} fps={:.3} bitrate={} color_range={} color_space={} has_b_frames={} refs={} sps_max_dec_frame_buffering=unavailable_in_public_api decoder_initial_pool_size={} extra_hw_frames={} src={}x{} target={}x{} pix_fmt={} hw_pool_initial_size={} hw_pool_w={} hw_pool_h={} hw_pool_sw_format={:?} ffmpeg_avutil={}",
            decode_mode,
            extras.device_model,
            codec_name,
            profile_str,
            level,
            bit_depth,
            extras.fps,
            bitrate,
            color_range,
            color_space,
            has_b_frames,
            refs,
            init_pool,
            extra_hw_frames,
            raw.width(),
            raw.height(),
            target_w,
            target_h,
            pix_fmt_name,
            init_pool,
            pw,
            ph,
            sw_fmt,
            avutil_str
        ));
    } else {
        nativis_core::frame_trace::record_comment(format!(
            "stream_meta decode_mode={} device_model={} codec_name={} profile={} level={} bit_depth={} fps={:.3} bitrate={} color_range={} color_space={} has_b_frames={} refs={} sps_max_dec_frame_buffering=unavailable_in_public_api decoder_initial_pool_size= extra_hw_frames={} src={}x{} target={}x{} pix_fmt={} hw_pool_initial_size= hw_pool_w= hw_pool_h= hw_pool_sw_format= ffmpeg_avutil={}",
            decode_mode,
            extras.device_model,
            codec_name,
            profile_str,
            level,
            bit_depth,
            extras.fps,
            bitrate,
            color_range,
            color_space,
            has_b_frames,
            refs,
            extra_hw_frames,
            raw.width(),
            raw.height(),
            target_w,
            target_h,
            pix_fmt_name,
            avutil_str
        ));
    }

    #[cfg(target_os = "windows")]
    if raw.format() == Pixel::from(ffi::AVPixelFormat::AV_PIX_FMT_D3D11) {
        use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
        let tex_ptr = (*raw.as_ptr()).data[0] as usize;
        if tex_ptr != 0 {
            let tex_ref: &ID3D11Texture2D = std::mem::transmute(&tex_ptr);
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex_ref.GetDesc(&mut desc);
            let slice_bytes = match desc.Format.0 {
                103 | 106 => Some((u64::from(desc.Width) * u64::from(desc.Height) * 3) / 2),
                104 | 105 => Some(u64::from(desc.Width) * u64::from(desc.Height) * 3),
                _ => None,
            };
            if let Some(sb) = slice_bytes {
                info_out.slice_bytes = Some(sb);
                info_out.pool_bytes = Some(sb * u64::from(desc.ArraySize));
            }
            nativis_core::frame_trace::record_comment(format!(
                "d3d11_decoder_tex width={} height={} format={} array_size={} bind_flags=0x{:x} usage={}",
                desc.Width,
                desc.Height,
                desc.Format.0,
                desc.ArraySize,
                desc.BindFlags,
                desc.Usage.0
            ));
        }
    }

    info_out
}

fn hw_transferred_bytes(frame: &ffmpeg::util::frame::video::Video) -> u64 {
    let planes = frame.planes();
    let h = frame.height();
    let s0 = if planes > 0 {
        frame.stride(0) as u64
    } else {
        0
    };
    let s1 = if planes > 1 {
        frame.stride(1) as u64
    } else {
        0
    };
    let s2 = if planes > 2 {
        frame.stride(2) as u64
    } else {
        0
    };
    s0 * u64::from(h) + (s1 + s2) * u64::from(h.div_ceil(2))
}

// 4-slot pre-allocated planar buffer pool (4 concurrent frames: last_handle + cached_frame + bounded(1) + decoder)
struct PlanarSlot {
    y: Arc<[u8]>,
    uv: Arc<[u8]>,
}

struct FilledPlanarSlot {
    y_plane: Arc<[u8]>,
    uv_plane: Arc<[u8]>,
    slot_idx: u32,
    slot_hit: bool,
    pre_strong_count: u32,
}

#[derive(Default)]
struct PlanarPool {
    slots: [Option<PlanarSlot>; 4],
    next_idx: usize,
    hits: u64,
    misses: u64,
}

impl PlanarPool {
    fn fill_with<F>(
        &mut self,
        y_len: usize,
        uv_len: usize,
        trace_on: bool,
        write_planes: F,
    ) -> Result<FilledPlanarSlot, String>
    where
        F: FnOnce(&mut [u8], &mut [u8]) -> Result<(), String>,
    {
        let cur_slot_idx = self.next_idx as u32;
        let slot = &mut self.slots[self.next_idx];
        let pre_strong_count = if trace_on {
            slot.as_ref().map_or(0, |s| Arc::strong_count(&s.y) as u32)
        } else {
            0
        };

        if let Some(ref mut s) = slot {
            if s.y.len() == y_len && s.uv.len() == uv_len {
                if let (Some(y_mut), Some(uv_mut)) =
                    (Arc::get_mut(&mut s.y), Arc::get_mut(&mut s.uv))
                {
                    write_planes(y_mut, uv_mut)?;
                    self.next_idx = (self.next_idx + 1) % 4;
                    self.hits += 1;
                    return Ok(FilledPlanarSlot {
                        y_plane: Arc::clone(&s.y),
                        uv_plane: Arc::clone(&s.uv),
                        slot_idx: cur_slot_idx,
                        slot_hit: true,
                        pre_strong_count,
                    });
                }
            }
        }

        let mut y_vec = vec![0u8; y_len];
        let mut uv_vec = vec![0u8; uv_len];
        write_planes(&mut y_vec, &mut uv_vec)?;
        let y: Arc<[u8]> = Arc::from(y_vec);
        let uv: Arc<[u8]> = Arc::from(uv_vec);
        let y_clone = Arc::clone(&y);
        let uv_clone = Arc::clone(&uv);
        *slot = Some(PlanarSlot { y, uv });
        self.next_idx = (self.next_idx + 1) % 4;
        self.misses += 1;
        Ok(FilledPlanarSlot {
            y_plane: y_clone,
            uv_plane: uv_clone,
            slot_idx: cur_slot_idx,
            slot_hit: false,
            pre_strong_count,
        })
    }

    fn total_bytes(&self) -> u64 {
        self.slots
            .iter()
            .flatten()
            .map(|s| (s.y.len() + s.uv.len()) as u64)
            .sum()
    }

    fn live_frames(&self) -> u32 {
        self.slots
            .iter()
            .flatten()
            .filter(|s| Arc::strong_count(&s.y) > 1)
            .count() as u32
    }

    fn reset_counters(&mut self) {
        self.hits = 0;
        self.misses = 0;
    }
}

// ── Decoder thread ────────────────────────────────────────────────────────────
//
// Owns ALL FFmpeg state. Runs on its own OS thread.
// Produces immutable `DecodedFrame`s. Has no knowledge of the Runtime or sink.
// Exits cleanly when `stop` is set OR the channel sender side is dropped.

fn decoder_thread(
    path: &str,
    tx: crossbeam_channel::Sender<DecodedFrame>,
    stop: Arc<AtomicBool>,
    resources: ResourceManager,
    counters: Arc<StreamTraceCounters>,
) {
    if let Err(e) = ffmpeg::init() {
        error!("[NATIVIS DECODE] ffmpeg::init() failed: {}", e);
        return;
    }

    let mut decode_count: u64 = 0;
    let mut total_decode_us: u64 = 0;
    let mut total_transfer_us: u64 = 0;
    let mut total_scale_us: u64 = 0;
    let mut total_copy_us: u64 = 0;
    let mut window_zero_copy_frames: u64 = 0;
    let mut window_readback_frames: u64 = 0;
    let mut thread_window = Instant::now();
    let metrics_interval: u64 = std::env::var("NATIVIS_METRICS_INTERVAL")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(METRICS_INTERVAL);
    let preference = DecodePreference::from_environment();
    let mut allow_hardware = preference != DecodePreference::Software;
    #[cfg_attr(not(target_os = "windows"), allow(unused_variables, unused_mut))]
    let mut logged_recreate_fallback = false;

    // Outer loop: restart from the top for seamless looping at EOF.
    'outer: loop {
        if stop.load(Ordering::Acquire) {
            break;
        }

        let mut ictx = match ffmpeg::format::input(&path) {
            Ok(c) => c,
            Err(e) => {
                error!("[NATIVIS DECODE] Cannot open '{}': {}", path, e);
                break;
            }
        };

        let video_index = match ictx.streams().best(MediaType::Video) {
            Some(s) => s.index(),
            None => {
                error!("[NATIVIS DECODE] No video stream in '{}'", path);
                break;
            }
        };

        let stream = ictx.stream(video_index).unwrap();
        let tb = stream.time_base();
        let avg_r = stream.avg_frame_rate();
        let raw_r = stream.rate();
        let stream_fps = if avg_r.denominator() > 0 && avg_r.numerator() > 0 {
            f64::from(avg_r.numerator()) / f64::from(avg_r.denominator())
        } else if raw_r.denominator() > 0 && raw_r.numerator() > 0 {
            f64::from(raw_r.numerator()) / f64::from(raw_r.denominator())
        } else {
            0.0
        };
        let container_bit_rate = unsafe {
            let par = stream.parameters().as_ptr();
            if !par.is_null() && (*par).bit_rate > 0 {
                (*par).bit_rate
            } else {
                (*ictx.as_ptr()).bit_rate
            }
        };

        let mut context =
            match ffmpeg::codec::context::Context::from_parameters(stream.parameters()) {
                Ok(context) => context,
                Err(error) => {
                    error!("[NATIVIS DECODE] codec context failed: {}", error);
                    break;
                }
            };
        // A3b: get video resolution from codec parameters to select software thread count if needed.
        let (stream_width, stream_height) = unsafe {
            let par = stream.parameters().as_ptr();
            ((*par).width as u32, (*par).height as u32)
        };

        let hardware_preference = if allow_hardware {
            preference
        } else {
            DecodePreference::Software
        };
        let mut hardware = match configure_hardware_decoder(
            &mut context,
            hardware_preference,
            resources.gpu_device(),
            &counters,
        ) {
            Ok(hardware) => hardware,
            Err(error) if preference == DecodePreference::Hardware => {
                error!(
                    "[NATIVIS DECODE] hardware decode required but unavailable: {}",
                    error
                );
                break;
            }
            Err(error) => {
                debug!(
                    "[NATIVIS DECODE] hardware setup unavailable; using software: {}",
                    error
                );
                None
            }
        };

        // Only enable FF_THREAD_FRAME multi-threading for software decoding.
        // Hardware decode (D3D11VA/VAAPI) runs on GPU ASIC and FF_THREAD_FRAME inflates
        // initial_pool_size by +thread_count surfaces (~50 MB at 4K) plus worker threads.
        if hardware.is_none() {
            configure_software_threads(&mut context, stream_width, stream_height);
        }

        let codec_id = unsafe { (*context.as_ptr()).codec_id };
        let open_result = if hardware.is_some() {
            open_hardware_video_decoder(context, codec_id)
        } else {
            open_software_video_decoder(context, codec_id)
        };
        let mut decoder = match open_result {
            Ok(decoder) => decoder,
            Err(error) if hardware.is_some() && preference == DecodePreference::Auto => {
                warn!(
                    "[NATIVIS DECODE] hardware decoder open failed; retrying software: {}",
                    error
                );
                hardware = None;
                let mut software_context =
                    match ffmpeg::codec::context::Context::from_parameters(stream.parameters()) {
                        Ok(context) => context,
                        Err(error) => {
                            error!("[NATIVIS DECODE] software codec context failed: {}", error);
                            break;
                        }
                    };
                configure_software_threads(&mut software_context, stream_width, stream_height);
                match open_software_video_decoder(software_context, codec_id) {
                    Ok(decoder) => decoder,
                    Err(error) => {
                        error!("[NATIVIS DECODE] software decoder open failed: {}", error);
                        break;
                    }
                }
            }

            Err(error) => {
                error!("[NATIVIS DECODE] decoder open failed: {}", error);
                break;
            }
        };

        let (w, h) = (decoder.width(), decoder.height());
        let decoder_format = decoder.format();
        let decoder_mode = hardware
            .as_ref()
            .map(|state| state.device_name)
            .unwrap_or("software");
        let active_threads = if hardware.is_some() {
            1
        } else {
            software_thread_count_for(stream_width, stream_height)
        };

        // K2: Log decode mode and adapter info at info level (D7.3 — no silent fallbacks).
        #[cfg(target_os = "windows")]
        {
            if let Some(state) = hardware.as_ref() {
                let mode_str = if state.is_shared_device {
                    "d3d11va+zero_copy"
                } else {
                    "d3d11va+cpu_readback"
                };
                info!(
                    "[NATIVIS DECODE] Opened: {}x{} {:?} → NV12 tb={}/{} mode={} threads={}",
                    w,
                    h,
                    decoder_format,
                    tb.numerator(),
                    tb.denominator(),
                    mode_str,
                    active_threads,
                );
            } else {
                warn!(
                    "[NATIVIS DECODE] Opened: {}x{} {:?} → NV12 tb={}/{} mode=software threads={} \
                     (hardware decode unavailable or disabled; expect higher CPU/RAM usage)",
                    w,
                    h,
                    decoder_format,
                    tb.numerator(),
                    tb.denominator(),
                    active_threads,
                );
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            if hardware.is_some() {
                info!(
                    "[NATIVIS DECODE] Opened: {}x{} {:?} → NV12 tb={}/{} mode={} threads={}",
                    w,
                    h,
                    decoder_format,
                    tb.numerator(),
                    tb.denominator(),
                    decoder_mode,
                    active_threads,
                );
            } else {
                warn!(
                    "[NATIVIS DECODE] Opened: {}x{} {:?} → NV12 tb={}/{} mode=software threads={} \
                     (hardware decode unavailable or disabled; expect higher CPU/RAM usage)",
                    w,
                    h,
                    decoder_format,
                    tb.numerator(),
                    tb.denominator(),
                    active_threads,
                );
            }
        }

        let mut raw = ffmpeg::util::frame::video::Video::empty();
        let mut gpu_scaled_hw = ffmpeg::util::frame::video::Video::empty();
        let mut transferred = ffmpeg::util::frame::video::Video::empty();
        let mut nv12 = ffmpeg::util::frame::video::Video::empty();
        let mut scaler: Option<(Pixel, u32, u32, u32, u32, ScaleFlags, Scaler)> = None;
        let mut vaapi_scaler: Option<VaapiScaleGraph> = None;
        let mut vaapi_scale_failed = false;
        #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
        let mut d3d11_scale_gate = d3d11_scale::VppFailureStateMachine::default();
        #[cfg(target_os = "windows")]
        let mut d3d11_scaler: Option<d3d11_scale::win_vpp::D3D11VideoScaler> = None;
        let mut restart_with_software = false;

        let downscale_pref = DownscalePreference::from_environment();
        let scale_flags = scale_flags_from_environment();
        let (monitor_bounds, bounds_source) = resolve_target_monitors(&resources);
        let mut last_decision_src: Option<(u32, u32, bool, bool)> = None;
        let mut cached_decision: Option<scale::TargetSizeDecision> = None;
        #[cfg(target_os = "windows")]
        let mut logged_zero_copy_downscale = false;
        let mut logged_gpu_fallback = false;

        let mut planar_pool = PlanarPool::default();
        let mut logged_non_nv12 = false;
        let mut trace_frame_idx: u64 = 0;
        let mut trace_meta_emitted = false;
        let mut trace_hw_pool = TraceHwPoolInfo::default();
        #[cfg(target_os = "windows")]
        let active_zero_copy_frames = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        'loop_playback: loop {
            if stop.load(Ordering::Acquire) {
                break 'outer;
            }

            'packets: for (stream_ref, packet) in ictx.packets() {
                if stop.load(Ordering::Acquire) {
                    break 'outer;
                }
                if stream_ref.index() != video_index {
                    continue;
                }

                let t0 = Instant::now();
                if let Err(e) = decoder.send_packet(&packet) {
                    if !matches!(e, ffmpeg::Error::Other { errno } if errno == ffi::EAGAIN) {
                        counters.decoder_errors.fetch_add(1, Ordering::Relaxed);
                    }
                    continue;
                }

                loop {
                    match decoder.receive_frame(&mut raw) {
                        Ok(()) => {}
                        Err(ffmpeg::Error::Eof) => break,
                        Err(ffmpeg::Error::Other { errno }) if errno == ffi::EAGAIN => break,
                        Err(e) => {
                            counters.decoder_errors.fetch_add(1, Ordering::Relaxed);
                            warn!("[NATIVIS DECODE] receive_frame error: {}", e);
                            break;
                        }
                    }
                    let t_decode_done = Instant::now();
                    let trace_on = nativis_core::frame_trace::is_enabled();
                    let t_decode_done_ticks = if trace_on {
                        nativis_core::frame_trace::now_ticks()
                    } else {
                        0
                    };
                    let raw_pts = raw.pts().unwrap_or(0);
                    let cur_trace_idx = trace_frame_idx;
                    if trace_on {
                        trace_frame_idx = trace_frame_idx.wrapping_add(1);
                        if !trace_meta_emitted {
                            let target_preview = scale::compute_target_size(
                                raw.width(),
                                raw.height(),
                                &monitor_bounds,
                                scale::TargetSizeMode::Cover,
                            );
                            let device_model = match hardware.as_ref() {
                                Some(hw) if hw.is_shared_device => {
                                    format!("{}_shared", hw.device_name)
                                }
                                Some(hw) => format!("{}_independent", hw.device_name),
                                None => "software".to_string(),
                            };
                            let extras = StreamMetaExtras {
                                device_model,
                                fps: stream_fps,
                                container_bit_rate,
                            };
                            trace_hw_pool = unsafe {
                                emit_stream_trace_metadata(
                                    decoder.as_ptr(),
                                    &raw,
                                    decoder_mode,
                                    target_preview.width,
                                    target_preview.height,
                                    &extras,
                                )
                            };
                            trace_meta_emitted = true;
                        }
                    }

                    // Zero-Copy Direct3D 11 VRAM Texture Path (Phase 1)
                    #[cfg(target_os = "windows")]
                    if let Some(state) = hardware.as_ref() {
                        if state.is_shared_device
                            && raw.format() == Pixel::from(ffi::AVPixelFormat::AV_PIX_FMT_D3D11)
                        {
                            let current_gpu = resources.gpu_device();
                            if current_gpu.map_or(0, |g| g.generation) == state.generation {
                                if !logged_zero_copy_downscale {
                                    info!(
                                        "[NATIVIS VIDEO] no downscale (d3d11va+zero_copy bypasses CPU readback/swscale, source={}x{})",
                                        raw.width(),
                                        raw.height()
                                    );
                                    logged_zero_copy_downscale = true;
                                }
                                let cloned_frame = unsafe { ffi::av_frame_clone(raw.as_ptr()) };
                                if !cloned_frame.is_null() {
                                    struct AvFrameKeeper {
                                        frame: *mut ffi::AVFrame,
                                        live_counter: Arc<std::sync::atomic::AtomicUsize>,
                                    }
                                    impl Drop for AvFrameKeeper {
                                        fn drop(&mut self) {
                                            self.live_counter.fetch_sub(1, Ordering::Relaxed);
                                            unsafe { ffi::av_frame_free(&mut self.frame) };
                                        }
                                    }
                                    unsafe impl Send for AvFrameKeeper {}
                                    unsafe impl Sync for AvFrameKeeper {}

                                    let live_now =
                                        active_zero_copy_frames.fetch_add(1, Ordering::Relaxed) + 1;
                                    counters.update_max_slices_in_flight(live_now as u64);
                                    let keeper = Arc::new(AvFrameKeeper {
                                        frame: cloned_frame,
                                        live_counter: Arc::clone(&active_zero_copy_frames),
                                    });
                                    // AVFrame.data[0] holds ID3D11Texture2D*; data[1] holds array slice index cast from intptr_t
                                    let tex_ptr = unsafe { (*cloned_frame).data[0] as usize };
                                    let sub_idx =
                                        unsafe { (*cloned_frame).data[1] as usize as u32 };

                                    let trace_info = if trace_on {
                                        let pts_us = if tb.denominator() > 0 {
                                            ((raw_pts as i128)
                                                * (tb.numerator() as i128)
                                                * 1_000_000
                                                / (tb.denominator() as i128))
                                                as i64
                                        } else {
                                            0
                                        };
                                        Some(nativis_core::frame_trace::DecodeTraceData {
                                            frame_idx: cur_trace_idx,
                                            pts_us,
                                            resource_id: None,
                                            t_decode_done_ticks,
                                            t_transfer_done_ticks: t_decode_done_ticks,
                                            decoder_slice_idx: Some(sub_idx),
                                            decoder_slice_bytes: trace_hw_pool.slice_bytes,
                                            decoder_pool_bytes: trace_hw_pool.pool_bytes,
                                            transfer_buf_bytes: 0,
                                            slot_idx: None,
                                            slot_hit: None,
                                            slot_strong_count: None,
                                            slot_bytes: 0,
                                            pool_total_bytes: 0,
                                            live_frames: active_zero_copy_frames
                                                .load(Ordering::Relaxed)
                                                as u32,
                                        })
                                    } else {
                                        None
                                    };

                                    let df = DecodedFrame {
                                        width: raw.width(),
                                        height: raw.height(),
                                        pts: raw_pts,
                                        time_base_num: tb.numerator(),
                                        time_base_den: tb.denominator(),
                                        y_plane: Arc::from([]),
                                        uv_plane: Arc::from([]),
                                        y_stride: 0,
                                        uv_stride: 0,
                                        chroma_height: (raw.height() + 1) / 2,
                                        d3d11_texture: Some(Arc::new(frame::D3D11GpuFrame {
                                            texture_ptr: tex_ptr,
                                            subresource_index: sub_idx,
                                            generation: state.generation,
                                            frame_ref: Some(keeper),
                                        })),
                                        trace_info,
                                    };

                                    let decode_us =
                                        t_decode_done.duration_since(t0).as_micros() as u64;
                                    total_decode_us += decode_us;
                                    window_zero_copy_frames += 1;
                                    decode_count += 1;

                                    if decode_count.is_multiple_of(metrics_interval) {
                                        let elapsed_s = thread_window.elapsed().as_secs_f64();
                                        let fps = decode_count as f64 / elapsed_s.max(0.001);
                                        let avg_dec = total_decode_us / decode_count.max(1);
                                        let avg_xfer = total_transfer_us / decode_count.max(1);
                                        let avg_scl = total_scale_us / decode_count.max(1);
                                        let avg_copy = total_copy_us / decode_count.max(1);
                                        let active_mode = determine_decode_mode(
                                            window_zero_copy_frames,
                                            window_readback_frames,
                                            hardware.as_ref().map(|s| s.device_name),
                                        );
                                        info!(
                                        "[NATIVIS DECODE] mode={} target={}x{} downscale=off(zero_copy) decode_fps={:.1} zero_copy_frames={} readback_frames={} avg_decode_us={}µs avg_transfer_us={}µs avg_scale_us={}µs avg_copy_us={}µs pool_hits={} pool_misses={}",
                                        active_mode, raw.width(), raw.height(), fps, window_zero_copy_frames, window_readback_frames, avg_dec, avg_xfer, avg_scl, avg_copy, planar_pool.hits, planar_pool.misses
                                    );
                                        counters.emit_trace_comment();
                                        decode_count = 0;
                                        total_decode_us = 0;
                                        total_transfer_us = 0;
                                        total_scale_us = 0;
                                        total_copy_us = 0;
                                        window_zero_copy_frames = 0;
                                        window_readback_frames = 0;
                                        planar_pool.reset_counters();
                                        thread_window = Instant::now();
                                    }

                                    match tx.send(df) {
                                        Ok(()) => {}
                                        Err(_) => {
                                            debug!("[NATIVIS DECODE] channel closed, exiting");
                                            break 'outer;
                                        }
                                    }
                                    if stop.load(Ordering::Acquire) {
                                        break 'outer;
                                    }
                                    continue;
                                }
                            } else if !logged_recreate_fallback {
                                warn!(
                                "[NATIVIS DECODE] Renderer device was recreated (generation mismatch: {} vs {}); falling back to CPU readback",
                                state.generation,
                                current_gpu.map_or(0, |g| g.generation)
                            );
                                logged_recreate_fallback = true;
                            }
                        }
                    }

                    struct DirectSlotFill {
                        y_plane: Arc<[u8]>,
                        uv_plane: Arc<[u8]>,
                        width: u32,
                        height: u32,
                        slot_idx: u32,
                        slot_hit: bool,
                        strong_count: u32,
                        copy_done: Instant,
                    }

                    let mut gpu_downscaled = false;
                    let mut t_gpu_scale_done = t_decode_done;
                    let mut did_hw_transfer = false;
                    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
                    let mut direct_slot_fill: Option<DirectSlotFill> = None;

                    let source = if let Some(state) = hardware.as_ref() {
                        if raw.format() == Pixel::from(state.pixel_format) {
                            if downscale_pref == DownscalePreference::Gpu
                                && state.device_name == "vaapi"
                                && !vaapi_scale_failed
                            {
                                let raw_w = raw.width();
                                let raw_h = raw.height();
                                let hw_frames_ctx = unsafe { (*raw.as_ptr()).hw_frames_ctx };
                                let hw_frames_data = if hw_frames_ctx.is_null() {
                                    0
                                } else {
                                    unsafe { (*hw_frames_ctx).data as usize }
                                };
                                let frame_sar = unsafe { (*raw.as_ptr()).sample_aspect_ratio };
                                let frame_csp = unsafe { (*raw.as_ptr()).colorspace };
                                let frame_range = unsafe { (*raw.as_ptr()).color_range };
                                let gpu_decision = scale::compute_target_size(
                                    raw_w,
                                    raw_h,
                                    &monitor_bounds,
                                    scale::TargetSizeMode::Cover,
                                );
                                if gpu_decision.should_downscale && hw_frames_data != 0 {
                                    let needs_new = vaapi_scaler.as_ref().is_none_or(|g| {
                                        !g.matches(
                                            raw_w,
                                            raw_h,
                                            gpu_decision.width,
                                            gpu_decision.height,
                                            hw_frames_data,
                                            frame_csp,
                                            frame_range,
                                        )
                                    });
                                    if needs_new {
                                        match unsafe {
                                            VaapiScaleGraph::new(
                                                hw_frames_ctx,
                                                state.pixel_format,
                                                raw_w,
                                                raw_h,
                                                gpu_decision.width,
                                                gpu_decision.height,
                                                tb,
                                                frame_sar,
                                                frame_csp,
                                                frame_range,
                                            )
                                        } {
                                            Ok(g) => {
                                                info!(
                                                    "[NATIVIS VIDEO] GPU scale_vaapi initialized: {}x{} -> {}x{} nv12 (bounds={}, reason={:?})",
                                                    raw_w,
                                                    raw_h,
                                                    gpu_decision.width,
                                                    gpu_decision.height,
                                                    bounds_source,
                                                    gpu_decision.reason
                                                );
                                                vaapi_scaler = Some(g);
                                            }
                                            Err(err) => {
                                                warn!(
                                                    "[NATIVIS VIDEO] GPU scale_vaapi init failed ({}); disabling GPU downscale for this stream",
                                                    err
                                                );
                                                vaapi_scaler = None;
                                                vaapi_scale_failed = true;
                                            }
                                        }
                                    }
                                    if let Some(graph) = vaapi_scaler.as_mut() {
                                        match unsafe { graph.scale(&raw, &mut gpu_scaled_hw) } {
                                            Ok(()) => {
                                                gpu_downscaled = true;
                                            }
                                            Err(code) => {
                                                warn!(
                                                    "[NATIVIS VIDEO] GPU scale_vaapi frame failed (code={}); falling back to unscaled VAAPI readback",
                                                    code
                                                );
                                                vaapi_scaler = None;
                                                vaapi_scale_failed = true;
                                            }
                                        }
                                    }
                                    t_gpu_scale_done = Instant::now();
                                }
                            }

                            #[cfg(target_os = "windows")]
                            if downscale_pref == DownscalePreference::Gpu
                                && state.device_name == "d3d11va"
                                && !state.is_shared_device
                                && d3d11_scale_gate.is_active()
                            {
                                let raw_w = raw.width();
                                let raw_h = raw.height();
                                let gpu_decision = scale::compute_target_size(
                                    raw_w,
                                    raw_h,
                                    &monitor_bounds,
                                    scale::TargetSizeMode::Cover,
                                );
                                if gpu_decision.should_downscale {
                                    let hw_frames_ctx = unsafe { (*raw.as_ptr()).hw_frames_ctx };
                                    let hw_frames_data = if hw_frames_ctx.is_null() {
                                        0
                                    } else {
                                        unsafe { (*hw_frames_ctx).data as usize }
                                    };
                                    if hw_frames_data != 0 {
                                        let current_gen =
                                            resources.gpu_device().map_or(0, |g| g.generation);
                                        match unsafe {
                                            d3d11_scale::win_vpp::D3D11VideoScaler::inspect_input_format(
                                                raw.as_ptr(),
                                            )
                                        } {
                                            Ok(in_fmt) => {
                                                let needs_new =
                                                    d3d11_scaler.as_ref().is_none_or(|s| {
                                                        !s.matches(
                                                            raw_w,
                                                            raw_h,
                                                            gpu_decision.width,
                                                            gpu_decision.height,
                                                            in_fmt,
                                                            hw_frames_data,
                                                            current_gen,
                                                        )
                                                    });
                                                if needs_new {
                                                    let reason_str = format!(
                                                        "{:?}, bounds={}",
                                                        gpu_decision.reason, bounds_source
                                                    );
                                                    match unsafe {
                                                        d3d11_scale::win_vpp::D3D11VideoScaler::new(
                                                            raw.as_ptr(),
                                                            raw_w,
                                                            raw_h,
                                                            gpu_decision.width,
                                                            gpu_decision.height,
                                                            current_gen,
                                                            &reason_str,
                                                        )
                                                    } {
                                                        Ok(s) => {
                                                            d3d11_scaler = Some(s);
                                                        }
                                                        Err(err) => {
                                                            d3d11_scaler = None;
                                                            if d3d11_scale_gate
                                                                .record_failure(err.to_string())
                                                            {
                                                                warn!(
                                                                    "[NATIVIS VIDEO] d3d11 video processor {}; falling back to unscaled D3D11VA readback for this stream",
                                                                    err
                                                                );
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            Err(err) => {
                                                d3d11_scaler = None;
                                                if d3d11_scale_gate.record_failure(err.to_string())
                                                {
                                                    warn!(
                                                        "[NATIVIS VIDEO] d3d11 video processor {}; falling back to unscaled D3D11VA readback for this stream",
                                                        err
                                                    );
                                                }
                                            }
                                        }

                                        if let Some(vpp) = d3d11_scaler.as_mut() {
                                            let frame_csp = unsafe { (*raw.as_ptr()).colorspace };
                                            let frame_range =
                                                unsafe { (*raw.as_ptr()).color_range };
                                            let is_bt709 = frame_csp
                                                == ffmpeg::ffi::AVColorSpace::AVCOL_SPC_BT709;
                                            let is_full_range = frame_range
                                                == ffmpeg::ffi::AVColorRange::AVCOL_RANGE_JPEG;

                                            let mut filled: Option<(FilledPlanarSlot, u32, u32)> =
                                                None;
                                            match unsafe {
                                                vpp.scale_and_map(
                                                    raw.as_ptr(),
                                                    is_bt709,
                                                    is_full_range,
                                                    |mapped, pitch, dst_w, dst_h| {
                                                        let y_len =
                                                            (dst_w as usize) * (dst_h as usize);
                                                        let uv_len = (dst_w as usize)
                                                            * (dst_h.div_ceil(2) as usize);
                                                        let slot_res = planar_pool.fill_with(
                                                            y_len,
                                                            uv_len,
                                                            trace_on,
                                                            |y_buf, uv_buf| {
                                                                d3d11_scale::copy_nv12_mapped_planes(
                                                                    mapped, pitch, dst_w, dst_h,
                                                                    y_buf, uv_buf,
                                                                )
                                                            },
                                                        )?;
                                                        filled = Some((slot_res, dst_w, dst_h));
                                                        Ok(())
                                                    },
                                                )
                                            } {
                                                Ok(blt_done) => {
                                                    if let Some((slot_res, width, height)) = filled
                                                    {
                                                        t_gpu_scale_done = blt_done;
                                                        gpu_downscaled = true;
                                                        did_hw_transfer = true;
                                                        direct_slot_fill = Some(DirectSlotFill {
                                                            y_plane: slot_res.y_plane,
                                                            uv_plane: slot_res.uv_plane,
                                                            width,
                                                            height,
                                                            slot_idx: slot_res.slot_idx,
                                                            slot_hit: slot_res.slot_hit,
                                                            strong_count: slot_res.pre_strong_count,
                                                            copy_done: Instant::now(),
                                                        });
                                                    }
                                                }
                                                Err(err) => {
                                                    d3d11_scaler = None;
                                                    if d3d11_scale_gate
                                                        .record_failure(err.to_string())
                                                    {
                                                        warn!(
                                                            "[NATIVIS VIDEO] d3d11 video processor {}; falling back to unscaled D3D11VA readback for this stream",
                                                            err
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }

                            if direct_slot_fill.is_some() {
                                &raw
                            } else {
                                unsafe {
                                    let transfer_src_ptr = if gpu_downscaled {
                                        gpu_scaled_hw.as_ptr()
                                    } else {
                                        raw.as_ptr()
                                    };
                                    ffi::av_frame_unref(transferred.as_mut_ptr());
                                    if ffi::av_hwframe_transfer_data(
                                        transferred.as_mut_ptr(),
                                        transfer_src_ptr,
                                        0,
                                    ) < 0
                                    {
                                        counters.decoder_errors.fetch_add(1, Ordering::Relaxed);
                                        if preference == DecodePreference::Auto {
                                            warn!("[NATIVIS DECODE] hardware frame transfer failed; restarting with software decode");
                                            allow_hardware = false;
                                            restart_with_software = true;
                                            break 'packets;
                                        }
                                        error!("[NATIVIS DECODE] hardware frame transfer failed");
                                        break 'outer;
                                    }
                                }
                                did_hw_transfer = true;
                                &transferred
                            }
                        } else {
                            &raw
                        }
                    } else {
                        &raw
                    };
                    if did_hw_transfer {
                        counters.update_max_slices_in_flight(1);
                    }
                    let t_transfer_done = Instant::now();
                    let t_transfer_done_ticks = if trace_on {
                        if did_hw_transfer {
                            nativis_core::frame_trace::now_ticks()
                        } else {
                            t_decode_done_ticks
                        }
                    } else {
                        0
                    };
                    let trace_transfer_bytes =
                        if trace_on && did_hw_transfer && direct_slot_fill.is_none() {
                            hw_transferred_bytes(source)
                        } else {
                            0
                        };

                    let (source_format, source_width, source_height) =
                        if let Some(ref fill) = direct_slot_fill {
                            (Pixel::NV12, fill.width, fill.height)
                        } else {
                            (source.format(), source.width(), source.height())
                        };
                    if source_width == 0 || source_height == 0 {
                        continue;
                    }

                    let gpu_scale_failed = vaapi_scale_failed || !d3d11_scale_gate.is_active();
                    let is_nv12_source = source_format == Pixel::NV12;
                    let effective_downscale_pref =
                        resolve_effective_downscale_pref(downscale_pref, gpu_downscaled);
                    let cpu_downscale_allowed = should_enable_cpu_downscale(
                        effective_downscale_pref,
                        hardware.as_ref().map(|s| s.device_name),
                        is_nv12_source,
                    );

                    let decision = if gpu_downscaled {
                        scale::TargetSizeDecision {
                            width: source_width,
                            height: source_height,
                            should_downscale: false,
                            reason: scale::DownscaleDecisionReason::Downscaled,
                        }
                    } else if last_decision_src
                        == Some((
                            source_width,
                            source_height,
                            cpu_downscale_allowed,
                            gpu_scale_failed,
                        ))
                    {
                        cached_decision.unwrap()
                    } else {
                        let raw_decision = scale::compute_target_size(
                            source_width,
                            source_height,
                            &monitor_bounds,
                            scale::TargetSizeMode::Cover,
                        );
                        if downscale_pref == DownscalePreference::Gpu
                            && !logged_gpu_fallback
                            && raw_decision.should_downscale
                        {
                            let fallback_why = if hardware.is_none() {
                                "software decode does not support GPU video processor scaling"
                            } else if gpu_scale_failed {
                                "GPU scaler failed"
                            } else if hardware.as_ref().is_some_and(|s| {
                                s.device_name != "vaapi" && s.device_name != "d3d11va"
                            }) {
                                "decode backend does not support GPU scaling"
                            } else {
                                "hw_frames_ctx unavailable"
                            };
                            info!(
                                "[NATIVIS VIDEO] NATIVIS_VIDEO_DOWNSCALE=gpu fell back to auto policy ({}, mode={}, cpu_downscale={})",
                                fallback_why,
                                decoder_mode,
                                if cpu_downscale_allowed { "enabled" } else { "disabled" }
                            );
                            logged_gpu_fallback = true;
                        }
                        let d = if cpu_downscale_allowed {
                            raw_decision
                        } else {
                            scale::TargetSizeDecision {
                                width: source_width,
                                height: source_height,
                                should_downscale: false,
                                reason: raw_decision.reason,
                            }
                        };
                        if d.should_downscale {
                            info!(
                                "[NATIVIS VIDEO] downscale: source {}x{} -> target {}x{} (reason={:?}, bounds={}, mode={}, downscale={}, flags={:?})",
                                source_width,
                                source_height,
                                d.width,
                                d.height,
                                d.reason,
                                bounds_source,
                                decoder_mode,
                                effective_downscale_pref.as_str(),
                                scale_flags
                            );
                        } else {
                            let reason_label = no_downscale_reason_label(
                                downscale_pref,
                                cpu_downscale_allowed,
                                raw_decision,
                                gpu_scale_failed,
                            );
                            info!(
                                "[NATIVIS VIDEO] no downscale ({}, source={}x{}, mode={}, downscale={})",
                                reason_label,
                                source_width,
                                source_height,
                                decoder_mode,
                                downscale_pref.as_str()
                            );
                        }
                        last_decision_src = Some((
                            source_width,
                            source_height,
                            cpu_downscale_allowed,
                            gpu_scale_failed,
                        ));
                        cached_decision = Some(d);
                        d
                    };

                    let out_width = decision.width;
                    let out_height = decision.height;

                    let mut scale_done = t_transfer_done;
                    let (
                        y_stride,
                        uv_stride,
                        y_plane,
                        uv_plane,
                        cur_slot_idx,
                        slot_hit_flag,
                        pre_strong_count,
                        copy_done,
                    ) = if let Some(fill) = direct_slot_fill {
                        (
                            fill.width,
                            fill.width,
                            fill.y_plane,
                            fill.uv_plane,
                            fill.slot_idx,
                            fill.slot_hit,
                            fill.strong_count,
                            fill.copy_done,
                        )
                    } else {
                        let needs_swscale =
                            source_format != Pixel::NV12 || decision.should_downscale;
                        let (y_stride, uv_stride, y_src, uv_src) = if !needs_swscale {
                            (
                                source.stride(0) as u32,
                                source.stride(1) as u32,
                                source.data(0),
                                source.data(1),
                            )
                        } else {
                            let needs_scaler =
                                scaler
                                    .as_ref()
                                    .is_none_or(|(format, sw, sh, dw, dh, flags, _)| {
                                        *format != source_format
                                            || *sw != source_width
                                            || *sh != source_height
                                            || *dw != out_width
                                            || *dh != out_height
                                            || *flags != scale_flags
                                    });
                            if needs_scaler {
                                if source_format != Pixel::NV12 && !logged_non_nv12 {
                                    info!(
                                            "[NATIVIS DECODE] Source format {:?} is 10-bit / non-NV12; converting via CPU swscale to {}x{} NV12",
                                            source_format, out_width, out_height
                                        );
                                    logged_non_nv12 = true;
                                }
                                let Ok(next_scaler) = Scaler::get(
                                    source_format,
                                    source_width,
                                    source_height,
                                    Pixel::NV12,
                                    out_width,
                                    out_height,
                                    scale_flags,
                                ) else {
                                    warn!(
                                        ?source_format,
                                        src = %format!("{}x{}", source_width, source_height),
                                        dst = %format!("{}x{}", out_width, out_height),
                                        "[NATIVIS DECODE] scaler setup failed; dropping frame"
                                    );
                                    continue;
                                };
                                scaler = Some((
                                    source_format,
                                    source_width,
                                    source_height,
                                    out_width,
                                    out_height,
                                    scale_flags,
                                    next_scaler,
                                ));
                            }
                            if nv12.format() != Pixel::NV12
                                || nv12.width() != out_width
                                || nv12.height() != out_height
                            {
                                nv12 = ffmpeg::util::frame::video::Video::new(
                                    Pixel::NV12,
                                    out_width,
                                    out_height,
                                );
                            }
                            if scaler.as_mut().unwrap().6.run(source, &mut nv12).is_err() {
                                continue;
                            }
                            scale_done = Instant::now();
                            (
                                nv12.stride(0) as u32,
                                nv12.stride(1) as u32,
                                nv12.data(0),
                                nv12.data(1),
                            )
                        };

                        // Readback Architecture & Memory Model:
                        // - Copy #1: GPU VRAM -> host memory via av_hwframe_transfer_data.
                        // - Copy #2: FFmpeg AVFrame buffers -> 4-slot pre-allocated planar buffer pool (copy_from_slice).
                        // - Copy #3: Host memory -> GPU staging/texture in sink via D3D11_MAP_WRITE_DISCARD.
                        let Ok(slot_res) = planar_pool.fill_with(
                            y_src.len(),
                            uv_src.len(),
                            trace_on,
                            |y_buf, uv_buf| {
                                y_buf.copy_from_slice(y_src);
                                uv_buf.copy_from_slice(uv_src);
                                Ok(())
                            },
                        ) else {
                            continue;
                        };
                        (
                            y_stride,
                            uv_stride,
                            slot_res.y_plane,
                            slot_res.uv_plane,
                            slot_res.slot_idx,
                            slot_res.slot_hit,
                            slot_res.pre_strong_count,
                            Instant::now(),
                        )
                    };

                    let trace_info = if trace_on {
                        let pts_us = if tb.denominator() > 0 {
                            ((raw_pts as i128) * (tb.numerator() as i128) * 1_000_000
                                / (tb.denominator() as i128)) as i64
                        } else {
                            0
                        };
                        let slot_bytes = (y_plane.len() + uv_plane.len()) as u64;
                        let pool_total_bytes = planar_pool.total_bytes();
                        let live_pool_frames = planar_pool.live_frames();
                        let decoder_slice_idx =
                            if raw.format() == Pixel::from(ffi::AVPixelFormat::AV_PIX_FMT_D3D11) {
                                Some(unsafe { (*raw.as_ptr()).data[1] as usize as u32 })
                            } else {
                                None
                            };
                        Some(nativis_core::frame_trace::DecodeTraceData {
                            frame_idx: cur_trace_idx,
                            pts_us,
                            resource_id: None,
                            t_decode_done_ticks,
                            t_transfer_done_ticks,
                            decoder_slice_idx,
                            decoder_slice_bytes: trace_hw_pool.slice_bytes,
                            decoder_pool_bytes: trace_hw_pool.pool_bytes,
                            transfer_buf_bytes: trace_transfer_bytes,
                            slot_idx: Some(cur_slot_idx),
                            slot_hit: Some(slot_hit_flag),
                            slot_strong_count: Some(pre_strong_count),
                            slot_bytes,
                            pool_total_bytes,
                            live_frames: live_pool_frames,
                        })
                    } else {
                        None
                    };

                    let decode_us = t_decode_done.duration_since(t0).as_micros() as u64;
                    let gpu_scale_us =
                        t_gpu_scale_done.duration_since(t_decode_done).as_micros() as u64;
                    let transfer_us =
                        t_transfer_done.duration_since(t_gpu_scale_done).as_micros() as u64;
                    let scale_us = gpu_scale_us
                        + scale_done.duration_since(t_transfer_done).as_micros() as u64;
                    let copy_us = copy_done.duration_since(scale_done).as_micros() as u64;

                    // PENTING: stride SEBENARNYA dari FFmpeg, bukan diasumsikan width*N.
                    // FFmpeg sering align ke 32 byte untuk SIMD, jadi stride >= width.
                    let chroma_h = out_height.div_ceil(2);

                    let df = DecodedFrame {
                        width: out_width,
                        height: out_height,
                        pts: raw_pts,
                        time_base_num: tb.numerator(),
                        time_base_den: tb.denominator(),
                        y_plane,
                        uv_plane,
                        y_stride,
                        uv_stride,
                        chroma_height: chroma_h,
                        d3d11_texture: None,
                        trace_info,
                    };

                    total_decode_us += decode_us;
                    total_transfer_us += transfer_us;
                    total_scale_us += scale_us;
                    total_copy_us += copy_us;
                    window_readback_frames += 1;
                    decode_count += 1;

                    if decode_count.is_multiple_of(metrics_interval) {
                        let elapsed_s = thread_window.elapsed().as_secs_f64();
                        let fps = decode_count as f64 / elapsed_s.max(0.001);
                        let avg_dec = total_decode_us / decode_count.max(1);
                        let avg_xfer = total_transfer_us / decode_count.max(1);
                        let avg_scl = total_scale_us / decode_count.max(1);
                        let avg_copy = total_copy_us / decode_count.max(1);
                        let active_mode = determine_decode_mode(
                            window_zero_copy_frames,
                            window_readback_frames,
                            hardware.as_ref().map(|s| s.device_name),
                        );
                        let downscale_state = if gpu_downscaled {
                            "gpu"
                        } else if decision.should_downscale {
                            effective_downscale_pref.as_str()
                        } else {
                            "none"
                        };
                        info!(
                        "[NATIVIS DECODE] mode={} target={}x{} downscale={} decode_fps={:.1} zero_copy_frames={} readback_frames={} avg_decode_us={}µs avg_transfer_us={}µs avg_scale_us={}µs avg_copy_us={}µs (scale_pct={:.0}%) pool_hits={} pool_misses={}",
                        active_mode, out_width, out_height, downscale_state, fps, window_zero_copy_frames, window_readback_frames, avg_dec, avg_xfer, avg_scl, avg_copy,
                        (avg_scl as f64 / (avg_dec + avg_xfer + avg_scl + avg_copy).max(1) as f64) * 100.0,
                        planar_pool.hits, planar_pool.misses,
                    );
                        counters.emit_trace_comment();
                        decode_count = 0;
                        total_decode_us = 0;
                        total_transfer_us = 0;
                        total_scale_us = 0;
                        total_copy_us = 0;
                        window_zero_copy_frames = 0;
                        window_readback_frames = 0;
                        planar_pool.reset_counters();
                        thread_window = Instant::now();
                    }

                    match tx.send(df) {
                        Ok(()) => {}
                        // Runtime dropped the receiver — exit cleanly.
                        Err(_) => {
                            debug!("[NATIVIS DECODE] channel closed, exiting");
                            break 'outer;
                        }
                    }

                    if stop.load(Ordering::Acquire) {
                        break 'outer;
                    }
                }
            }

            if restart_with_software {
                continue 'outer;
            }

            // EOF — seek demuxer first, then flush codec buffers without tearing down D3D11VA/pool.
            if let Err(e) = ictx.seek(0, ..) {
                warn!(
                    "[NATIVIS DECODE] EOF seek failed ({}); reopening container cleanly",
                    e
                );
                break 'loop_playback;
            }
            decoder.flush();
            debug!("[NATIVIS DECODE] EOF — seeked to start for loop playback");
        }
    }

    counters.emit_trace_comment();
    info!("[NATIVIS DECODE] decoder thread exited cleanly");
}

#[cfg(test)]
mod tests {
    use super::*;
    use nativis_core::resource::ResourceManager;

    #[test]
    fn test_determine_decode_mode() {
        assert_eq!(
            determine_decode_mode(10, 0, Some("d3d11va")),
            "d3d11va+zero_copy"
        );
        assert_eq!(
            determine_decode_mode(0, 10, Some("d3d11va")),
            "d3d11va+cpu_readback"
        );
        assert_eq!(
            determine_decode_mode(0, 10, Some("vaapi")),
            "vaapi+cpu_readback"
        );
        assert_eq!(
            determine_decode_mode(0, 10, Some("cuda")),
            "cuda+cpu_readback"
        );
        assert_eq!(determine_decode_mode(0, 10, None), "software");
        assert_eq!(determine_decode_mode(0, 0, None), "software");
    }

    #[test]
    fn test_gpu_texture_resource_keeper_lifecycle() {
        use nativis_core::resource::GpuTextureResource;
        use std::sync::atomic::{AtomicBool, Ordering};

        let dropped = Arc::new(AtomicBool::new(false));
        struct MockKeeper(Arc<AtomicBool>);
        impl Drop for MockKeeper {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let keeper = Arc::new(MockKeeper(dropped.clone()));
        let res = GpuTextureResource {
            texture_ptr: 0x12345678,
            subresource_index: 0,
            width: 1920,
            height: 1080,
            format: 103,
            generation: 1,
            keeper: Some(keeper),
        };

        let resources = ResourceManager::new();
        let handle = resources.register(Box::new(res));
        assert!(!dropped.load(Ordering::Acquire));

        resources.free(handle);
        assert!(
            dropped.load(Ordering::Acquire),
            "Keeper must be dropped when resource handle is freed"
        );
    }

    #[test]
    fn test_generation_mismatch_fallback_logic() {
        use nativis_core::resource::GpuDeviceResource;

        let resources = ResourceManager::new();
        assert!(resources.gpu_device().is_none());

        resources.set_gpu_device(GpuDeviceResource {
            device_ptr: 0x1000,
            device_context_ptr: 0x2000,
            generation: 1,
        });

        let dev = resources.gpu_device().expect("registered gpu device");
        assert_eq!(dev.generation, 1);

        // Generation matches
        assert_eq!(dev.generation, 1);

        // Explorer recreates swapchain and increments generation
        resources.set_gpu_device(GpuDeviceResource {
            device_ptr: 0x3000,
            device_context_ptr: 0x4000,
            generation: 2,
        });
        let new_dev = resources.gpu_device().expect("updated gpu device");
        assert_eq!(new_dev.generation, 2);
        // Old state.generation (1) mismatches new_dev.generation (2) -> triggers fallback
        assert_ne!(1, new_dev.generation);
    }

    #[test]
    fn test_avd3d11va_context_layout_and_frame_data_extraction() {
        assert_eq!(
            std::mem::size_of::<AVD3D11VADeviceContext>(),
            64,
            "AVD3D11VADeviceContext must be exactly 64 bytes to match <libavutil/hwcontext_d3d11va.h>"
        );
        assert_eq!(
            std::mem::offset_of!(AVD3D11VADeviceContext, bind_flags),
            56,
            "bind_flags must be at byte offset 56 to match FFmpeg D3D11VA layout"
        );

        // Verify AVFrame.data[0] and data[1] extraction logic
        unsafe {
            let mut mock_frame = ffi::av_frame_alloc();
            assert!(!mock_frame.is_null());
            (*mock_frame).data[0] = 0xdeadbeef_usize as *mut u8;
            (*mock_frame).data[1] = 3_usize as *mut u8; // Subresource array index 3

            let tex_ptr = (*mock_frame).data[0] as usize;
            let sub_idx = (*mock_frame).data[1] as usize as u32;

            assert_eq!(tex_ptr, 0xdeadbeef_usize);
            assert_eq!(sub_idx, 3);

            ffi::av_frame_free(&mut mock_frame);
        }
    }

    #[test]
    fn test_downscale_preference_and_resolution_parsing() {
        assert_eq!(DownscalePreference::parse("off"), DownscalePreference::Off);
        assert_eq!(DownscalePreference::parse("OFF"), DownscalePreference::Off);
        assert_eq!(DownscalePreference::parse("0"), DownscalePreference::Off);
        assert_eq!(
            DownscalePreference::parse("false"),
            DownscalePreference::Off
        );
        assert_eq!(
            DownscalePreference::parse("auto"),
            DownscalePreference::Auto
        );
        assert_eq!(DownscalePreference::parse("cpu"), DownscalePreference::Cpu);
        assert_eq!(DownscalePreference::parse("gpu"), DownscalePreference::Gpu);
        assert_eq!(
            DownscalePreference::parse("unknown_val"),
            DownscalePreference::Auto
        );

        assert_eq!(parse_target_resolution_str("1920x1080"), Some((1920, 1080)));
        assert_eq!(
            parse_target_resolution_str(" 2560X1440 "),
            Some((2560, 1440))
        );
        assert_eq!(parse_target_resolution_str("0x1080"), None);
        assert_eq!(parse_target_resolution_str("1920x1080x60"), None);
        assert_eq!(parse_target_resolution_str("bad"), None);

        // A3 CPU gate: Auto enables CPU downscale only on software decode (`hw_device.is_none()`).
        // Both HW 8-bit NV12 and HW 10-bit P010LE fail A3 real-time/CPU variance rules on VAAPI
        // (opt-in via `cpu` or `gpu`).
        assert!(!should_enable_cpu_downscale(
            DownscalePreference::Off,
            None,
            false
        ));
        assert!(!should_enable_cpu_downscale(
            DownscalePreference::Gpu,
            Some("vaapi"),
            true
        ));
        assert!(should_enable_cpu_downscale(
            DownscalePreference::Auto,
            None,
            false
        ));
        assert!(should_enable_cpu_downscale(
            DownscalePreference::Auto,
            None,
            true
        ));
        assert!(!should_enable_cpu_downscale(
            DownscalePreference::Auto,
            Some("vaapi"),
            false
        ));
        assert!(!should_enable_cpu_downscale(
            DownscalePreference::Auto,
            Some("vaapi"),
            true
        ));
        assert!(!should_enable_cpu_downscale(
            DownscalePreference::Auto,
            Some("d3d11va"),
            true
        ));
        assert!(should_enable_cpu_downscale(
            DownscalePreference::Cpu,
            Some("vaapi"),
            true
        ));

        // A4.1: Gpu falls back to Auto when GPU scale does not apply.
        assert_eq!(
            resolve_effective_downscale_pref(DownscalePreference::Gpu, true),
            DownscalePreference::Gpu
        );
        assert_eq!(
            resolve_effective_downscale_pref(DownscalePreference::Gpu, false),
            DownscalePreference::Auto
        );
        assert!(should_enable_cpu_downscale(
            resolve_effective_downscale_pref(DownscalePreference::Gpu, false),
            None,
            false
        ));
        assert!(!should_enable_cpu_downscale(
            resolve_effective_downscale_pref(DownscalePreference::Gpu, false),
            Some("d3d11va"),
            true
        ));
    }

    #[test]
    fn test_resolve_target_monitors_uses_display_bounds_or_unknown() {
        let rm = ResourceManager::new();
        // Only assert ResourceManager behavior when NATIVIS_TARGET_RESOLUTION is unset in test env
        if std::env::var_os("NATIVIS_TARGET_RESOLUTION").is_none() {
            let (unknown, src_label) = resolve_target_monitors(&rm);
            assert!(unknown.is_empty());
            assert_eq!(src_label, "unknown");

            let bounds =
                nativis_core::DisplayBoundsResource::from_outputs(&[(1920, 1080), (2560, 1440)])
                    .unwrap();
            rm.set_display_bounds(bounds);
            let (monitors, src_label2) = resolve_target_monitors(&rm);
            assert_eq!(monitors, vec![(1920, 1080), (2560, 1440)]);
            assert_eq!(src_label2, "DisplayBoundsResource");
        }
    }

    #[test]
    fn test_swscale_nv12_downscale_padded_stride_invariants() {
        ffmpeg::init().expect("ffmpeg init");
        // Ultrawide 4096x1716 on 1920x1080 -> 2578x1080 (non-32-aligned width!)
        let decision =
            scale::compute_target_size(4096, 1716, &[(1920, 1080)], scale::TargetSizeMode::Cover);
        assert!(decision.should_downscale);
        assert_eq!((decision.width, decision.height), (2578, 1080));

        let mut src = ffmpeg::util::frame::video::Video::new(Pixel::NV12, 4096, 1716);
        src.data_mut(0).fill(128);
        src.data_mut(1).fill(128);

        let mut dst =
            ffmpeg::util::frame::video::Video::new(Pixel::NV12, decision.width, decision.height);
        let mut scaler = Scaler::get(
            Pixel::NV12,
            4096,
            1716,
            Pixel::NV12,
            decision.width,
            decision.height,
            ScaleFlags::BILINEAR,
        )
        .expect("NV12->NV12 scaler");
        scaler.run(&src, &mut dst).expect("swscale run");

        let y_stride = dst.stride(0) as u32;
        let uv_stride = dst.stride(1) as u32;
        assert!(y_stride >= decision.width);
        assert!(uv_stride >= decision.width);
        assert_eq!(uv_stride % 2, 0);
        assert_eq!(dst.data(0).len(), (y_stride * decision.height) as usize);
        assert_eq!(
            dst.data(1).len(),
            (uv_stride * decision.height.div_ceil(2)) as usize
        );
    }

    #[test]
    fn test_no_downscale_reason_label_distinguishes_unknown_fits_and_gates() {
        let unknown = scale::compute_target_size(3840, 2160, &[], scale::TargetSizeMode::Cover);
        assert_eq!(
            no_downscale_reason_label(DownscalePreference::Auto, false, unknown, false),
            "unknown display bounds"
        );
        assert_eq!(
            no_downscale_reason_label(DownscalePreference::Gpu, false, unknown, false),
            "unknown display bounds"
        );

        let fits =
            scale::compute_target_size(1920, 1080, &[(1920, 1080)], scale::TargetSizeMode::Cover);
        assert_eq!(
            no_downscale_reason_label(DownscalePreference::Gpu, false, fits, false),
            "source fits display (no upscale)"
        );
        assert_eq!(
            no_downscale_reason_label(DownscalePreference::Auto, false, fits, false),
            "source fits display (no upscale)"
        );

        let would_scale =
            scale::compute_target_size(3840, 2160, &[(1920, 1080)], scale::TargetSizeMode::Cover);
        assert!(
            no_downscale_reason_label(DownscalePreference::Auto, false, would_scale, false)
                .contains("auto gate disabled CPU downscale")
        );
        assert!(
            no_downscale_reason_label(DownscalePreference::Gpu, false, would_scale, true)
                .contains("GPU scale_vaapi failed")
        );
        assert_eq!(
            no_downscale_reason_label(DownscalePreference::Off, false, would_scale, false),
            "NATIVIS_VIDEO_DOWNSCALE=off"
        );
    }

    #[test]
    fn test_experiment_hw_pool_size_parsing_and_safety_gate() {
        assert_eq!(parse_experiment_hw_pool_size(None), None);
        assert_eq!(parse_experiment_hw_pool_size(Some("")), None);
        assert_eq!(parse_experiment_hw_pool_size(Some("0")), None);
        assert_eq!(parse_experiment_hw_pool_size(Some("bad")), None);
        assert_eq!(parse_experiment_hw_pool_size(Some("12")), Some(12));
        assert_eq!(parse_experiment_hw_pool_size(Some("999")), Some(127));

        let min_safe = estimate_min_safe_hw_pool(4, 2);
        assert_eq!(min_safe, 10);
        assert_eq!(
            should_apply_experiment_pool_override(Some(12), min_safe, false),
            Some(12)
        );
        // Below DPB requires NATIVIS_EXPERIMENT_UNSAFE=1
        assert_eq!(
            should_apply_experiment_pool_override(Some(6), min_safe, false),
            None
        );
        assert_eq!(
            should_apply_experiment_pool_override(Some(6), min_safe, true),
            Some(6)
        );
    }

    #[test]
    fn test_verify_ffmpeg_lgpl_minimal_gate() {
        let enforce = cfg!(feature = "bundle-ffmpeg")
            || std::env::var("NATIVIS_STRICT_FFMPEG_GATE").as_deref() == Ok("1");
        if enforce {
            let report = verify_lgpl_minimal_ffmpeg()
                .expect("FFmpeg build must be LGPL-2.1 with VP8/VP9/AV1 only and no H.264/HEVC");
            assert!(report.avutil_license.starts_with("LGPL version 2.1"));
        } else {
            // System-FFmpeg builds must still report non-empty runtime metadata without panicking.
            let report = ffmpeg_build_audit();
            assert!(!report.avutil_license.is_empty());
        }
    }
}
