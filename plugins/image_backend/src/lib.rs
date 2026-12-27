//! `image_backend` — PNG / JPG / WebP image media backend plugin for Nativis.

use nativis_asset::AssetPath;
use nativis_core::{
    clock::MediaClock,
    contract::{Frame, FrameStatus, MediaBackend, MediaCapability, MediaError},
    resource::{CpuBuffer, ResourceManager},
};
use std::time::Duration;
use tracing::{info, warn};

static CAPABILITIES: &[MediaCapability] = &[MediaCapability::Alpha];

/// Media backend for loading static image files into CPU buffers.
pub struct ImageBackend {
    frame: Option<Frame>,
    handle: Option<nativis_core::contract::ResourceHandle>,
    pending: Option<Frame>,
    emit_on_next_update: bool,
    free_on_next_update: bool,
    /// Retained so that `update()` or `close()` can free the registered `CpuBuffer` handle.
    resources: Option<ResourceManager>,
    target_resolution: Option<(u32, u32)>,
}

impl ImageBackend {
    pub fn new() -> Self {
        Self {
            frame: None,
            handle: None,
            pending: None,
            emit_on_next_update: false,
            free_on_next_update: false,
            resources: None,
            target_resolution: None,
        }
    }

    /// Set an explicit target resolution to downscale images on load.
    pub fn with_target_resolution(mut self, width: u32, height: u32) -> Self {
        self.target_resolution = Some((width, height));
        self
    }
}

fn decode_local_image(source: &AssetPath) -> Result<image::DynamicImage, MediaError> {
    let local_path = source.to_file_path().ok_or_else(|| {
        MediaError::Open(format!(
            "Non-local URIs not supported by ImageBackend: {}",
            source.raw_uri()
        ))
    })?;

    let bytes = std::fs::read(&local_path).map_err(|e| {
        MediaError::Open(format!(
            "Failed to read file {}: {}",
            local_path.display(),
            e
        ))
    })?;

    image::load_from_memory(&bytes).map_err(|e| {
        MediaError::Decode(format!(
            "Image decode error for {}: {}",
            source.raw_uri(),
            e
        ))
    })
}

impl Default for ImageBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaBackend for ImageBackend {
    fn name(&self) -> &'static str {
        "image_backend"
    }

    fn open(
        &mut self,
        source: &AssetPath,
        _clock: &MediaClock,
        resources: &ResourceManager,
    ) -> Result<(), MediaError> {
        // If re-opening (e.g. hot-swap), free the previously registered buffer first.
        if let (Some(res), Some(old_handle)) = (self.resources.as_ref(), self.handle.take()) {
            res.free(old_handle);
        }

        // Retain a clone of the ResourceManager so close() can free the handle later.
        self.resources = Some(resources.clone());

        let dynamic_img = decode_local_image(source)?;

        let (monitors, bounds_source) = if let Some(res) = self.target_resolution {
            (vec![res], "with_target_resolution")
        } else if let Ok(raw) = std::env::var("NATIVIS_TARGET_RESOLUTION") {
            if let Some(parsed) = parse_target_resolution_str(&raw) {
                (vec![parsed], "env:NATIVIS_TARGET_RESOLUTION")
            } else {
                if !raw.trim().is_empty() {
                    warn!(
                        value = %raw,
                        "ImageBackend: invalid NATIVIS_TARGET_RESOLUTION (expected WxH); checking display bounds"
                    );
                }
                bounds_from_resources(resources)
            }
        } else {
            bounds_from_resources(resources)
        };

        let image_downscale = ImageDownscalePreference::from_environment();
        if let Some(age) = resources.display_bounds_age() {
            info!(
                "ImageBackend: bounds from startup (age={:.1}s, source={})",
                age.as_secs_f64(),
                bounds_source
            );
        }

        let src_w = dynamic_img.width();
        let src_h = dynamic_img.height();
        let dynamic_img = if image_downscale == ImageDownscalePreference::Off {
            info!(
                "ImageBackend: no downscale (NATIVIS_IMAGE_DOWNSCALE=off, source={}x{})",
                src_w, src_h
            );
            dynamic_img
        } else if let Some((target_w, target_h)) = compute_cover_target(src_w, src_h, &monitors) {
            info!(
                "ImageBackend: downscaling {}x{} -> {}x{} (Cover, source={})",
                src_w, src_h, target_w, target_h, bounds_source
            );
            dynamic_img.resize_exact(target_w, target_h, image::imageops::FilterType::Triangle)
        } else {
            if monitors.is_empty() {
                info!(
                    "ImageBackend: no downscale (unknown display bounds, source={}x{})",
                    src_w, src_h
                );
            }
            dynamic_img
        };

        let (width, height) = (dynamic_img.width(), dynamic_img.height());
        let has_alpha = dynamic_img.color().has_alpha();
        // into_rgba8() consumes dynamic_img without duplicating the uncompressed pixel buffer
        let rgba = dynamic_img.into_rgba8();

        // Register the raw pixel buffer as a CPU resource
        let cpu_buffer = CpuBuffer {
            data: rgba.into_raw(),
            width,
            height,
        };
        let handle = resources.register(Box::new(cpu_buffer));
        self.handle = Some(handle);

        self.frame = Some(Frame::new(
            handle,
            width,
            height,
            Duration::ZERO,
            !has_alpha,
        ));
        self.emit_on_next_update = true;
        self.free_on_next_update = false;

        info!(
            "ImageBackend successfully opened '{}' ({}x{}, alpha={})",
            source.raw_uri(),
            width,
            height,
            has_alpha
        );

        // Immediately reclaim temporary decoder arena memory back to OS.
        // malloc_trim is a glibc extension — guard against musl and other non-glibc targets
        // (Alpine Linux, static musl builds) where the symbol does not exist.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            extern "C" {
                fn malloc_trim(pad: usize) -> std::ffi::c_int;
            }
            unsafe {
                malloc_trim(0);
            }
        }

        Ok(())
    }

    fn source_class(&self) -> nativis_core::contract::SourceClass {
        nativis_core::contract::SourceClass::Declarative
    }

    fn update(&mut self, _dt: Duration) -> Result<(), MediaError> {
        // Free the CpuBuffer on the tick AFTER emitting the frame (Item 4).
        // By this tick, the sink has already processed and submitted the frame
        // (copied to POSIX SHM or uploaded to GPU swapchain). Freeing the ~33 MB
        // CpuBuffer from ResourceManager reduces daemon RSS to ~34 MB on 4K, or ~8 MB on 1080p.
        if self.free_on_next_update {
            if let (Some(res), Some(handle)) = (self.resources.as_ref(), self.handle.take()) {
                res.free(handle);
                #[cfg(all(target_os = "linux", target_env = "gnu"))]
                {
                    extern "C" {
                        fn malloc_trim(pad: usize) -> std::ffi::c_int;
                    }
                    unsafe {
                        malloc_trim(0);
                    }
                }
            }
            self.free_on_next_update = false;
        }

        self.pending = if self.emit_on_next_update {
            self.emit_on_next_update = false;
            self.free_on_next_update = true;
            self.frame.clone()
        } else {
            None
        };
        Ok(())
    }

    fn current_frame(&self) -> FrameStatus {
        if let Some(ref frame) = self.pending {
            FrameStatus::Ready(frame.clone())
        } else {
            // Phase 2: Static image is idle after presenting its frame (0 wakeups/s).
            FrameStatus::Idle
        }
    }

    fn capabilities(&self) -> &[MediaCapability] {
        CAPABILITIES
    }

    fn media_type(&self) -> &'static str {
        "image"
    }

    fn supports(&self, source: &AssetPath) -> bool {
        let ext = source.extension();
        matches!(ext, "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tga")
    }

    fn discover_wallpapers(
        &self,
        search_dirs: &[&std::path::Path],
    ) -> Vec<nativis_core::WallpaperEntry> {
        nativis_core::thumbnail::scan_dir_entries(self, search_dirs)
    }

    fn close(&mut self) {
        // Free the registered CpuBuffer from the ResourceManager if still held.
        if let (Some(res), Some(handle)) = (self.resources.as_ref(), self.handle.take()) {
            res.free(handle);
        }

        self.frame = None;
        self.pending = None;
        self.emit_on_next_update = false;
        self.free_on_next_update = false;
        self.resources = None;

        // On Linux/glibc, aggressively return freed pages back to the OS.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            extern "C" {
                fn malloc_trim(pad: usize) -> std::ffi::c_int;
            }
            // SAFETY: malloc_trim is a standard glibc function with no preconditions.
            unsafe {
                malloc_trim(0);
            }
        }
    }

    fn thumbnail(
        &self,
        source: &AssetPath,
        width: u32,
        height: u32,
    ) -> Result<Option<nativis_core::Thumbnail>, MediaError> {
        let dynamic_img = decode_local_image(source)?;
        let (sw, sh) = nativis_core::thumbnail::cover_scale_dimensions(
            dynamic_img.width(),
            dynamic_img.height(),
            width,
            height,
        )
        .ok_or_else(|| MediaError::Decode("Invalid image or thumbnail dimensions".into()))?;

        let resized = dynamic_img
            .resize_exact(sw, sh, image::imageops::FilterType::Triangle)
            .into_rgba8();
        let stride = sw as usize * 4;
        Ok(nativis_core::thumbnail::center_crop_rgba(
            resized.as_raw(),
            sw,
            sh,
            stride,
            width,
            height,
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImageDownscalePreference {
    Off,
    Auto,
}

impl ImageDownscalePreference {
    fn from_environment() -> Self {
        let raw = std::env::var("NATIVIS_IMAGE_DOWNSCALE").unwrap_or_else(|_| "auto".to_owned());
        Self::parse(&raw)
    }

    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Self::Auto,
            "off" | "0" | "false" => Self::Off,
            other => {
                warn!(
                    value = other,
                    "ImageBackend: unknown NATIVIS_IMAGE_DOWNSCALE value; using auto"
                );
                Self::Auto
            }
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

fn bounds_from_resources(resources: &ResourceManager) -> (Vec<(u32, u32)>, &'static str) {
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

#[inline]
fn round_up_even(value: f64) -> u32 {
    // Identical to nativis_plugin_video::scale::round_up_even:
    // subtract tiny epsilon so exact integer products do not ceil to +1/+2
    // from IEEE-754 noise, round up so target is never 1px below monitor size,
    // and align to even (>= 2).
    let n = (value - 1e-9).max(0.0).ceil() as u32;
    let even = n + (n & 1);
    even.max(2)
}

/// Computes Cover target dimensions using the exact same formula as
/// `plugins/video_backend/src/scale.rs::compute_target_size` (kept local per D4).
fn compute_cover_target(src_w: u32, src_h: u32, monitors: &[(u32, u32)]) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 {
        return None;
    }

    let mut max_scale: Option<f64> = None;
    for &(mw, mh) in monitors {
        if mw == 0 || mh == 0 {
            continue;
        }
        let s = (mw as f64 / src_w as f64).max(mh as f64 / src_h as f64);
        max_scale = Some(match max_scale {
            Some(prev) => prev.max(s),
            None => s,
        });
    }

    let scale = max_scale?;
    if scale >= 1.0 - 1e-9 {
        return None;
    }

    let tw = round_up_even(src_w as f64 * scale);
    let th = round_up_even(src_h as f64 * scale);

    if (tw >= src_w && th >= src_h) || tw > src_w || th > src_h {
        return None;
    }

    let src_area = u64::from(src_w) * u64::from(src_h);
    let dst_area = u64::from(tw) * u64::from(th);
    if dst_area * 100 >= src_area * 81 {
        return None;
    }

    Some((tw, th))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nativis_core::{contract::ResourceHandle, DisplayBoundsResource};

    #[test]
    fn emits_a_static_frame_once() {
        let frame = Frame::new(ResourceHandle(1), 1, 1, Duration::ZERO, true);
        let mut backend = ImageBackend {
            frame: Some(frame),
            handle: Some(ResourceHandle(1)),
            pending: None,
            emit_on_next_update: true,
            free_on_next_update: false,
            resources: None,
            target_resolution: None,
        };

        backend.update(Duration::ZERO).unwrap();
        assert!(matches!(backend.current_frame(), FrameStatus::Ready(_)));

        backend.update(Duration::ZERO).unwrap();
        assert!(matches!(backend.current_frame(), FrameStatus::Idle));
    }

    #[test]
    fn test_frees_cpu_buffer_on_second_tick() {
        let resources = ResourceManager::new();
        let cpu_buf = CpuBuffer {
            data: vec![0u8; 1024],
            width: 16,
            height: 16,
        };
        let handle = resources.register(Box::new(cpu_buf));
        assert!(resources.acquire(handle, |_| true).is_some());

        let frame = Frame::new(handle, 16, 16, Duration::ZERO, true);
        let mut backend = ImageBackend {
            frame: Some(frame),
            handle: Some(handle),
            pending: None,
            emit_on_next_update: true,
            free_on_next_update: false,
            resources: Some(resources.clone()),
            target_resolution: None,
        };

        // First tick: emits frame, schedules free_on_next_update
        backend.update(Duration::ZERO).unwrap();
        assert!(
            resources.acquire(handle, |_| true).is_some(),
            "Buffer must remain alive on first tick for sink to upload"
        );

        // Second tick: frees CpuBuffer from ResourceManager to release RAM
        backend.update(Duration::ZERO).unwrap();
        assert!(
            resources.acquire(handle, |_| true).is_none(),
            "CpuBuffer must be freed on second tick to reclaim host RAM"
        );
        assert!(backend.handle.is_none());
    }

    #[test]
    fn test_cover_target_semantics_matches_video_scale_vectors() {
        assert_eq!(
            compute_cover_target(3840, 2160, &[(1920, 1080)]),
            Some((1920, 1080))
        );
        assert_eq!(
            compute_cover_target(3840, 2160, &[(2560, 1440)]),
            Some((2560, 1440))
        );
        assert_eq!(
            compute_cover_target(7680, 4320, &[(1920, 1080)]),
            Some((1920, 1080))
        );
        // Never upscale same-size or smaller source
        assert_eq!(compute_cover_target(3840, 2160, &[(3840, 2160)]), None);
        assert_eq!(compute_cover_target(1280, 720, &[(1920, 1080)]), None);
        // Ultrawide Cover preserves 1080p height instead of shrinking to 1920x804 (Fit)
        assert_eq!(
            compute_cover_target(4096, 1716, &[(1920, 1080)]),
            Some((2578, 1080))
        );
        // Portrait video on landscape and portrait monitors
        assert_eq!(
            compute_cover_target(2160, 3840, &[(1920, 1080)]),
            Some((1920, 3414))
        );
        assert_eq!(
            compute_cover_target(2160, 3840, &[(1080, 1920)]),
            Some((1080, 1920))
        );
        // Odd dimensions round up (never 1px below monitor) and align to even >= 2
        let odd = compute_cover_target(3841, 2161, &[(1921, 1081)]).unwrap();
        assert_eq!(odd.0 % 2, 0);
        assert_eq!(odd.1 % 2, 0);
        assert!(odd.0 >= 1921 && odd.1 >= 1081);
        assert_eq!(compute_cover_target(100, 100, &[(1, 1)]), Some((2, 2)));
        // Multi-monitor picks largest requirement
        assert_eq!(
            compute_cover_target(3840, 2160, &[(1920, 1080), (2560, 1440)]),
            Some((2560, 1440))
        );
        assert_eq!(
            compute_cover_target(3840, 2160, &[(1920, 1080), (3840, 2160)]),
            None
        );
        assert_eq!(
            compute_cover_target(3840, 2160, &[(1920, 1080), (1080, 1920)]),
            Some((3414, 1920))
        );
        // Unknown / zero / <81% savings threshold
        assert_eq!(compute_cover_target(3840, 2160, &[]), None);
        assert_eq!(
            compute_cover_target(3840, 2160, &[(0, 1080), (1920, 0)]),
            None
        );
        assert_eq!(compute_cover_target(0, 2160, &[(1920, 1080)]), None);
        assert_eq!(compute_cover_target(2048, 1152, &[(1920, 1080)]), None);

        assert_eq!(
            ImageDownscalePreference::parse("off"),
            ImageDownscalePreference::Off
        );
        assert_eq!(
            ImageDownscalePreference::parse("0"),
            ImageDownscalePreference::Off
        );
        assert_eq!(
            ImageDownscalePreference::parse("false"),
            ImageDownscalePreference::Off
        );
        assert_eq!(
            ImageDownscalePreference::parse("auto"),
            ImageDownscalePreference::Auto
        );
        assert_eq!(
            ImageDownscalePreference::parse(""),
            ImageDownscalePreference::Auto
        );
    }

    #[test]
    fn test_open_uses_display_bounds_resource_and_unknown_stays_full() {
        let dir = std::env::temp_dir().join(format!("nativis_img_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img_path = dir.join("test_4k.png");
        let img = image::RgbaImage::from_pixel(3840, 2160, image::Rgba([10, 20, 30, 255]));
        img.save(&img_path).unwrap();

        let asset = AssetPath::parse(img_path.to_str().unwrap()).unwrap();
        let clock = MediaClock::new();

        // 1. Unknown DisplayBoundsResource -> unscaled 3840x2160 (only when NATIVIS_TARGET_RESOLUTION unset)
        if std::env::var_os("NATIVIS_TARGET_RESOLUTION").is_none() {
            let res_unknown = ResourceManager::new();
            let mut backend_unknown = ImageBackend::new();
            backend_unknown.open(&asset, &clock, &res_unknown).unwrap();
            let handle = backend_unknown.handle.unwrap();
            let frame = backend_unknown.frame.as_ref().unwrap();
            assert_eq!((frame.width, frame.height), (3840, 2160));
            let mut bytes = 0;
            res_unknown.acquire(handle, |res| {
                let buf = res.as_any().downcast_ref::<CpuBuffer>().unwrap();
                bytes = buf.data.len();
                assert_eq!((buf.width, buf.height), (3840, 2160));
                true
            });
            assert_eq!(bytes, 3840 * 2160 * 4);
            backend_unknown.close();
        }

        // 2. DisplayBoundsResource(1920x1080) -> downscales 4K to 1920x1080
        let res_1080p = ResourceManager::new();
        res_1080p.set_display_bounds(DisplayBoundsResource::from_outputs(&[(1920, 1080)]).unwrap());
        let mut backend_scaled = ImageBackend::new();
        backend_scaled.open(&asset, &clock, &res_1080p).unwrap();
        let handle = backend_scaled.handle.unwrap();
        let frame = backend_scaled.frame.as_ref().unwrap();
        assert_eq!((frame.width, frame.height), (1920, 1080));
        let mut bytes = 0;
        res_1080p.acquire(handle, |res| {
            let buf = res.as_any().downcast_ref::<CpuBuffer>().unwrap();
            bytes = buf.data.len();
            assert_eq!((buf.width, buf.height), (1920, 1080));
            true
        });
        assert_eq!(bytes, 1920 * 1080 * 4);
        backend_scaled.close();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_thumbnail_generates_cover_cropped_rgba() {
        let dir = std::env::temp_dir().join(format!("nativis_img_thumb_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img_path = dir.join("thumb_src.png");
        let img = image::RgbaImage::from_pixel(1200, 1200, image::Rgba([42, 84, 126, 255]));
        img.save(&img_path).unwrap();

        let asset = AssetPath::parse(img_path.to_str().unwrap()).unwrap();
        let backend = ImageBackend::new();
        let thumb = backend.thumbnail(&asset, 384, 216).unwrap().unwrap();
        assert_eq!((thumb.width, thumb.height), (384, 216));
        assert_eq!(thumb.rgba.len(), 384 * 216 * 4);
        assert_eq!(&thumb.rgba[0..4], &[42, 84, 126, 255]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
