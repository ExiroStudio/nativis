use anyhow::{Context, Result};
use nativis_asset::AssetPath;
use nativis_core::Thumbnail;
use nativis_ipc::{send_command, IpcCommand, IpcResponse};
use nativis_plugin::PluginManager;
use slint::{Model, ModelRc, VecModel};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;
use tracing::{info, warn};

slint::include_modules!();

const THUMB_WIDTH: u32 = 384;
const THUMB_HEIGHT: u32 = 216;
const THUMB_CACHE_MAGIC: &[u8; 4] = b"NTH1";

pub fn run_ui(plugin_manager: Arc<PluginManager>) -> Result<()> {
    info!("Starting Nativis UI...");

    let app = AppWindow::new().context("failed to create UI window")?;

    app.on_apply_wallpaper(move |target_path| {
        info!("UI requested to apply wallpaper: {}", target_path);
        let path_str = target_path.to_string();

        let cmd = IpcCommand::SetWallpaper {
            uri: path_str.clone(),
            monitor: None,
            scaling: None,
        };
        match send_command(&cmd) {
            Ok(IpcResponse::Ok { message }) => {
                info!("Daemon applied wallpaper: {}", message);
            }
            Ok(IpcResponse::Error { message }) => {
                warn!("Daemon reported error applying wallpaper: {}", message);
            }
            Ok(other) => {
                info!("Daemon response: {:?}", other);
            }
            Err(e) => {
                warn!(
                    "Could not reach daemon via IPC ({}). Engine may be offline.",
                    e
                );
            }
        }
    });
    load_thumbnails(&app, plugin_manager);
    app.run()
        .context("UI event loop has stopped due to an error.")?;
    Ok(())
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

fn thumbnail_cache_path(cache_dir: &Path, raw_path: &str) -> Option<PathBuf> {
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
        THUMB_WIDTH,
        THUMB_HEIGHT,
        meta.len(),
        modified_ns
    );
    Some(cache_dir.join(format!("{:016x}.nth", fnv1a_64(key.as_bytes()))))
}

fn read_cached_thumbnail(cache_path: &Path) -> Option<Thumbnail> {
    let bytes = std::fs::read(cache_path).ok()?;
    if bytes.len() < 12 || &bytes[0..4] != THUMB_CACHE_MAGIC {
        return None;
    }
    let width = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
    let height = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    if width != THUMB_WIDTH || height != THUMB_HEIGHT {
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

fn apply_thumbnail_to_ui(weak: &slint::Weak<AppWindow>, index: usize, thumb: Thumbnail) {
    let _ = weak.upgrade_in_event_loop(move |app| {
        let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
            &thumb.rgba,
            thumb.width,
            thumb.height,
        );
        let model = app.get_wallpapers();
        if let Some(mut row) = model.row_data(index) {
            row.thumbnail = slint::Image::from_rgba8(buffer);
            model.set_row_data(index, row);
        }
    });
}

fn load_thumbnails(app: &AppWindow, plugin_manager: Arc<PluginManager>) {
    let items: Vec<WallpaperData> = app.get_wallpapers().iter().collect();
    let paths: Vec<String> = items.iter().map(|w| w.path.to_string()).collect();
    app.set_wallpapers(ModelRc::new(VecModel::from(items)));

    let weak = app.as_weak();
    std::thread::spawn(move || {
        let cache_dir = thumbnail_cache_dir();
        let mut misses = Vec::new();

        for (i, raw_path) in paths.into_iter().enumerate() {
            let cache_path = thumbnail_cache_path(&cache_dir, &raw_path);
            if let Some(ref cp) = cache_path {
                if let Some(thumb) = read_cached_thumbnail(cp) {
                    apply_thumbnail_to_ui(&weak, i, thumb);
                    continue;
                }
            }
            misses.push((i, raw_path, cache_path));
        }

        if misses.is_empty() {
            return;
        }

        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 4))
            .unwrap_or(2)
            .min(misses.len());
        let queue = Arc::new(Mutex::new(misses.into_iter()));

        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let queue = Arc::clone(&queue);
            let plugin_manager = Arc::clone(&plugin_manager);
            let weak = weak.clone();
            handles.push(std::thread::spawn(move || {
                let probes = plugin_manager.create_probes();
                loop {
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
                    let thumb = match PluginManager::thumbnail_with_probes(
                        &probes,
                        &asset_path,
                        THUMB_WIDTH,
                        THUMB_HEIGHT,
                    ) {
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
                    apply_thumbnail_to_ui(&weak, i, thumb);
                }
            }));
        }
        for handle in handles {
            let _ = handle.join();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_cache_round_trip_and_rejects_corrupt() {
        let dir =
            std::env::temp_dir().join(format!("nativis_ui_thumb_cache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let src_file = dir.join("wall.bin");
        std::fs::write(&src_file, b"hello").unwrap();

        let cp = thumbnail_cache_path(&dir, src_file.to_str().unwrap()).unwrap();
        assert!(read_cached_thumbnail(&cp).is_none());

        let thumb = Thumbnail {
            width: THUMB_WIDTH,
            height: THUMB_HEIGHT,
            rgba: vec![99u8; THUMB_WIDTH as usize * THUMB_HEIGHT as usize * 4],
        };
        write_cached_thumbnail(&cp, &thumb);

        let loaded = read_cached_thumbnail(&cp).unwrap();
        assert_eq!(loaded, thumb);

        // Corrupt cache entry should be ignored cleanly
        std::fs::write(&cp, b"NTH1bad").unwrap();
        assert!(read_cached_thumbnail(&cp).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
