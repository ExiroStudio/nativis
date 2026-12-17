use crate::throttler::Throttler;
use anyhow::Result;
use nativis_core::contract::{Frame, FrameSink, MediaError};
use nativis_core::resource::ResourceManager;
use std::sync::Arc;

#[cfg(windows)]
use anyhow::Context;
#[cfg(windows)]
use nativis_core::resource::{CpuBuffer, PlanarBuffer};
#[cfg(windows)]
use parking_lot::Mutex;
#[cfg(windows)]
use tracing::warn;

#[cfg(windows)]
use crate::d3d11_renderer::D3D11Renderer;

/// GPU-backed Direct3D 11 texture resource for Windows platform.
/// Aliased to neutral GpuTextureResource in core (D1.3, D4).
pub type D3D11TextureResource = nativis_core::resource::GpuTextureResource;

pub struct WindowsDirectSink {
    pub wallpaper_hwnd: Arc<std::sync::atomic::AtomicIsize>,
    #[cfg(windows)]
    renderer: Arc<Mutex<Option<D3D11Renderer>>>,
    #[cfg(windows)]
    throttler: Arc<Throttler>,
    resources: ResourceManager,
    #[cfg(windows)]
    trace_frame_counter: u64,
    #[cfg(windows)]
    trace_adapter_emitted: bool,
}

impl WindowsDirectSink {
    pub fn new(
        wallpaper_hwnd: isize,
        _width: u32,
        _height: u32,
        _throttler: Arc<Throttler>,
        resources: ResourceManager,
    ) -> Result<Self> {
        let hwnd_atomic = Arc::new(std::sync::atomic::AtomicIsize::new(wallpaper_hwnd));
        #[cfg(windows)]
        let renderer = {
            if wallpaper_hwnd != 0 {
                let hwnd = windows::Win32::Foundation::HWND(wallpaper_hwnd as *mut _);
                let r = D3D11Renderer::new(hwnd, _width, _height)
                    .context("Failed to initialize Direct3D 11 renderer")?;
                Arc::new(Mutex::new(Some(r)))
            } else {
                Arc::new(Mutex::new(None))
            }
        };

        Ok(Self {
            wallpaper_hwnd: hwnd_atomic,
            #[cfg(windows)]
            renderer,
            #[cfg(windows)]
            throttler: _throttler,
            resources,
            #[cfg(windows)]
            trace_frame_counter: 0,
            #[cfg(windows)]
            trace_adapter_emitted: false,
        })
    }

    pub fn with_shared(
        wallpaper_hwnd: Arc<std::sync::atomic::AtomicIsize>,
        #[cfg(windows)] renderer: Arc<Mutex<Option<D3D11Renderer>>>,
        _throttler: Arc<Throttler>,
        resources: ResourceManager,
    ) -> Self {
        Self {
            wallpaper_hwnd,
            #[cfg(windows)]
            renderer,
            #[cfg(windows)]
            throttler: _throttler,
            resources,
            #[cfg(windows)]
            trace_frame_counter: 0,
            #[cfg(windows)]
            trace_adapter_emitted: false,
        }
    }
}

impl Drop for WindowsDirectSink {
    fn drop(&mut self) {
        #[cfg(windows)]
        let _ = self.renderer.lock().take();
    }
}

#[cfg(windows)]
fn query_windows_process_mem() -> nativis_core::frame_trace::OsMemSample {
    use windows::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        PROCESS_MEMORY_COUNTERS_EX2,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut sample = nativis_core::frame_trace::OsMemSample::default();
    unsafe {
        let proc_handle = GetCurrentProcess();
        let mut ex2 = PROCESS_MEMORY_COUNTERS_EX2 {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32,
            ..Default::default()
        };
        if GetProcessMemoryInfo(
            proc_handle,
            (&mut ex2 as *mut PROCESS_MEMORY_COUNTERS_EX2).cast::<PROCESS_MEMORY_COUNTERS>(),
            ex2.cb,
        )
        .is_ok()
        {
            sample.working_set_bytes = Some(ex2.WorkingSetSize as u64);
            sample.private_bytes = Some(ex2.PrivateUsage as u64);
            if ex2.PrivateWorkingSetSize > 0 {
                sample.private_ws_bytes = Some(ex2.PrivateWorkingSetSize as u64);
            } else {
                static EX2_ZERO_LOGGED: std::sync::Once = std::sync::Once::new();
                EX2_ZERO_LOGGED.call_once(|| {
                    tracing::info!(
                        "GetProcessMemoryInfo(EX2) returned PrivateWorkingSetSize=0 (expected on Windows builds before 22621.2361 / Sept 2023 CU); leaving os_private_ws_bytes empty"
                    );
                });
            }
            return sample;
        }

        let mut ex = PROCESS_MEMORY_COUNTERS_EX {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        if GetProcessMemoryInfo(
            proc_handle,
            (&mut ex as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            ex.cb,
        )
        .is_ok()
        {
            sample.working_set_bytes = Some(ex.WorkingSetSize as u64);
            sample.private_bytes = Some(ex.PrivateUsage as u64);
        }
    }
    sample
}

impl FrameSink for WindowsDirectSink {
    fn submit(&mut self, frame: Frame) -> Result<(), MediaError> {
        #[cfg(windows)]
        {
            if self.throttler.is_paused() {
                // Batch 2 / C2 fix: do NOT block conductor thread in a sleep loop.
                // Return Ok(()) immediately so conductor stays responsive to IPC commands (SetWallpaper/Stop).
                // Conductor is notified via PlatformEvent::Pause and suspends at 0.00% CPU.
                // Upon resume, PlatformEvent::Resume / Redraw triggers re-presentation of last_frame.
                return Ok(());
            }

            let trace_on = nativis_core::frame_trace::is_enabled();
            let t_submit_ticks = if trace_on {
                nativis_core::frame_trace::now_ticks()
            } else {
                0
            };

            let mut renderer_guard = self.renderer.lock();
            let renderer = match renderer_guard.as_mut() {
                Some(r) => r,
                None => {
                    return Err(MediaError::GpuUpload(
                        "D3D11 Renderer not initialized".into(),
                    ))
                }
            };

            if trace_on && !self.trace_adapter_emitted {
                renderer.emit_trace_adapter_info();
                self.trace_adapter_emitted = true;
            }

            // 1. Adjust all per-monitor swapchain buffers if any monitor window changed size
            if let Err(e) = renderer.sync_output_sizes() {
                warn!("D3D11 sync_output_sizes error: {}", e);
            }

            // 2. Acquire frame resource and render
            let success = self.resources.acquire(frame.resource, |res| {
                // Zero-Copy Direct3D 11 VRAM Texture Path
                if let Some(gpu) = res.as_any().downcast_ref::<D3D11TextureResource>() {
                    if gpu.generation != 0 && gpu.generation != renderer.generation() {
                        warn!(
                            "Skipping stale zero-copy D3D11 frame (frame_gen={} != renderer_gen={})",
                            gpu.generation,
                            renderer.generation()
                        );
                        return false;
                    }
                    let ptr = gpu.texture_ptr as *mut std::ffi::c_void;
                    if ptr.is_null() {
                        return false;
                    }
                    let tex: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D =
                        unsafe { std::mem::transmute(&ptr) };
                    if let Err(e) = renderer.draw_d3d11_texture(
                        tex,
                        gpu.subresource_index,
                        gpu.width,
                        gpu.height,
                    ) {
                        warn!("D3D11 draw_d3d11_texture error: {}", e);
                        return false;
                    }
                    true
                }
                // NV12 Multi-plane Video path
                else if let Some(planar) = res.as_any().downcast_ref::<PlanarBuffer>() {
                    if planar.planes.len() < 2 {
                        return false;
                    }

                    let y_plane = &planar.planes[0];
                    let uv_plane = &planar.planes[1];

                    let y_w = planar.width;
                    let y_h = planar.height;
                    let uv_w = planar.width.div_ceil(2);
                    let uv_h = planar.height.div_ceil(2);

                    if let Err(e) = renderer.draw_nv12(
                        &y_plane.data,
                        y_plane.stride,
                        y_w,
                        y_h,
                        &uv_plane.data,
                        uv_plane.stride,
                        uv_w,
                        uv_h,
                    ) {
                        warn!("D3D11 draw_nv12 error: {}", e);
                        return false;
                    }
                    true
                }
                // RGBA Static Image / Fallback path
                else if let Some(cpu) = res.as_any().downcast_ref::<CpuBuffer>() {
                    if let Err(e) = renderer.draw_rgba(&cpu.data, cpu.width, cpu.height) {
                        warn!("D3D11 draw_rgba error: {}", e);
                        return false;
                    }
                    true
                } else {
                    warn!("Unknown frame resource type in WindowsDirectSink");
                    false
                }
            });

            match success {
                Some(true) => {
                    if let Err(e) = renderer.present_frame(true) {
                        warn!("D3D11 present error: {}", e);
                    }
                    if trace_on {
                        let t_present_ticks = nativis_core::frame_trace::now_ticks();
                        if self.throttler.take_pending_resume_trace() {
                            nativis_core::frame_trace::record_comment(format!(
                                "first_present_after_resume t={t_present_ticks}"
                            ));
                        }
                        let os_sample = if nativis_core::frame_trace::should_sample_os(
                            self.trace_frame_counter,
                        ) {
                            let mut os = query_windows_process_mem();
                            let (local, nonlocal) = renderer.query_dxgi_memory_usage();
                            os.gpu_local_bytes = local;
                            os.gpu_nonlocal_bytes = nonlocal;
                            Some(os)
                        } else {
                            None
                        };
                        self.trace_frame_counter = self.trace_frame_counter.wrapping_add(1);
                        nativis_core::frame_trace::record_sink(
                            nativis_core::frame_trace::SinkTraceData {
                                resource_id: frame.resource.0,
                                t_submit_ticks,
                                t_present_ticks: Some(t_present_ticks),
                                sink_upload_bytes: renderer.upload_bytes(),
                                renderer_live_bytes: renderer.renderer_live_bytes(),
                                os_sample,
                            },
                        );
                    }
                    Ok(())
                }
                // Resource known but drawing failed: keep reporting the real error.
                Some(false) => Err(MediaError::GpuUpload(
                    "Failed to render frame to D3D11 swapchain".into(),
                )),
                // Resource already freed (e.g. image CpuBuffer released after the first frame):
                // redraw from the renderer's persistent texture instead of failing silently.
                None => {
                    let res = renderer.re_present_last_frame().map_err(|e| {
                        MediaError::GpuUpload(format!(
                            "Re-present from persistent texture failed: {}",
                            e
                        ))
                    });
                    if res.is_ok() && trace_on && self.throttler.take_pending_resume_trace() {
                        nativis_core::frame_trace::record_comment(format!(
                            "first_present_after_resume t={}",
                            nativis_core::frame_trace::now_ticks()
                        ));
                    }
                    res
                }
            }
        }
        #[cfg(not(windows))]
        {
            let _ = frame;
            let _ = &self.resources;
            Ok(())
        }
    }

    fn capabilities(&self) -> nativis_core::contract::SinkCapabilities {
        nativis_core::contract::SinkCapabilities {
            accepted_kinds: vec![
                nativis_protocol::NATIVIS_SURFACE_KIND_D3D11_SHARED,
                nativis_protocol::NATIVIS_SURFACE_KIND_CPU_PLANAR,
                nativis_protocol::NATIVIS_SURFACE_KIND_CPU_BUFFER,
            ],
            accepted_formats: vec![
                nativis_protocol::NATIVIS_FORMAT_NV12,
                nativis_protocol::NATIVIS_FORMAT_RGBA8888,
            ],
        }
    }
}
