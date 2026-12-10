use crate::contract::ResourceHandle;
use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A media resource, such as a CpuBuffer, Dmabuf, or GPU Texture.
/// Implementations must support downcasting via `Any`.
pub trait Resource: Any + Send + Sync {
    fn as_any(&self) -> &dyn Any;
}

/// A CPU-backed RGBA pixel buffer.
pub struct CpuBuffer {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl Resource for CpuBuffer {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Format piksel untuk buffer planar. Menambah varian di masa depan (P010, dst.)
/// tidak mengubah signature fungsi manapun — hanya menambah satu match arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PixelFormat {
    Nv12,
    // P010 ditambahkan di sini nanti, tanpa ubah struct manapun
}

/// Satu plane data mentah + stride SEBENARNYA (bukan diasumsikan width*N).
#[derive(Clone)]
pub struct PlaneDesc {
    pub data: Arc<[u8]>,
    pub stride: u32,
}

/// Buffer CPU multi-plane (video). Setara CpuBuffer tapi generik jumlah plane.
pub struct PlanarBuffer {
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    pub planes: Vec<PlaneDesc>, // NV12 = 2 elemen: [Y, UV]
}

impl Resource for PlanarBuffer {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// An opaque platform/host GPU device context descriptor (e.g. ID3D11Device* on Windows).
/// Shared by the platform sink with hardware decoders for zero-copy GPU paths (D6).
/// Completely POD and neutral: core does not know graphics API types (D1.3, D3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuDeviceResource {
    pub device_ptr: usize,
    pub device_context_ptr: usize,
    pub generation: u64,
}

impl Resource for GpuDeviceResource {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// An opaque GPU-backed texture resource (D3D11 on Windows, DMA-BUF on Linux).
/// Completely neutral across platforms and graphics APIs (D1.3, D3).
pub struct GpuTextureResource {
    pub texture_ptr: usize,
    pub subresource_index: u32,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub generation: u64,
    pub keeper: Option<Arc<dyn Any + Send + Sync>>,
}

impl Resource for GpuTextureResource {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Maximum number of distinct display outputs stored in `DisplayBoundsResource`.
pub const MAX_DISPLAY_OUTPUTS: usize = 16;

/// POD dimensions (in physical pixels) of a single active display output.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DisplayOutputSize {
    pub width: u32,
    pub height: u32,
}

/// POD descriptor of known physical display monitor bounds (D1.3, D3).
/// Published by the host/platform before opening media backends.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayBoundsResource {
    pub max_width: u32,
    pub max_height: u32,
    pub output_count: u32,
    pub outputs: [DisplayOutputSize; MAX_DISPLAY_OUTPUTS],
}

impl DisplayBoundsResource {
    /// Construct from a slice of `(width, height)` pairs in physical pixels.
    /// Returns `None` if no valid positive output dimensions are present (unknown bounds).
    pub fn from_outputs(raw_outputs: &[(u32, u32)]) -> Option<Self> {
        let mut outputs = [DisplayOutputSize::default(); MAX_DISPLAY_OUTPUTS];
        let mut count = 0usize;
        let mut max_width = 0u32;
        let mut max_height = 0u32;

        for &(w, h) in raw_outputs {
            if w == 0 || h == 0 {
                continue;
            }
            max_width = max_width.max(w);
            max_height = max_height.max(h);
            let item = DisplayOutputSize {
                width: w,
                height: h,
            };
            if !outputs[..count].contains(&item) && count < MAX_DISPLAY_OUTPUTS {
                outputs[count] = item;
                count += 1;
            }
        }

        if count == 0 {
            return None;
        }

        Some(Self {
            max_width,
            max_height,
            output_count: count as u32,
            outputs,
        })
    }

    /// Active output dimensions slice.
    pub fn outputs(&self) -> &[DisplayOutputSize] {
        let len = (self.output_count as usize).min(MAX_DISPLAY_OUTPUTS);
        &self.outputs[..len]
    }
}

impl Resource for DisplayBoundsResource {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Central registry for media resources.
/// Shared between MediaBackends (producers) and FrameSinks (consumers).
#[derive(Clone, Default)]
pub struct ResourceManager {
    resources: Arc<Mutex<HashMap<ResourceHandle, Box<dyn Resource>>>>,
    next_id: Arc<Mutex<u64>>,
    bounds_updated_at: Arc<Mutex<Option<std::time::Instant>>>,
}

impl ResourceManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a new resource and get an opaque handle.
    pub fn register(&self, resource: Box<dyn Resource>) -> ResourceHandle {
        let mut id_lock = self.next_id.lock().unwrap();
        let id = *id_lock;
        *id_lock += 1;

        let handle = ResourceHandle(id);
        self.resources.lock().unwrap().insert(handle, resource);
        handle
    }

    /// Retrieve a reference to a resource.
    /// The consumer can downcast it via `as_any().downcast_ref::<T>()`.
    pub fn acquire<F, R>(&self, handle: ResourceHandle, f: F) -> Option<R>
    where
        F: FnOnce(&dyn Resource) -> R,
    {
        let lock = self.resources.lock().unwrap();
        lock.get(&handle).map(|res| f(res.as_ref()))
    }

    /// Unregister and free a resource.
    pub fn free(&self, handle: ResourceHandle) {
        let removed = self.resources.lock().unwrap().remove(&handle);
        drop(removed);
        crate::frame_trace::record_release(handle.0);
    }

    /// Reserved handle for the platform host GPU device descriptor.
    pub const GPU_DEVICE_HANDLE: ResourceHandle = ResourceHandle(u64::MAX);

    /// Reserved handle for physical display bounds published by the host.
    pub const DISPLAY_BOUNDS_HANDLE: ResourceHandle = ResourceHandle(u64::MAX - 1);

    /// Publish the platform GPU device descriptor (e.g. ID3D11Device on Windows).
    pub fn set_gpu_device(&self, device: GpuDeviceResource) {
        self.resources
            .lock()
            .unwrap()
            .insert(Self::GPU_DEVICE_HANDLE, Box::new(device));
    }

    /// Retrieve the current platform GPU device descriptor, if registered.
    pub fn gpu_device(&self) -> Option<GpuDeviceResource> {
        let lock = self.resources.lock().unwrap();
        lock.get(&Self::GPU_DEVICE_HANDLE)
            .and_then(|r| r.as_any().downcast_ref::<GpuDeviceResource>())
            .copied()
    }

    /// Publish physical display bounds for downstream media backends.
    pub fn set_display_bounds(&self, bounds: DisplayBoundsResource) {
        self.resources
            .lock()
            .unwrap()
            .insert(Self::DISPLAY_BOUNDS_HANDLE, Box::new(bounds));
        *self.bounds_updated_at.lock().unwrap() = Some(std::time::Instant::now());
    }

    /// Remove registered display bounds (e.g. when display size becomes unknown).
    pub fn clear_display_bounds(&self) {
        let removed = self
            .resources
            .lock()
            .unwrap()
            .remove(&Self::DISPLAY_BOUNDS_HANDLE);
        *self.bounds_updated_at.lock().unwrap() = None;
        drop(removed);
    }

    /// Retrieve the physical display bounds, if known.
    pub fn display_bounds(&self) -> Option<DisplayBoundsResource> {
        let lock = self.resources.lock().unwrap();
        lock.get(&Self::DISPLAY_BOUNDS_HANDLE)
            .and_then(|r| r.as_any().downcast_ref::<DisplayBoundsResource>())
            .copied()
    }

    /// Elapsed time since `set_display_bounds` was last called (bounds are captured at startup).
    pub fn display_bounds_age(&self) -> Option<std::time::Duration> {
        self.bounds_updated_at.lock().unwrap().map(|t| t.elapsed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_bounds_from_outputs_rejects_empty_and_zero() {
        assert!(DisplayBoundsResource::from_outputs(&[]).is_none());
        assert!(DisplayBoundsResource::from_outputs(&[(0, 1080), (1920, 0)]).is_none());
    }

    #[test]
    fn display_bounds_tracks_max_and_deduplicates_outputs() {
        let bounds =
            DisplayBoundsResource::from_outputs(&[(1920, 1080), (2560, 1440), (1920, 1080)])
                .expect("valid bounds");
        assert_eq!(bounds.max_width, 2560);
        assert_eq!(bounds.max_height, 1440);
        assert_eq!(bounds.outputs().len(), 2);
        assert_eq!(
            bounds.outputs()[0],
            DisplayOutputSize {
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(
            bounds.outputs()[1],
            DisplayOutputSize {
                width: 2560,
                height: 1440
            }
        );
    }

    #[test]
    fn resource_manager_display_bounds_lifecycle() {
        let rm = ResourceManager::new();
        assert!(rm.display_bounds().is_none());
        assert!(rm.display_bounds_age().is_none());

        let bounds = DisplayBoundsResource::from_outputs(&[(1920, 1080)]).unwrap();
        rm.set_display_bounds(bounds);
        assert_eq!(rm.display_bounds(), Some(bounds));
        assert!(rm.display_bounds_age().is_some());

        rm.clear_display_bounds();
        assert!(rm.display_bounds().is_none());
        assert!(rm.display_bounds_age().is_none());
    }
}
