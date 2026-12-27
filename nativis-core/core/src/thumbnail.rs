//! Pure-Rust thumbnail data contract and shared cover-crop helpers.
//!
//! Decoding stays inside individual `MediaBackend` plugins (image, video, etc.)
//! so `nativis-core` never pulls in codec or image-library dependencies.

/// Decoded RGBA8 thumbnail buffer produced by a [`crate::contract::MediaBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumbnail {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Complete UI-ready wallpaper metadata paired with an optional pre-rendered thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WallpaperEntry {
    pub name: String,
    pub path: String,
    pub media_type: String,
    pub thumbnail: Option<Thumbnail>,
}

/// Computes `(scaled_width, scaled_height)` that covers `target_w x target_h`
/// while preserving the source aspect ratio.
pub fn cover_scale_dimensions(
    src_w: u32,
    src_h: u32,
    target_w: u32,
    target_h: u32,
) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 || target_w == 0 || target_h == 0 {
        return None;
    }
    let ratio = f64::max(
        target_w as f64 / src_w as f64,
        target_h as f64 / src_h as f64,
    );
    let sw = ((src_w as f64 * ratio).ceil() as u32).max(target_w);
    let sh = ((src_h as f64 * ratio).ceil() as u32).max(target_h);
    Some((sw, sh))
}

/// Center-crops a strided RGBA8 buffer of size `src_w x src_h` into `target_w x target_h`.
pub fn center_crop_rgba(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    target_w: u32,
    target_h: u32,
) -> Option<Thumbnail> {
    if target_w == 0 || target_h == 0 || src_w < target_w || src_h < target_h {
        return None;
    }
    let row_bytes = target_w as usize * 4;
    let src_row_bytes = src_w as usize * 4;
    if src_stride < src_row_bytes {
        return None;
    }

    let x_bytes = ((src_w - target_w) / 2) as usize * 4;
    let y_start = ((src_h - target_h) / 2) as usize;
    let needed = (y_start + target_h as usize - 1)
        .checked_mul(src_stride)?
        .checked_add(x_bytes + row_bytes)?;
    if src.len() < needed {
        return None;
    }

    let mut rgba = vec![0u8; row_bytes * target_h as usize];
    for (row, dst_row) in rgba.chunks_exact_mut(row_bytes).enumerate() {
        let start = (y_start + row) * src_stride + x_bytes;
        dst_row.copy_from_slice(&src[start..start + row_bytes]);
    }

    Some(Thumbnail {
        width: target_w,
        height: target_h,
        rgba,
    })
}

/// Scans `search_dirs` (non-recursively) and returns [`WallpaperEntry`] items supported by `backend`.
pub fn scan_dir_entries(
    backend: &dyn crate::contract::MediaBackend,
    search_dirs: &[&std::path::Path],
) -> Vec<WallpaperEntry> {
    let mut entries = Vec::new();
    for dir in search_dirs {
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            continue;
        };
        for item in read_dir.flatten() {
            let path = item.path();
            if !path.is_file() {
                continue;
            }
            let raw = path.to_string_lossy();
            let clean_path = raw
                .strip_prefix("./")
                .or_else(|| raw.strip_prefix(".\\"))
                .unwrap_or(&raw)
                .to_string();
            let Ok(asset_path) = nativis_asset::AssetPath::parse(&clean_path) else {
                continue;
            };
            if !backend.supports(&asset_path) {
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| clean_path.clone());
            entries.push(WallpaperEntry {
                name,
                path: clean_path,
                media_type: backend.media_type().to_string(),
                thumbnail: None,
            });
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_scale_preserves_cover_invariant() {
        assert_eq!(
            cover_scale_dimensions(1920, 1080, 384, 216),
            Some((384, 216))
        );
        let (sw, sh) = cover_scale_dimensions(1080, 1920, 384, 216).unwrap();
        assert!(sw >= 384 && sh >= 216);
        assert_eq!(cover_scale_dimensions(0, 1080, 384, 216), None);
    }

    #[test]
    fn center_crop_handles_strided_rgba() {
        // 4x4 RGBA with 20-byte stride (4 extra padding bytes per row)
        let mut src = vec![0u8; 4 * 20];
        for r in 0..4 {
            for c in 0..4 {
                let idx = r * 20 + c * 4;
                src[idx] = (r * 10 + c) as u8;
                src[idx + 3] = 255;
            }
        }
        let thumb = center_crop_rgba(&src, 4, 4, 20, 2, 2).unwrap();
        assert_eq!(thumb.width, 2);
        assert_eq!(thumb.height, 2);
        // Center 2x2 starts at (x=1, y=1) -> values 11, 12, 21, 22
        assert_eq!(thumb.rgba[0], 11);
        assert_eq!(thumb.rgba[4], 12);
        assert_eq!(thumb.rgba[8], 21);
        assert_eq!(thumb.rgba[12], 22);
    }
}
