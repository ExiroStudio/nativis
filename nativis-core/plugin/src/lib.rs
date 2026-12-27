//! nativis-plugin — Plugin registry and loader for media backends.
//!
//! Responsibility: Find the right `MediaBackend` for a given `AssetPath`.
//!
//! The runtime calls `registry.create_backend(&asset_path)` and receives
//! a ready-to-open backend. It never names a backend type directly.
//!
//! # Plugin registration
//!
//! Static (built-in) backends call `registry.register(factory_fn)`.
//! Dynamic (.so/.dll) backends will call the same function from their
//! `nativis_plugin_init()` C entry point.

pub mod thumbnail;

use nativis_asset::AssetPath;
use nativis_core::contract::{MediaBackend, MediaError};
use nativis_core::{Thumbnail, WallpaperEntry};
use tracing::{debug, warn};

/// A factory function that constructs a `MediaBackend` instance.
pub type BackendFactory = Box<dyn Fn() -> Box<dyn MediaBackend> + Send + Sync>;

/// A registered backend entry: factory + supported-uri predicate.
struct BackendEntry {
    name: &'static str,
    factory: BackendFactory,
}

/// Central manager for all available media backends.
///
/// The Application creates one `PluginManager` at startup, registers built-in
/// backends, then calls `open()` for each media open request.
pub struct PluginManager {
    entries: Vec<BackendEntry>,
}

impl PluginManager {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Register a media backend factory.
    ///
    /// The `factory` must return a fresh backend instance each call.
    /// `name` is used only for logging.
    pub fn register<F>(&mut self, name: &'static str, factory: F)
    where
        F: Fn() -> Box<dyn MediaBackend> + Send + Sync + 'static,
    {
        debug!("Plugin registered: {name}");
        self.entries.push(BackendEntry {
            name,
            factory: Box::new(factory),
        });
    }

    /// Find and instantiate a backend that supports the given `AssetPath`.
    ///
    /// Returns `None` if no registered backend supports the URI.
    /// The application uses this to open a media file without knowing the backend.
    pub fn open(&self, source: &AssetPath) -> Option<Box<dyn MediaBackend>> {
        for entry in &self.entries {
            // Probe using a temporary instance — supports() is cheap.
            let probe = (entry.factory)();
            if probe.supports(source) {
                debug!(
                    "Backend '{}' selected for '{}'",
                    entry.name,
                    source.raw_uri()
                );
                // Return a fresh instance (not the probe).
                return Some((entry.factory)());
            }
        }
        warn!("No backend found for '{}'", source.raw_uri());
        None
    }

    /// Instantiate one reusable backend probe per registered plugin (for batch queries like thumbnails).
    pub fn create_probes(&self) -> Vec<Box<dyn MediaBackend>> {
        self.entries.iter().map(|e| (e.factory)()).collect()
    }

    /// Generate a thumbnail for `source` using pre-created probes.
    pub fn thumbnail_with_probes(
        probes: &[Box<dyn MediaBackend>],
        source: &AssetPath,
        width: u32,
        height: u32,
    ) -> Result<Option<Thumbnail>, MediaError> {
        for probe in probes {
            if probe.supports(source) {
                return probe.thumbnail(source, width, height);
            }
        }
        Ok(None)
    }

    /// Generate a thumbnail for a single `source` via the first matching backend.
    pub fn thumbnail(
        &self,
        source: &AssetPath,
        width: u32,
        height: u32,
    ) -> Result<Option<Thumbnail>, MediaError> {
        for entry in &self.entries {
            let probe = (entry.factory)();
            if probe.supports(source) {
                return probe.thumbnail(source, width, height);
            }
        }
        Ok(None)
    }

    /// Resolve thumbnails for `paths` using disk cache + bounded parallel workers.
    pub fn resolve_thumbnails(
        &self,
        paths: &[String],
        width: u32,
        height: u32,
    ) -> Vec<Option<Thumbnail>> {
        thumbnail::resolve_thumbnails(self, paths, width, height)
    }

    /// Populate `thumbnail` on every [`WallpaperEntry`] in place.
    pub fn populate_wallpapers_thumbnails(
        &self,
        entries: &mut [WallpaperEntry],
        width: u32,
        height: u32,
    ) {
        thumbnail::populate_wallpapers_thumbnails(self, entries, width, height);
    }

    /// Default wallpaper search directories (`NATIVIS_WALLPAPER_DIR`, cwd, user data wallpapers dir).
    pub fn default_search_dirs() -> Vec<std::path::PathBuf> {
        let mut candidates = Vec::new();
        if let Ok(env_dirs) = std::env::var("NATIVIS_WALLPAPER_DIR") {
            for dir in std::env::split_paths(&env_dirs) {
                if !dir.as_os_str().is_empty() {
                    candidates.push(dir);
                }
            }
        }
        candidates.push(std::path::PathBuf::from("."));

        #[cfg(windows)]
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if !local.is_empty() {
                candidates.push(
                    std::path::Path::new(&local)
                        .join("nativis")
                        .join("wallpapers"),
                );
            }
        }
        #[cfg(not(windows))]
        {
            let data_dir = std::env::var("XDG_DATA_HOME")
                .ok()
                .filter(|s| !s.is_empty())
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
                    std::path::Path::new(&home).join(".local/share")
                });
            candidates.push(data_dir.join("nativis").join("wallpapers"));
        }

        let mut seen = std::collections::HashSet::new();
        let mut result = Vec::new();
        for dir in candidates {
            if !dir.is_dir() {
                continue;
            }
            let key = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            if seen.insert(key) {
                result.push(dir);
            }
        }
        result
    }

    /// Ask every registered plugin to discover wallpapers it supports, deduplicate, and sort.
    pub fn discover_wallpapers(&self, search_dirs: &[&std::path::Path]) -> Vec<WallpaperEntry> {
        let probes = self.create_probes();
        let mut seen = std::collections::HashSet::new();
        let mut entries = Vec::new();

        for probe in &probes {
            for entry in probe.discover_wallpapers(search_dirs) {
                let key = std::fs::canonicalize(&entry.path)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| entry.path.clone());
                if seen.insert(key) {
                    entries.push(entry);
                }
            }
        }

        entries.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.path.cmp(&b.path))
        });
        entries
    }

    /// Discover wallpapers from all registered plugins and populate their thumbnails.
    pub fn discover_wallpapers_with_thumbnails(
        &self,
        search_dirs: &[&std::path::Path],
        width: u32,
        height: u32,
    ) -> Vec<WallpaperEntry> {
        let mut entries = self.discover_wallpapers(search_dirs);
        self.populate_wallpapers_thumbnails(&mut entries, width, height);
        entries
    }

    /// Number of registered backends.
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl Default for PluginManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nativis_core::{
        clock::MediaClock,
        contract::{FrameStatus, MediaCapability},
        resource::ResourceManager,
    };
    use std::time::Duration;

    struct DummyBackend;

    impl MediaBackend for DummyBackend {
        fn name(&self) -> &'static str {
            "dummy"
        }
        fn open(
            &mut self,
            _: &AssetPath,
            _: &MediaClock,
            _: &ResourceManager,
        ) -> Result<(), MediaError> {
            Ok(())
        }
        fn update(&mut self, _: Duration) -> Result<(), MediaError> {
            Ok(())
        }
        fn current_frame(&self) -> FrameStatus {
            FrameStatus::Idle
        }
        fn capabilities(&self) -> &[MediaCapability] {
            &[]
        }
        fn media_type(&self) -> &'static str {
            "dummy"
        }
        fn supports(&self, source: &AssetPath) -> bool {
            source.extension() == "dummy"
        }
        fn discover_wallpapers(&self, search_dirs: &[&std::path::Path]) -> Vec<WallpaperEntry> {
            nativis_core::thumbnail::scan_dir_entries(self, search_dirs)
        }
        fn close(&mut self) {}
        fn thumbnail(
            &self,
            _: &AssetPath,
            width: u32,
            height: u32,
        ) -> Result<Option<Thumbnail>, MediaError> {
            Ok(Some(Thumbnail {
                width,
                height,
                rgba: vec![7; width as usize * height as usize * 4],
            }))
        }
    }

    #[test]
    fn routes_thumbnails_through_matching_probe() {
        let mut mgr = PluginManager::new();
        mgr.register("dummy", || Box::new(DummyBackend));
        let probes = mgr.create_probes();

        let hit = AssetPath::parse("sample.dummy").unwrap();
        let thumb = PluginManager::thumbnail_with_probes(&probes, &hit, 16, 9)
            .unwrap()
            .unwrap();
        assert_eq!((thumb.width, thumb.height), (16, 9));

        let miss = AssetPath::parse("sample.other").unwrap();
        assert!(PluginManager::thumbnail_with_probes(&probes, &miss, 16, 9)
            .unwrap()
            .is_none());
    }

    #[test]
    fn discovers_and_populates_wallpapers_from_plugins_without_duplicates() {
        let dir = std::env::temp_dir().join(format!("nativis_plugin_disc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("alpha.dummy"), b"a").unwrap();
        std::fs::write(dir.join("ignored.txt"), b"b").unwrap();

        let mut mgr = PluginManager::new();
        mgr.register("dummy", || Box::new(DummyBackend));
        mgr.register("dummy_dup", || Box::new(DummyBackend));

        let entries = mgr.discover_wallpapers_with_thumbnails(&[dir.as_path()], 16, 9);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "alpha.dummy");
        assert_eq!(entries[0].media_type, "dummy");
        assert_eq!(entries[0].thumbnail.as_ref().unwrap().width, 16);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
