//! Pure target-size computation for monitor-aware video downscaling (F2).
//!
//! Zero FFmpeg, GPU, or OS dependencies so all geometry invariants can be
//! unit-tested deterministically across platforms.

/// Aspect-ratio semantics matching platform renderers (`d3d11_renderer.rs` Fill / cover).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetSizeMode {
    /// Fill/Cover: scale uniformly so both width and height are >= monitor dimensions.
    /// Matches `compute_fill_uv_transform` on Windows and full-rect fill on KDE.
    Cover,
    /// Fit/Contain: scale uniformly so the frame fits inside the monitor box.
    Fit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownscaleDecisionReason {
    /// Source was downscaled to match monitor cover/fit demand.
    Downscaled,
    /// No valid monitor bounds were reported by the platform.
    UnknownDisplayBounds,
    /// Source dimensions were invalid (zero).
    InvalidSourceDimensions,
    /// Source is already <= target requirement on the constraining axis (no upscale).
    SourceFitsDisplay,
    /// Target savings are below threshold (>= 81% of source pixels / >= ~90% linear).
    BelowSavingsThreshold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetSizeDecision {
    pub width: u32,
    pub height: u32,
    pub should_downscale: bool,
    pub reason: DownscaleDecisionReason,
}

/// Skip downscale when target pixel count is >= 81% of source pixels (~90% linear scale).
/// Derived from F0 baseline: 4K Copy#2 + ShmSink memcpy costs ~2.5 ms/frame total;
/// saving <19% (<0.48 ms) does not justify ~1+ ms of CPU swscale work.
const MAX_SCALED_PIXEL_RATIO_NUM: u64 = 81;
const MAX_SCALED_PIXEL_RATIO_DEN: u64 = 100;

#[inline]
fn round_up_even(value: f64) -> u32 {
    // Subtract tiny epsilon so exact integer products (e.g. 3840 * (1440 / 2160) = 2560.0)
    // do not ceil to +1/+2 from IEEE-754 rounding noise.
    let n = (value - 1e-9).max(0.0).ceil() as u32;
    let even = n + (n & 1);
    even.max(2)
}

/// Computes target NV12 dimensions for a frame of `(src_w, src_h)` across `monitors`.
///
/// Rules:
/// - Unknown/empty `monitors` -> no downscale (returns `(src_w, src_h)`).
/// - Multi-monitor: satisfies the largest scale demand across all valid monitors.
/// - Never upscales: if required scale >= 1.0 or rounded dimensions >= source, no downscale.
/// - Output dimensions are rounded up to even integers (>= 2) for NV12 4:2:0 chroma alignment.
/// - Skips scaling when target pixel area >= 81% of source pixel area (~90% linear).
pub fn compute_target_size(
    src_w: u32,
    src_h: u32,
    monitors: &[(u32, u32)],
    mode: TargetSizeMode,
) -> TargetSizeDecision {
    if src_w == 0 || src_h == 0 {
        return TargetSizeDecision {
            width: src_w,
            height: src_h,
            should_downscale: false,
            reason: DownscaleDecisionReason::InvalidSourceDimensions,
        };
    }

    let mut max_scale: Option<f64> = None;
    for &(mw, mh) in monitors {
        if mw == 0 || mh == 0 {
            continue;
        }
        let sx = mw as f64 / src_w as f64;
        let sy = mh as f64 / src_h as f64;
        let s = match mode {
            TargetSizeMode::Cover => sx.max(sy),
            TargetSizeMode::Fit => sx.min(sy),
        };
        max_scale = Some(match max_scale {
            Some(prev) => prev.max(s),
            None => s,
        });
    }

    let Some(scale) = max_scale else {
        return TargetSizeDecision {
            width: src_w,
            height: src_h,
            should_downscale: false,
            reason: DownscaleDecisionReason::UnknownDisplayBounds,
        };
    };

    if scale >= 1.0 - 1e-9 {
        return TargetSizeDecision {
            width: src_w,
            height: src_h,
            should_downscale: false,
            reason: DownscaleDecisionReason::SourceFitsDisplay,
        };
    }

    let target_w = round_up_even(src_w as f64 * scale);
    let target_h = round_up_even(src_h as f64 * scale);

    // Never upscale either axis, even due to even-rounding on odd sources.
    if target_w >= src_w && target_h >= src_h {
        return TargetSizeDecision {
            width: src_w,
            height: src_h,
            should_downscale: false,
            reason: DownscaleDecisionReason::SourceFitsDisplay,
        };
    }
    if target_w > src_w || target_h > src_h {
        return TargetSizeDecision {
            width: src_w,
            height: src_h,
            should_downscale: false,
            reason: DownscaleDecisionReason::SourceFitsDisplay,
        };
    }

    let src_pixels = (src_w as u64) * (src_h as u64);
    let target_pixels = (target_w as u64) * (target_h as u64);
    if target_pixels * MAX_SCALED_PIXEL_RATIO_DEN >= src_pixels * MAX_SCALED_PIXEL_RATIO_NUM {
        return TargetSizeDecision {
            width: src_w,
            height: src_h,
            should_downscale: false,
            reason: DownscaleDecisionReason::BelowSavingsThreshold,
        };
    }

    TargetSizeDecision {
        width: target_w,
        height: target_h,
        should_downscale: true,
        reason: DownscaleDecisionReason::Downscaled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_k_to_1080p_and_1440p() {
        let d1080 = compute_target_size(3840, 2160, &[(1920, 1080)], TargetSizeMode::Cover);
        assert!(d1080.should_downscale);
        assert_eq!((d1080.width, d1080.height), (1920, 1080));
        assert_eq!(d1080.reason, DownscaleDecisionReason::Downscaled);

        let d1440 = compute_target_size(3840, 2160, &[(2560, 1440)], TargetSizeMode::Cover);
        assert!(d1440.should_downscale);
        assert_eq!((d1440.width, d1440.height), (2560, 1440));
        assert_eq!(d1440.reason, DownscaleDecisionReason::Downscaled);
    }

    #[test]
    fn four_k_on_four_k_and_1080p_on_four_k_never_upscale() {
        let same = compute_target_size(3840, 2160, &[(3840, 2160)], TargetSizeMode::Cover);
        assert!(!same.should_downscale);
        assert_eq!((same.width, same.height), (3840, 2160));
        assert_eq!(same.reason, DownscaleDecisionReason::SourceFitsDisplay);

        let smaller = compute_target_size(1920, 1080, &[(3840, 2160)], TargetSizeMode::Cover);
        assert!(!smaller.should_downscale);
        assert_eq!((smaller.width, smaller.height), (1920, 1080));
        assert_eq!(smaller.reason, DownscaleDecisionReason::SourceFitsDisplay);
    }

    #[test]
    fn ultrawide_cover_prevents_upscale_blur_unlike_fit() {
        // 4096x1716 on 1920x1080:
        // Cover scale = max(1920/4096, 1080/1716) = 1080/1716 -> 2578x1080 (height >= 1080!).
        // Fit would give 1920x804 which upscales vertically to 1080 under Fill!
        let cover = compute_target_size(4096, 1716, &[(1920, 1080)], TargetSizeMode::Cover);
        assert!(cover.should_downscale);
        assert_eq!((cover.width, cover.height), (2578, 1080));
        assert!(cover.width >= 1920 && cover.height >= 1080);

        let fit = compute_target_size(4096, 1716, &[(1920, 1080)], TargetSizeMode::Fit);
        assert!(fit.should_downscale);
        assert_eq!((fit.width, fit.height), (1920, 806));
        assert!(fit.width <= 1920 && fit.height <= 1080);
    }

    #[test]
    fn portrait_video_on_landscape_and_portrait_monitors() {
        // 2160x3840 portrait video on 1920x1080 landscape monitor (Cover):
        // scale = max(1920/2160, 1080/3840) = 1920/2160 -> 1920x3414
        let p_cover = compute_target_size(2160, 3840, &[(1920, 1080)], TargetSizeMode::Cover);
        assert!(p_cover.should_downscale);
        assert_eq!((p_cover.width, p_cover.height), (1920, 3414));
        assert!(p_cover.width >= 1920 && p_cover.height >= 1080);

        // 2160x3840 on 1080x1920 portrait monitor -> 1080x1920
        let p_portrait = compute_target_size(2160, 3840, &[(1080, 1920)], TargetSizeMode::Cover);
        assert!(p_portrait.should_downscale);
        assert_eq!((p_portrait.width, p_portrait.height), (1080, 1920));
    }

    #[test]
    fn odd_dimensions_round_up_to_even_and_handle_small_dims() {
        // 3841x2161 on 1921x1081 -> cover scale = 1921/3841 -> even >= 2
        let d = compute_target_size(3841, 2161, &[(1921, 1081)], TargetSizeMode::Cover);
        assert!(d.should_downscale);
        assert_eq!(d.width % 2, 0);
        assert_eq!(d.height % 2, 0);
        assert!(d.width >= 1921 && d.height >= 1081);

        // Tiny source on 2x2 monitor -> minimum 2
        let tiny = compute_target_size(100, 100, &[(1, 1)], TargetSizeMode::Cover);
        assert!(tiny.should_downscale);
        assert_eq!((tiny.width, tiny.height), (2, 2));
    }

    #[test]
    fn unknown_and_zero_inputs_do_not_downscale() {
        let empty = compute_target_size(3840, 2160, &[], TargetSizeMode::Cover);
        assert!(!empty.should_downscale);
        assert_eq!((empty.width, empty.height), (3840, 2160));
        assert_eq!(empty.reason, DownscaleDecisionReason::UnknownDisplayBounds);

        let zero_mon =
            compute_target_size(3840, 2160, &[(0, 1080), (1920, 0)], TargetSizeMode::Cover);
        assert!(!zero_mon.should_downscale);
        assert_eq!(
            zero_mon.reason,
            DownscaleDecisionReason::UnknownDisplayBounds
        );

        let zero_src = compute_target_size(0, 2160, &[(1920, 1080)], TargetSizeMode::Cover);
        assert!(!zero_src.should_downscale);
        assert_eq!(
            zero_src.reason,
            DownscaleDecisionReason::InvalidSourceDimensions
        );
    }

    #[test]
    fn multi_monitor_picks_largest_requirement() {
        // 1920x1080 + 2560x1440 -> 4K scales to 2560x1440 (not 1920x1080)
        let mixed = compute_target_size(
            3840,
            2160,
            &[(1920, 1080), (2560, 1440)],
            TargetSizeMode::Cover,
        );
        assert!(mixed.should_downscale);
        assert_eq!((mixed.width, mixed.height), (2560, 1440));

        // 1920x1080 + 3840x2160 -> 4K stays 4K
        let with_4k = compute_target_size(
            3840,
            2160,
            &[(1920, 1080), (3840, 2160)],
            TargetSizeMode::Cover,
        );
        assert!(!with_4k.should_downscale);
        assert_eq!((with_4k.width, with_4k.height), (3840, 2160));

        // 1920x1080 landscape + 1080x1920 portrait for 4K 16:9 video (Cover):
        // Portrait monitor needs scale 1920/2160 = 0.8889 -> 3414x1920 (79.0% of 4K pixels < 81%)
        let with_portrait = compute_target_size(
            3840,
            2160,
            &[(1920, 1080), (1080, 1920)],
            TargetSizeMode::Cover,
        );
        assert!(with_portrait.should_downscale);
        assert_eq!((with_portrait.width, with_portrait.height), (3414, 1920));
        assert!(with_portrait.width >= 1920 && with_portrait.height >= 1920);
    }

    #[test]
    fn skips_small_differences_above_threshold() {
        // 2048x1152 on 1920x1080 -> 93.75% linear (~87.9% pixels >= 81%) -> skip
        let small_diff = compute_target_size(2048, 1152, &[(1920, 1080)], TargetSizeMode::Cover);
        assert!(!small_diff.should_downscale);
        assert_eq!((small_diff.width, small_diff.height), (2048, 1152));
        assert_eq!(
            small_diff.reason,
            DownscaleDecisionReason::BelowSavingsThreshold
        );
    }
}
