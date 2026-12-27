//! Core plugin thumbnail resolution, bounded parallel worker execution, and disk caching.

use crate::PluginManager;
use nativis_asset::AssetPath;
use nativis_core::{Thumbnail, WallpaperEntry};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;
use tracing::warn;

pub const DEFAULT_THUMB_WIDTH: u32 = 384;
pub const DEFAULT_THUMB_HEIGHT: u32 = 216;
const THUMB_CACHE_MAGIC: &[u8; 4] = b"NTH1";

/// Resolves thumbnails for `paths` using disk cache hits first and a bounded worker pool for misses.
pub fn resolve_thumbnails(
    manager: &PluginManager,
    paths: &[String],
    width: u32,
    height: u32,
) -> Vec<Option<Thumbnail>> {
    let mut results = vec![None; paths.len()];
    let cache_dir = thumbnail_cache_dir();
    let mut misses = Vec::new();

    for (i, raw_path) in paths.iter().enumerate() {
        let cache_path = thumbnail_cache_path(&cache_dir, raw_path, width, height);
        if let Some(ref cp) = cache_path {
            if let Some(thumb) = read_cached_thumbnail(cp, width, height) {
                results[i] = Some(thumb);
                continue;
            }
        }
        misses.push((i, raw_path.clone(), cache_path));
    }

    if misses.is_empty() {
        return results;
    }

    let worker_count = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4))
        .unwrap_or(2)
        .min(misses.len());
    let queue = Arc::new(Mutex::new(misses.into_iter()));
    let generated = Arc::new(Mutex::new(Vec::<(usize, Thumbnail)>::new()));
    let probes_list: Vec<_> = (0..worker_count).map(|_| manager.create_probes()).collect();

    std::thread::scope(|scope| {
        for probes in probes_list {
            let queue = Arc::clone(&queue);
            let generated = Arc::clone(&generated);
            scope.spawn(move || loop {
                let next = { queue.lock().unwrap().next() };
                let Some((i, raw_path, cache_path)) = next else {
                    break;
                };
                let asset_path = match AssetPath::parse(&raw_path) {
                    Ok(p) => p,
                    Err(e) => {
                        warn!("thumbnail path {} invalid: {}", raw_path, e);
                        continue;
                    }
                };
                let thumb =
                    match PluginManager::thumbnail_with_probes(&probes, &asset_path, width, height)
                    {
                        Ok(Some(t)) => t,
                        Ok(None) => continue,
                        Err(e) => {
                            warn!("thumbnail {} gagal: {}", raw_path, e);
                            continue;
                        }
                    };
                if let Some(ref cp) = cache_path {
                    write_cached_thumbnail(cp, &thumb);
                }
                generated.lock().unwrap().push((i, thumb));
            });
        }
    });

    for (i, thumb) in Arc::try_unwrap(generated)
        .expect("thumbnail workers joined")
        .into_inner()
        .unwrap()
    {
        results[i] = Some(thumb);
    }

    results
}

/// Populates `thumbnail` fields on a slice of [`WallpaperEntry`] items in place.
pub fn populate_wallpapers_thumbnails(
    manager: &PluginManager,
    entries: &mut [WallpaperEntry],
    width: u32,
    height: u32,
) {
    let paths: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
    let thumbs = resolve_thumbnails(manager, &paths, width, height);
    for (entry, thumb) in entries.iter_mut().zip(thumbs) {
        entry.thumbnail = thumb;
    }
}

fn thumbnail_cache_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if !local.is_empty() {
                return Path::new(&local)
                    .join("nativis")
                    .join("cache")
                    .join("thumbnails");
            }
        }
        std::env::temp_dir().join("nativis").join("thumbnails")
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
            if !xdg.is_empty() {
                return Path::new(&xdg).join("nativis").join("thumbnails");
            }
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        Path::new(&home)
            .join(".cache")
            .join("nativis")
            .join("thumbnails")
    }
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn thumbnail_cache_path(
    cache_dir: &Path,
    raw_path: &str,
    width: u32,
    height: u32,
) -> Option<PathBuf> {
    let meta = std::fs::metadata(raw_path).ok()?;
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let canonical = std::fs::canonicalize(raw_path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| raw_path.to_string());
    let key = format!(
        "{}|{}x{}|{}|{}",
        canonical,
        width,
        height,
        meta.len(),
        modified_ns
    );
    Some(cache_dir.join(format!("{:016x}.nth", fnv1a_64(key.as_bytes()))))
}

fn read_cached_thumbnail(cache_path: &Path, expected_w: u32, expected_h: u32) -> Option<Thumbnail> {
    let bytes = std::fs::read(cache_path).ok()?;
    if bytes.len() < 12 || &bytes[0..4] != THUMB_CACHE_MAGIC {
        return None;
    }
    let width = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let height = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    if width != expected_w || height != expected_h {
        return None;
    }
    let expected_len = 12 + (width as usize * height as usize * 4);
    if bytes.len() != expected_len {
        return None;
    }
    Some(Thumbnail {
        width,
        height,
        rgba: bytes[12..].to_vec(),
    })
}

fn write_cached_thumbnail(cache_path: &Path, thumb: &Thumbnail) {
    let Some(parent) = cache_path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let mut buf = Vec::with_capacity(12 + thumb.rgba.len());
    buf.extend_from_slice(THUMB_CACHE_MAGIC);
    buf.extend_from_slice(&thumb.width.to_le_bytes());
    buf.extend_from_slice(&thumb.height.to_le_bytes());
    buf.extend_from_slice(&thumb.rgba);

    let tmp_path = cache_path.with_extension(format!("tmp.{}", std::process::id()));
    if std::fs::write(&tmp_path, &buf).is_ok() {
        let _ = std::fs::rename(&tmp_path, cache_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_cache_round_trip_and_rejects_corrupt() {
        let dir =
            std::env::temp_dir().join(format!("nativis_plugin_thumb_cache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let src_file = dir.join("wall.bin");
        std::fs::write(&src_file, b"hello").unwrap();

        let cp = thumbnail_cache_path(
            &dir,
            src_file.to_str().unwrap(),
            DEFAULT_THUMB_WIDTH,
            DEFAULT_THUMB_HEIGHT,
        )
        .unwrap();
        assert!(read_cached_thumbnail(&cp, DEFAULT_THUMB_WIDTH, DEFAULT_THUMB_HEIGHT).is_none());

        let thumb = Thumbnail {
            width: DEFAULT_THUMB_WIDTH,
            height: DEFAULT_THUMB_HEIGHT,
            rgba: vec![99u8; DEFAULT_THUMB_WIDTH as usize * DEFAULT_THUMB_HEIGHT as usize * 4],
        };
        write_cached_thumbnail(&cp, &thumb);

        let loaded = read_cached_thumbnail(&cp, DEFAULT_THUMB_WIDTH, DEFAULT_THUMB_HEIGHT).unwrap();
        assert_eq!(loaded, thumb);

        std::fs::write(&cp, b"NTH1bad").unwrap();
        assert!(read_cached_thumbnail(&cp, DEFAULT_THUMB_WIDTH, DEFAULT_THUMB_HEIGHT).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
