#![allow(clippy::not_unsafe_ptr_arg_deref)]

use nativis_protocol::{NativisAttachment, NativisFrameHeader, NATIVIS_ATTACHMENT_USAGE_COLOR};
use nativis_transport_shm::{ShmSurface, SurfaceOps};
use std::os::raw::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const NATIVIS_FRAME_VIEW_ABI_VERSION: u32 = 1;
pub const NATIVIS_MAX_PLANES: usize = 4;

pub const NATIVIS_FRAME_STATUS_READY: u32 = 1;
pub const NATIVIS_FRAME_STATUS_NOT_READY: u32 = 2;
pub const NATIVIS_FRAME_STATUS_UNSUPPORTED_FORMAT: u32 = 3;
pub const NATIVIS_FRAME_STATUS_INVALID_ARGS: u32 = 4;

/// Bounded wait for a writer's seqlock odd window (~12.4 MB 4K NV12 copy takes ~0.6–1.5 ms).
const MAX_SEQLOCK_RETRY: Duration = Duration::from_millis(2);
const MAX_SEQLOCK_SPINS: u32 = 64;
const MAX_ATTACHMENT_SLOTS: usize = 8;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NativisPlaneView {
    pub data: *const u8,
    pub len: usize,
    pub stride: u32,
    pub width: u32,
    pub height: u32,
    pub _pad: u32,
}

impl Default for NativisPlaneView {
    fn default() -> Self {
        Self {
            data: ptr::null(),
            len: 0,
            stride: 0,
            width: 0,
            height: 0,
            _pad: 0,
        }
    }
}

/// Versioned POD snapshot returned atomically by `nativis_acquire_frame`.
///
/// All fields (`format`, `width`, `height`, `frame_id`, `epoch`, and every plane's
/// `data`/`len`/`stride`/`width`/`height`) originate from a single validated seqlock
/// snapshot and remain pinned until `nativis_end_frame`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct NativisFrameView {
    pub struct_size: u32,
    pub abi_version: u32,
    pub status: u32,
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub frame_id: u64,
    pub epoch: u64,
    pub plane_count: u32,
    pub _reserved: u32,
    pub planes: [NativisPlaneView; NATIVIS_MAX_PLANES],
}

impl NativisFrameView {
    pub fn empty() -> Self {
        Self {
            struct_size: std::mem::size_of::<Self>() as u32,
            abi_version: NATIVIS_FRAME_VIEW_ABI_VERSION,
            status: NATIVIS_FRAME_STATUS_NOT_READY,
            format: 0,
            width: 0,
            height: 0,
            frame_id: 0,
            epoch: 0,
            plane_count: 0,
            _reserved: 0,
            planes: [NativisPlaneView::default(); NATIVIS_MAX_PLANES],
        }
    }
}

#[no_mangle]
pub extern "C" fn nativis_version() -> u32 {
    nativis_protocol::NATIVIS_VERSION
}

struct SurfaceSession {
    surface: Arc<ShmSurface>,
    epoch: u64,
}

pub struct NativisConsumer {
    shm_name: String,
    shm: Mutex<Option<SurfaceSession>>,
    pinned_shm: Mutex<Option<Arc<ShmSurface>>>,
    in_frame: AtomicBool,
    last_shm_attempt: AtomicU64,
    last_validate_ms: AtomicU64,
    last_observed_frame_id: AtomicU64,
    last_frame_id: AtomicU64,
    fallback_buffer: Mutex<Arc<Vec<u8>>>,
    pinned_fallback: Mutex<Option<Arc<Vec<u8>>>>,
    stopped: AtomicBool,
    fstat_count: AtomicU64,
    version_warned: AtomicBool,
}

fn monotonic_ms() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64) * 1000 + (ts.tv_nsec as u64) / 1_000_000
}

unsafe fn read_header_snapshot(ptr: *const u8) -> Option<NativisFrameHeader> {
    let header_ptr = ptr as *const NativisFrameHeader;
    let magic = std::ptr::read_volatile(&(*header_ptr).magic);
    if magic != nativis_protocol::NATIVIS_MAGIC {
        return None;
    }
    for _ in 0..32 {
        let seq1 = std::ptr::read_volatile(&(*header_ptr).sequence);
        if seq1 & 1 != 0 {
            core::hint::spin_loop();
            continue;
        }
        std::sync::atomic::fence(Ordering::Acquire);
        let copy = std::ptr::read_volatile(header_ptr);
        std::sync::atomic::fence(Ordering::Acquire);
        let seq2 = std::ptr::read_volatile(&(*header_ptr).sequence);
        if seq1 == seq2 && copy.magic == nativis_protocol::NATIVIS_MAGIC {
            return Some(copy);
        }
    }
    None
}

fn attachment_plane_range(att: &NativisAttachment, shm_size: usize) -> Option<(usize, usize)> {
    if att.width == 0 || att.height == 0 || att.stride == 0 {
        return None;
    }
    let min_row_bytes = match att.format {
        nativis_protocol::NATIVIS_FORMAT_RGBA8888 => (att.width as usize).checked_mul(4)?,
        nativis_protocol::NATIVIS_FORMAT_NV12 => {
            if att.surface_index == 0 {
                att.width as usize
            } else {
                (att.width as usize).checked_mul(2)?
            }
        }
        nativis_protocol::NATIVIS_FORMAT_P010 => {
            if att.surface_index == 0 {
                (att.width as usize).checked_mul(2)?
            } else {
                (att.width as usize).checked_mul(4)?
            }
        }
        _ => att.width as usize,
    };
    if (att.stride as usize) < min_row_bytes {
        return None;
    }
    let plane_bytes = (att.stride as usize).checked_mul(att.height as usize)?;
    let start = att.data_offset as usize;
    if start < std::mem::size_of::<NativisFrameHeader>() {
        return None;
    }
    let end = start.checked_add(plane_bytes)?;
    if end > shm_size {
        return None;
    }
    Some((start, plane_bytes))
}

fn with_fallback_buffer<F: FnOnce(&mut [u8])>(
    runtime: &NativisConsumer,
    expected_size: usize,
    fill: F,
) -> *mut u8 {
    let mut fb_guard = runtime.fallback_buffer.lock().unwrap();
    let mut pin_guard = runtime.pinned_fallback.lock().unwrap();
    if Arc::strong_count(&*fb_guard) == 1 {
        if let Some(buf) = Arc::get_mut(&mut *fb_guard) {
            if buf.len() != expected_size {
                buf.resize(expected_size, 0);
            }
            fill(buf);
            let ptr = buf.as_mut_ptr();
            *pin_guard = Some(Arc::clone(&*fb_guard));
            return ptr;
        }
    }
    let mut new_buf = vec![0u8; expected_size];
    fill(&mut new_buf);
    let arc = Arc::new(new_buf);
    let ptr = arc.as_ptr() as *mut u8;
    *fb_guard = Arc::clone(&arc);
    *pin_guard = Some(arc);
    ptr
}

fn convert_nv12_to_rgba(
    width: usize,
    height: usize,
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    dst: &mut [u8],
) {
    for y in 0..height {
        let y_row_start = y * y_stride;
        let uv_row_start = (y / 2) * uv_stride;
        let dst_row_start = y * width * 4;

        if y_row_start + width > y_plane.len() || dst_row_start + width * 4 > dst.len() {
            break;
        }

        let y_row = &y_plane[y_row_start..y_row_start + width];
        let dst_row = &mut dst[dst_row_start..dst_row_start + width * 4];

        for (x, &y_byte) in y_row.iter().enumerate().take(width) {
            let y_val = y_byte as i32;
            let uv_idx = uv_row_start + (x / 2) * 2;
            if uv_idx + 1 >= uv_plane.len() {
                break;
            }
            let u_val = uv_plane[uv_idx] as i32;
            let v_val = uv_plane[uv_idx + 1] as i32;

            let c = y_val - 16;
            let d = u_val - 128;
            let e = v_val - 128;

            let r = ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
            let g = ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
            let b = ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8;

            let out_idx = x * 4;
            dst_row[out_idx] = r;
            dst_row[out_idx + 1] = g;
            dst_row[out_idx + 2] = b;
            dst_row[out_idx + 3] = 255;
        }
    }
}

impl NativisConsumer {
    fn new() -> Self {
        Self::with_shm_name("/nativis_shm")
    }

    fn read_session_metadata(surface: &ShmSurface) -> (u64, u64) {
        if let Ok(handle) = surface.acquire() {
            if handle.size >= std::mem::size_of::<NativisFrameHeader>() {
                if let Some(hdr) = unsafe { read_header_snapshot(handle.ptr) } {
                    if hdr.version == nativis_protocol::NATIVIS_VERSION {
                        return (hdr.epoch, hdr.frame_id);
                    }
                }
            }
        }
        (0, 0)
    }

    pub fn with_shm_name(name: &str) -> Self {
        let now = monotonic_ms();
        let (session, obs_id) = match ShmSurface::new(name, 0, false) {
            Ok(s) => {
                let (epoch, frame_id) = Self::read_session_metadata(&s);
                (
                    Some(SurfaceSession {
                        surface: Arc::new(s),
                        epoch,
                    }),
                    frame_id,
                )
            }
            Err(_) => (None, 0),
        };
        Self {
            shm_name: name.to_string(),
            shm: Mutex::new(session),
            pinned_shm: Mutex::new(None),
            in_frame: AtomicBool::new(false),
            last_shm_attempt: AtomicU64::new(0),
            last_validate_ms: AtomicU64::new(now),
            last_observed_frame_id: AtomicU64::new(obs_id),
            last_frame_id: AtomicU64::new(0),
            fallback_buffer: Mutex::new(Arc::new(Vec::new())),
            pinned_fallback: Mutex::new(None),
            stopped: AtomicBool::new(false),
            fstat_count: AtomicU64::new(0),
            version_warned: AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub fn fstat_calls(&self) -> u64 {
        self.fstat_count.load(Ordering::Relaxed)
    }

    fn clear_frame_pins(&self) {
        self.in_frame.store(false, Ordering::Release);
        if let Ok(mut pin) = self.pinned_shm.lock() {
            *pin = None;
        }
        if let Ok(mut pin) = self.pinned_fallback.lock() {
            *pin = None;
        }
    }

    fn reopen_shm(&self) -> Option<Arc<ShmSurface>> {
        let mut guard = self.shm.lock().ok()?;
        *guard = None;
        let now = monotonic_ms();
        self.last_shm_attempt.store(now, Ordering::Relaxed);
        if let Ok(surface) = ShmSurface::new(&self.shm_name, 0, false) {
            let (epoch, frame_id) = Self::read_session_metadata(&surface);
            self.last_validate_ms.store(now, Ordering::Relaxed);
            self.last_observed_frame_id
                .store(frame_id, Ordering::Relaxed);
            self.version_warned.store(false, Ordering::Relaxed);
            let arc = Arc::new(surface);
            *guard = Some(SurfaceSession {
                surface: Arc::clone(&arc),
                epoch,
            });
            Some(arc)
        } else {
            None
        }
    }

    fn get_shm(&self) -> Option<Arc<ShmSurface>> {
        let mut guard = self.shm.lock().ok()?;
        let mut bypass_throttle = false;

        if let Some(session) = guard.as_mut() {
            if let Ok(handle) = session.surface.acquire() {
                if handle.size >= std::mem::size_of::<NativisFrameHeader>() {
                    let magic = unsafe {
                        std::ptr::read_volatile(&(*(handle.ptr as *const NativisFrameHeader)).magic)
                    };
                    if magic == nativis_protocol::NATIVIS_MAGIC {
                        if let Some(hdr) = unsafe { read_header_snapshot(handle.ptr) } {
                            if hdr.version != nativis_protocol::NATIVIS_VERSION {
                                if !self.version_warned.swap(true, Ordering::Relaxed) {
                                    eprintln!(
                                        "[nativis] SHM protocol version mismatch: expected {}, got {}",
                                        nativis_protocol::NATIVIS_VERSION,
                                        hdr.version
                                    );
                                }
                                let now = monotonic_ms();
                                let last_val = self.last_validate_ms.load(Ordering::Relaxed);
                                if now.saturating_sub(last_val) >= 250 {
                                    self.last_validate_ms.store(now, Ordering::Relaxed);
                                    self.fstat_count.fetch_add(1, Ordering::Relaxed);
                                    if !session.surface.is_valid() {
                                        *guard = None;
                                        bypass_throttle = true;
                                    } else {
                                        return None;
                                    }
                                } else {
                                    return None;
                                }
                            } else if hdr.shm_size != session.surface.size() as u64 {
                                // Producer resized SHM in place: reopen immediately.
                                *guard = None;
                                bypass_throttle = true;
                            } else if hdr.epoch != session.epoch {
                                if session.epoch == 0 {
                                    session.epoch = hdr.epoch;
                                    self.last_observed_frame_id
                                        .store(hdr.frame_id, Ordering::Relaxed);
                                    return Some(session.surface.clone());
                                }
                                self.fstat_count.fetch_add(1, Ordering::Relaxed);
                                self.last_validate_ms
                                    .store(monotonic_ms(), Ordering::Relaxed);
                                if session.surface.is_valid() {
                                    session.epoch = hdr.epoch;
                                    self.last_observed_frame_id
                                        .store(hdr.frame_id, Ordering::Relaxed);
                                    return Some(session.surface.clone());
                                }
                                *guard = None;
                                bypass_throttle = true;
                            } else {
                                let prev_id = self.last_observed_frame_id.load(Ordering::Relaxed);
                                if hdr.frame_id != 0 && hdr.frame_id != prev_id {
                                    self.last_observed_frame_id
                                        .store(hdr.frame_id, Ordering::Relaxed);
                                    self.last_validate_ms
                                        .store(monotonic_ms(), Ordering::Relaxed);
                                    return Some(session.surface.clone());
                                }
                                let now = monotonic_ms();
                                let last_val = self.last_validate_ms.load(Ordering::Relaxed);
                                if now.saturating_sub(last_val) < 250 {
                                    return Some(session.surface.clone());
                                }
                                self.last_validate_ms.store(now, Ordering::Relaxed);
                                self.fstat_count.fetch_add(1, Ordering::Relaxed);
                                if session.surface.is_valid() {
                                    return Some(session.surface.clone());
                                }
                                *guard = None;
                                bypass_throttle = true;
                            }
                        } else {
                            // Writer actively in seqlock write on this live surface.
                            return Some(session.surface.clone());
                        }
                    } else {
                        // SHM exists but magic not yet populated (cold start / cleared header).
                        let now = monotonic_ms();
                        let last_val = self.last_validate_ms.load(Ordering::Relaxed);
                        if now.saturating_sub(last_val) < 250 {
                            return Some(session.surface.clone());
                        }
                        self.last_validate_ms.store(now, Ordering::Relaxed);
                        self.fstat_count.fetch_add(1, Ordering::Relaxed);
                        if session.surface.is_valid() {
                            return Some(session.surface.clone());
                        }
                        *guard = None;
                        bypass_throttle = true;
                    }
                } else {
                    *guard = None;
                    bypass_throttle = true;
                }
            } else {
                *guard = None;
                bypass_throttle = true;
            }
        }

        let now = monotonic_ms();
        let last = self.last_shm_attempt.load(Ordering::Relaxed);
        if bypass_throttle || now.saturating_sub(last) >= 100 {
            self.last_shm_attempt.store(now, Ordering::Relaxed);
            if let Ok(surface) = ShmSurface::new(&self.shm_name, 0, false) {
                let (epoch, frame_id) = Self::read_session_metadata(&surface);
                self.last_validate_ms.store(now, Ordering::Relaxed);
                self.last_observed_frame_id
                    .store(frame_id, Ordering::Relaxed);
                self.version_warned.store(false, Ordering::Relaxed);
                *guard = Some(SurfaceSession {
                    surface: Arc::new(surface),
                    epoch,
                });
            } else {
                *guard = None;
            }
        }
        guard.as_ref().map(|s| s.surface.clone())
    }
}

#[no_mangle]
pub extern "C" fn nativis_create() -> *mut c_void {
    let runtime = Box::new(NativisConsumer::new());
    Box::into_raw(runtime) as *mut c_void
}

#[no_mangle]
pub extern "C" fn nativis_create_with_shm(name: *const std::os::raw::c_char) -> *mut c_void {
    let shm_name = if name.is_null() {
        "/nativis_shm"
    } else {
        unsafe {
            std::ffi::CStr::from_ptr(name)
                .to_str()
                .unwrap_or("/nativis_shm")
        }
    };
    let runtime = Box::new(NativisConsumer::with_shm_name(shm_name));
    Box::into_raw(runtime) as *mut c_void
}

#[no_mangle]
pub extern "C" fn nativis_destroy(ctx: *mut c_void) {
    if !ctx.is_null() {
        unsafe {
            let _ = Box::from_raw(ctx as *mut NativisConsumer);
        }
    }
}

fn reset_view_output(view: &mut NativisFrameView, status: u32) {
    view.struct_size = std::mem::size_of::<NativisFrameView>() as u32;
    view.abi_version = NATIVIS_FRAME_VIEW_ABI_VERSION;
    view.status = status;
    view.format = 0;
    view.width = 0;
    view.height = 0;
    view.frame_id = 0;
    view.epoch = 0;
    view.plane_count = 0;
    view._reserved = 0;
    view.planes = [NativisPlaneView::default(); NATIVIS_MAX_PLANES];
}

/// Acquires a single, seqlock-consistent frame snapshot into `out_view`.
///
/// Enforces Invariants 1–4:
/// - All fields originate from one validated seqlock header + attachment snapshot.
/// - Every returned plane has `len >= stride * height` and lies strictly within the
///   mapped SHM region (or pinned conversion buffer).
/// - Pinned `Arc<ShmSurface>` / `Arc<Vec<u8>>` stay alive until `nativis_end_frame`.
/// - On `NotReady` / error, pins are cleared and `out_view.status` describes the reason.
#[no_mangle]
pub extern "C" fn nativis_acquire_frame(
    ctx: *mut c_void,
    force_rgba: u32,
    out_view: *mut NativisFrameView,
) -> u32 {
    if out_view.is_null() {
        return NATIVIS_FRAME_STATUS_INVALID_ARGS;
    }

    let view = unsafe { &mut *out_view };
    let expected_size = std::mem::size_of::<NativisFrameView>() as u32;
    if view.struct_size < expected_size || view.abi_version != NATIVIS_FRAME_VIEW_ABI_VERSION {
        if view.struct_size >= 12 {
            view.status = NATIVIS_FRAME_STATUS_INVALID_ARGS;
        }
        return NATIVIS_FRAME_STATUS_INVALID_ARGS;
    }

    reset_view_output(view, NATIVIS_FRAME_STATUS_NOT_READY);

    if ctx.is_null() {
        view.status = NATIVIS_FRAME_STATUS_INVALID_ARGS;
        return NATIVIS_FRAME_STATUS_INVALID_ARGS;
    }

    let runtime = unsafe { &*(ctx as *const NativisConsumer) };
    runtime.clear_frame_pins();

    let mut shm = match runtime.get_shm() {
        Some(s) => s,
        None => return NATIVIS_FRAME_STATUS_NOT_READY,
    };

    if let Ok(mut pin) = runtime.pinned_shm.lock() {
        *pin = Some(Arc::clone(&shm));
    }
    runtime.in_frame.store(true, Ordering::Release);

    let deadline = Instant::now() + MAX_SEQLOCK_RETRY;
    let mut spins = 0u32;
    let mut reopens = 0u32;

    while let Ok(handle) = shm.acquire() {
        let ptr = handle.ptr;
        let header_size = std::mem::size_of::<NativisFrameHeader>();
        if handle.size < header_size {
            if reopens < 2 {
                if let Some(next_shm) = runtime.reopen_shm() {
                    shm = next_shm;
                    if let Ok(mut pin) = runtime.pinned_shm.lock() {
                        *pin = Some(Arc::clone(&shm));
                    }
                    reopens += 1;
                    continue;
                }
            }
            break;
        }

        let header_ptr = ptr as *const NativisFrameHeader;
        let magic = unsafe { std::ptr::read_volatile(&(*header_ptr).magic) };
        if magic != nativis_protocol::NATIVIS_MAGIC {
            // Cold start (magic == 0) or invalid region -> NotReady without burning retry budget.
            break;
        }

        let seq1 = unsafe { std::ptr::read_volatile(&(*header_ptr).sequence) };
        if (seq1 & 1) != 0 {
            if Instant::now() >= deadline {
                break;
            }
            if spins < MAX_SEQLOCK_SPINS {
                core::hint::spin_loop();
                spins += 1;
            } else {
                std::thread::yield_now();
            }
            continue;
        }

        std::sync::atomic::fence(Ordering::Acquire);
        let hdr = unsafe { std::ptr::read_volatile(header_ptr) };
        if hdr.magic != nativis_protocol::NATIVIS_MAGIC {
            break;
        }
        if hdr.version != nativis_protocol::NATIVIS_VERSION {
            if !runtime.version_warned.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "[nativis] SHM protocol version mismatch: expected {}, got {}",
                    nativis_protocol::NATIVIS_VERSION,
                    hdr.version
                );
            }
            break;
        }

        if hdr.shm_size > handle.size as u64 {
            if reopens < 2 {
                if let Some(next_shm) = runtime.reopen_shm() {
                    shm = next_shm;
                    if let Ok(mut pin) = runtime.pinned_shm.lock() {
                        *pin = Some(Arc::clone(&shm));
                    }
                    reopens += 1;
                    continue;
                }
            }
            break;
        }

        let offset = hdr.attachment_offset as usize;
        let count = hdr.attachment_count as usize;
        let Some(att_bytes) = count.checked_mul(std::mem::size_of::<NativisAttachment>()) else {
            break;
        };
        let Some(att_end) = offset.checked_add(att_bytes) else {
            break;
        };
        if offset < header_size || att_end > handle.size {
            if Instant::now() >= deadline {
                break;
            }
            std::thread::yield_now();
            continue;
        }

        let mut color_atts = [NativisAttachment {
            usage: 0,
            format: 0,
            width: 0,
            height: 0,
            stride: 0,
            planes: 0,
            surface_index: 0,
            data_offset: 0,
        }; MAX_ATTACHMENT_SLOTS];
        let mut color_count = 0usize;

        let att_ptr = unsafe { ptr.add(offset) as *const NativisAttachment };
        let all = unsafe { std::slice::from_raw_parts(att_ptr, count) };
        for att in all {
            if att.usage == NATIVIS_ATTACHMENT_USAGE_COLOR && color_count < MAX_ATTACHMENT_SLOTS {
                color_atts[color_count] = *att;
                color_count += 1;
            }
        }

        std::sync::atomic::fence(Ordering::Acquire);
        let seq2 = unsafe { std::ptr::read_volatile(&(*header_ptr).sequence) };
        if seq1 != seq2 {
            if Instant::now() >= deadline {
                break;
            }
            std::thread::yield_now();
            continue;
        }

        // Single validated seqlock snapshot achieved.
        let effective_size = usize::try_from(hdr.shm_size)
            .map(|sz| handle.size.min(sz))
            .unwrap_or(handle.size);

        if color_count == 0 {
            break;
        }

        let primary_fmt = color_atts[0].format;
        if primary_fmt == nativis_protocol::NATIVIS_FORMAT_NV12 {
            let att0 = color_atts[..color_count]
                .iter()
                .find(|a| a.surface_index == 0 && a.format == nativis_protocol::NATIVIS_FORMAT_NV12)
                .copied();
            let att1 = color_atts[..color_count]
                .iter()
                .find(|a| a.surface_index == 1 && a.format == nativis_protocol::NATIVIS_FORMAT_NV12)
                .copied();

            let (Some(y_att), Some(uv_att)) = (att0, att1) else {
                break;
            };
            if y_att.width == 0
                || y_att.height == 0
                || uv_att.width != y_att.width.div_ceil(2)
                || uv_att.height != y_att.height.div_ceil(2)
                || (uv_att.stride % 2) != 0
            {
                break;
            }

            let Some((y_start, y_len)) = attachment_plane_range(&y_att, effective_size) else {
                break;
            };
            let Some((uv_start, uv_len)) = attachment_plane_range(&uv_att, effective_size) else {
                break;
            };

            if force_rgba != 0 {
                let Some(rgba_row_bytes) = y_att.width.checked_mul(4) else {
                    break;
                };
                let Some(rgba_len) = (rgba_row_bytes as usize).checked_mul(y_att.height as usize)
                else {
                    break;
                };
                let y_plane = unsafe { std::slice::from_raw_parts(ptr.add(y_start), y_len) };
                let uv_plane = unsafe { std::slice::from_raw_parts(ptr.add(uv_start), uv_len) };
                let ptr_out = with_fallback_buffer(runtime, rgba_len, |dst| {
                    convert_nv12_to_rgba(
                        y_att.width as usize,
                        y_att.height as usize,
                        y_plane,
                        y_att.stride as usize,
                        uv_plane,
                        uv_att.stride as usize,
                        dst,
                    );
                });
                view.status = NATIVIS_FRAME_STATUS_READY;
                view.format = nativis_protocol::NATIVIS_FORMAT_RGBA8888;
                view.width = y_att.width;
                view.height = y_att.height;
                view.frame_id = hdr.frame_id;
                view.epoch = hdr.epoch;
                view.plane_count = 1;
                view.planes[0] = NativisPlaneView {
                    data: ptr_out as *const u8,
                    len: rgba_len,
                    stride: rgba_row_bytes,
                    width: y_att.width,
                    height: y_att.height,
                    _pad: 0,
                };
            } else {
                view.status = NATIVIS_FRAME_STATUS_READY;
                view.format = nativis_protocol::NATIVIS_FORMAT_NV12;
                view.width = y_att.width;
                view.height = y_att.height;
                view.frame_id = hdr.frame_id;
                view.epoch = hdr.epoch;
                view.plane_count = 2;
                view.planes[0] = NativisPlaneView {
                    data: unsafe { ptr.add(y_start) as *const u8 },
                    len: y_len,
                    stride: y_att.stride,
                    width: y_att.width,
                    height: y_att.height,
                    _pad: 0,
                };
                view.planes[1] = NativisPlaneView {
                    data: unsafe { ptr.add(uv_start) as *const u8 },
                    len: uv_len,
                    stride: uv_att.stride,
                    width: uv_att.width,
                    height: uv_att.height,
                    _pad: 0,
                };
            }

            runtime.last_frame_id.store(hdr.frame_id, Ordering::Relaxed);
            return NATIVIS_FRAME_STATUS_READY;
        } else if primary_fmt == nativis_protocol::NATIVIS_FORMAT_RGBA8888 {
            let Some(rgba_att) = color_atts[..color_count]
                .iter()
                .find(|a| {
                    a.surface_index == 0 && a.format == nativis_protocol::NATIVIS_FORMAT_RGBA8888
                })
                .copied()
            else {
                break;
            };
            if (rgba_att.stride % 4) != 0 {
                break;
            }
            let Some((start, plane_len)) = attachment_plane_range(&rgba_att, effective_size) else {
                break;
            };

            view.status = NATIVIS_FRAME_STATUS_READY;
            view.format = nativis_protocol::NATIVIS_FORMAT_RGBA8888;
            view.width = rgba_att.width;
            view.height = rgba_att.height;
            view.frame_id = hdr.frame_id;
            view.epoch = hdr.epoch;
            view.plane_count = 1;
            view.planes[0] = NativisPlaneView {
                data: unsafe { ptr.add(start) as *const u8 },
                len: plane_len,
                stride: rgba_att.stride,
                width: rgba_att.width,
                height: rgba_att.height,
                _pad: 0,
            };

            runtime.last_frame_id.store(hdr.frame_id, Ordering::Relaxed);
            return NATIVIS_FRAME_STATUS_READY;
        } else {
            runtime.clear_frame_pins();
            view.status = NATIVIS_FRAME_STATUS_UNSUPPORTED_FORMAT;
            view.format = primary_fmt;
            return NATIVIS_FRAME_STATUS_UNSUPPORTED_FORMAT;
        }
    }

    runtime.clear_frame_pins();
    NATIVIS_FRAME_STATUS_NOT_READY
}

#[no_mangle]
pub extern "C" fn nativis_end_frame(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    let runtime = unsafe { &*(ctx as *const NativisConsumer) };
    runtime.clear_frame_pins();
}

/// Item 5: Blocks calling thread using Linux FUTEX_WAIT on the lower 32 bits of frame_id (offset 8).
/// Returns immediately if frame_id != last_seen_id.
/// On timeout or error, returns the current frame_id (or 0).
/// CRITICAL FIX (T4): futex wait is performed on Arc<ShmSurface> outside any mutex, preventing
/// render thread starvation and eliminating compositor ghosting/hitching.
#[no_mangle]
pub extern "C" fn nativis_wait_frame(ctx: *mut c_void, last_seen_id: u64, timeout_ms: u32) -> u64 {
    if ctx.is_null() {
        return 0;
    }
    let runtime = unsafe { &*(ctx as *const NativisConsumer) };
    if runtime.stopped.load(Ordering::SeqCst) {
        return 0;
    }

    let shm = match runtime.get_shm() {
        Some(s) => s,
        None => {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms.min(100) as u64));
            return 0;
        }
    };

    let handle = match shm.acquire() {
        Ok(h) => h,
        Err(_) => {
            std::thread::sleep(std::time::Duration::from_millis(timeout_ms.min(100) as u64));
            return 0;
        }
    };

    if handle.size < std::mem::size_of::<NativisFrameHeader>() {
        std::thread::sleep(std::time::Duration::from_millis(timeout_ms.min(100) as u64));
        return 0;
    }

    let header = unsafe { &*(handle.ptr as *const NativisFrameHeader) };
    if header.magic != nativis_protocol::NATIVIS_MAGIC
        || header.version != nativis_protocol::NATIVIS_VERSION
    {
        std::thread::sleep(std::time::Duration::from_millis(timeout_ms.min(100) as u64));
        return 0;
    }

    let current_id = header.frame_id;
    if current_id != last_seen_id && current_id != 0 {
        return current_id;
    }

    if runtime.stopped.load(Ordering::SeqCst) {
        return 0;
    }

    #[cfg(target_os = "linux")]
    {
        let futex_ptr = unsafe {
            handle
                .ptr
                .add(std::mem::offset_of!(NativisFrameHeader, frame_id)) as *mut u32
        };
        let val = (last_seen_id & 0xFFFF_FFFF) as u32;
        let ts = libc::timespec {
            tv_sec: (timeout_ms / 1000) as libc::time_t,
            tv_nsec: ((timeout_ms % 1000) * 1_000_000) as libc::c_long,
        };
        unsafe {
            libc::syscall(
                libc::SYS_futex,
                futex_ptr,
                libc::FUTEX_WAIT,
                val,
                &ts,
                std::ptr::null::<c_void>(),
                0,
            );
        }
        let new_header = unsafe { &*(handle.ptr as *const NativisFrameHeader) };
        if new_header.magic == nativis_protocol::NATIVIS_MAGIC
            && new_header.version == nativis_protocol::NATIVIS_VERSION
        {
            return new_header.frame_id;
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::thread::sleep(std::time::Duration::from_millis(4));
        return current_id;
    }

    0
}

/// Item 6: Wakes any thread currently blocked in `nativis_wait_frame` immediately.
#[no_mangle]
pub extern "C" fn nativis_wake(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    let runtime = unsafe { &*(ctx as *const NativisConsumer) };
    runtime.stopped.store(true, Ordering::SeqCst);
    if let Some(shm) = runtime.get_shm() {
        if let Ok(handle) = shm.acquire() {
            #[cfg(target_os = "linux")]
            {
                let futex_ptr = unsafe {
                    handle
                        .ptr
                        .add(std::mem::offset_of!(NativisFrameHeader, frame_id))
                        as *mut u32
                };
                unsafe {
                    libc::syscall(
                        libc::SYS_futex,
                        futex_ptr,
                        libc::FUTEX_WAKE,
                        libc::INT_MAX,
                        0,
                        0,
                        0,
                    );
                }
            }
        }
    }
}

/// Clears the `stopped` flag before starting a new FrameWatcher thread on re-attach.
#[no_mangle]
pub extern "C" fn nativis_resume_wait(ctx: *mut c_void) {
    if ctx.is_null() {
        return;
    }
    let runtime = unsafe { &*(ctx as *const NativisConsumer) };
    runtime.stopped.store(false, Ordering::SeqCst);
}

/// Returns the current producer epoch from the SHM header (or 0 if unavailable).
#[no_mangle]
pub extern "C" fn nativis_get_epoch(ctx: *mut c_void) -> u64 {
    if ctx.is_null() {
        return 0;
    }
    let runtime = unsafe { &*(ctx as *const NativisConsumer) };
    if let Some(shm) = runtime.get_shm() {
        if let Ok(handle) = shm.acquire() {
            if handle.size >= std::mem::size_of::<NativisFrameHeader>() {
                if let Some(hdr) = unsafe { read_header_snapshot(handle.ptr) } {
                    if hdr.version == nativis_protocol::NATIVIS_VERSION {
                        return hdr.epoch;
                    }
                }
            }
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use nativis_transport_shm::ShmSurface;

    fn consumer_pinned_mapping(ctx: *mut c_void) -> Option<(*const u8, usize)> {
        let runtime = unsafe { &*(ctx as *const NativisConsumer) };
        let pin = runtime.pinned_shm.lock().ok()?;
        let surf = pin.as_ref()?;
        let h = surf.acquire().ok()?;
        Some((h.ptr as *const u8, h.size))
    }

    fn assert_view_invariants(ctx: *mut c_void, view: &NativisFrameView) {
        let mapped_ptr = consumer_pinned_mapping(ctx);
        let runtime = unsafe { &*(ctx as *const NativisConsumer) };
        let fallback_ptr_len = runtime
            .fallback_buffer
            .lock()
            .ok()
            .map(|fb| (fb.as_ptr(), fb.len()));

        assert_eq!(view.status, NATIVIS_FRAME_STATUS_READY);
        assert_eq!(
            view.struct_size,
            std::mem::size_of::<NativisFrameView>() as u32
        );
        assert_eq!(view.abi_version, NATIVIS_FRAME_VIEW_ABI_VERSION);
        assert!(view.width > 0 && view.height > 0);
        assert!(view.plane_count >= 1 && (view.plane_count as usize) <= NATIVIS_MAX_PLANES);

        for i in 0..view.plane_count as usize {
            let p = &view.planes[i];
            assert!(!p.data.is_null(), "plane {} data must be non-null", i);
            assert!(p.width > 0 && p.height > 0);
            let min_row = match view.format {
                nativis_protocol::NATIVIS_FORMAT_RGBA8888 => (p.width as usize) * 4,
                nativis_protocol::NATIVIS_FORMAT_NV12 => {
                    if i == 0 {
                        p.width as usize
                    } else {
                        (p.width as usize) * 2
                    }
                }
                _ => panic!("unexpected format {}", view.format),
            };
            assert!(
                (p.stride as usize) >= min_row,
                "plane {} stride {} < min_row {}",
                i,
                p.stride,
                min_row
            );
            let required = (p.stride as usize) * (p.height as usize);
            assert!(
                p.len >= required,
                "plane {} len {} < required {} ({}x{})",
                i,
                p.len,
                required,
                p.stride,
                p.height
            );

            let start = p.data as usize;
            let end = start.checked_add(p.len).expect("pointer overflow");
            if let Some((base, cap)) = fallback_ptr_len {
                if cap > 0 && start == base as usize {
                    assert!(
                        p.len <= cap,
                        "fallback plane len {} exceeds fallback buffer {}",
                        p.len,
                        cap
                    );
                    continue;
                }
            }
            let (m_ptr, m_len) = mapped_ptr.expect("pinned SHM mapping must exist on READY");
            let m_start = m_ptr as usize;
            let m_end = m_start + m_len;
            assert!(
                start >= m_start && end <= m_end,
                "plane {} [{:#x}..{:#x}) outside consumer mapping [{:#x}..{:#x})",
                i,
                start,
                end,
                m_start,
                m_end
            );
        }
    }

    #[test]
    fn test_frame_view_abi_layout() {
        assert_eq!(std::mem::size_of::<NativisPlaneView>(), 32);
        assert_eq!(std::mem::size_of::<NativisFrameView>(), 176);
        assert_eq!(std::mem::offset_of!(NativisFrameView, status), 8);
        assert_eq!(std::mem::offset_of!(NativisFrameView, frame_id), 24);
        assert_eq!(std::mem::offset_of!(NativisFrameView, planes), 48);
    }

    #[test]
    fn test_acquire_frame_validates_args() {
        assert_eq!(
            nativis_acquire_frame(ptr::null_mut(), 0, ptr::null_mut()),
            NATIVIS_FRAME_STATUS_INVALID_ARGS
        );

        let mut view = NativisFrameView::empty();
        assert_eq!(
            nativis_acquire_frame(ptr::null_mut(), 0, &mut view),
            NATIVIS_FRAME_STATUS_INVALID_ARGS
        );
        assert_eq!(view.status, NATIVIS_FRAME_STATUS_INVALID_ARGS);

        let shm_name = format!("/nativis_test_args_v2_{}", std::process::id());
        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());

        let mut bad_size = NativisFrameView::empty();
        bad_size.struct_size = 16;
        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut bad_size),
            NATIVIS_FRAME_STATUS_INVALID_ARGS
        );
        assert_eq!(bad_size.status, NATIVIS_FRAME_STATUS_INVALID_ARGS);

        let mut bad_ver = NativisFrameView::empty();
        bad_ver.abi_version = 999;
        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut bad_ver),
            NATIVIS_FRAME_STATUS_INVALID_ARGS
        );
        assert_eq!(bad_ver.status, NATIVIS_FRAME_STATUS_INVALID_ARGS);

        nativis_destroy(ctx);
    }

    #[test]
    fn test_seqlock_prevents_torn_frame_read() {
        let shm_name = format!("/nativis_shm_test_seq_v2_{}", std::process::id());
        let size = 65536;
        let surface = ShmSurface::new(&shm_name, size, true).expect("create test SHM");
        let handle = surface.acquire().expect("acquire handle");

        let header_size = std::mem::size_of::<NativisFrameHeader>();
        let att_size = std::mem::size_of::<NativisAttachment>();
        let data_offset = (header_size + att_size) as u32;

        // Odd sequence (19 = write in progress)
        let header = NativisFrameHeader {
            magic: nativis_protocol::NATIVIS_MAGIC,
            version: nativis_protocol::NATIVIS_VERSION,
            frame_id: 10,
            timestamp: 1000,
            sequence: 19,
            attachment_count: 1,
            attachment_offset: header_size as u32,
            shm_size: size as u64,
            epoch: 1,
        };
        let attachment = NativisAttachment {
            usage: NATIVIS_ATTACHMENT_USAGE_COLOR,
            format: nativis_protocol::NATIVIS_FORMAT_RGBA8888,
            width: 16,
            height: 16,
            stride: 64,
            planes: 1,
            surface_index: 0,
            data_offset,
        };

        unsafe {
            std::ptr::copy_nonoverlapping(
                &header as *const _ as *const u8,
                handle.ptr,
                header_size,
            );
            std::ptr::copy_nonoverlapping(
                &attachment as *const _ as *const u8,
                handle.ptr.add(header_size),
                att_size,
            );
        }

        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());
        assert!(!ctx.is_null());

        let mut view = NativisFrameView::empty();
        let status = nativis_acquire_frame(ctx, 0, &mut view);
        assert_eq!(status, NATIVIS_FRAME_STATUS_NOT_READY);
        assert!(view.planes[0].data.is_null());
        nativis_end_frame(ctx);

        unsafe {
            let data_slice =
                std::slice::from_raw_parts_mut(handle.ptr.add(data_offset as usize), 16 * 64);
            data_slice.fill(0x42);
            let header_ptr = handle.ptr as *mut NativisFrameHeader;
            (*header_ptr).sequence = 20;
        }

        let status = nativis_acquire_frame(ctx, 0, &mut view);
        assert_eq!(status, NATIVIS_FRAME_STATUS_READY);
        assert_view_invariants(ctx, &view);
        assert_eq!(view.width, 16);
        assert_eq!(view.height, 16);
        assert_eq!(view.frame_id, 10);
        let read_slice = unsafe { std::slice::from_raw_parts(view.planes[0].data, 64) };
        assert_eq!(read_slice, &[0x42; 64]);
        nativis_end_frame(ctx);

        nativis_destroy(ctx);
    }

    #[test]
    fn test_e1_mutex_held_across_futex_wait_blocks_readers() {
        let shm_name = format!("/nativis_shm_test_e1_v2_{}", std::process::id());
        let size = 65536;
        let surface = ShmSurface::new(&shm_name, size, true).expect("create test SHM");
        let handle = surface.acquire().expect("acquire handle");

        let header = NativisFrameHeader {
            magic: nativis_protocol::NATIVIS_MAGIC,
            version: nativis_protocol::NATIVIS_VERSION,
            frame_id: 100,
            timestamp: 1000,
            sequence: 2,
            attachment_count: 0,
            attachment_offset: 0,
            shm_size: size as u64,
            epoch: 7,
        };
        unsafe {
            std::ptr::copy_nonoverlapping(
                &header as *const _ as *const u8,
                handle.ptr,
                std::mem::size_of::<NativisFrameHeader>(),
            );
        }

        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());
        assert!(!ctx.is_null());

        assert_eq!(nativis_get_epoch(ctx), 7);

        let ctx_usize = ctx as usize;
        let handle_a = std::thread::spawn(move || {
            let thread_ctx = ctx_usize as *mut c_void;
            nativis_wait_frame(thread_ctx, 100, 400)
        });

        std::thread::sleep(std::time::Duration::from_millis(30));

        let start = std::time::Instant::now();
        let epoch = nativis_get_epoch(ctx);
        let elapsed = start.elapsed();

        assert_eq!(epoch, 7);
        assert!(
            elapsed < std::time::Duration::from_millis(5),
            "Reader was blocked for {:?}! Mutex is still held across futex wait!",
            elapsed
        );

        nativis_wake(ctx);
        handle_a.join().unwrap();
        nativis_destroy(ctx);
    }

    #[test]
    fn test_nv12_to_rgba_conversion_in_acquire_frame() {
        let shm_name = format!("/nativis_shm_test_nv12_conv_v2_{}", std::process::id());
        let size = 65536;
        let surface = ShmSurface::new(&shm_name, size, true).expect("create test SHM");
        let handle = surface.acquire().expect("acquire handle");

        let header_size = std::mem::size_of::<NativisFrameHeader>();
        let att_size = std::mem::size_of::<NativisAttachment>();
        let att_count = 2u32;
        let data_start = header_size + (att_size * att_count as usize);

        let w = 4u32;
        let h = 4u32;
        let y_len = (w * h) as usize;
        let uv_len = (w * (h / 2)) as usize;

        let y_offset = data_start as u32;
        let uv_offset = y_offset + y_len as u32;

        let header = NativisFrameHeader {
            magic: nativis_protocol::NATIVIS_MAGIC,
            version: nativis_protocol::NATIVIS_VERSION,
            frame_id: 200,
            timestamp: 2000,
            sequence: 4,
            attachment_count: att_count,
            attachment_offset: header_size as u32,
            shm_size: size as u64,
            epoch: 1,
        };

        let att_y = NativisAttachment {
            usage: nativis_protocol::NATIVIS_ATTACHMENT_USAGE_COLOR,
            format: nativis_protocol::NATIVIS_FORMAT_NV12,
            width: w,
            height: h,
            stride: w,
            planes: 2,
            surface_index: 0,
            data_offset: y_offset,
        };

        let att_uv = NativisAttachment {
            usage: nativis_protocol::NATIVIS_ATTACHMENT_USAGE_COLOR,
            format: nativis_protocol::NATIVIS_FORMAT_NV12,
            width: w / 2,
            height: h / 2,
            stride: w,
            planes: 2,
            surface_index: 1,
            data_offset: uv_offset,
        };

        unsafe {
            std::ptr::copy_nonoverlapping(
                &header as *const _ as *const u8,
                handle.ptr,
                header_size,
            );
            let att_ptr = handle.ptr.add(header_size) as *mut NativisAttachment;
            std::ptr::write(att_ptr, att_y);
            std::ptr::write(att_ptr.add(1), att_uv);

            let y_slice = std::slice::from_raw_parts_mut(handle.ptr.add(y_offset as usize), y_len);
            y_slice.fill(128);
            let uv_slice =
                std::slice::from_raw_parts_mut(handle.ptr.add(uv_offset as usize), uv_len);
            uv_slice.fill(128);
        }

        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());
        assert!(!ctx.is_null());

        let mut view = NativisFrameView::empty();
        assert_eq!(
            nativis_acquire_frame(ctx, 1, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert_eq!(view.format, nativis_protocol::NATIVIS_FORMAT_RGBA8888);
        assert_eq!(view.plane_count, 1);
        assert_eq!(view.planes[0].len, (w * h * 4) as usize);

        assert_view_invariants(ctx, &view);

        let rgba_len = (w * h * 4) as usize;
        let rgba_slice = unsafe { std::slice::from_raw_parts(view.planes[0].data, rgba_len) };

        for i in 0..(w * h) as usize {
            let px = &rgba_slice[i * 4..(i + 1) * 4];
            assert_eq!(px[0], 130, "R mismatch");
            assert_eq!(px[1], 130, "G mismatch");
            assert_eq!(px[2], 130, "B mismatch");
            assert_eq!(px[3], 255, "Alpha mismatch");
        }
        nativis_end_frame(ctx);

        nativis_destroy(ctx);
    }

    #[test]
    fn test_r1_oob_attachment_rejected() {
        let shm_name = format!("/nativis_test_oob_v2_{}", std::process::id());
        let size = 4096;
        let surface = ShmSurface::new(&shm_name, size, true).expect("create test SHM");
        let handle = surface.acquire().expect("acquire handle");

        let header_size = std::mem::size_of::<NativisFrameHeader>();
        let header = NativisFrameHeader {
            magic: nativis_protocol::NATIVIS_MAGIC,
            version: nativis_protocol::NATIVIS_VERSION,
            frame_id: 10,
            timestamp: 1000,
            sequence: 2,
            attachment_count: 1,
            attachment_offset: header_size as u32,
            shm_size: size as u64,
            epoch: 1,
        };
        let att_oob = NativisAttachment {
            usage: nativis_protocol::NATIVIS_ATTACHMENT_USAGE_COLOR,
            format: nativis_protocol::NATIVIS_FORMAT_NV12,
            width: 1920,
            height: 1080,
            stride: 1920,
            planes: 1,
            surface_index: 0,
            data_offset: 65536,
        };

        unsafe {
            std::ptr::copy_nonoverlapping(
                &header as *const _ as *const u8,
                handle.ptr,
                header_size,
            );
            std::ptr::write(
                handle.ptr.add(header_size) as *mut NativisAttachment,
                att_oob,
            );
        }

        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());
        assert!(!ctx.is_null());

        let mut view = NativisFrameView::empty();
        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_NOT_READY
        );
        assert!(view.planes[0].data.is_null());
        nativis_end_frame(ctx);

        nativis_destroy(ctx);
    }

    #[test]
    fn test_unsupported_format_reported() {
        let shm_name = format!("/nativis_test_unsup_v2_{}", std::process::id());
        let size = 4096;
        let surface = ShmSurface::new(&shm_name, size, true).expect("create test SHM");
        let handle = surface.acquire().expect("acquire handle");

        let header_size = std::mem::size_of::<NativisFrameHeader>();
        let att_size = std::mem::size_of::<NativisAttachment>();
        let header = NativisFrameHeader {
            magic: nativis_protocol::NATIVIS_MAGIC,
            version: nativis_protocol::NATIVIS_VERSION,
            frame_id: 1,
            timestamp: 0,
            sequence: 2,
            attachment_count: 1,
            attachment_offset: header_size as u32,
            shm_size: size as u64,
            epoch: 1,
        };
        let att = NativisAttachment {
            usage: NATIVIS_ATTACHMENT_USAGE_COLOR,
            format: nativis_protocol::NATIVIS_FORMAT_P010,
            width: 8,
            height: 8,
            stride: 16,
            planes: 2,
            surface_index: 0,
            data_offset: (header_size + att_size) as u32,
        };

        unsafe {
            std::ptr::copy_nonoverlapping(
                &header as *const _ as *const u8,
                handle.ptr,
                header_size,
            );
            std::ptr::write(handle.ptr.add(header_size) as *mut NativisAttachment, att);
        }

        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());

        let mut view = NativisFrameView::empty();
        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_UNSUPPORTED_FORMAT
        );
        assert_eq!(view.format, nativis_protocol::NATIVIS_FORMAT_P010);
        nativis_end_frame(ctx);
        nativis_destroy(ctx);
    }

    #[test]
    fn test_r1_resize_and_daemon_restart_reconnect() {
        use nativis_core::contract::{Frame, FrameSink};
        use nativis_core::resource::{CpuBuffer, ResourceManager};
        use nativis_transport_shm::ShmSink;

        let shm_name = format!("/nativis_test_r1_recon_v2_{}", std::process::id());
        let resources = ResourceManager::new();
        let mut sink1 = ShmSink::new(&shm_name, 4096, resources.clone()).expect("sink1");

        let h1 = resources.register(Box::new(CpuBuffer {
            width: 8,
            height: 8,
            data: vec![0x11; 8 * 8 * 4],
        }));
        sink1
            .submit(Frame::new(
                h1,
                8,
                8,
                std::time::Duration::from_millis(16),
                true,
            ))
            .expect("submit small");
        resources.free(h1);

        let shm_c_str = std::ffi::CString::new(shm_name.clone()).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());
        assert!(!ctx.is_null());

        let mut view = NativisFrameView::empty();
        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert_eq!(view.width, 8);
        assert_eq!(view.height, 8);
        nativis_end_frame(ctx);

        // Resize larger (128x128 RGBA = 65536 bytes > 4096)
        let h2 = resources.register(Box::new(CpuBuffer {
            width: 128,
            height: 128,
            data: vec![0x33; 128 * 128 * 4],
        }));
        sink1
            .submit(Frame::new(
                h2,
                128,
                128,
                std::time::Duration::from_millis(32),
                true,
            ))
            .expect("submit large");
        resources.free(h2);

        let start = std::time::Instant::now();
        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert_eq!(view.width, 128);
        assert_eq!(view.height, 128);
        let runtime = unsafe { &*(ctx as *const NativisConsumer) };
        let mapped_size = {
            let guard = runtime.shm.lock().unwrap();
            guard.as_ref().map(|s| s.surface.size()).unwrap_or(0)
        };
        assert!(mapped_size >= 128 * 128 * 4);
        assert_eq!(view.planes[0].len, 128 * 128 * 4);
        let slice = unsafe { std::slice::from_raw_parts(view.planes[0].data, 128 * 128 * 4) };
        assert_eq!(slice[0], 0x33);
        assert_eq!(slice[128 * 128 * 4 - 1], 0x33);
        nativis_end_frame(ctx);
        assert!(start.elapsed() < std::time::Duration::from_millis(50));

        // Daemon restart: drop sink1 (unlink) + start sink2
        drop(sink1);
        let mut sink2 = ShmSink::new(&shm_name, 4096, resources.clone()).expect("sink2");
        let h3 = resources.register(Box::new(CpuBuffer {
            width: 16,
            height: 16,
            data: vec![0x77; 16 * 16 * 4],
        }));
        sink2
            .submit(Frame::new(
                h3,
                16,
                16,
                std::time::Duration::from_millis(16),
                true,
            ))
            .expect("submit restart");
        resources.free(h3);

        // Epoch changed + old SHM unlinked -> consumer recovers well within 300ms (and even <50ms)
        let restart_t0 = std::time::Instant::now();
        let mut recovered = false;
        while restart_t0.elapsed() < std::time::Duration::from_millis(300) {
            if nativis_acquire_frame(ctx, 0, &mut view) == NATIVIS_FRAME_STATUS_READY
                && view.width == 16
            {
                let slice2 =
                    unsafe { std::slice::from_raw_parts(view.planes[0].data, 16 * 16 * 4) };
                assert_eq!(slice2[0], 0x77);
                recovered = true;
                nativis_end_frame(ctx);
                break;
            }
            nativis_end_frame(ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(recovered, "Consumer did not recover after daemon restart");

        nativis_destroy(ctx);
    }

    #[test]
    fn test_r1_same_size_frames_do_not_trigger_per_call_fstat() {
        use nativis_core::contract::{Frame, FrameSink};
        use nativis_core::resource::{CpuBuffer, ResourceManager};
        use nativis_transport_shm::ShmSink;

        let shm_name = format!("/nativis_test_r1_fstat_v2_{}", std::process::id());
        let resources = ResourceManager::new();
        let mut sink = ShmSink::new(&shm_name, 65536, resources.clone()).expect("sink");

        let h1 = resources.register(Box::new(CpuBuffer {
            width: 16,
            height: 16,
            data: vec![0x55; 16 * 16 * 4],
        }));
        sink.submit(Frame::new(
            h1,
            16,
            16,
            std::time::Duration::from_millis(16),
            true,
        ))
        .expect("initial frame");
        resources.free(h1);

        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());
        assert!(!ctx.is_null());
        let runtime = unsafe { &*(ctx as *const NativisConsumer) };
        let baseline_fstats = runtime.fstat_calls();

        let mut view = NativisFrameView::empty();
        for i in 0..200u64 {
            let h = resources.register(Box::new(CpuBuffer {
                width: 16,
                height: 16,
                data: vec![(i & 0xFF) as u8; 16 * 16 * 4],
            }));
            sink.submit(Frame::new(
                h,
                16,
                16,
                std::time::Duration::from_millis(16),
                true,
            ))
            .expect("submit");
            resources.free(h);

            assert_eq!(
                nativis_acquire_frame(ctx, 0, &mut view),
                NATIVIS_FRAME_STATUS_READY
            );
            assert!(!view.planes[0].data.is_null());
            nativis_end_frame(ctx);
        }

        let delta = runtime.fstat_calls() - baseline_fstats;
        assert!(
            delta <= 2,
            "200 same-size frames triggered {} fstat syscalls, expected <= 2",
            delta
        );

        nativis_destroy(ctx);
    }

    #[test]
    fn test_r1_pinned_shm_survives_concurrent_resize_until_end_frame() {
        use nativis_core::contract::{Frame, FrameSink};
        use nativis_core::resource::{CpuBuffer, ResourceManager};
        use nativis_transport_shm::ShmSink;

        let shm_name = format!("/nativis_test_r1_pin_v2_{}", std::process::id());
        let resources = ResourceManager::new();
        let mut sink = ShmSink::new(&shm_name, 4096, resources.clone()).expect("sink");

        let h1 = resources.register(Box::new(CpuBuffer {
            width: 8,
            height: 8,
            data: vec![0x22; 8 * 8 * 4],
        }));
        sink.submit(Frame::new(
            h1,
            8,
            8,
            std::time::Duration::from_millis(16),
            true,
        ))
        .expect("submit small");
        resources.free(h1);

        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());
        assert!(!ctx.is_null());
        let runtime = unsafe { &*(ctx as *const NativisConsumer) };

        let mut view = NativisFrameView::empty();
        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert!(!view.planes[0].data.is_null());

        let old_surface = {
            let pin = runtime.pinned_shm.lock().unwrap();
            Arc::clone(pin.as_ref().expect("surface pinned during frame"))
        };
        let old_size = old_surface.size();

        // Producer resizes while render thread holds view pointers (before end_frame)
        let h2 = resources.register(Box::new(CpuBuffer {
            width: 128,
            height: 128,
            data: vec![0x44; 128 * 128 * 4],
        }));
        sink.submit(Frame::new(
            h2,
            128,
            128,
            std::time::Duration::from_millis(32),
            true,
        ))
        .expect("submit large");
        resources.free(h2);

        // Background watcher thread refreshes runtime.shm via get_shm()
        let refreshed = runtime.get_shm().expect("refreshed surface");
        assert!(refreshed.size() > old_size);

        assert!(
            Arc::strong_count(&old_surface) >= 2,
            "Old ShmSurface must remain pinned until nativis_end_frame"
        );

        nativis_end_frame(ctx);
        assert_eq!(
            Arc::strong_count(&old_surface),
            1,
            "Old ShmSurface must be unpinned once nativis_end_frame is called"
        );
        drop(old_surface);

        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert_eq!(view.width, 128);
        nativis_end_frame(ctx);

        nativis_destroy(ctx);
    }

    #[test]
    fn test_not_ready_when_no_shm_and_resume_wait() {
        let shm_name = format!("/nativis_test_opaque_v2_{}", std::process::id());
        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());
        assert!(!ctx.is_null());

        let mut view = NativisFrameView::empty();
        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_NOT_READY
        );
        assert!(view.planes[0].data.is_null());
        nativis_end_frame(ctx);

        nativis_wake(ctx);
        let t0 = std::time::Instant::now();
        assert_eq!(nativis_wait_frame(ctx, 0, 60), 0);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(20),
            "stopped wait must return immediately"
        );

        nativis_resume_wait(ctx);
        let t1 = std::time::Instant::now();
        assert_eq!(nativis_wait_frame(ctx, 0, 50), 0);
        assert!(
            t1.elapsed() >= std::time::Duration::from_millis(40),
            "after nativis_resume_wait, nativis_wait_frame must sleep instead of busy-spinning"
        );

        nativis_destroy(ctx);
    }

    struct ProducerGuard {
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for ProducerGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    #[test]
    fn test_t1_snapshot_invariants_under_concurrent_4k_write() {
        let shm_name = format!("/nativis_test_t1_fixed_v2_{}", std::process::id());
        let w = 3840u32;
        let h = 2160u32;
        let y_len = (w * h) as usize;
        let uv_len = (w * (h / 2)) as usize;
        let header_size = std::mem::size_of::<NativisFrameHeader>();
        let att_size = std::mem::size_of::<NativisAttachment>();
        let data_start = header_size + att_size * 2;
        let total_size = data_start + y_len + uv_len;

        let surface = ShmSurface::new(&shm_name, total_size, true).expect("create 4K SHM");
        let handle = surface.acquire().expect("acquire");
        let base_usize = handle.ptr as usize;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_prod = Arc::clone(&stop);

        // Producer writes odd -> ~1ms realistic copy window -> even sequence
        let producer = std::thread::spawn(move || {
            let base = base_usize as *mut u8;
            let mut fid = 1u64;
            while !stop_prod.load(Ordering::Relaxed) {
                unsafe {
                    let seq_ptr =
                        base.add(std::mem::offset_of!(NativisFrameHeader, sequence)) as *mut u64;
                    std::ptr::write_volatile(seq_ptr, fid * 2 - 1);
                    std::sync::atomic::fence(Ordering::Release);

                    std::thread::sleep(Duration::from_millis(1));

                    let att_y = NativisAttachment {
                        usage: NATIVIS_ATTACHMENT_USAGE_COLOR,
                        format: nativis_protocol::NATIVIS_FORMAT_NV12,
                        width: w,
                        height: h,
                        stride: w,
                        planes: 2,
                        surface_index: 0,
                        data_offset: data_start as u32,
                    };
                    let att_uv = NativisAttachment {
                        usage: NATIVIS_ATTACHMENT_USAGE_COLOR,
                        format: nativis_protocol::NATIVIS_FORMAT_NV12,
                        width: w / 2,
                        height: h / 2,
                        stride: w,
                        planes: 2,
                        surface_index: 1,
                        data_offset: (data_start + y_len) as u32,
                    };
                    let att_ptr = base.add(header_size) as *mut NativisAttachment;
                    std::ptr::write(att_ptr, att_y);
                    std::ptr::write(att_ptr.add(1), att_uv);

                    let hdr = NativisFrameHeader {
                        magic: nativis_protocol::NATIVIS_MAGIC,
                        version: nativis_protocol::NATIVIS_VERSION,
                        frame_id: fid,
                        timestamp: fid * 16,
                        sequence: fid * 2,
                        attachment_count: 2,
                        attachment_offset: header_size as u32,
                        shm_size: total_size as u64,
                        epoch: 1,
                    };
                    std::sync::atomic::fence(Ordering::Release);
                    std::ptr::copy_nonoverlapping(&hdr as *const _ as *const u8, base, header_size);
                    std::sync::atomic::fence(Ordering::Release);
                }
                fid += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let _prod_guard = ProducerGuard {
            stop,
            handle: Some(producer),
        };

        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());
        assert!(!ctx.is_null());

        let mut ready_count = 0usize;
        let mut view = NativisFrameView::empty();
        for _ in 0..300 {
            let status = nativis_acquire_frame(ctx, 0, &mut view);
            match status {
                NATIVIS_FRAME_STATUS_READY => {
                    ready_count += 1;
                    assert_eq!(view.format, nativis_protocol::NATIVIS_FORMAT_NV12);
                    assert_eq!(view.width, 3840);
                    assert_eq!(view.height, 2160);
                    assert_view_invariants(ctx, &view);
                }
                NATIVIS_FRAME_STATUS_NOT_READY => {
                    assert!(view.planes[0].data.is_null());
                }
                other => panic!("unexpected status {}", other),
            }
            nativis_end_frame(ctx);
            std::thread::sleep(Duration::from_micros(300));
        }
        assert!(ready_count > 0, "consumer never observed a READY 4K frame");

        nativis_destroy(ctx);
    }

    fn run_multi_consumer_stress(shm_name: &str, max_duration: Duration, target_calls: usize) {
        let w = 3840u32;
        let h = 2160u32;
        let y_len = (w * h) as usize;
        let uv_len = (w * (h / 2)) as usize;
        let header_size = std::mem::size_of::<NativisFrameHeader>();
        let att_size = std::mem::size_of::<NativisAttachment>();
        let data_start = header_size + att_size * 2;
        let total_size = data_start + y_len + uv_len;

        let surface = ShmSurface::new(shm_name, total_size, true).expect("create 4K SHM");
        let handle = surface.acquire().expect("acquire");
        let base_usize = handle.ptr as usize;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_prod = Arc::clone(&stop);

        // Write initial valid frame so consumers immediately have data
        unsafe {
            let att_y = NativisAttachment {
                usage: NATIVIS_ATTACHMENT_USAGE_COLOR,
                format: nativis_protocol::NATIVIS_FORMAT_NV12,
                width: w,
                height: h,
                stride: w,
                planes: 2,
                surface_index: 0,
                data_offset: data_start as u32,
            };
            let att_uv = NativisAttachment {
                usage: NATIVIS_ATTACHMENT_USAGE_COLOR,
                format: nativis_protocol::NATIVIS_FORMAT_NV12,
                width: w / 2,
                height: h / 2,
                stride: w,
                planes: 2,
                surface_index: 1,
                data_offset: (data_start + y_len) as u32,
            };
            let att_ptr = handle.ptr.add(header_size) as *mut NativisAttachment;
            std::ptr::write(att_ptr, att_y);
            std::ptr::write(att_ptr.add(1), att_uv);
            let hdr = NativisFrameHeader {
                magic: nativis_protocol::NATIVIS_MAGIC,
                version: nativis_protocol::NATIVIS_VERSION,
                frame_id: 1,
                timestamp: 16,
                sequence: 2,
                attachment_count: 2,
                attachment_offset: header_size as u32,
                shm_size: total_size as u64,
                epoch: 1,
            };
            std::ptr::copy_nonoverlapping(&hdr as *const _ as *const u8, handle.ptr, header_size);
        }

        let producer = std::thread::spawn(move || {
            let base = base_usize as *mut u8;
            let mut fid = 2u64;
            while !stop_prod.load(Ordering::Relaxed) {
                unsafe {
                    let seq_ptr =
                        base.add(std::mem::offset_of!(NativisFrameHeader, sequence)) as *mut u64;
                    std::ptr::write_volatile(seq_ptr, fid * 2 - 1);
                    std::sync::atomic::fence(Ordering::Release);

                    std::ptr::write_volatile(base.add(data_start), (fid & 0xFF) as u8);
                    std::ptr::write_volatile(
                        base.add(data_start + y_len + uv_len - 1),
                        (fid & 0xFF) as u8,
                    );
                    if fid.is_multiple_of(50) {
                        std::thread::sleep(Duration::from_micros(200));
                    }

                    let hdr = NativisFrameHeader {
                        magic: nativis_protocol::NATIVIS_MAGIC,
                        version: nativis_protocol::NATIVIS_VERSION,
                        frame_id: fid,
                        timestamp: fid * 16,
                        sequence: fid * 2,
                        attachment_count: 2,
                        attachment_offset: header_size as u32,
                        shm_size: total_size as u64,
                        epoch: 1,
                    };
                    std::sync::atomic::fence(Ordering::Release);
                    std::ptr::copy_nonoverlapping(&hdr as *const _ as *const u8, base, header_size);
                    std::sync::atomic::fence(Ordering::Release);
                    std::thread::sleep(Duration::from_micros(200));
                }
                fid += 1;
            }
        });
        let _prod_guard = ProducerGuard {
            stop,
            handle: Some(producer),
        };

        let total_done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ready_done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let start = Instant::now();
        let per_thread_target = target_calls.div_ceil(8);
        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();

        let mut consumers = Vec::with_capacity(8);
        for tid in 0..8 {
            let c_str = shm_c_str.clone();
            let done = Arc::clone(&total_done);
            let ready = Arc::clone(&ready_done);
            consumers.push(std::thread::spawn(move || {
                let ctx = nativis_create_with_shm(c_str.as_ptr());
                assert!(!ctx.is_null());
                let mut view = NativisFrameView::empty();
                let mut local_calls = 0usize;
                while local_calls < per_thread_target && start.elapsed() < max_duration {
                    let status = nativis_acquire_frame(ctx, 0, &mut view);
                    match status {
                        NATIVIS_FRAME_STATUS_READY => {
                            ready.fetch_add(1, Ordering::Relaxed);
                            assert_eq!(view.format, nativis_protocol::NATIVIS_FORMAT_NV12);
                            assert_eq!(view.width, 3840);
                            assert_eq!(view.height, 2160);
                            assert_view_invariants(ctx, &view);
                        }
                        NATIVIS_FRAME_STATUS_NOT_READY => {
                            assert!(view.planes[0].data.is_null());
                        }
                        other => panic!("thread {} unexpected status {}", tid, other),
                    }
                    nativis_end_frame(ctx);
                    local_calls += 1;
                    done.fetch_add(1, Ordering::Relaxed);
                }
                nativis_destroy(ctx);
            }));
        }

        for c in consumers {
            c.join().unwrap();
        }

        let ready = ready_done.load(Ordering::Relaxed);
        let total = total_done.load(Ordering::Relaxed);
        println!(
            "[T6 STRESS] total_calls={} ready_calls={} elapsed={:?}",
            total,
            ready,
            start.elapsed()
        );
        assert!(ready > 0);
        assert!(total > 0);
        if target_calls >= 1_000_000 {
            assert!(
                total >= target_calls,
                "manual stress completed {} < target {}",
                total,
                target_calls
            );
        }
    }

    #[test]
    fn test_t6_epoch_change_recovers_immediately() {
        let shm_name = format!("/nativis_test_epoch_v2_{}", std::process::id());
        let size = 65536;
        let surface = ShmSurface::new(&shm_name, size, true).expect("create SHM");
        let handle = surface.acquire().expect("acquire");

        let header_size = std::mem::size_of::<NativisFrameHeader>();
        let att_size = std::mem::size_of::<NativisAttachment>();
        let data_offset = (header_size + att_size) as u32;

        let write_frame = |fid: u64, epoch: u64, fill: u8| unsafe {
            let data =
                std::slice::from_raw_parts_mut(handle.ptr.add(data_offset as usize), 16 * 64);
            data.fill(fill);
            let att = NativisAttachment {
                usage: NATIVIS_ATTACHMENT_USAGE_COLOR,
                format: nativis_protocol::NATIVIS_FORMAT_RGBA8888,
                width: 16,
                height: 16,
                stride: 64,
                planes: 1,
                surface_index: 0,
                data_offset,
            };
            std::ptr::write(handle.ptr.add(header_size) as *mut NativisAttachment, att);
            let hdr = NativisFrameHeader {
                magic: nativis_protocol::NATIVIS_MAGIC,
                version: nativis_protocol::NATIVIS_VERSION,
                frame_id: fid,
                timestamp: fid * 16,
                sequence: fid * 2,
                attachment_count: 1,
                attachment_offset: header_size as u32,
                shm_size: size as u64,
                epoch,
            };
            std::ptr::copy_nonoverlapping(&hdr as *const _ as *const u8, handle.ptr, header_size);
        };

        write_frame(1, 100, 0xAA);
        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());

        let mut view = NativisFrameView::empty();
        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert_eq!(view.epoch, 100);
        assert_eq!(view.frame_id, 1);
        assert_view_invariants(ctx, &view);
        nativis_end_frame(ctx);

        // Epoch bumps while frame_id resets to 1 (simulates new session)
        write_frame(1, 200, 0xBB);
        let t0 = Instant::now();
        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert!(t0.elapsed() < Duration::from_millis(20));
        assert_eq!(view.epoch, 200);
        assert_eq!(view.frame_id, 1);
        assert_eq!(nativis_get_epoch(ctx), 200);
        assert_view_invariants(ctx, &view);
        nativis_end_frame(ctx);

        nativis_destroy(ctx);
    }

    #[test]
    fn test_t6_stress_8_consumers_ci_short() {
        let shm_name = format!("/nativis_test_t6_ci_v2_{}", std::process::id());
        run_multi_consumer_stress(&shm_name, Duration::from_secs(2), 100_000);
    }

    #[test]
    #[ignore]
    fn test_t6_stress_8_consumers_1m_manual() {
        let shm_name = format!("/nativis_test_t6_1m_v2_{}", std::process::id());
        run_multi_consumer_stress(&shm_name, Duration::from_secs(60), 1_000_000);
    }

    #[test]
    fn test_1080p_frame_inside_4k_shm_region() {
        use nativis_core::contract::{Frame, FrameSink};
        use nativis_core::resource::{PixelFormat, PlanarBuffer, PlaneDesc, ResourceManager};
        use nativis_transport_shm::ShmSink;

        let shm_name = format!("/nativis_test_4k_to_1080p_v2_{}", std::process::id());
        let resources = ResourceManager::new();
        // Start with 4K-capable SHM region (12.44 MB+)
        let four_k_shm_size = (3840 * 2160 * 3 / 2) + 4096;
        let mut sink =
            ShmSink::new(&shm_name, four_k_shm_size, resources.clone()).expect("create 4K ShmSink");

        // First submit a 4K NV12 frame
        let h4k = resources.register(Box::new(PlanarBuffer {
            format: PixelFormat::Nv12,
            width: 3840,
            height: 2160,
            planes: vec![
                PlaneDesc {
                    data: Arc::from(vec![0x80; 3840 * 2160]),
                    stride: 3840,
                },
                PlaneDesc {
                    data: Arc::from(vec![0x80; 3840 * 1080]),
                    stride: 3840,
                },
            ],
        }));
        sink.submit(Frame::new(h4k, 3840, 2160, Duration::from_millis(16), true))
            .expect("submit 4K frame");
        resources.free(h4k);

        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());
        assert!(!ctx.is_null());

        let mut view = NativisFrameView::empty();
        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert_eq!((view.width, view.height), (3840, 2160));
        assert_view_invariants(ctx, &view);
        nativis_end_frame(ctx);

        // Now submit a downscaled 1920x1080 NV12 frame (with 32-byte padded stride 1920)
        // into the existing 4K SHM region without shrinking it.
        let h1080 = resources.register(Box::new(PlanarBuffer {
            format: PixelFormat::Nv12,
            width: 1920,
            height: 1080,
            planes: vec![
                PlaneDesc {
                    data: Arc::from(vec![0x42; 1920 * 1080]),
                    stride: 1920,
                },
                PlaneDesc {
                    data: Arc::from(vec![0x24; 1920 * 540]),
                    stride: 1920,
                },
            ],
        }));
        sink.submit(Frame::new(
            h1080,
            1920,
            1080,
            Duration::from_millis(33),
            true,
        ))
        .expect("submit 1080p frame into 4K SHM");
        resources.free(h1080);

        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert_eq!(view.format, nativis_protocol::NATIVIS_FORMAT_NV12);
        assert_eq!((view.width, view.height), (1920, 1080));
        assert_eq!(view.plane_count, 2);
        assert_eq!((view.planes[0].width, view.planes[0].height), (1920, 1080));
        assert_eq!(view.planes[0].len, 1920 * 1080);
        assert_eq!((view.planes[1].width, view.planes[1].height), (960, 540));
        assert_eq!(view.planes[1].len, 1920 * 540);
        assert_view_invariants(ctx, &view);
        nativis_end_frame(ctx);

        // Also verify a downscaled ultrawide frame with padded stride (2578x1080, stride=2592 > width)
        let h_uw = resources.register(Box::new(PlanarBuffer {
            format: PixelFormat::Nv12,
            width: 2578,
            height: 1080,
            planes: vec![
                PlaneDesc {
                    data: Arc::from(vec![0x55; 2592 * 1080]),
                    stride: 2592,
                },
                PlaneDesc {
                    data: Arc::from(vec![0x66; 2592 * 540]),
                    stride: 2592,
                },
            ],
        }));
        sink.submit(Frame::new(
            h_uw,
            2578,
            1080,
            Duration::from_millis(50),
            true,
        ))
        .expect("submit padded 2578x1080 frame into 4K SHM");
        resources.free(h_uw);

        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert_eq!((view.width, view.height), (2578, 1080));
        assert_eq!(view.planes[0].stride, 2592);
        assert_eq!(view.planes[0].len, 2592 * 1080);
        assert_eq!((view.planes[1].width, view.planes[1].height), (1289, 540));
        assert_eq!(view.planes[1].stride, 2592);
        assert_eq!(view.planes[1].len, 2592 * 540);
        assert_view_invariants(ctx, &view);
        nativis_end_frame(ctx);

        nativis_destroy(ctx);
    }

    #[test]
    fn test_midstream_1080p_to_4k_resize_and_back_in_shm_consumer() {
        use nativis_core::contract::{Frame, FrameSink};
        use nativis_core::resource::{PixelFormat, PlanarBuffer, PlaneDesc, ResourceManager};
        use nativis_transport_shm::ShmSink;

        let shm_name = format!("/nativis_test_midstream_v2_{}", std::process::id());
        let resources = ResourceManager::new();
        // Start with 1080p RGBA SHM region (~8.3 MB), matching initial scale_vaapi 1080p output.
        let initial_1080p_shm = (1920 * 1080 * 4) + 4096;
        let mut sink = ShmSink::new(&shm_name, initial_1080p_shm, resources.clone())
            .expect("create 1080p ShmSink");

        let h1080 = resources.register(Box::new(PlanarBuffer {
            format: PixelFormat::Nv12,
            width: 1920,
            height: 1080,
            planes: vec![
                PlaneDesc {
                    data: Arc::from(vec![0x11; 1920 * 1080]),
                    stride: 1920,
                },
                PlaneDesc {
                    data: Arc::from(vec![0x22; 1920 * 540]),
                    stride: 1920,
                },
            ],
        }));
        sink.submit(Frame::new(
            h1080,
            1920,
            1080,
            Duration::from_millis(16),
            true,
        ))
        .expect("submit initial 1080p frame");
        resources.free(h1080);

        let shm_c_str = std::ffi::CString::new(shm_name).unwrap();
        let ctx = nativis_create_with_shm(shm_c_str.as_ptr());
        assert!(!ctx.is_null());

        let mut view = NativisFrameView::empty();
        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert_eq!((view.width, view.height), (1920, 1080));
        assert_view_invariants(ctx, &view);
        let fid_1080 = view.frame_id;
        nativis_end_frame(ctx);

        // Simulate mid-stream scale_vaapi failure -> full 3840x2160 (~12.44 MB > 8.3 MB),
        // triggering ShmSink in-place growth while consumer is attached.
        let h4k = resources.register(Box::new(PlanarBuffer {
            format: PixelFormat::Nv12,
            width: 3840,
            height: 2160,
            planes: vec![
                PlaneDesc {
                    data: Arc::from(vec![0x33; 3840 * 2160]),
                    stride: 3840,
                },
                PlaneDesc {
                    data: Arc::from(vec![0x44; 3840 * 1080]),
                    stride: 3840,
                },
            ],
        }));
        sink.submit(Frame::new(h4k, 3840, 2160, Duration::from_millis(33), true))
            .expect("submit 4K frame triggering SHM resize");
        resources.free(h4k);

        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert!(view.frame_id > fid_1080);
        assert_eq!((view.width, view.height), (3840, 2160));
        assert_eq!(view.planes[0].len, 3840 * 2160);
        assert_eq!(view.planes[1].len, 3840 * 1080);
        assert_view_invariants(ctx, &view);
        let fid_4k = view.frame_id;
        nativis_end_frame(ctx);

        // Switching back to 1080p inside the grown SHM region also stays intact.
        let h1080_back = resources.register(Box::new(PlanarBuffer {
            format: PixelFormat::Nv12,
            width: 1920,
            height: 1080,
            planes: vec![
                PlaneDesc {
                    data: Arc::from(vec![0x55; 1920 * 1080]),
                    stride: 1920,
                },
                PlaneDesc {
                    data: Arc::from(vec![0x66; 1920 * 540]),
                    stride: 1920,
                },
            ],
        }));
        sink.submit(Frame::new(
            h1080_back,
            1920,
            1080,
            Duration::from_millis(50),
            true,
        ))
        .expect("submit 1080p frame after 4K resize");
        resources.free(h1080_back);

        assert_eq!(
            nativis_acquire_frame(ctx, 0, &mut view),
            NATIVIS_FRAME_STATUS_READY
        );
        assert!(view.frame_id > fid_4k);
        assert_eq!((view.width, view.height), (1920, 1080));
        assert_view_invariants(ctx, &view);
        nativis_end_frame(ctx);

        nativis_destroy(ctx);
    }
}
