use anyhow::{Context, Result};
use crossbeam_channel::{unbounded, Sender};
use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tracing::{error, info, warn};

use nativis_asset::AssetPath;
use nativis_core::clock::MediaClock;
use nativis_core::resource::ResourceManager;
use nativis_ipc::{
    detect_environment, get_socket_path, is_daemon_running, send_command, EngineStatus, IpcCommand,
    IpcResponse, UserConfig,
};
use nativis_plugin::PluginManager;
use nativis_plugin_image::ImageBackend;
use nativis_runtime::{Runtime, RuntimeCommand, RuntimeConfig};

use nativis_core::platform::Platform;

#[cfg(not(target_os = "windows"))]
use nativis_platform_kde::KdePlatform;
#[cfg(not(target_os = "windows"))]
use nativis_platform_kde_wayland::KdeWaylandPlatform;
#[cfg(not(target_os = "windows"))]
use nativis_platform_wayland::WaylandPlatform;
#[cfg(any(not(target_os = "windows"), feature = "video"))]
use nativis_plugin_video::VideoBackend;

#[cfg(target_os = "windows")]
use nativis_platform_windows::WindowsPlatform;

#[cfg(not(target_os = "windows"))]
fn create_platform() -> Box<dyn Platform> {
    let env = detect_environment();
    let de_upper = env.desktop_environment.to_uppercase();
    if de_upper.contains("KDE") {
        if env.is_wayland {
            info!("Selected KDE Wayland Platform Adapter (Native Plasma 6 QML Plugin & POSIX SHM)");
            Box::new(KdeWaylandPlatform::new())
        } else {
            info!("Selected KDE X11 Platform Adapter (Native Plasma 5 QML Plugin & POSIX SHM)");
            Box::new(KdePlatform::new())
        }
    } else if env.is_wayland {
        info!("Selected Generic Wayland Platform Adapter (zwlr_layer_shell_v1, Layer::Background)");
        Box::new(WaylandPlatform::new())
    } else {
        info!("Selected Fallback Platform Adapter (KDE X11)");
        Box::new(KdePlatform::new())
    }
}

#[cfg(target_os = "windows")]
fn create_platform() -> Box<dyn Platform> {
    info!("Selected Windows Platform Adapter (WorkerW Desktop Injection)");
    Box::new(WindowsPlatform::new())
}

fn build_plugin_manager() -> PluginManager {
    let mut plugin_manager = PluginManager::new();
    plugin_manager.register("image_backend", || Box::new(ImageBackend::new()));
    #[cfg(any(not(target_os = "windows"), feature = "video"))]
    plugin_manager.register("video_backend", || Box::new(VideoBackend::new()));
    plugin_manager
}

const EMBEDDED_SAMPLE_IMAGE: &[u8] = include_bytes!("../assets/samples/nativis-sample.png");
const EMBEDDED_SAMPLE_VIDEO: &[u8] = include_bytes!("../assets/samples/nativis-sample.webm");

fn materialize_embedded_sample(filename: &str, bytes: &[u8]) -> Result<std::path::PathBuf> {
    let sample_dir = UserConfig::config_dir().join("samples");
    std::fs::create_dir_all(&sample_dir)?;
    let target = sample_dir.join(filename);
    let needs_write = match std::fs::metadata(&target) {
        Ok(meta) => meta.len() != bytes.len() as u64,
        Err(_) => true,
    };
    if needs_write {
        std::fs::write(&target, bytes)?;
        info!(
            "Materialized embedded CC0 sample '{}' to '{}'",
            filename,
            target.display()
        );
    }
    Ok(target)
}

fn resolve_sample_fallback_image() -> Result<std::path::PathBuf> {
    let mut candidates = vec![std::path::PathBuf::from(
        "assets/samples/nativis-sample.png",
    )];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("assets/samples/nativis-sample.png"));
            candidates.push(dir.join("nativis-sample.png"));
        }
    }
    for cand in candidates {
        if cand.is_file() {
            return Ok(cand);
        }
    }

    materialize_embedded_sample("nativis-sample.png", EMBEDDED_SAMPLE_IMAGE)
}

fn resolve_default_sample_media() -> Result<std::path::PathBuf> {
    let mut candidates = vec![
        std::path::PathBuf::from("assets/samples/nativis-sample.webm"),
        std::path::PathBuf::from("nativis-sample.webm"),
    ];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("assets/samples/nativis-sample.webm"));
            candidates.push(dir.join("nativis-sample.webm"));
        }
    }
    for cand in candidates {
        if cand.is_file() {
            return Ok(cand);
        }
    }
    materialize_embedded_sample("nativis-sample.webm", EMBEDDED_SAMPLE_VIDEO)
}

fn prepare_ui_wallpapers(plugin_manager: &PluginManager) -> Vec<nativis_core::WallpaperEntry> {
    let _ = resolve_sample_fallback_image();
    let _ = resolve_default_sample_media();
    let mut dirs = PluginManager::default_search_dirs();
    for extra in [
        std::path::PathBuf::from("assets/samples"),
        UserConfig::config_dir().join("samples"),
    ] {
        if extra.is_dir() && !dirs.contains(&extra) {
            dirs.push(extra);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let bundled = dir.join("assets/samples");
            if bundled.is_dir() && !dirs.contains(&bundled) {
                dirs.push(bundled);
            }
        }
    }
    let dir_refs: Vec<&std::path::Path> = dirs.iter().map(|p| p.as_path()).collect();
    plugin_manager.discover_wallpapers_with_thumbnails(
        &dir_refs,
        nativis_plugin::thumbnail::DEFAULT_THUMB_WIDTH,
        nativis_plugin::thumbnail::DEFAULT_THUMB_HEIGHT,
    )
}

fn apply_wallpaper_via_ipc(target_path: &str) -> Result<String, String> {
    info!("UI requested to apply wallpaper: {}", target_path);
    let cmd = IpcCommand::SetWallpaper {
        uri: target_path.to_string(),
        monitor: None,
        scaling: None,
    };
    match send_command(&cmd) {
        Ok(IpcResponse::Ok { message }) => {
            info!("Daemon applied wallpaper: {}", message);
            Ok(message)
        }
        Ok(IpcResponse::Error { message }) => {
            warn!("Daemon reported error applying wallpaper: {}", message);
            Err(message)
        }
        Ok(other) => {
            info!("Daemon response: {:?}", other);
            Ok(format!("Daemon response: {:?}", other))
        }
        Err(e) => {
            let msg = format!(
                "Could not reach daemon via IPC ({}). Engine may be offline.",
                e
            );
            warn!("{}", msg);
            Err(msg)
        }
    }
}

fn launch_ui(default_wallpaper: Option<&str>) -> Result<()> {
    ensure_daemon_running(default_wallpaper)?;
    let initial_status = match send_command(&IpcCommand::GetStatus) {
        Ok(IpcResponse::Status(status)) => status.last_error.map(|e| (e, true)),
        _ => None,
    };
    let plugin_manager = build_plugin_manager();
    let wallpapers = prepare_ui_wallpapers(&plugin_manager);
    nativis_ui::run_ui(wallpapers, initial_status, apply_wallpaper_via_ipc)
}

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let args: Vec<String> = std::env::args().collect();

    // 1. Check for platform reinstallation
    if args.iter().any(|a| a == "--reinstall-platform") {
        let mut platform = create_platform();
        platform.bootstrap(true)?;
        println!("Platform bootstrapped successfully.");
        return Ok(());
    }

    // 2. CLI commands (client/query commands must NEVER initialize or truncate NATIVIS_FRAME_TRACE)
    if args.len() > 1 {
        match args[1].as_str() {
            "--version" | "-V" | "version" => {
                println!(
                    "nativis {} ({})",
                    env!("CARGO_PKG_VERSION"),
                    nativis_core::frame_trace::git_commit()
                );
                return Ok(());
            }
            "--license" | "license" => {
                use std::io::Write;
                let _ = std::io::stdout().write_all(include_bytes!("../LICENSE"));
                return Ok(());
            }
            "--notices" | "notices" => {
                use std::io::Write;
                let _ = std::io::stdout().write_all(include_bytes!("../THIRD_PARTY_NOTICES.md"));
                return Ok(());
            }
            "--verify-ffmpeg" => {
                #[cfg(any(not(target_os = "windows"), feature = "video"))]
                {
                    let report = nativis_plugin_video::verify_lgpl_minimal_ffmpeg()
                        .map_err(|e| anyhow::anyhow!("FFmpeg verification gate failed: {}", e))?;
                    println!("avutil_license:  {}", report.avutil_license);
                    println!("avcodec_license: {}", report.avcodec_license);
                    println!("decoders:        {:?}", report.decoders);
                    println!("parsers:         {:?}", report.parsers);
                    return Ok(());
                }
                #[cfg(not(any(not(target_os = "windows"), feature = "video")))]
                {
                    anyhow::bail!("Built without video feature");
                }
            }
            "status" => {
                if is_daemon_running() {
                    match send_command(&IpcCommand::GetStatus) {
                        Ok(IpcResponse::Status(status)) => {
                            println!("🌌 Nativis Engine Status:");
                            println!("  Running:      {}", status.is_running);
                            println!("  Paused:       {}", status.is_paused);
                            println!(
                                "  Wallpaper:    {}",
                                status.active_wallpaper.as_deref().unwrap_or("None")
                            );
                            println!("  Target FPS:   {}", status.target_fps);
                            println!("  Active Sink:  {}", status.active_sink);
                            println!("  Platform:     {}", status.platform);
                        }
                        other => println!("Daemon response: {:?}", other),
                    }
                } else {
                    let env = detect_environment();
                    let cfg = UserConfig::load();
                    println!("🌌 Nativis (Daemon Offline)");
                    println!("  OS:           {}", env.os_release);
                    println!("  DE:           {}", env.desktop_environment);
                    println!("  Display:      {}", env.display_server);
                    println!("  Active Sink:  {}", env.active_sink_name);
                    println!("  Saved Config: {}", UserConfig::config_path().display());
                    println!("  Wallpaper:    {}", cfg.active_wallpaper);
                }
                return Ok(());
            }
            "pause" => {
                match send_command(&IpcCommand::Pause) {
                    Ok(_) => println!("Wallpaper paused."),
                    Err(e) => eprintln!("Error sending pause command: {}", e),
                }
                return Ok(());
            }
            "resume" => {
                match send_command(&IpcCommand::Resume) {
                    Ok(_) => println!("Wallpaper resumed."),
                    Err(e) => eprintln!("Error sending resume command: {}", e),
                }
                return Ok(());
            }
            "stop" | "--stop" | "shutdown" => {
                if is_daemon_running() {
                    match send_command(&IpcCommand::Shutdown) {
                        Ok(_) => println!("✓ Nativis daemon stopped."),
                        Err(e) => eprintln!("Error sending shutdown command: {}", e),
                    }
                } else {
                    println!("Nativis daemon is not running.");
                }
                return Ok(());
            }
            "restart" => {
                if is_daemon_running() {
                    let _ = send_command(&IpcCommand::Shutdown);
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
                let cfg = UserConfig::load();
                ensure_daemon_running(Some(&cfg.active_wallpaper))?;
                println!("✓ Nativis daemon restarted.");
                return Ok(());
            }
            "help" | "--help" | "-h" => {
                println!("🌌 Nativis Wallpaper Engine");
                println!("Usage:");
                println!("  nativis                 Launch the modern UI");
                println!("  nativis --no-gui        Start headless daemon using saved config");
                println!("  nativis <path/to/media> Set wallpaper directly");
                println!("  nativis status          Show engine status");
                println!("  nativis pause           Pause live playback");
                println!("  nativis resume          Resume live playback");
                println!("  nativis stop            Stop background daemon");
                println!("  nativis restart         Restart background daemon");
                println!("  nativis --version       Show binary version and git commit");
                println!("  nativis --license       Show Nativis license (Apache-2.0)");
                println!("  nativis --notices       Show third-party license notices");
                println!("  nativis --help          Show this help message");
                return Ok(());
            }
            "--no-gui" | "no-gui" | "--daemon" | "daemon" => {
                let cfg = UserConfig::load();
                let initial_wallpaper = args
                    .get(2)
                    .map(|s| s.as_str())
                    .unwrap_or(&cfg.active_wallpaper);
                info!(
                    "Starting Nativis background daemon (--no-gui) with wallpaper: {}",
                    initial_wallpaper
                );
                return run_daemon(Some(initial_wallpaper));
            }
            "--decode-worker" => {
                let default_media;
                let media = match args.get(2) {
                    Some(s) => s.as_str(),
                    None => {
                        default_media = resolve_default_sample_media()?
                            .to_string_lossy()
                            .into_owned();
                        &default_media
                    }
                };
                return run_decode_worker(media);
            }
            "--ui" | "ui" => {
                let cfg = UserConfig::load();
                return launch_ui(Some(&cfg.active_wallpaper));
            }

            _ => {
                let target_media = &args[1];
                if is_daemon_running() {
                    info!("Daemon is already running. Sending SetWallpaper IPC command...");
                    match send_command(&IpcCommand::SetWallpaper {
                        uri: target_media.clone(),
                        monitor: None,
                        scaling: None,
                    }) {
                        Ok(IpcResponse::Ok { message }) => {
                            println!("✓ {}", message);
                            return Ok(());
                        }
                        Ok(IpcResponse::Error { message }) => {
                            eprintln!("✗ Error setting wallpaper: {}", message);
                            return Ok(());
                        }
                        Ok(other) => {
                            println!("Daemon response: {:?}", other);
                            return Ok(());
                        }
                        Err(e) => {
                            warn!("Failed to communicate with running daemon ({}). Falling back to direct run.", e);
                        }
                    }
                } else {
                    let mut cfg = UserConfig::load();
                    cfg.active_wallpaper = target_media.clone();
                    let _ = cfg.save();
                    return run_daemon(Some(target_media));
                }
            }
        }
    }

    // Default with no arguments: Load saved user configuration and launch Modern UI!
    let cfg = UserConfig::load();
    info!(
        "No arguments provided. Launching Nativis Modern UI with saved wallpaper: {}",
        cfg.active_wallpaper
    );
    launch_ui(Some(&cfg.active_wallpaper))
}

/// Ensures the daemon is running; if not, spawns it as a detached background process.
fn ensure_daemon_running(default_wallpaper: Option<&str>) -> Result<()> {
    if !is_daemon_running() {
        info!("Spawning background Nativis Engine daemon process...");
        let current_exe = std::env::current_exe()?;
        let mut cmd = std::process::Command::new(current_exe);
        cmd.arg("--no-gui");
        if let Some(wp) = default_wallpaper {
            cmd.arg(wp);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit());

        cmd.spawn()
            .context("Failed to spawn background daemon process")?;

        // Give the daemon a moment to bind the IPC socket
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if is_daemon_running() {
                info!("Nativis daemon is online and responding via IPC.");
                break;
            }
        }
    }
    Ok(())
}

/// Runs the Nativis engine daemon with IPC listener and dynamic wallpaper orchestrator.
fn run_daemon(initial_wallpaper: Option<&str>) -> Result<()> {
    nativis_core::frame_trace::init_from_env();
    info!("Bootstrapping Nativis Daemon Engine...");

    let resources = Arc::new(ResourceManager::new());
    let current_wallpaper = Arc::new(RwLock::new(initial_wallpaper.map(|s| s.to_string())));
    let last_error: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
    // `is_paused` = explicit user pause (IPC). `platform_paused` = fullscreen/lock/display-off.
    let is_paused = Arc::new(AtomicBool::new(false));
    let platform_paused = Arc::new(AtomicBool::new(false));

    // Channel for dynamic conductor commands
    let (command_tx, command_rx) = unbounded::<RuntimeCommand>();

    // 1. Initialize Platform and Sink (keep platform alive for daemon lifetime)
    let mut platform = create_platform();

    // Wire platform events into conductor command channel (Batch 2)
    let (platform_tx, platform_rx) = unbounded::<nativis_core::platform::PlatformEvent>();
    platform.set_event_sender(platform_tx);
    let cmd_tx_bridge = command_tx.clone();
    let bridge_platform_paused = platform_paused.clone();
    std::thread::Builder::new()
        .name("nativis-platform-events".into())
        .spawn(move || {
            while let Ok(event) = platform_rx.recv() {
                match event {
                    nativis_core::platform::PlatformEvent::Pause => {
                        bridge_platform_paused.store(true, Ordering::SeqCst)
                    }
                    nativis_core::platform::PlatformEvent::Resume => {
                        bridge_platform_paused.store(false, Ordering::SeqCst)
                    }
                    nativis_core::platform::PlatformEvent::Redraw => {}
                }
                let _ = cmd_tx_bridge.send(RuntimeCommand::PlatformEvent(event));
            }
        })?;

    platform.bootstrap(false)?;
    let sink = platform.create_sink(&resources)?;

    // Publish physical display bounds after bootstrap (e.g. after DPI awareness on Windows).
    // If no active outputs are detected, clear bounds and log so backends do not downscale blindly.
    let output_sizes: Vec<(u32, u32)> = platform
        .outputs()
        .into_iter()
        .map(|o| (o.width, o.height))
        .collect();
    if let Some(bounds) = nativis_core::DisplayBoundsResource::from_outputs(&output_sizes) {
        info!(
            "Published display bounds: max={}x{} across {} output(s): {:?}",
            bounds.max_width,
            bounds.max_height,
            bounds.outputs().len(),
            bounds
                .outputs()
                .iter()
                .map(|o| format!("{}x{}", o.width, o.height))
                .collect::<Vec<_>>()
        );
        resources.set_display_bounds(bounds);
    } else {
        resources.clear_display_bounds();
        info!("Display bounds unknown (platform.outputs() returned no active modes); video/image downscale disabled");
    }

    // 2. Start IPC Server Listener
    let _ipc_handle = start_ipc_server(
        command_tx.clone(),
        resources.clone(),
        current_wallpaper.clone(),
        last_error.clone(),
        is_paused.clone(),
        platform_paused.clone(),
    );

    // 3. Initial media backend
    let default_sample_path = resolve_default_sample_media()?;
    let default_sample_str = default_sample_path.to_string_lossy().into_owned();
    let fallback_path = resolve_sample_fallback_image()?;
    let fallback_str = fallback_path.to_string_lossy().into_owned();

    let requested_uri = initial_wallpaper
        .map(|s| s.to_string())
        .unwrap_or_else(|| default_sample_str.clone());

    let plugin_manager = build_plugin_manager();
    let clock = MediaClock::new();

    // If the configured path is a missing file, log the reason and resolve fallback cleanly.
    let mut active_uri = requested_uri.clone();
    let mut active_asset_path = match AssetPath::parse(&requested_uri) {
        Ok(p) => p,
        Err(e) => {
            let msg = format!(
                "Invalid initial wallpaper URI '{}': {}. Falling back to built-in sample image '{}'.",
                requested_uri, e, fallback_str
            );
            warn!("{}", msg);
            *last_error.write() = Some(msg);
            active_uri = fallback_str.clone();
            AssetPath::parse(&fallback_str)?
        }
    };

    if !std::path::Path::new(active_asset_path.path()).exists() {
        if requested_uri == "assets/samples/nativis-sample.webm"
            || requested_uri == "assets/samples/nativis-sample.png"
        {
            info!(
                "Default sample '{}' not found in working directory; using '{}'",
                requested_uri, default_sample_str
            );
            active_uri = default_sample_str.clone();
            active_asset_path = AssetPath::parse(&default_sample_str)?;
        } else {
            let msg = format!(
                "Configured wallpaper '{}' does not exist; falling back to built-in sample image '{}'.",
                requested_uri, fallback_str
            );
            warn!("{}", msg);
            *last_error.write() = Some(msg);
            active_uri = fallback_str.clone();
            active_asset_path = AssetPath::parse(&fallback_str)?;
        }
    }

    let mut backend = match plugin_manager.open(&active_asset_path) {
        Some(b) => b,
        None => {
            let msg = format!(
                "No media plugin supports initial wallpaper '{}'; falling back to built-in sample image '{}'.",
                active_uri, fallback_str
            );
            warn!("{}", msg);
            *last_error.write() = Some(msg);
            active_uri = fallback_str.clone();
            active_asset_path = AssetPath::parse(&fallback_str)?;
            plugin_manager.open(&active_asset_path).ok_or_else(|| {
                anyhow::anyhow!("No plugin found for fallback image: {}", fallback_str)
            })?
        }
    };

    if let Err(e) = backend.open(&active_asset_path, &clock, &resources) {
        let msg = format!(
            "Failed to open initial wallpaper '{}': {}. Falling back to built-in sample image '{}'.",
            active_uri, e, fallback_str
        );
        warn!("{}", msg);
        *last_error.write() = Some(msg);
        active_uri = fallback_str.clone();
        active_asset_path = AssetPath::parse(&fallback_str)?;
        let mut fallback_backend = plugin_manager
            .open(&active_asset_path)
            .ok_or_else(|| anyhow::anyhow!("No plugin found for fallback image"))?;
        fallback_backend.open(&active_asset_path, &clock, &resources)?;
        backend = fallback_backend;
    }
    *current_wallpaper.write() = Some(active_uri);

    info!("Starting runtime conductor loop with IPC command channel...");
    let config = RuntimeConfig { target_fps: 60 };
    let runtime = Runtime::new(config);

    // Pass resources and clock into the conductor so it can handle OpenAndSwap
    // commands atomically (close old → open new, no parallel decode window).
    let runtime_resources = (*resources).clone();
    runtime.run_with_commands(
        backend,
        sink,
        command_rx,
        runtime_resources,
        clock,
        Some(active_asset_path),
    )?;

    nativis_core::frame_trace::flush_and_shutdown();
    Ok(())
}

#[cfg(unix)]
fn start_ipc_server(
    command_tx: Sender<RuntimeCommand>,
    resources: Arc<ResourceManager>,
    current_wallpaper: Arc<RwLock<Option<String>>>,
    last_error: Arc<RwLock<Option<String>>>,
    is_paused: Arc<AtomicBool>,
    platform_paused: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let socket_path = get_socket_path();
        let _ = std::fs::remove_file(&socket_path);

        use std::os::unix::net::UnixListener;
        let listener = match UnixListener::bind(&socket_path) {
            Ok(l) => l,
            Err(e) => {
                error!("Failed to bind IPC socket at {:?}: {}", socket_path, e);
                return;
            }
        };

        info!("Nativis IPC server listening at {:?}", socket_path);

        for mut stream in listener.incoming().flatten() {
            let cmd_tx = command_tx.clone();
            let res = resources.clone();
            let cur_wp = current_wallpaper.clone();
            let err_state = last_error.clone();
            let paused = is_paused.clone();
            let plat = platform_paused.clone();

            std::thread::spawn(move || {
                use std::io::{BufRead, BufReader, Write};
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() {
                    if let Ok(cmd) = serde_json::from_str::<IpcCommand>(&line) {
                        let resp = handle_ipc_command(
                            cmd, &cmd_tx, &res, &cur_wp, &err_state, &paused, &plat,
                        );
                        if let Ok(resp_json) = serde_json::to_string(&resp) {
                            let _ = stream.write_all(resp_json.as_bytes());
                            let _ = stream.write_all(b"\n");
                            let _ = stream.flush();
                        }
                    }
                }
            });
        }
    })
}

#[cfg(windows)]
fn start_ipc_server(
    command_tx: Sender<RuntimeCommand>,
    resources: Arc<ResourceManager>,
    current_wallpaper: Arc<RwLock<Option<String>>>,
    last_error: Arc<RwLock<Option<String>>>,
    is_paused: Arc<AtomicBool>,
    platform_paused: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::Foundation::*;
        use windows_sys::Win32::Storage::FileSystem::*;
        use windows_sys::Win32::System::Pipes::*;

        let pipe_path = get_socket_path();
        let wide_path: Vec<u16> = pipe_path.as_os_str().encode_wide().chain(Some(0)).collect();

        info!(
            "Nativis Windows IPC Named Pipe server listening at {:?}",
            pipe_path
        );

        loop {
            let handle = unsafe {
                CreateNamedPipeW(
                    wide_path.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    PIPE_UNLIMITED_INSTANCES,
                    4096,
                    4096,
                    0,
                    std::ptr::null(),
                )
            };

            if handle == INVALID_HANDLE_VALUE {
                error!(
                    "Failed to create Windows Named Pipe at {:?}: error code {}",
                    pipe_path,
                    unsafe { GetLastError() }
                );
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }

            let connect_res = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
            let connected = connect_res != 0 || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;

            if !connected {
                unsafe {
                    CloseHandle(handle);
                }
                continue;
            }

            let mut stream = unsafe { std::fs::File::from_raw_handle(handle as *mut _) };
            let cmd_tx = command_tx.clone();
            let res = resources.clone();
            let cur_wp = current_wallpaper.clone();
            let err_state = last_error.clone();
            let paused = is_paused.clone();
            let plat = platform_paused.clone();

            std::thread::spawn(move || {
                let stream_reader = match stream.try_clone() {
                    Ok(f) => f,
                    Err(_) => return,
                };
                let mut reader = BufReader::new(stream_reader);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() {
                    if let Ok(cmd) = serde_json::from_str::<IpcCommand>(&line) {
                        let resp = handle_ipc_command(
                            cmd, &cmd_tx, &res, &cur_wp, &err_state, &paused, &plat,
                        );
                        if let Ok(resp_json) = serde_json::to_string(&resp) {
                            let _ = stream.write_all(resp_json.as_bytes());
                            let _ = stream.write_all(b"\n");
                            let _ = stream.flush();
                        }
                    }
                }
            });
        }
    })
}

#[cfg(all(not(unix), not(windows)))]
fn start_ipc_server(
    _command_tx: Sender<RuntimeCommand>,
    _resources: Arc<ResourceManager>,
    _current_wallpaper: Arc<RwLock<Option<String>>>,
    _last_error: Arc<RwLock<Option<String>>>,
    _is_paused: Arc<AtomicBool>,
    _platform_paused: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(|| {})
}

fn handle_ipc_command(
    cmd: IpcCommand,
    command_tx: &Sender<RuntimeCommand>,
    _resources: &ResourceManager,
    current_wallpaper: &RwLock<Option<String>>,
    last_error: &RwLock<Option<String>>,
    is_paused: &AtomicBool,
    platform_paused: &AtomicBool,
) -> IpcResponse {
    match cmd {
        IpcCommand::SetWallpaper {
            uri,
            monitor,
            scaling,
        } => {
            info!(
                "IPC request: SetWallpaper -> {} (monitor={:?}, scaling={:?})",
                uri, monitor, scaling
            );
            let asset_path = match AssetPath::parse(&uri) {
                Ok(p) => p,
                Err(e) => {
                    return IpcResponse::Error {
                        message: format!("Invalid URI {}: {}", uri, e),
                    }
                }
            };

            // C3: Cheap probe first before touching or closing anything
            let file_path = std::path::Path::new(asset_path.path());
            if !file_path.exists() {
                return IpcResponse::Error {
                    message: format!("Wallpaper file does not exist: {}", file_path.display()),
                };
            }
            if let Err(e) = std::fs::File::open(file_path) {
                return IpcResponse::Error {
                    message: format!("Cannot read wallpaper file {}: {}", file_path.display(), e),
                };
            }

            let plugin_manager = build_plugin_manager();

            // Select the backend by extension only — do NOT call open() here.
            // The conductor will call close() on the old backend then open() on the new one
            // atomically via OpenAndSwap, eliminating the parallel-decode race (K4).
            let backend = match plugin_manager.open(&asset_path) {
                Some(b) => b,
                None => {
                    return IpcResponse::Error {
                        message: format!("No plugin found for {}", uri),
                    }
                }
            };

            let (reply_tx, reply_rx) = crossbeam_channel::bounded(1);
            if let Err(e) = command_tx.send(RuntimeCommand::OpenAndSwap {
                backend,
                source: asset_path,
                reply: Some(reply_tx),
            }) {
                return IpcResponse::Error {
                    message: format!("Failed to dispatch command to runtime: {}", e),
                };
            }

            // C3: Await confirmation from conductor before updating state or config
            match reply_rx.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(Ok(())) => {
                    *current_wallpaper.write() = Some(uri.clone());
                    *last_error.write() = None;

                    // Persist wallpaper choice and scaling mode in user config ONLY on verified success (C3)
                    let mut cfg = UserConfig::load();
                    cfg.active_wallpaper = uri.clone();
                    if let Some(ref s) = scaling {
                        cfg.scaling = s.clone();
                    }
                    let _ = cfg.save();

                    let target_desc = match monitor {
                        Some(ref m) => format!("monitor {}", m),
                        None => "all outputs".to_string(),
                    };
                    IpcResponse::Ok {
                        message: format!("Wallpaper set to {} on {}", uri, target_desc),
                    }
                }
                Ok(Err(err)) => {
                    let msg = format!("Failed to open wallpaper: {}", err);
                    warn!("{}", msg);
                    *last_error.write() = Some(msg.clone());
                    IpcResponse::Error { message: msg }
                }
                Err(_) => {
                    let msg = "Timed out waiting for wallpaper backend to initialize".to_string();
                    *last_error.write() = Some(msg.clone());
                    IpcResponse::Error { message: msg }
                }
            }
        }

        IpcCommand::Pause => {
            is_paused.store(true, Ordering::SeqCst);
            let _ = command_tx.send(RuntimeCommand::SetPause(true));
            IpcResponse::Ok {
                message: "Paused".into(),
            }
        }
        IpcCommand::Resume => {
            is_paused.store(false, Ordering::SeqCst);
            let _ = command_tx.send(RuntimeCommand::SetPause(false));
            IpcResponse::Ok {
                message: "Resumed".into(),
            }
        }
        IpcCommand::TogglePause => {
            let next = !is_paused.load(Ordering::SeqCst);
            is_paused.store(next, Ordering::SeqCst);
            let _ = command_tx.send(RuntimeCommand::SetPause(next));
            IpcResponse::Ok {
                message: if next {
                    "Paused".into()
                } else {
                    "Resumed".into()
                },
            }
        }
        IpcCommand::SetSpeed { speed } => {
            let mut cfg = UserConfig::load();
            cfg.playback_speed = speed;
            let _ = cfg.save();
            IpcResponse::Ok {
                message: format!("Speed set to {}", speed),
            }
        }
        IpcCommand::SetVolume { volume } => {
            let mut cfg = UserConfig::load();
            cfg.volume = volume;
            let _ = cfg.save();
            IpcResponse::Ok {
                message: format!("Volume set to {}", volume),
            }
        }
        IpcCommand::GetStatus => {
            let wp = current_wallpaper.read().clone();
            let err = last_error.read().clone();
            let env = detect_environment();
            let cfg = UserConfig::load();
            IpcResponse::Status(EngineStatus {
                is_running: true,
                is_paused: is_paused.load(Ordering::SeqCst)
                    || platform_paused.load(Ordering::SeqCst),
                active_wallpaper: wp,
                target_fps: cfg.target_fps,
                playback_speed: cfg.playback_speed,
                volume: cfg.volume,
                active_sink: env.active_sink_name,
                platform: env.desktop_environment,
                last_error: err,
            })
        }
        IpcCommand::GetConfig => IpcResponse::Config(UserConfig::load()),
        IpcCommand::SaveConfig(new_cfg) => {
            let _ = new_cfg.save();
            IpcResponse::Ok {
                message: "Config saved".into(),
            }
        }
        IpcCommand::ListWallpapers => IpcResponse::Wallpapers(vec![]),
        IpcCommand::ListPlugins => IpcResponse::Plugins(nativis_ipc::get_default_plugins()),
        IpcCommand::InstallPlugin { name } => IpcResponse::Ok {
            message: format!("Plugin '{}' installation requested", name),
        },
        IpcCommand::GetEnvironment => IpcResponse::Environment(detect_environment()),
        IpcCommand::Shutdown => {
            let _ = command_tx.send(RuntimeCommand::Stop);
            IpcResponse::Ok {
                message: "Shutdown initiated".into(),
            }
        }
    }
}

/// Out-of-process decode worker (Phase 5, D5: single executable with worker mode).
///
/// Running the heavy decoder (FFmpeg) in a worker process allows 100% of decoder
/// memory (100–400 MB anon heap) to be immediately reclaimed by the OS upon exit.
fn run_decode_worker(media_path: &str) -> Result<()> {
    nativis_core::frame_trace::init_from_env();
    info!(
        "Starting Nativis out-of-process decode worker for '{}'",
        media_path
    );
    let asset_path = AssetPath::parse(media_path)?;
    let plugin_manager = build_plugin_manager();

    let mut backend = plugin_manager
        .open(&asset_path)
        .ok_or_else(|| anyhow::anyhow!("No plugin found for worker decode of {}", media_path))?;

    let resources = Arc::new(ResourceManager::new());
    let clock = MediaClock::new();
    backend.open(&asset_path, &clock, &resources)?;
    info!(
        "Decode worker opened successfully for '{}'. Waiting on stdin for termination...",
        media_path
    );

    use std::io::BufRead;
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        match line {
            Ok(ref l) if l == "exit" || l == "stop" || l == "quit" => break,
            Err(_) => break,
            _ => {}
        }
    }

    info!("Worker received termination command / EOF. Closing backend and returning RAM to OS...");
    backend.close();
    nativis_core::frame_trace::flush_and_shutdown();
    info!("Decode worker terminated cleanly.");
    Ok(())
}
