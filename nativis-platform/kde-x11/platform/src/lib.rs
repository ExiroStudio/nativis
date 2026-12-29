use anyhow::{anyhow, Context, Result};
use nativis_core::contract::FrameSink;
use nativis_core::platform::Platform;
use nativis_core::resource::ResourceManager;
use nativis_transport_shm::ShmSink;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tracing::{info, warn};

pub struct KdePlatform {
    installed_plugin_dir: PathBuf,
    event_sender: Option<nativis_core::platform::PlatformEventSender>,
}

const METADATA_JSON: &[u8] = include_bytes!("../../../../platforms/kde-x11/metadata.json");
const MANIFEST_TOML: &[u8] = include_bytes!("../../../../platforms/kde-x11/manifest.toml");
const MAIN_QML: &[u8] = include_bytes!("../../../../platforms/kde-x11/contents/ui/main.qml");
const QMLDIR: &[u8] = include_bytes!("../../../../platforms/kde-x11/contents/ui/qmldir");
const ROOT_LICENSE: &[u8] = include_bytes!("../../../../LICENSE");
const THIRD_PARTY_NOTICES: &[u8] = include_bytes!("../../../../THIRD_PARTY_NOTICES.md");
const QT_LGPL_3_0: &[u8] = include_bytes!("../../../../licenses/LGPL-3.0.txt");
const QT_GPL_3_0: &[u8] = include_bytes!("../../../../licenses/GPL-3.0.txt");
include!(concat!(env!("OUT_DIR"), "/embedded_bundle.rs"));

fn install_embedded_bundle(target_dir: &Path) -> Result<()> {
    let plugin_so = LIBNATIVISPLUGIN_SO.ok_or_else(|| {
        anyhow!(
            "Embedded KDE X11 libnativisplugin.so not compiled into binary; run 'cargo xtask bundle-kde' before building"
        )
    })?;
    let core_so = LIBNATIVIS_V1_CORE_SO.ok_or_else(|| {
        anyhow!(
            "Embedded KDE X11 libnativis_v1_core.so not compiled into binary; run 'cargo xtask bundle-kde' before building"
        )
    })?;

    let ui_dir = target_dir.join("contents/ui");
    let licenses_dir = target_dir.join("licenses");
    fs::create_dir_all(&ui_dir)?;
    fs::create_dir_all(&licenses_dir)?;

    fs::write(target_dir.join("metadata.json"), METADATA_JSON)?;
    fs::write(target_dir.join("manifest.toml"), MANIFEST_TOML)?;
    fs::write(target_dir.join("LICENSE"), ROOT_LICENSE)?;
    fs::write(
        target_dir.join("THIRD_PARTY_NOTICES.md"),
        THIRD_PARTY_NOTICES,
    )?;
    fs::write(licenses_dir.join("LGPL-3.0.txt"), QT_LGPL_3_0)?;
    fs::write(licenses_dir.join("GPL-3.0.txt"), QT_GPL_3_0)?;

    fs::write(ui_dir.join("main.qml"), MAIN_QML)?;
    fs::write(ui_dir.join("qmldir"), QMLDIR)?;
    fs::write(ui_dir.join("libnativisplugin.so"), plugin_so)?;
    fs::write(ui_dir.join("libnativis_v1_core.so"), core_so)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(
            ui_dir.join("libnativisplugin.so"),
            fs::Permissions::from_mode(0o755),
        );
        let _ = fs::set_permissions(
            ui_dir.join("libnativis_v1_core.so"),
            fs::Permissions::from_mode(0o755),
        );
    }

    Ok(())
}

fn file_differs_from_bytes(path: &Path, expected: &[u8]) -> bool {
    match fs::read(path) {
        Ok(actual) => actual.as_slice() != expected,
        Err(_) => true,
    }
}

fn file_differs_from_path(dst: &Path, src: &Path) -> bool {
    match (fs::read(dst), fs::read(src)) {
        (Ok(a), Ok(b)) => a != b,
        _ => true,
    }
}

impl KdePlatform {
    pub fn new() -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        let installed_plugin_dir =
            Path::new(&home).join(".local/share/plasma/wallpapers/com.nativis.wallpaper");

        Self {
            installed_plugin_dir,
            event_sender: None,
        }
    }
}

impl Default for KdePlatform {
    fn default() -> Self {
        Self::new()
    }
}

impl KdePlatform {
    fn is_installed_stale(&self, disk_bundle: Option<&Path>) -> bool {
        let checks = [
            "metadata.json",
            "manifest.toml",
            "LICENSE",
            "THIRD_PARTY_NOTICES.md",
            "licenses/LGPL-3.0.txt",
            "licenses/GPL-3.0.txt",
            "contents/ui/main.qml",
            "contents/ui/qmldir",
            "contents/ui/libnativisplugin.so",
            "contents/ui/libnativis_v1_core.so",
        ];

        if let Some(bundle_dir) = disk_bundle {
            return checks.iter().any(|rel| {
                file_differs_from_path(&self.installed_plugin_dir.join(rel), &bundle_dir.join(rel))
            });
        }

        if file_differs_from_bytes(
            &self.installed_plugin_dir.join("metadata.json"),
            METADATA_JSON,
        ) || file_differs_from_bytes(
            &self.installed_plugin_dir.join("manifest.toml"),
            MANIFEST_TOML,
        ) || file_differs_from_bytes(&self.installed_plugin_dir.join("LICENSE"), ROOT_LICENSE)
            || file_differs_from_bytes(
                &self.installed_plugin_dir.join("THIRD_PARTY_NOTICES.md"),
                THIRD_PARTY_NOTICES,
            )
            || file_differs_from_bytes(
                &self.installed_plugin_dir.join("licenses/LGPL-3.0.txt"),
                QT_LGPL_3_0,
            )
            || file_differs_from_bytes(
                &self.installed_plugin_dir.join("licenses/GPL-3.0.txt"),
                QT_GPL_3_0,
            )
            || file_differs_from_bytes(
                &self.installed_plugin_dir.join("contents/ui/main.qml"),
                MAIN_QML,
            )
            || file_differs_from_bytes(
                &self.installed_plugin_dir.join("contents/ui/qmldir"),
                QMLDIR,
            )
        {
            return true;
        }

        if let Some(plugin_so) = LIBNATIVISPLUGIN_SO {
            if file_differs_from_bytes(
                &self
                    .installed_plugin_dir
                    .join("contents/ui/libnativisplugin.so"),
                plugin_so,
            ) {
                return true;
            }
        }
        if let Some(core_so) = LIBNATIVIS_V1_CORE_SO {
            if file_differs_from_bytes(
                &self
                    .installed_plugin_dir
                    .join("contents/ui/libnativis_v1_core.so"),
                core_so,
            ) {
                return true;
            }
        }

        false
    }

    fn check_and_install_bundle(&self, force: bool) -> Result<bool> {
        let bundle_dir = find_bundle_dir();
        let disk_bundle_ready = bundle_dir.join("contents/ui/libnativisplugin.so").exists()
            && bundle_dir
                .join("contents/ui/libnativis_v1_core.so")
                .exists();

        let main_qml = self.installed_plugin_dir.join("contents/ui/main.qml");
        let plugin_so = self
            .installed_plugin_dir
            .join("contents/ui/libnativisplugin.so");

        let stale = if disk_bundle_ready {
            self.is_installed_stale(Some(&bundle_dir))
        } else {
            self.is_installed_stale(None)
        };
        let needs_install = force || !main_qml.exists() || !plugin_so.exists() || stale;

        if needs_install {
            info!(
                "Installing KDE Plasma 5 wallpaper package into {:?} (force={}, stale={})...",
                self.installed_plugin_dir, force, stale
            );
            fs::create_dir_all(&self.installed_plugin_dir)?;

            if disk_bundle_ready {
                info!("Installing from disk bundle directory: {:?}", bundle_dir);
                copy_dir_all(&bundle_dir, &self.installed_plugin_dir)
                    .context("Failed to copy KDE Plasma 5 wallpaper package from disk")?;
            } else {
                info!("Complete disk bundle not found. Extracting embedded KDE Plasma 5 wallpaper package into {:?}", self.installed_plugin_dir);
                install_embedded_bundle(&self.installed_plugin_dir)
                    .context("Failed to unpack embedded KDE Plasma 5 wallpaper package")?;
            }

            // Refresh sycoca cache if kbuildsycoca is available
            for sycoca_cmd in &["kbuildsycoca5", "kbuildsycoca6"] {
                if let Ok(status) = Command::new(sycoca_cmd)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                {
                    if status.success() {
                        info!("Refreshed KDE sycoca cache using {}", sycoca_cmd);
                        break;
                    }
                }
            }

            info!("KDE Plasma 5 wallpaper package installed successfully.");
            return Ok(true);
        }

        Ok(false)
    }

    fn reload_plasma(&self) -> Result<()> {
        info!("Applying Nativis wallpaper to Plasma 5 via DBus...");
        let script = "var Desktops = desktops(); for (i=0;i<Desktops.length;i++) { d = Desktops[i]; d.wallpaperPlugin = 'org.kde.image'; d.wallpaperPlugin = 'com.nativis.wallpaper'; }";

        for qdbus_cmd in &["qdbus", "qdbus-qt5", "qdbus5"] {
            let output = Command::new(qdbus_cmd)
                .args([
                    "org.kde.plasmashell",
                    "/PlasmaShell",
                    "org.kde.PlasmaShell.evaluateScript",
                    script,
                ])
                .output();

            match output {
                Ok(out) if out.status.success() => {
                    info!(
                        "Plasma 5 wallpaper plugin reloaded successfully using {}.",
                        qdbus_cmd
                    );
                    return Ok(());
                }
                Ok(out) => {
                    warn!("{} reload script returned non-zero: {:?}", qdbus_cmd, out);
                }
                Err(_) => {
                    // Try next command
                }
            }
        }

        warn!("Could not find working qdbus executable (tried qdbus, qdbus-qt5, qdbus5).");
        Ok(())
    }
}

impl Platform for KdePlatform {
    fn bootstrap(&mut self, force: bool) -> Result<()> {
        info!("Bootstrapping KdePlatform (force={})...", force);

        // 1. Check and install bundle if necessary or forced
        let installed = self.check_and_install_bundle(force)?;

        // 2. Reload plasmashell if we installed or updated
        if installed {
            self.reload_plasma()?;
        }

        Ok(())
    }

    fn set_event_sender(&mut self, sender: nativis_core::platform::PlatformEventSender) {
        let sender_clone = sender.clone();
        std::thread::Builder::new()
            .name("nativis-dbus-screensaver".into())
            .spawn(move || {
                run_screensaver_monitor(sender_clone);
            })
            .ok();

        #[cfg(feature = "x11-fullscreen")]
        {
            let sender_fs = sender.clone();
            std::thread::Builder::new()
                .name("nativis-x11-fullscreen".into())
                .spawn(move || {
                    run_x11_fullscreen_monitor(sender_fs);
                })
                .ok();
        }

        self.event_sender = Some(sender);
    }

    fn create_sink(&self, resources: &ResourceManager) -> Result<Box<dyn FrameSink>> {
        let shm_size = detect_initial_shm_size();
        let sink =
            ShmSink::new("/nativis_shm", shm_size, resources.clone()).map_err(|e| anyhow!(e))?;
        Ok(Box::new(sink))
    }

    fn outputs(&self) -> Vec<nativis_core::platform::OutputInfo> {
        if let Some(text) =
            run_command_stdout_with_timeout("kscreen-doctor", &["-o"], OUTPUT_PROBE_TIMEOUT)
        {
            let parsed = parse_kscreen_doctor_outputs(&text);
            if !parsed.is_empty() {
                return parsed;
            }
        }

        if let Some(text) =
            run_command_stdout_with_timeout("xrandr", &["--query"], OUTPUT_PROBE_TIMEOUT)
        {
            let parsed = parse_xrandr_outputs(&text);
            if !parsed.is_empty() {
                return parsed;
            }
        }

        warn!("KDE X11 output detection failed (kscreen-doctor and xrandr yielded no active outputs); reporting unknown bounds");
        Vec::new()
    }
}

const OUTPUT_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(2500);

fn run_command_stdout_with_timeout(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;

    let mut child = match Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            warn!(
                "Failed to run {} {:?} ({}); reporting unknown bounds",
                program, args, e
            );
            return None;
        }
    };

    let stdout_pipe = child.stdout.take();
    let reader_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = reader_handle.join().unwrap_or_default();
                if status.success() {
                    return Some(String::from_utf8_lossy(&bytes).into_owned());
                }
                warn!(
                    status = ?status.code(),
                    "{} {:?} failed; reporting unknown bounds",
                    program,
                    args
                );
                return None;
            }
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    warn!(
                        timeout_ms = timeout.as_millis() as u64,
                        "{} {:?} timed out; killing and reporting unknown bounds", program, args
                    );
                    let _ = child.kill();
                    let _ = child.wait();
                    drop(reader_handle);
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => {
                warn!("Error waiting on {} {:?}: {}; killing", program, args, e);
                let _ = child.kill();
                let _ = child.wait();
                drop(reader_handle);
                return None;
            }
        }
    }
}

fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for nc in chars.by_ref() {
                    if nc.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_mode_token(token: &str) -> Option<(u32, u32, u32)> {
    if !token.contains('*') {
        return None;
    }
    let after_colon = token.split_once(':').map(|(_, r)| r).unwrap_or(token);
    let (res_part, rate_part) = match after_colon.split_once('@') {
        Some((r, hz)) => (r, Some(hz)),
        None => (after_colon.trim_end_matches(['*', '!']), None),
    };
    let (w_str, h_str) = res_part.split_once('x')?;
    let w = w_str.trim().parse::<u32>().ok()?;
    let h = h_str.trim().parse::<u32>().ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    let refresh_mhz = rate_part
        .and_then(|s| s.trim_end_matches(['*', '!']).parse::<f64>().ok())
        .map(|hz| (hz * 1000.0).round() as u32)
        .filter(|&mhz| mhz > 0)
        .unwrap_or(60000);
    Some((w, h, refresh_mhz))
}

/// Parses `kscreen-doctor -o` output into physical-pixel `OutputInfo` entries.
pub fn parse_kscreen_doctor_outputs(raw: &str) -> Vec<nativis_core::platform::OutputInfo> {
    let clean = strip_ansi_escapes(raw);

    struct PendingOutput {
        id: String,
        name: String,
        enabled: bool,
        connected: bool,
        priority: Option<u32>,
        x: i32,
        y: i32,
        scale: f64,
        rotation: u32,
        active_mode: Option<(u32, u32, u32)>,
        in_modes: bool,
    }

    let mut pending: Vec<PendingOutput> = Vec::new();
    let mut current: Option<PendingOutput> = None;

    for raw_line in clean.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Output:") {
            if let Some(prev) = current.take() {
                pending.push(prev);
            }
            let mut parts = rest.split_whitespace();
            let idx_str = parts.next().unwrap_or("0");
            let name = parts.next().unwrap_or("unknown").to_string();
            let uuid = parts.next().unwrap_or(idx_str).to_string();
            current = Some(PendingOutput {
                id: uuid,
                name,
                enabled: false,
                connected: false,
                priority: None,
                x: 0,
                y: 0,
                scale: 1.0,
                rotation: 1,
                active_mode: None,
                in_modes: false,
            });
            continue;
        }

        let Some(ref mut cur) = current else {
            continue;
        };

        if trimmed == "enabled" {
            cur.enabled = true;
            cur.in_modes = false;
        } else if trimmed == "disabled" {
            cur.enabled = false;
            cur.in_modes = false;
        } else if trimmed == "connected" {
            cur.connected = true;
            cur.in_modes = false;
        } else if trimmed == "disconnected" {
            cur.connected = false;
            cur.in_modes = false;
        } else if let Some(prio) = trimmed.strip_prefix("priority ") {
            cur.in_modes = false;
            cur.priority = prio.trim().parse::<u32>().ok();
        } else if let Some(scale_str) = trimmed.strip_prefix("Scale:") {
            cur.in_modes = false;
            if let Ok(s) = scale_str.trim().parse::<f64>() {
                if s > 0.0 {
                    cur.scale = s;
                }
            }
        } else if let Some(rot_str) = trimmed.strip_prefix("Rotation:") {
            cur.in_modes = false;
            if let Ok(r) = rot_str.trim().parse::<u32>() {
                cur.rotation = r;
            }
        } else if let Some(geom) = trimmed.strip_prefix("Geometry:") {
            cur.in_modes = false;
            let mut gparts = geom.split_whitespace();
            if let Some(pos) = gparts.next() {
                if let Some((xs, ys)) = pos.split_once(',') {
                    if let (Ok(x), Ok(y)) = (xs.parse::<i32>(), ys.parse::<i32>()) {
                        cur.x = x;
                        cur.y = y;
                    }
                }
            }
        } else if let Some(modes_rest) = trimmed.strip_prefix("Modes:") {
            cur.in_modes = true;
            for tok in modes_rest.split_whitespace() {
                if let Some(m) = parse_mode_token(tok) {
                    cur.active_mode = Some(m);
                }
            }
        } else if cur.in_modes
            && trimmed
                .split_whitespace()
                .next()
                .and_then(|tok| tok.split_once(':'))
                .is_some_and(|(id, rest)| {
                    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && rest.contains('x')
                })
        {
            for tok in trimmed.split_whitespace() {
                if let Some(m) = parse_mode_token(tok) {
                    cur.active_mode = Some(m);
                }
            }
        } else {
            cur.in_modes = false;
        }
    }
    if let Some(last) = current {
        pending.push(last);
    }

    let mut out: Vec<nativis_core::platform::OutputInfo> = Vec::new();
    let has_priority_one = pending
        .iter()
        .any(|p| p.enabled && p.connected && p.active_mode.is_some() && p.priority == Some(1));

    for p in pending {
        if !p.enabled || !p.connected {
            continue;
        }
        let Some((mut width, mut height, refresh_rate_mhz)) = p.active_mode else {
            continue;
        };
        if p.rotation == 2 || p.rotation == 8 {
            std::mem::swap(&mut width, &mut height);
        }
        let is_primary = if has_priority_one {
            p.priority == Some(1)
        } else {
            out.is_empty()
        };
        out.push(nativis_core::platform::OutputInfo {
            id: p.id,
            name: p.name,
            x: p.x,
            y: p.y,
            width,
            height,
            scale_factor: p.scale,
            refresh_rate_mhz,
            is_primary,
        });
    }
    out
}

/// Fallback parser for `xrandr --query` output on X11 sessions without KScreen.
pub fn parse_xrandr_outputs(raw: &str) -> Vec<nativis_core::platform::OutputInfo> {
    let mut outputs = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current_primary = false;
    let mut current_pos: (i32, i32) = (0, 0);
    let mut current_geom_size: Option<(u32, u32)> = None;
    let mut current_active_mode: Option<(u32, u32, u32)> = None;

    let flush = |outputs: &mut Vec<nativis_core::platform::OutputInfo>,
                 name: Option<String>,
                 is_primary: bool,
                 pos: (i32, i32),
                 geom_size: Option<(u32, u32)>,
                 active_mode: Option<(u32, u32, u32)>| {
        if let Some(name) = name {
            if let Some((w, h, mhz)) =
                active_mode.or_else(|| geom_size.map(|(gw, gh)| (gw, gh, 60000)))
            {
                if w > 0 && h > 0 {
                    outputs.push(nativis_core::platform::OutputInfo {
                        id: name.clone(),
                        name,
                        x: pos.0,
                        y: pos.1,
                        width: w,
                        height: h,
                        scale_factor: 1.0,
                        refresh_rate_mhz: mhz,
                        is_primary,
                    });
                }
            }
        }
    };

    for line in raw.lines() {
        if !line.starts_with(' ') && !line.starts_with('\t') {
            flush(
                &mut outputs,
                current_name.take(),
                current_primary,
                current_pos,
                current_geom_size.take(),
                current_active_mode.take(),
            );
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 && parts[1] == "connected" {
                current_name = Some(parts[0].to_string());
                current_primary = parts.get(2) == Some(&"primary");
                current_pos = (0, 0);
                for token in &parts[2..] {
                    if let Some((wh, rest)) = token.split_once('+') {
                        if let Some((w_s, h_s)) = wh.split_once('x') {
                            if let (Ok(w), Ok(h)) = (w_s.parse::<u32>(), h_s.parse::<u32>()) {
                                current_geom_size = Some((w, h));
                                if let Some((x_s, y_s)) = rest.split_once('+') {
                                    if let (Ok(x), Ok(y)) = (x_s.parse::<i32>(), y_s.parse::<i32>())
                                    {
                                        current_pos = (x, y);
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
            }
        } else if current_name.is_some() && line.contains('*') {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if let Some(res_tok) = parts.first() {
                if let Some((w_s, h_s)) = res_tok.split_once('x') {
                    if let (Ok(w), Ok(h)) = (w_s.parse::<u32>(), h_s.parse::<u32>()) {
                        let mhz = parts[1..]
                            .iter()
                            .find(|t| t.contains('*'))
                            .and_then(|t| t.trim_end_matches(['*', '+']).parse::<f64>().ok())
                            .map(|hz| (hz * 1000.0).round() as u32)
                            .filter(|&m| m > 0)
                            .unwrap_or(60000);
                        current_active_mode = Some((w, h, mhz));
                    }
                }
            }
        }
    }
    flush(
        &mut outputs,
        current_name.take(),
        current_primary,
        current_pos,
        current_geom_size.take(),
        current_active_mode.take(),
    );

    if !outputs.is_empty() && !outputs.iter().any(|o| o.is_primary) {
        outputs[0].is_primary = true;
    }
    outputs
}

fn detect_initial_shm_size() -> usize {
    // Try to detect primary display resolution via kscreen-doctor (bounded timeout)
    if let Some(text) =
        run_command_stdout_with_timeout("kscreen-doctor", &["-o"], OUTPUT_PROBE_TIMEOUT)
    {
        for line in text.lines() {
            if let Some(geom_idx) = line.find("Geometry:") {
                let part = line[geom_idx + "Geometry:".len()..].trim();
                if let Some(res) = part.split_whitespace().nth(1) {
                    let mut dims = res.split('x');
                    if let (Some(w_str), Some(h_str)) = (dims.next(), dims.next()) {
                        if let (Ok(w), Ok(h)) = (w_str.parse::<usize>(), h_str.parse::<usize>()) {
                            if w > 0 && h > 0 {
                                let size = (w * h * 4) + 4096;
                                info!(
                                    "Detected display resolution {}x{}; initialized SHM to {} bytes (~{:.1} MB)",
                                    w, h, size, size as f64 / (1024.0 * 1024.0)
                                );
                                return size;
                            }
                        }
                    }
                }
            }
        }
    }
    // Baseline fallback: 1080p RGBA + header (~8.3 MB)
    let default_size = (1920 * 1080 * 4) + 4096;
    info!(
        "Display resolution auto-detect unavailable; using baseline 1080p SHM size ({} bytes)",
        default_size
    );
    default_size
}

/// Listens for freedesktop ScreenSaver ActiveChanged signals to pause/resume playback
/// when the screen locks or display enters sleep mode (0.00% CPU when occluded).
fn run_screensaver_monitor(sender: nativis_core::platform::PlatformEventSender) {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let child = Command::new("dbus-monitor")
        .arg("--session")
        .arg("type='signal',interface='org.freedesktop.ScreenSaver',member='ActiveChanged'")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();

    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(
                "Failed to spawn dbus-monitor ({}); lock/screen-off pausing is disabled",
                e
            );
            return;
        }
    };
    {
        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.contains("boolean true") {
                    info!("Linux ScreenSaver active: pausing desktop wallpaper (0.00% CPU)");
                    let _ = sender.send(nativis_core::platform::PlatformEvent::Pause);
                } else if trimmed.contains("boolean false") {
                    info!("Linux ScreenSaver inactive: resuming desktop wallpaper");
                    let _ = sender.send(nativis_core::platform::PlatformEvent::Resume);
                }
            }
        }
        tracing::warn!("dbus-monitor exited; lock/screen-off pausing has stopped");
        let _ = child.kill();
    }
}

#[cfg(feature = "x11-fullscreen")]
fn run_x11_fullscreen_monitor(sender: nativis_core::platform::PlatformEventSender) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, EventMask};

    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        warn!("Failed to connect to X11 server for fullscreen detection");
        return;
    };

    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;

    if conn
        .change_window_attributes(
            root,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE),
        )
        .is_err()
    {
        return;
    }
    let _ = conn.flush();

    let Ok(net_active_cookie) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW") else {
        return;
    };
    let Ok(net_state_cookie) = conn.intern_atom(false, b"_NET_WM_STATE") else {
        return;
    };
    let Ok(net_fullscreen_cookie) = conn.intern_atom(false, b"_NET_WM_STATE_FULLSCREEN") else {
        return;
    };

    let Ok(net_active) = net_active_cookie.reply().map(|r| r.atom) else {
        return;
    };
    let Ok(net_state) = net_state_cookie.reply().map(|r| r.atom) else {
        return;
    };
    let Ok(net_fullscreen) = net_fullscreen_cookie.reply().map(|r| r.atom) else {
        return;
    };

    let mut is_fullscreen = false;

    loop {
        let Ok(event) = conn.wait_for_event() else {
            break;
        };
        if let x11rb::protocol::Event::PropertyNotify(ev) = event {
            if ev.atom == net_active || ev.atom == net_state {
                let active_win = conn
                    .get_property(false, root, net_active, AtomEnum::WINDOW, 0, 1)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .and_then(|r| r.value32().and_then(|mut v| v.next()));

                let mut current_fs = false;
                if let Some(win) = active_win {
                    if let Ok(cookie) =
                        conn.get_property(false, win, net_state, AtomEnum::ATOM, 0, 32)
                    {
                        if let Ok(reply) = cookie.reply() {
                            if let Some(atoms) = reply.value32() {
                                current_fs = atoms.into_iter().any(|a| a == net_fullscreen);
                            }
                        }
                    }
                }

                if current_fs != is_fullscreen {
                    is_fullscreen = current_fs;
                    if is_fullscreen {
                        info!(
                            "X11 active window entered fullscreen: pausing wallpaper (0.00% CPU)"
                        );
                        let _ = sender.send(nativis_core::platform::PlatformEvent::Pause);
                    } else {
                        info!("X11 active window exited fullscreen: resuming wallpaper");
                        let _ = sender.send(nativis_core::platform::PlatformEvent::Resume);
                    }
                }
            }
        }
    }
}

impl Drop for KdePlatform {
    fn drop(&mut self) {
        info!("KdePlatform cleaning up...");
        // Here we could unmap SHM or do DBus teardown if needed.
        // For PoC, the OS cleans up our SHM because we don't unlink it if plasma is still using it,
        // or we do unlink it if we want it to die with us.
    }
}

fn find_bundle_dir() -> PathBuf {
    let local = Path::new("./platforms/kde-x11");
    if local.exists() {
        return local.to_path_buf();
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let next_to_exe = parent.join("platforms/kde-x11");
            if next_to_exe.exists() {
                return next_to_exe;
            }
        }
    }
    PathBuf::from("./platforms/kde-x11")
}

fn copy_dir_all(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    fs::create_dir_all(&dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.as_ref().join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(entry.path(), dst_path)?;
        } else {
            fs::copy(entry.path(), dst_path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{parse_kscreen_doctor_outputs, parse_xrandr_outputs};

    #[test]
    fn parses_kscreen_doctor_with_scale_and_multi_monitor() {
        let sample = "\
Output: 1 DP-1 uuid-1
\tenabled
\tconnected
\tpriority 1
\tModes:  1:3840x2160@60.00*!
\tGeometry: 0,0 1920x1080
\tScale: 2
\tRotation: 1
Output: 2 HDMI-A-1 uuid-2
\tenabled
\tconnected
\tpriority 2
\tModes:  1:2560x1440@144.00*
\tGeometry: 1920,0 2560x1440
\tScale: 1
\tRotation: 1
";
        let outputs = parse_kscreen_doctor_outputs(sample);
        assert_eq!(outputs.len(), 2);
        assert_eq!((outputs[0].width, outputs[0].height), (3840, 2160));
        assert!(outputs[0].is_primary);
        assert_eq!((outputs[1].width, outputs[1].height), (2560, 1440));
        assert!(!outputs[1].is_primary);
    }

    #[test]
    fn parses_xrandr_multi_monitor_and_ignores_disconnected() {
        let sample = "\
Screen 0: minimum 8 x 8, current 6400 x 2160, maximum 32767 x 32767
DP-1 connected primary 3840x2160+0+0 (normal left inverted right x axis y axis) 600mm x 340mm
   3840x2160     60.00*+  50.00
   1920x1080     60.00
HDMI-1 disconnected (normal left inverted right x axis y axis)
DP-2 connected 2560x1440+3840+0 (normal left inverted right x axis y axis) 600mm x 340mm
   2560x1440    143.91*+  60.00
";
        let outputs = parse_xrandr_outputs(sample);
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].name, "DP-1");
        assert_eq!((outputs[0].width, outputs[0].height), (3840, 2160));
        assert_eq!(outputs[0].refresh_rate_mhz, 60000);
        assert!(outputs[0].is_primary);

        assert_eq!(outputs[1].name, "DP-2");
        assert_eq!((outputs[1].width, outputs[1].height), (2560, 1440));
        assert_eq!(outputs[1].x, 3840);
        assert!(!outputs[1].is_primary);

        assert!(parse_xrandr_outputs("").is_empty());
    }

    #[test]
    fn parses_wrapped_multiline_modes_list() {
        let sample = "\
Output: 1 DP-1 uuid-wrap
\tenabled
\tconnected
\tpriority 1
\tModes:  1:3840x2160@60.00  2:2560x1440@60.00
\t        3:1920x1080@144.00*!  4:1280x720@60.00
\tCustom modes: None
\tGeometry: 0,0 1920x1080
\tScale: 1
\tRotation: 1
";
        let outputs = parse_kscreen_doctor_outputs(sample);
        assert_eq!(outputs.len(), 1);
        assert_eq!((outputs[0].width, outputs[0].height), (1920, 1080));
        assert_eq!(outputs[0].refresh_rate_mhz, 144000);
    }

    #[test]
    fn output_probe_timeout_kills_hanging_command_without_blocking() {
        let start = std::time::Instant::now();
        let res = super::run_command_stdout_with_timeout(
            "sh",
            &["-c", "sleep 5"],
            std::time::Duration::from_millis(80),
        );
        let elapsed = start.elapsed();
        assert!(res.is_none(), "timed-out command must return None");
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "timed-out command blocked too long: {elapsed:?}"
        );
    }
}
