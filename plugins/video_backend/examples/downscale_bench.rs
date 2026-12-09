//! Repeatable decode + downscale + SHM sink benchmark harness (Prompt A1).
//!
//! Runs `VideoBackend` inside `Runtime` feeding a private `ShmSink`
//! (`/nativis_bench_shm_<pid>`, never touching `/nativis_shm`), discards a
//! warmup window (default 5s), measures for >=30s, and emits one CSV row.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::unbounded;
use nativis_asset::AssetPath;
use nativis_core::clock::MediaClock;
use nativis_core::contract::{Frame, FrameSink, MediaBackend, MediaError};
use nativis_core::resource::{DisplayBoundsResource, ResourceManager};
use nativis_plugin_video::VideoBackend;
use nativis_runtime::{Runtime, RuntimeCommand, RuntimeConfig};
use nativis_transport_shm::ShmSink;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::Layer;

const CSV_HEADER: &str = "round,label,clip,decode_env,downscale_env,target_env,ffmpeg_linkage,ffmpeg_avutil,active_mode,target_res,downscale_active,warmup_s,measure_s,submitted_frames,fps_submitted,dropped_frames,cpu_1core_pct,cpu_total_pct,vm_rss_kb,rss_anon_kb,rss_shmem_kb,vm_hwm_kb,pool_hits,pool_misses,avg_decode_us,avg_transfer_us,avg_scale_us,avg_copy_us,decode_windows";

struct CountingSink {
    inner: ShmSink,
    submitted: Arc<AtomicU64>,
    measuring: Arc<AtomicBool>,
}

impl FrameSink for CountingSink {
    fn submit(&mut self, frame: Frame) -> Result<(), MediaError> {
        self.inner.submit(frame)?;
        if self.measuring.load(Ordering::Acquire) {
            self.submitted.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct DecodeWindow {
    at: Instant,
    mode: String,
    target_res: String,
    downscale: String,
    avg_decode_us: u64,
    avg_transfer_us: u64,
    avg_scale_us: u64,
    avg_copy_us: u64,
    pool_hits: u64,
    pool_misses: u64,
}

#[derive(Default)]
struct BenchLogState {
    windows: Vec<DecodeWindow>,
}

struct EventCollector {
    fields: BTreeMap<String, String>,
}

impl EventCollector {
    fn new() -> Self {
        Self {
            fields: BTreeMap::new(),
        }
    }
}

impl Visit for EventCollector {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.fields
            .insert(field.name().to_string(), format!("{value:?}"));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields
            .insert(field.name().to_string(), value.to_string());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields
            .insert(field.name().to_string(), value.to_string());
    }
}

struct BenchTracingLayer {
    state: Arc<Mutex<BenchLogState>>,
    measuring: Arc<AtomicBool>,
    dropped_frames: Arc<AtomicU64>,
}

impl<S: Subscriber> Layer<S> for BenchTracingLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut collector = EventCollector::new();
        event.record(&mut collector);
        let msg = collector
            .fields
            .get("message")
            .map(String::as_str)
            .unwrap_or("");
        let clean_msg = msg.trim_matches('"');

        if clean_msg.contains("[NATIVIS DECODE]") {
            if let Some(win) = parse_decode_log(clean_msg) {
                if let Ok(mut guard) = self.state.lock() {
                    guard.windows.push(win);
                }
            }
        } else if clean_msg.contains("VideoBackend: runtime behind decoder")
            && self.measuring.load(Ordering::Acquire)
        {
            if let Some(skipped) = collector
                .fields
                .get("skipped")
                .and_then(|v| v.parse::<u64>().ok())
            {
                self.dropped_frames.fetch_add(skipped, Ordering::Relaxed);
            }
        }
    }
}

fn extract_kv<'a>(msg: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}=");
    for token in msg.split_whitespace() {
        if let Some(val) = token.strip_prefix(&prefix) {
            return Some(val);
        }
    }
    None
}

fn strip_us_suffix(s: &str) -> Option<u64> {
    s.trim_end_matches("µs")
        .trim_end_matches("us")
        .parse::<u64>()
        .ok()
}

fn parse_decode_log(msg: &str) -> Option<DecodeWindow> {
    let mode = extract_kv(msg, "mode")?.to_string();
    let target_res = extract_kv(msg, "target")?.to_string();
    let downscale = extract_kv(msg, "downscale")?.to_string();
    let avg_decode_us = extract_kv(msg, "avg_decode_us").and_then(strip_us_suffix)?;
    let avg_transfer_us = extract_kv(msg, "avg_transfer_us").and_then(strip_us_suffix)?;
    let avg_scale_us = extract_kv(msg, "avg_scale_us").and_then(strip_us_suffix)?;
    let avg_copy_us = extract_kv(msg, "avg_copy_us").and_then(strip_us_suffix)?;
    let pool_hits = extract_kv(msg, "pool_hits")?.parse::<u64>().ok()?;
    let pool_misses = extract_kv(msg, "pool_misses")?.parse::<u64>().ok()?;
    Some(DecodeWindow {
        at: Instant::now(),
        mode,
        target_res,
        downscale,
        avg_decode_us,
        avg_transfer_us,
        avg_scale_us,
        avg_copy_us,
        pool_hits,
        pool_misses,
    })
}

fn read_proc_cpu_ticks() -> Option<(u64, u64)> {
    let content = std::fs::read_to_string("/proc/self/stat").ok()?;
    let rparen = content.rfind(')')?;
    let after = content.get(rparen + 2..)?;
    let fields: Vec<&str> = after.split_whitespace().collect();
    // After ') ': field[0]=state (3rd overall), field[11]=utime (14th), field[12]=stime (15th)
    let utime = fields.get(11)?.parse::<u64>().ok()?;
    let stime = fields.get(12)?.parse::<u64>().ok()?;
    Some((utime, stime))
}

#[derive(Default, Clone, Copy)]
struct MemSample {
    vm_rss_kb: u64,
    rss_anon_kb: u64,
    rss_shmem_kb: u64,
    vm_hwm_kb: u64,
}

fn parse_status_kb(line: &str) -> Option<u64> {
    line.split_whitespace().next()?.parse::<u64>().ok()
}

fn read_proc_mem() -> MemSample {
    let mut sample = MemSample::default();
    let Ok(content) = std::fs::read_to_string("/proc/self/status") else {
        return sample;
    };
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            sample.vm_rss_kb = parse_status_kb(rest).unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("RssAnon:") {
            sample.rss_anon_kb = parse_status_kb(rest).unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("RssShmem:") {
            sample.rss_shmem_kb = parse_status_kb(rest).unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            sample.vm_hwm_kb = parse_status_kb(rest).unwrap_or(0);
        }
    }
    sample
}

fn median_u64(values: &mut [u64]) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2
    }
}

fn csv_escape(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn parse_wx_h(s: &str) -> Option<(u32, u32)> {
    let mut parts = s.trim().split(['x', 'X']);
    let w = parts.next()?.parse::<u32>().ok()?;
    let h = parts.next()?.parse::<u32>().ok()?;
    if parts.next().is_some() || w == 0 || h == 0 {
        return None;
    }
    Some((w, h))
}

struct Args {
    clip: String,
    warmup_s: u64,
    measure_s: u64,
    target: Option<(u32, u32)>,
    round: u32,
    label: String,
    print_header: bool,
    header_only: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut clip = None;
    let mut warmup_s = 5u64;
    let mut measure_s = 30u64;
    let mut target = None;
    let mut round = 1u32;
    let mut label = String::from("default");
    let mut print_header = false;
    let mut header_only = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--clip" => clip = args.next(),
            "--warmup" => {
                warmup_s = args
                    .next()
                    .ok_or("--warmup needs seconds")?
                    .parse()
                    .map_err(|e| format!("invalid --warmup: {e}"))?;
            }
            "--duration" => {
                measure_s = args
                    .next()
                    .ok_or("--duration needs seconds")?
                    .parse()
                    .map_err(|e| format!("invalid --duration: {e}"))?;
            }
            "--target" => {
                let raw = args.next().ok_or("--target needs WxH")?;
                target = Some(parse_wx_h(&raw).ok_or_else(|| format!("invalid --target: {raw}"))?);
            }
            "--round" => {
                round = args
                    .next()
                    .ok_or("--round needs integer")?
                    .parse()
                    .map_err(|e| format!("invalid --round: {e}"))?;
            }
            "--label" => label = args.next().ok_or("--label needs value")?,
            "--print-header" => print_header = true,
            "--csv-header" => header_only = true,
            "--help" | "-h" => {
                return Err(
                    "Usage: downscale_bench --clip <path> [--warmup 5] [--duration 30] [--target WxH] [--round N] [--label STR] [--print-header] [--csv-header]"
                        .to_string(),
                );
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    if header_only {
        return Ok(Args {
            clip: String::new(),
            warmup_s,
            measure_s,
            target,
            round,
            label,
            print_header: true,
            header_only: true,
        });
    }

    let clip = clip.ok_or("--clip <path> is required")?;
    Ok(Args {
        clip,
        warmup_s,
        measure_s,
        target,
        round,
        label,
        print_header,
        header_only: false,
    })
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };

    if args.header_only {
        println!("{CSV_HEADER}");
        return;
    }

    let log_state = Arc::new(Mutex::new(BenchLogState::default()));
    let measuring = Arc::new(AtomicBool::new(false));
    let submitted_frames = Arc::new(AtomicU64::new(0));
    let dropped_frames = Arc::new(AtomicU64::new(0));

    let bench_layer = BenchTracingLayer {
        state: Arc::clone(&log_state),
        measuring: Arc::clone(&measuring),
        dropped_frames: Arc::clone(&dropped_frames),
    };
    let verbose = std::env::var("NATIVIS_BENCH_VERBOSE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let env_filter = tracing_subscriber::EnvFilter::new("info");
    if verbose {
        let subscriber = tracing_subscriber::registry()
            .with(env_filter)
            .with(bench_layer)
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr));
        let _ = tracing::subscriber::set_global_default(subscriber);
    } else {
        let subscriber = tracing_subscriber::registry()
            .with(env_filter)
            .with(bench_layer);
        let _ = tracing::subscriber::set_global_default(subscriber);
    }

    if std::env::var_os("NATIVIS_METRICS_INTERVAL").is_none() {
        std::env::set_var("NATIVIS_METRICS_INTERVAL", "60");
    }

    nativis_core::frame_trace::init_from_env();

    let resources = ResourceManager::new();
    if let Some((tw, th)) = args.target {
        if let Some(bounds) = DisplayBoundsResource::from_outputs(&[(tw, th)]) {
            resources.set_display_bounds(bounds);
        }
    }

    let shm_name = format!("/nativis_bench_shm_{}", std::process::id());
    let initial_shm_bytes = (1920 * 1080 * 4) + 4096;
    let shm_sink = ShmSink::new(&shm_name, initial_shm_bytes, resources.clone())
        .expect("create private ShmSink");
    let sink = CountingSink {
        inner: shm_sink,
        submitted: Arc::clone(&submitted_frames),
        measuring: Arc::clone(&measuring),
    };

    let asset = AssetPath::parse(&args.clip).expect("parse clip path");
    let clock = MediaClock::new();
    let mut backend = VideoBackend::new();
    backend
        .open(&asset, &clock, &resources)
        .expect("open video clip");

    let (cmd_tx, cmd_rx) = unbounded::<RuntimeCommand>();
    let runtime_resources = resources.clone();
    let runtime_handle = std::thread::Builder::new()
        .name("nativis-bench-runtime".to_string())
        .spawn(move || {
            let runtime = Runtime::new(RuntimeConfig { target_fps: 60 });
            if let Err(err) = runtime.run_with_commands(
                Box::new(backend),
                Box::new(sink),
                cmd_rx,
                runtime_resources,
                clock,
                Some(asset),
            ) {
                eprintln!("runtime error: {err}");
            }
        })
        .expect("spawn runtime thread");

    // Warmup phase (discarded)
    std::thread::sleep(Duration::from_secs(args.warmup_s));

    // Measurement window
    let measure_start = Instant::now();
    let cpu_start = read_proc_cpu_ticks().unwrap_or((0, 0));
    measuring.store(true, Ordering::Release);

    let target_dur = Duration::from_secs(args.measure_s);
    let mut rss_samples = Vec::new();
    let mut anon_samples = Vec::new();
    let mut shmem_samples = Vec::new();
    let mut peak_hwm_kb = 0u64;

    while measure_start.elapsed() < target_dur {
        let remaining = target_dur.saturating_sub(measure_start.elapsed());
        std::thread::sleep(remaining.min(Duration::from_millis(250)));
        let m = read_proc_mem();
        rss_samples.push(m.vm_rss_kb);
        anon_samples.push(m.rss_anon_kb);
        shmem_samples.push(m.rss_shmem_kb);
        peak_hwm_kb = peak_hwm_kb.max(m.vm_hwm_kb);
    }

    measuring.store(false, Ordering::Release);
    let elapsed_s = measure_start.elapsed().as_secs_f64();
    let cpu_end = read_proc_cpu_ticks().unwrap_or(cpu_start);
    let final_mem = read_proc_mem();
    peak_hwm_kb = peak_hwm_kb.max(final_mem.vm_hwm_kb);

    let _ = cmd_tx.send(RuntimeCommand::Stop);
    let _ = runtime_handle.join();
    nativis_core::frame_trace::flush_and_shutdown();

    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let delta_ticks = cpu_end.0.saturating_sub(cpu_start.0) + cpu_end.1.saturating_sub(cpu_start.1);
    let cpu_secs = delta_ticks as f64 / clk_tck;
    let cpu_1core_pct = (cpu_secs / elapsed_s.max(0.001)) * 100.0;
    let num_cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .max(1) as f64;
    let cpu_total_pct = cpu_1core_pct / num_cpus;

    let sub_count = submitted_frames.load(Ordering::Acquire);
    let fps_submitted = sub_count as f64 / elapsed_s.max(0.001);
    let dropped = dropped_frames.load(Ordering::Acquire);

    let vm_rss_kb = median_u64(&mut rss_samples);
    let rss_anon_kb = median_u64(&mut anon_samples);
    let rss_shmem_kb = median_u64(&mut shmem_samples);

    let windows_after_warmup: Vec<DecodeWindow> = {
        let guard = log_state.lock().unwrap();
        let after: Vec<DecodeWindow> = guard
            .windows
            .iter()
            .filter(|w| w.at >= measure_start)
            .cloned()
            .collect();
        // Skip the first window after measure_start if >=2 exist, because the first
        // 300-frame window typically started during warmup.
        if after.len() >= 2 {
            after[1..].to_vec()
        } else if !after.is_empty() {
            after
        } else {
            guard.windows.clone()
        }
    };

    let win_count = windows_after_warmup.len() as u64;
    let (
        active_mode,
        target_res,
        downscale_active,
        pool_hits,
        pool_misses,
        avg_decode_us,
        avg_transfer_us,
        avg_scale_us,
        avg_copy_us,
    ) = if let Some(last) = windows_after_warmup.last() {
        let sum_hits: u64 = windows_after_warmup.iter().map(|w| w.pool_hits).sum();
        let sum_misses: u64 = windows_after_warmup.iter().map(|w| w.pool_misses).sum();
        let avg_dec = windows_after_warmup
            .iter()
            .map(|w| w.avg_decode_us)
            .sum::<u64>()
            / win_count.max(1);
        let avg_xfer = windows_after_warmup
            .iter()
            .map(|w| w.avg_transfer_us)
            .sum::<u64>()
            / win_count.max(1);
        let avg_scl = windows_after_warmup
            .iter()
            .map(|w| w.avg_scale_us)
            .sum::<u64>()
            / win_count.max(1);
        let avg_cpy = windows_after_warmup
            .iter()
            .map(|w| w.avg_copy_us)
            .sum::<u64>()
            / win_count.max(1);
        (
            last.mode.clone(),
            last.target_res.clone(),
            last.downscale.clone(),
            sum_hits,
            sum_misses,
            avg_dec,
            avg_xfer,
            avg_scl,
            avg_cpy,
        )
    } else {
        (
            "unknown".to_string(),
            "unknown".to_string(),
            "unknown".to_string(),
            0,
            0,
            0,
            0,
            0,
            0,
        )
    };

    let decode_env = std::env::var("NATIVIS_DECODE").unwrap_or_else(|_| "auto".to_string());
    let downscale_env =
        std::env::var("NATIVIS_VIDEO_DOWNSCALE").unwrap_or_else(|_| "auto".to_string());
    let target_env = std::env::var("NATIVIS_TARGET_RESOLUTION").unwrap_or_else(|_| {
        args.target
            .map(|(w, h)| format!("{w}x{h}"))
            .unwrap_or_else(|| "unset".to_string())
    });

    let ffmpeg_linkage = if cfg!(feature = "vaapi") {
        "bundle-ffmpeg+vaapi"
    } else if cfg!(feature = "bundle-ffmpeg") {
        "bundle-ffmpeg"
    } else {
        "system-dynamic"
    };
    let avutil_ver = ffmpeg_next::util::version();
    let ffmpeg_avutil = format!(
        "{}.{}.{}",
        (avutil_ver >> 16) & 0xff,
        (avutil_ver >> 8) & 0xff,
        avutil_ver & 0xff
    );

    if args.print_header {
        println!("{CSV_HEADER}");
    }

    println!(
        "{},{},{},{},{},{},{},{},{},{},{},{},{:.2},{},{:.2},{},{:.2},{:.3},{},{},{},{},{},{},{},{},{},{},{}",
        args.round,
        csv_escape(&args.label),
        csv_escape(&args.clip),
        csv_escape(&decode_env),
        csv_escape(&downscale_env),
        csv_escape(&target_env),
        ffmpeg_linkage,
        ffmpeg_avutil,
        csv_escape(&active_mode),
        csv_escape(&target_res),
        csv_escape(&downscale_active),
        args.warmup_s,
        elapsed_s,
        sub_count,
        fps_submitted,
        dropped,
        cpu_1core_pct,
        cpu_total_pct,
        vm_rss_kb,
        rss_anon_kb,
        rss_shmem_kb,
        peak_hwm_kb,
        pool_hits,
        pool_misses,
        avg_decode_us,
        avg_transfer_us,
        avg_scale_us,
        avg_copy_us,
        win_count,
    );
}
