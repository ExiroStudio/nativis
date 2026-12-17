//! Opt-in per-frame memory and timing trace (`NATIVIS_FRAME_TRACE=<path.csv>`).
//!
//! Design invariants (D1/D3, `docs/FRAME_TRACE.md`):
//! - Zero cost when disabled: a single `AtomicBool::load(Ordering::Relaxed)` check,
//!   zero heap allocations, zero syscalls, zero locks.
//! - Non-blocking bounded ring (`crossbeam_channel::bounded(4096)`): full ring drops
//!   records and increments `dropped_records`, never blocking decode or rendering.
//! - Completely platform-neutral: no D3D11, DXGI, or graphics-API types here.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crossbeam_channel::{bounded, Receiver, Sender, TrySendError};

pub const TRACE_SCHEMA_VERSION: u32 = 1;
const RING_CAPACITY: usize = 4096;
const MAX_INFLIGHT_JOIN: usize = 64;

pub const CSV_HEADER: &str = "frame_idx,pts_us,resource_id,t_decode_done_ticks,t_transfer_done_ticks,t_submit_ticks,t_present_ticks,t_release_ticks,decoder_slice_idx,decoder_slice_bytes,decoder_pool_bytes,transfer_buf_bytes,slot_idx,slot_hit,slot_strong_count,slot_bytes,pool_total_bytes,sink_upload_bytes,renderer_live_bytes,live_frames,accounted_live_bytes,os_working_set_bytes,os_private_bytes,os_private_ws_bytes,gpu_local_bytes,gpu_nonlocal_bytes";

static TRACE_ENABLED: AtomicBool = AtomicBool::new(false);
static TRACER: OnceLock<Option<FrameTraceHandle>> = OnceLock::new();

#[derive(Clone, Debug, Default)]
pub struct DecodeTraceData {
    pub frame_idx: u64,
    pub pts_us: i64,
    pub resource_id: Option<u64>,
    pub t_decode_done_ticks: u64,
    pub t_transfer_done_ticks: u64,
    pub decoder_slice_idx: Option<u32>,
    pub decoder_slice_bytes: Option<u64>,
    pub decoder_pool_bytes: Option<u64>,
    pub transfer_buf_bytes: u64,
    pub slot_idx: Option<u32>,
    pub slot_hit: Option<bool>,
    pub slot_strong_count: Option<u32>,
    pub slot_bytes: u64,
    pub pool_total_bytes: u64,
    pub live_frames: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OsMemSample {
    pub working_set_bytes: Option<u64>,
    pub private_bytes: Option<u64>,
    pub private_ws_bytes: Option<u64>,
    pub gpu_local_bytes: Option<u64>,
    pub gpu_nonlocal_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct SinkTraceData {
    pub resource_id: u64,
    pub t_submit_ticks: u64,
    pub t_present_ticks: Option<u64>,
    pub sink_upload_bytes: u64,
    pub renderer_live_bytes: u64,
    pub os_sample: Option<OsMemSample>,
}

#[derive(Clone, Debug)]
pub enum TraceEvent {
    Comment(String),
    Decode(DecodeTraceData),
    Sink(SinkTraceData),
    Release {
        resource_id: u64,
        t_release_ticks: u64,
    },
    Shutdown,
}

/// Bounded non-blocking ring buffer + drop counter.
pub struct TraceRing {
    tx: Sender<TraceEvent>,
    dropped: Arc<AtomicU64>,
}

impl TraceRing {
    pub fn new(capacity: usize) -> (Self, Receiver<TraceEvent>, Arc<AtomicU64>) {
        let (tx, rx) = bounded(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        (
            Self {
                tx,
                dropped: Arc::clone(&dropped),
            },
            rx,
            dropped,
        )
    }

    #[inline]
    pub fn try_send(&self, event: TraceEvent) -> bool {
        match self.tx.try_send(event) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    pub fn send_shutdown(&self) -> bool {
        self.tx
            .send_timeout(TraceEvent::Shutdown, std::time::Duration::from_secs(2))
            .is_ok()
    }

    pub fn dropped_records(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

pub struct FrameTraceHandle {
    ring: TraceRing,
    os_sample_interval: u64,
    writer_thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// Returns the build's short git commit SHA if available at compile time.
pub fn git_commit() -> &'static str {
    option_env!("NATIVIS_GIT_COMMIT")
        .or(option_env!("NATIVIS_GIT_SHA"))
        .unwrap_or("unknown")
}

#[inline(always)]
pub fn is_enabled() -> bool {
    TRACE_ENABLED.load(Ordering::Relaxed)
}

/// Initialize global frame trace from `NATIVIS_FRAME_TRACE` if set.
/// Safe to call multiple times (only initializes once).
pub fn init_from_env() {
    let _ = TRACER.get_or_init(|| {
        let path_str = match std::env::var("NATIVIS_FRAME_TRACE") {
            Ok(p) if !p.trim().is_empty() => p,
            _ => return None,
        };
        let os_interval = std::env::var("NATIVIS_FRAME_TRACE_OS_INTERVAL")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(1);
        match start_file_tracer(Path::new(&path_str), os_interval) {
            Ok(handle) => {
                TRACE_ENABLED.store(true, Ordering::Release);
                Some(handle)
            }
            Err(e) => {
                tracing::warn!(
                    path = %path_str,
                    error = %e,
                    "NATIVIS_FRAME_TRACE failed to open output CSV; trace disabled"
                );
                None
            }
        }
    });
}

pub fn os_sample_interval() -> u64 {
    TRACER
        .get()
        .and_then(|opt| opt.as_ref())
        .map_or(1, |h| h.os_sample_interval)
}

pub fn should_sample_os(frame_index: u64) -> bool {
    let interval = os_sample_interval().max(1);
    frame_index.is_multiple_of(interval)
}

/// Returns current high-resolution monotonic ticks (`QueryPerformanceCounter` on Windows,
/// `CLOCK_MONOTONIC` nanoseconds on Linux).
#[inline]
pub fn now_ticks() -> u64 {
    #[cfg(target_os = "windows")]
    {
        extern "system" {
            fn QueryPerformanceCounter(lp_performance_count: *mut i64) -> i32;
        }
        let mut count: i64 = 0;
        unsafe {
            QueryPerformanceCounter(&mut count);
        }
        count.max(0) as u64
    }
    #[cfg(target_os = "linux")]
    {
        #[repr(C)]
        struct Timespec {
            tv_sec: i64,
            tv_nsec: i64,
        }
        extern "C" {
            fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
        }
        const CLOCK_MONOTONIC: i32 = 1;
        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        unsafe {
            clock_gettime(CLOCK_MONOTONIC, &mut ts);
        }
        (ts.tv_sec.max(0) as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec.max(0) as u64)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        static START: OnceLock<std::time::Instant> = OnceLock::new();
        let origin = START.get_or_init(std::time::Instant::now);
        origin.elapsed().as_nanos() as u64
    }
}

pub fn counter_freq_hz() -> u64 {
    #[cfg(target_os = "windows")]
    {
        extern "system" {
            fn QueryPerformanceFrequency(lp_frequency: *mut i64) -> i32;
        }
        let mut freq: i64 = 0;
        unsafe {
            QueryPerformanceFrequency(&mut freq);
        }
        freq.max(1) as u64
    }
    #[cfg(not(target_os = "windows"))]
    {
        1_000_000_000
    }
}

/// Reads current process memory on Linux from `/proc/self/statm`.
/// Returns `(working_set_bytes, private_est_bytes)`.
#[cfg(target_os = "linux")]
pub fn read_linux_statm() -> OsMemSample {
    extern "C" {
        fn getpagesize() -> i32;
    }
    static PAGE_SIZE: OnceLock<u64> = OnceLock::new();
    let page_size = *PAGE_SIZE.get_or_init(|| unsafe { getpagesize() }.max(4096) as u64);

    let Ok(raw) = std::fs::read_to_string("/proc/self/statm") else {
        return OsMemSample::default();
    };
    let mut parts = raw.split_whitespace();
    let _size = parts.next();
    let resident = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let shared = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    OsMemSample {
        working_set_bytes: Some(resident.saturating_mul(page_size)),
        private_bytes: Some(resident.saturating_sub(shared).saturating_mul(page_size)),
        private_ws_bytes: None,
        gpu_local_bytes: None,
        gpu_nonlocal_bytes: None,
    }
}

#[cfg(not(target_os = "linux"))]
pub fn read_linux_statm() -> OsMemSample {
    OsMemSample::default()
}

pub fn record_comment(line: impl Into<String>) {
    if !is_enabled() {
        return;
    }
    if let Some(Some(h)) = TRACER.get() {
        h.ring.try_send(TraceEvent::Comment(line.into()));
    }
}

pub fn record_decode(data: DecodeTraceData) {
    if !is_enabled() {
        return;
    }
    if let Some(Some(h)) = TRACER.get() {
        h.ring.try_send(TraceEvent::Decode(data));
    }
}

pub fn record_sink(data: SinkTraceData) {
    if !is_enabled() {
        return;
    }
    if let Some(Some(h)) = TRACER.get() {
        h.ring.try_send(TraceEvent::Sink(data));
    }
}

#[inline]
pub fn record_release(resource_id: u64) {
    if !is_enabled() {
        return;
    }
    if let Some(Some(h)) = TRACER.get() {
        h.ring.try_send(TraceEvent::Release {
            resource_id,
            t_release_ticks: now_ticks(),
        });
    }
}

pub fn flush_and_shutdown() {
    TRACE_ENABLED.store(false, Ordering::Release);
    if let Some(Some(h)) = TRACER.get() {
        let _ = h.ring.send_shutdown();
        if let Ok(mut guard) = h.writer_thread.lock() {
            if let Some(join) = guard.take() {
                let _ = join.join();
            }
        }
    }
}

fn start_file_tracer(path: &Path, os_sample_interval: u64) -> std::io::Result<FrameTraceHandle> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let file = File::create(path)?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);

    let anchor_utc_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let anchor_ticks = now_ticks();
    let freq_hz = counter_freq_hz();
    let git_commit = git_commit();
    let platform = std::env::consts::OS;

    let env_val = |k: &str| std::env::var(k).unwrap_or_else(|_| "unset".to_string());
    writeln!(writer, "# schema={TRACE_SCHEMA_VERSION}")?;
    writeln!(writer, "# git_commit={git_commit}")?;
    writeln!(writer, "# platform={platform}")?;
    writeln!(writer, "# anchor_utc_ms={anchor_utc_ms}")?;
    writeln!(writer, "# anchor_counter_ticks={anchor_ticks}")?;
    writeln!(writer, "# counter_freq_hz={freq_hz}")?;
    writeln!(writer, "# os_sample_interval={os_sample_interval}")?;
    writeln!(
        writer,
        "# env_decode={} env_downscale={} env_target_res={} env_d3d11_zero_copy={} env_d3d11_gpu_pref={}",
        env_val("NATIVIS_DECODE"),
        env_val("NATIVIS_VIDEO_DOWNSCALE"),
        env_val("NATIVIS_TARGET_RESOLUTION"),
        env_val("NATIVIS_D3D11_ZERO_COPY"),
        env_val("NATIVIS_D3D11_GPU_PREFERENCE"),
    )?;
    writeln!(writer, "{CSV_HEADER}")?;
    writer.flush()?;

    let (ring, rx, dropped) = TraceRing::new(RING_CAPACITY);
    let join = std::thread::Builder::new()
        .name("nativis-frame-trace".to_string())
        .spawn(move || {
            run_writer_loop(writer, rx, dropped);
        })?;

    Ok(FrameTraceHandle {
        ring,
        os_sample_interval,
        writer_thread: std::sync::Mutex::new(Some(join)),
    })
}

struct PendingJoinedFrame {
    decode: DecodeTraceData,
    sink: Option<SinkTraceData>,
    t_release_ticks: Option<u64>,
}

fn fmt_opt<T: std::fmt::Display>(v: Option<T>) -> String {
    match v {
        Some(x) => x.to_string(),
        None => String::new(),
    }
}

fn write_joined_row<W: Write>(writer: &mut W, entry: &PendingJoinedFrame) -> std::io::Result<()> {
    let d = &entry.decode;
    let s = entry.sink.as_ref();
    let os = s.and_then(|x| x.os_sample);
    let sink_upload = s.map(|x| x.sink_upload_bytes);
    let renderer_live = s.map(|x| x.renderer_live_bytes);
    let accounted_live = d
        .pool_total_bytes
        .saturating_add(d.transfer_buf_bytes)
        .saturating_add(sink_upload.unwrap_or(0));

    writeln!(
        writer,
        "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
        d.frame_idx,
        d.pts_us,
        fmt_opt(d.resource_id),
        d.t_decode_done_ticks,
        d.t_transfer_done_ticks,
        fmt_opt(s.map(|x| x.t_submit_ticks)),
        fmt_opt(s.and_then(|x| x.t_present_ticks)),
        fmt_opt(entry.t_release_ticks),
        fmt_opt(d.decoder_slice_idx),
        fmt_opt(d.decoder_slice_bytes),
        fmt_opt(d.decoder_pool_bytes),
        d.transfer_buf_bytes,
        fmt_opt(d.slot_idx),
        fmt_opt(d.slot_hit.map(u8::from)),
        fmt_opt(d.slot_strong_count),
        d.slot_bytes,
        d.pool_total_bytes,
        fmt_opt(sink_upload),
        fmt_opt(renderer_live),
        d.live_frames,
        accounted_live,
        fmt_opt(os.and_then(|o| o.working_set_bytes)),
        fmt_opt(os.and_then(|o| o.private_bytes)),
        fmt_opt(os.and_then(|o| o.private_ws_bytes)),
        fmt_opt(os.and_then(|o| o.gpu_local_bytes)),
        fmt_opt(os.and_then(|o| o.gpu_nonlocal_bytes)),
    )
}

fn run_writer_loop<W: Write>(mut writer: W, rx: Receiver<TraceEvent>, dropped: Arc<AtomicU64>) {
    let mut inflight: HashMap<u64, PendingJoinedFrame> = HashMap::new();
    let mut fifo_ids: std::collections::VecDeque<u64> = std::collections::VecDeque::new();
    let mut written_since_flush = 0u32;

    while let Ok(ev) = rx.recv() {
        match ev {
            TraceEvent::Comment(line) => {
                let clean = line.trim_start_matches('#').trim();
                let _ = writeln!(writer, "# {clean}");
                let _ = writer.flush();
            }
            TraceEvent::Decode(decode) => {
                if let Some(res_id) = decode.resource_id {
                    let pending = PendingJoinedFrame {
                        decode,
                        sink: None,
                        t_release_ticks: None,
                    };
                    inflight.insert(res_id, pending);
                    fifo_ids.push_back(res_id);
                    while fifo_ids.len() > MAX_INFLIGHT_JOIN {
                        if let Some(old_id) = fifo_ids.pop_front() {
                            if let Some(evicted) = inflight.remove(&old_id) {
                                let _ = write_joined_row(&mut writer, &evicted);
                                written_since_flush += 1;
                            }
                        }
                    }
                } else {
                    // Frame dropped in VideoBackend::update() before registration.
                    let pending = PendingJoinedFrame {
                        decode,
                        sink: None,
                        t_release_ticks: None,
                    };
                    let _ = write_joined_row(&mut writer, &pending);
                    written_since_flush += 1;
                }
            }
            TraceEvent::Sink(sink) => {
                if let Some(entry) = inflight.get_mut(&sink.resource_id) {
                    entry.sink = Some(sink);
                }
            }
            TraceEvent::Release {
                resource_id,
                t_release_ticks,
            } => {
                if let Some(mut entry) = inflight.remove(&resource_id) {
                    entry.t_release_ticks = Some(t_release_ticks);
                    let _ = write_joined_row(&mut writer, &entry);
                    written_since_flush += 1;
                }
            }
            TraceEvent::Shutdown => break,
        }

        if written_since_flush >= 32 {
            let _ = writer.flush();
            written_since_flush = 0;
        }
    }

    for id in fifo_ids {
        if let Some(entry) = inflight.remove(&id) {
            let _ = write_joined_row(&mut writer, &entry);
        }
    }
    let drop_total = dropped.load(Ordering::Relaxed);
    if drop_total > 0 {
        let _ = writeln!(writer, "# dropped_records={drop_total}");
    }
    let _ = writer.flush();
}

/// Computes nearest-rank percentile (`pct` in `0.0..=1.0`) from an already-sorted slice.
pub fn percentile_u64(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let clamped = pct.clamp(0.0, 1.0);
    let idx = ((sorted.len() - 1) as f64 * clamped).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_trace_performs_no_io_and_reports_false() {
        assert!(!TRACE_ENABLED.load(Ordering::Relaxed));
        // Calling helpers when disabled is a no-op and does not panic or block.
        record_comment("ignored");
        record_release(42);
    }

    #[test]
    fn ring_drops_without_blocking_when_full_and_counts_drops() {
        let (ring, rx, _dropped) = TraceRing::new(2);
        assert!(ring.try_send(TraceEvent::Comment("a".into())));
        assert!(ring.try_send(TraceEvent::Comment("b".into())));
        // Channel full -> must return false immediately without blocking and increment dropped
        assert!(!ring.try_send(TraceEvent::Comment("c".into())));
        assert!(!ring.try_send(TraceEvent::Comment("d".into())));
        assert_eq!(ring.dropped_records(), 2);

        drop(ring);
        assert_eq!(rx.iter().count(), 2);
    }

    #[test]
    fn writer_joins_decode_sink_release_into_schema1_csv() {
        let (ring, rx, dropped) = TraceRing::new(16);
        ring.try_send(TraceEvent::Comment(
            "dxgi_adapter name=Intel_UHD vendor_id=0x8086 device_id=0xA7A0 luid=0x0000000000012345"
                .into(),
        ));
        ring.try_send(TraceEvent::Comment(
            "present_stats t=1500 monitor=0 calls=30 new=30 repeat=0 block_us_p50=120 block_us_p99=900 sync_interval=1".into(),
        ));
        ring.try_send(TraceEvent::Comment(
            "throttler event=pause reason=DesktopOccluded t=2000".into(),
        ));
        ring.try_send(TraceEvent::Comment(
            "first_present_after_resume t=3000".into(),
        ));
        ring.try_send(TraceEvent::Decode(DecodeTraceData {
            frame_idx: 0,
            pts_us: 16_667,
            resource_id: Some(7),
            t_decode_done_ticks: 1000,
            t_transfer_done_ticks: 1200,
            decoder_slice_idx: Some(3),
            decoder_slice_bytes: Some(12_441_600),
            decoder_pool_bytes: Some(298_598_400),
            transfer_buf_bytes: 3_110_400,
            slot_idx: Some(0),
            slot_hit: Some(false),
            slot_strong_count: Some(0),
            slot_bytes: 3_110_400,
            pool_total_bytes: 3_110_400,
            live_frames: 1,
        }));
        ring.try_send(TraceEvent::Sink(SinkTraceData {
            resource_id: 7,
            t_submit_ticks: 1300,
            t_present_ticks: Some(1500),
            sink_upload_bytes: 4_147_200,
            renderer_live_bytes: 16_588_800,
            os_sample: Some(OsMemSample {
                working_set_bytes: Some(150_000_000),
                private_bytes: Some(120_000_000),
                private_ws_bytes: None,
                gpu_local_bytes: Some(0),
                gpu_nonlocal_bytes: Some(300_000_000),
            }),
        }));
        ring.try_send(TraceEvent::Release {
            resource_id: 7,
            t_release_ticks: 1600,
        });
        ring.try_send(TraceEvent::Shutdown);

        let mut buf: Vec<u8> = Vec::new();
        run_writer_loop(&mut buf, rx, dropped);
        let out = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert!(
            lines[0].starts_with("# dxgi_adapter ") && lines[0].contains("luid=0x0000000000012345")
        );
        assert_eq!(
            lines[1],
            "# present_stats t=1500 monitor=0 calls=30 new=30 repeat=0 block_us_p50=120 block_us_p99=900 sync_interval=1"
        );
        assert_eq!(
            lines[2],
            "# throttler event=pause reason=DesktopOccluded t=2000"
        );
        assert_eq!(lines[3], "# first_present_after_resume t=3000");
        let cols: Vec<&str> = lines[4].trim().split(',').collect();
        assert_eq!(cols.len(), CSV_HEADER.split(',').count());
        assert_eq!(cols[0], "0");
        assert_eq!(cols[1], "16667");
        assert_eq!(cols[2], "7");
        assert_eq!(cols[5], "1300");
        assert_eq!(cols[6], "1500");
        assert_eq!(cols[7], "1600");
        assert_eq!(cols[8], "3"); // decoder_slice_idx
        assert_eq!(cols[10], "298598400"); // decoder_pool_bytes
        assert_eq!(cols[20], "10368000"); // accounted_live_bytes = 3110400 + 3110400 + 4147200
        assert_eq!(cols[22], "120000000"); // os_private_bytes
        assert_eq!(cols[25], "300000000"); // gpu_nonlocal_bytes
    }

    #[test]
    fn percentile_u64_computes_expected_ranks() {
        assert_eq!(percentile_u64(&[], 0.50), 0);
        assert_eq!(percentile_u64(&[42], 0.99), 42);
        assert_eq!(percentile_u64(&[10, 20, 30, 40, 50], 0.50), 30);
        let vals: Vec<u64> = (1..=100).collect();
        // (100 - 1) * 0.50 = 49.5 -> round() = 50 -> vals[50] == 51
        assert_eq!(percentile_u64(&vals, 0.50), 51);
        assert_eq!(percentile_u64(&vals, 0.99), 99);
    }

    #[test]
    fn file_tracer_shutdown_joins_writer_and_flushes() {
        let dir = std::env::temp_dir().join(format!(
            "nativis_ft_join_test_{}_{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let path = dir.join("trace.csv");
        let handle = start_file_tracer(&path, 1).expect("start_file_tracer");
        handle
            .ring
            .try_send(TraceEvent::Comment("test_event_1".into()));
        assert!(handle.ring.send_shutdown());
        if let Ok(mut guard) = handle.writer_thread.lock() {
            if let Some(join) = guard.take() {
                join.join().expect("join writer thread");
            }
        }
        let body = std::fs::read_to_string(&path).expect("read trace");
        assert!(body.contains("# schema=1"));
        assert!(body.contains("# test_event_1"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
