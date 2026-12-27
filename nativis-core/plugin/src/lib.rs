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
        fn supports(&self, source: &AssetPath) -> bool {
            source.extension() == "dummy"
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
}
