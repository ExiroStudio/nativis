#[cfg(windows)]
use anyhow::Context;
use anyhow::{bail, Result};
#[cfg(windows)]
use tracing::{debug, info, warn};

#[cfg(windows)]
use std::ffi::OsStr;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
#[cfg(windows)]
use windows_sys::Win32::Foundation::*;
#[cfg(windows)]
use windows_sys::Win32::Graphics::Gdi::*;
#[cfg(windows)]
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::*;

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

use crate::throttler::Throttler;
use std::sync::Arc;

#[cfg(windows)]
#[derive(Clone, Copy)]
struct MonitorWindowInfo {
    screen_x: i32,
    screen_y: i32,
    width: u32,
    height: u32,
}

#[cfg(windows)]
fn build_monitor_windows_list() -> Vec<MonitorWindowInfo> {
    let monitors = crate::monitor::enumerate_monitors();
    if monitors.is_empty() {
        let (x, y, width, height) = crate::monitor::get_virtual_screen_bounds();
        return vec![MonitorWindowInfo {
            screen_x: x,
            screen_y: y,
            width,
            height,
        }];
    }

    // Place primary monitor at index 0 so SwapChain[0] drives VSync.
    let mut ordered: Vec<MonitorWindowInfo> = Vec::with_capacity(monitors.len());
    for m in monitors.iter().filter(|m| m.is_primary) {
        ordered.push(MonitorWindowInfo {
            screen_x: m.rect.0,
            screen_y: m.rect.1,
            width: m.width.max(1),
            height: m.height.max(1),
        });
    }
    for m in monitors.iter().filter(|m| !m.is_primary) {
        ordered.push(MonitorWindowInfo {
            screen_x: m.rect.0,
            screen_y: m.rect.1,
            width: m.width.max(1),
            height: m.height.max(1),
        });
    }
    ordered
}

pub struct WorkerWContext {
    pub progman_hwnd: isize,
    pub workerw_hwnd: isize,
    pub wallpaper_hwnd: Arc<std::sync::atomic::AtomicIsize>,
    pub wallpaper_hwnds: Arc<parking_lot::RwLock<Vec<isize>>>,
    pub width: u32,
    pub height: u32,
    pub throttler: Arc<Throttler>,
    #[cfg(windows)]
    pub renderer: Arc<parking_lot::Mutex<Option<crate::d3d11_renderer::D3D11Renderer>>>,
    #[cfg(windows)]
    thread_handle: Option<std::thread::JoinHandle<()>>,
    #[cfg(windows)]
    recovery_thread_handle: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
struct EnumState {
    workerw_hwnd: HWND,
}

#[cfg(windows)]
unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam as *mut EnumState);
    let shelldll = FindWindowExW(
        hwnd,
        std::ptr::null_mut(),
        to_wide("SHELLDLL_DefView").as_ptr(),
        std::ptr::null(),
    );
    if !shelldll.is_null() {
        // Found WorkerW that contains the desktop icons!
        // The next WorkerW directly behind it in z-order is the target desktop background.
        let next_workerw = FindWindowExW(
            std::ptr::null_mut(),
            hwnd,
            to_wide("WorkerW").as_ptr(),
            std::ptr::null(),
        );
        if !next_workerw.is_null() {
            state.workerw_hwnd = next_workerw;
            return 0; // Stop enumeration
        }
    }
    1 // Continue enumeration
}

#[cfg(windows)]
thread_local! {
    static OPEN_WALLPAPER_WINDOWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(windows)]
unsafe extern "system" fn wallpaper_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1, // Suppress default background erase (avoids flickering)
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            BeginPaint(hwnd, &mut ps);
            EndPaint(hwnd, &ps);
            0
        }
        WM_POWERBROADCAST => {
            if wparam == PBT_POWERSETTINGCHANGE as usize {
                crate::throttler::on_power_broadcast(lparam);
            }
            1
        }
        WM_WTSSESSION_CHANGE => {
            crate::throttler::on_session_change(wparam);
            0
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                let mw = (mi.rcMonitor.right - mi.rcMonitor.left).max(1);
                let mh = (mi.rcMonitor.bottom - mi.rcMonitor.top).max(1);
                let parent = GetParent(hwnd);
                let mut pt = POINT {
                    x: mi.rcMonitor.left,
                    y: mi.rcMonitor.top,
                };
                if !parent.is_null() {
                    ScreenToClient(parent, &mut pt);
                }
                debug!(
                    "Display configuration or DPI changed for HWND 0x{:X}. Repositioning to ({}, {}) {}x{}",
                    hwnd as usize, pt.x, pt.y, mw, mh
                );
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    pt.x,
                    pt.y,
                    mw,
                    mh,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                );
            }
            crate::throttler::on_display_changed();
            0
        }
        WM_DESTROY => {
            let remaining = OPEN_WALLPAPER_WINDOWS.with(|c| {
                let next = c.get().saturating_sub(1);
                c.set(next);
                next
            });
            if remaining == 0 {
                PostQuitMessage(0);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(windows)]
unsafe fn discover_workerw(progman: HWND) -> HWND {
    // Topology A: Windows 11 24H2+ (WorkerW as direct child of Progman)
    let child_workerw = FindWindowExW(
        progman,
        std::ptr::null_mut(),
        to_wide("WorkerW").as_ptr(),
        std::ptr::null(),
    );
    if !child_workerw.is_null() {
        return child_workerw;
    }

    // Topology B: Classic Windows 10 & Windows 11 < 24H2 (WorkerW as sibling via EnumWindows)
    let mut state = EnumState {
        workerw_hwnd: std::ptr::null_mut(),
    };
    EnumWindows(Some(enum_windows_proc), &mut state as *mut _ as LPARAM);
    state.workerw_hwnd
}

impl WorkerWContext {
    #[cfg(windows)]
    pub fn new() -> Result<Self> {
        info!("Initializing Windows WorkerW desktop injection...");

        let monitor_infos = build_monitor_windows_list();
        info!(
            "Preparing {} independent per-monitor wallpaper viewport(s)",
            monitor_infos.len()
        );

        unsafe {
            // 1. Locate Progman window
            let progman = FindWindowW(to_wide("Progman").as_ptr(), std::ptr::null());
            if progman.is_null() {
                bail!("Progman window not found. Windows Explorer shell is not running.");
            }
            debug!("Found Progman window handle: 0x{:X}", progman as usize);

            // 2. Trigger Explorer to spawn WorkerW behind SHELLDLL_DefView
            let combinations: [(usize, isize); 3] = [
                (0x0000000D, 1), // Win 10 22H2 / Modern
                (0, 0),          // Classic Aero
                (0x0000000D, 0), // Fallback
            ];

            let mut target_workerw: HWND = std::ptr::null_mut();
            for (wparam, lparam) in combinations {
                let mut result: usize = 0;
                let _ = SendMessageTimeoutW(
                    progman,
                    0x052C, // WM_SPAWN_WORKER
                    wparam,
                    lparam,
                    SMTO_NORMAL,
                    1000,
                    &mut result,
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
                target_workerw = discover_workerw(progman);
                if !target_workerw.is_null() {
                    info!(
                        "WorkerW found (0x{:X}) after 0x052C with wParam=0x{:X}, lParam={}",
                        target_workerw as usize, wparam, lparam
                    );
                    break;
                }
            }

            let is_fallback_progman = target_workerw.is_null();
            if is_fallback_progman {
                warn!("Specific WorkerW not found via dual-topology discovery; falling back to Progman (0x{:X})", progman as usize);
                target_workerw = progman;
            }

            // 3. Create one dedicated child HWND per monitor on the background window thread
            let (window_targets, thread_handle) = spawn_wallpaper_windows_thread(
                target_workerw as usize,
                is_fallback_progman,
                monitor_infos,
            )?;

            let primary_hwnd = window_targets.first().map_or(0, |t| t.0 as isize);
            let primary_w = window_targets.first().map_or(1920, |t| t.1);
            let primary_h = window_targets.first().map_or(1080, |t| t.2);
            let all_hwnds: Vec<isize> = window_targets.iter().map(|t| t.0 as isize).collect();

            let throttler = Arc::new(Throttler::new(0, progman as isize, target_workerw as isize));
            throttler.set_wallpaper_hwnd(primary_hwnd);
            throttler.evaluate();

            let d3d_targets: Vec<crate::d3d11_renderer::MonitorWindowTarget> = window_targets
                .iter()
                .map(
                    |&(hwnd, width, height)| crate::d3d11_renderer::MonitorWindowTarget {
                        hwnd: windows::Win32::Foundation::HWND(hwnd as *mut _),
                        width,
                        height,
                    },
                )
                .collect();

            let renderer =
                match crate::d3d11_renderer::D3D11Renderer::new_for_outputs(&d3d_targets, 1) {
                    Ok(r) => Arc::new(parking_lot::Mutex::new(Some(r))),
                    Err(e) => {
                        warn!("Failed to create initial D3D11Renderer: {:?}", e);
                        Arc::new(parking_lot::Mutex::new(None))
                    }
                };

            let wallpaper_hwnd_atomic = Arc::new(std::sync::atomic::AtomicIsize::new(primary_hwnd));
            let wallpaper_hwnds_lock = Arc::new(parking_lot::RwLock::new(all_hwnds));

            // 4. Setup hidden top-level window to recover on Explorer restart (C1 / TaskbarCreated)
            let recovery_ctx = Arc::new(RecoveryContext {
                wallpaper_hwnd: Arc::clone(&wallpaper_hwnd_atomic),
                wallpaper_hwnds: Arc::clone(&wallpaper_hwnds_lock),
                renderer: Arc::clone(&renderer),
                throttler: Arc::clone(&throttler),
                resources: parking_lot::Mutex::new(None),
                generation: std::sync::atomic::AtomicU64::new(1),
            });
            *RECOVERY_CTX.write() = Some(recovery_ctx);
            let recovery_thread = spawn_recovery_listener();

            info!(
                "WorkerW desktop injection successful. Primary HWND: 0x{:X} ({}x{}), total outputs: {}",
                primary_hwnd,
                primary_w,
                primary_h,
                window_targets.len()
            );

            Ok(Self {
                progman_hwnd: progman as isize,
                workerw_hwnd: target_workerw as isize,
                wallpaper_hwnd: wallpaper_hwnd_atomic,
                wallpaper_hwnds: wallpaper_hwnds_lock,
                width: primary_w,
                height: primary_h,
                throttler,
                renderer,
                thread_handle: Some(thread_handle),
                recovery_thread_handle: Some(recovery_thread),
            })
        }
    }

    #[cfg(windows)]
    pub fn set_resources(&self, resources: nativis_core::resource::ResourceManager) {
        if let Some(ctx) = RECOVERY_CTX.read().as_ref() {
            *ctx.resources.lock() = Some(resources);
        }
    }

    #[cfg(not(windows))]
    pub fn new() -> Result<Self> {
        bail!("Windows WorkerW is only supported on Windows targets");
    }
}

#[cfg(windows)]
type SpawnedWindows = Vec<(usize, u32, u32)>;

#[cfg(windows)]
unsafe fn spawn_wallpaper_windows_thread(
    parent_for_thread: usize,
    is_fallback_progman: bool,
    monitor_infos: Vec<MonitorWindowInfo>,
) -> Result<(SpawnedWindows, std::thread::JoinHandle<()>)> {
    let (tx, rx) = std::sync::mpsc::channel::<Result<SpawnedWindows>>();

    let thread_handle = std::thread::spawn(move || {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = to_wide("NativisWallpaperWindowClass");

        let wnd_class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wallpaper_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&wnd_class);

        let (vx, vy, _vcx, _vcy) = crate::monitor::get_virtual_screen_bounds();
        let parent_hwnd = parent_for_thread as HWND;
        let mut created_targets = Vec::with_capacity(monitor_infos.len());
        let mut primary_hwnd_for_hooks: HWND = std::ptr::null_mut();

        for (idx, m) in monitor_infos.iter().enumerate() {
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class_name.as_ptr(),
                to_wide("Nativis Wallpaper").as_ptr(),
                WS_POPUP,
                m.screen_x,
                m.screen_y,
                m.width as i32,
                m.height as i32,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            );

            if hwnd.is_null() {
                let err = GetLastError();
                for (prev_hwnd, _, _) in &created_targets {
                    DestroyWindow(*prev_hwnd as HWND);
                }
                let _ = tx.send(Err(anyhow::anyhow!(
                    "Failed to create wallpaper window for monitor {}, error: {}",
                    idx,
                    err
                )));
                return;
            }

            // Convert style to WS_CHILD before SetParent
            let current_style = GetWindowLongPtrW(hwnd, GWL_STYLE);
            let new_style = (current_style & !(WS_POPUP as isize)) | (WS_CHILD as isize);
            SetWindowLongPtrW(hwnd, GWL_STYLE, new_style);

            // Attach to WorkerW or Progman
            SetParent(hwnd, parent_hwnd);

            // Convert monitor screen coordinates into WorkerW client coordinates
            // (crucial when secondary monitors sit at negative offsets like (1001, -720))
            let mut pt = POINT {
                x: m.screen_x,
                y: m.screen_y,
            };
            let (client_x, client_y) = if ScreenToClient(parent_hwnd, &mut pt) != 0 {
                (pt.x, pt.y)
            } else {
                (m.screen_x - vx, m.screen_y - vy)
            };

            let (insert_after, insert_flags) = if is_fallback_progman {
                (
                    HWND_BOTTOM,
                    SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                )
            } else {
                (
                    std::ptr::null_mut(),
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
                )
            };

            SetWindowPos(
                hwnd,
                insert_after,
                client_x,
                client_y,
                m.width as i32,
                m.height as i32,
                insert_flags,
            );

            info!(
                "Created Monitor {} child HWND 0x{:X}: screen=({}, {}) client=({}, {}) size={}x{}",
                idx, hwnd as usize, m.screen_x, m.screen_y, client_x, client_y, m.width, m.height
            );

            if idx == 0 {
                primary_hwnd_for_hooks = hwnd;
            }
            created_targets.push((hwnd as usize, m.width, m.height));
        }

        OPEN_WALLPAPER_WINDOWS.with(|c| c.set(created_targets.len()));

        // Register display power, session notifications, and WinEvent hook once on primary HWND
        let power_notify = if !primary_hwnd_for_hooks.is_null() {
            let pn = windows::Win32::System::Power::RegisterPowerSettingNotification(
                windows::Win32::Foundation::HANDLE(primary_hwnd_for_hooks as _),
                &windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE,
                windows::Win32::UI::WindowsAndMessaging::REGISTER_NOTIFICATION_FLAGS(0),
            );
            let _ = windows::Win32::System::RemoteDesktop::WTSRegisterSessionNotification(
                windows::Win32::Foundation::HWND(primary_hwnd_for_hooks as _),
                0,
            );
            pn
        } else {
            Err(windows::core::Error::empty())
        };

        let winevent_hook = windows::Win32::UI::Accessibility::SetWinEventHook(
            windows::Win32::UI::WindowsAndMessaging::EVENT_SYSTEM_FOREGROUND,
            windows::Win32::UI::WindowsAndMessaging::EVENT_SYSTEM_FOREGROUND,
            windows::Win32::Foundation::HMODULE::default(),
            Some(crate::throttler::winevent_proc),
            0,
            0,
            windows::Win32::UI::WindowsAndMessaging::WINEVENT_OUTOFCONTEXT,
        );

        let _ = tx.send(Ok(created_targets));

        // Standard message pump for all child wallpaper windows on this thread
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if let Ok(pn) = power_notify {
            let _ = windows::Win32::System::Power::UnregisterPowerSettingNotification(pn);
        }
        if !primary_hwnd_for_hooks.is_null() {
            let _ = windows::Win32::System::RemoteDesktop::WTSUnRegisterSessionNotification(
                windows::Win32::Foundation::HWND(primary_hwnd_for_hooks as _),
            );
        }
        if !winevent_hook.is_invalid() {
            let _ = windows::Win32::UI::Accessibility::UnhookWinEvent(winevent_hook);
        }
    });

    let targets = rx
        .recv()
        .context("Failed to receive window handles from thread")??;
    Ok((targets, thread_handle))
}

#[cfg(windows)]
static TASKBAR_CREATED_MSG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(windows)]
struct RecoveryContext {
    wallpaper_hwnd: Arc<std::sync::atomic::AtomicIsize>,
    wallpaper_hwnds: Arc<parking_lot::RwLock<Vec<isize>>>,
    renderer: Arc<parking_lot::Mutex<Option<crate::d3d11_renderer::D3D11Renderer>>>,
    throttler: Arc<Throttler>,
    resources: parking_lot::Mutex<Option<nativis_core::resource::ResourceManager>>,
    generation: std::sync::atomic::AtomicU64,
}

#[cfg(windows)]
static RECOVERY_CTX: parking_lot::RwLock<Option<Arc<RecoveryContext>>> =
    parking_lot::RwLock::new(None);

#[cfg(windows)]
unsafe extern "system" fn recovery_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let taskbar_msg = TASKBAR_CREATED_MSG.load(std::sync::atomic::Ordering::Relaxed);
    if taskbar_msg != 0 && msg == taskbar_msg {
        info!("Explorer restart broadcast received (TaskbarCreated)! Initiating automatic recovery...");
        if let Some(ctx) = RECOVERY_CTX.read().clone() {
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                unsafe {
                    for attempt in 1..=5 {
                        let progman = FindWindowW(to_wide("Progman").as_ptr(), std::ptr::null());
                        if progman.is_null() {
                            std::thread::sleep(std::time::Duration::from_millis(150));
                            continue;
                        }

                        let combinations: [(usize, isize); 3] =
                            [(0x0000000D, 1), (0, 0), (0x0000000D, 0)];

                        let mut target_workerw: HWND = std::ptr::null_mut();
                        for (wparam, lparam) in combinations {
                            let mut result: usize = 0;
                            let _ = SendMessageTimeoutW(
                                progman,
                                0x052C,
                                wparam,
                                lparam,
                                SMTO_NORMAL,
                                1000,
                                &mut result,
                            );
                            std::thread::sleep(std::time::Duration::from_millis(50));
                            target_workerw = discover_workerw(progman);
                            if !target_workerw.is_null() {
                                break;
                            }
                        }

                        let is_fallback = target_workerw.is_null();
                        let parent = if is_fallback { progman } else { target_workerw };
                        let monitor_infos = build_monitor_windows_list();

                        match spawn_wallpaper_windows_thread(
                            parent as usize,
                            is_fallback,
                            monitor_infos,
                        ) {
                            Ok((window_targets, _th)) => {
                                let primary_hwnd =
                                    window_targets.first().map_or(0, |t| t.0 as isize);
                                let all_hwnds: Vec<isize> =
                                    window_targets.iter().map(|t| t.0 as isize).collect();

                                info!(
                                    "Explorer recovery: {} new wallpaper HWND(s) (primary=0x{:X})",
                                    all_hwnds.len(),
                                    primary_hwnd
                                );
                                ctx.wallpaper_hwnd
                                    .store(primary_hwnd, std::sync::atomic::Ordering::SeqCst);
                                *ctx.wallpaper_hwnds.write() = all_hwnds;
                                ctx.throttler.set_wallpaper_hwnd(primary_hwnd);

                                let d3d_targets: Vec<crate::d3d11_renderer::MonitorWindowTarget> =
                                    window_targets
                                        .iter()
                                        .map(|&(hwnd, width, height)| {
                                            crate::d3d11_renderer::MonitorWindowTarget {
                                                hwnd: windows::Win32::Foundation::HWND(
                                                    hwnd as *mut _,
                                                ),
                                                width,
                                                height,
                                            }
                                        })
                                        .collect();

                                let gen = ctx
                                    .generation
                                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                                    + 1;

                                match crate::d3d11_renderer::D3D11Renderer::new_for_outputs(
                                    &d3d_targets,
                                    gen,
                                ) {
                                    Ok(new_r) => {
                                        if let Some(res) = ctx.resources.lock().as_ref() {
                                            let dev_ptr =
                                                windows::core::Interface::as_raw(new_r.device())
                                                    as usize;
                                            let ctx_ptr =
                                                windows::core::Interface::as_raw(new_r.context())
                                                    as usize;
                                            res.set_gpu_device(
                                                nativis_core::resource::GpuDeviceResource {
                                                    device_ptr: dev_ptr,
                                                    device_context_ptr: ctx_ptr,
                                                    generation: gen,
                                                },
                                            );
                                        }
                                        *ctx.renderer.lock() = Some(new_r);
                                        info!(
                                            "Explorer recovery: swapchains recreated successfully (generation={}). Triggering Redraw.",
                                            gen
                                        );
                                        crate::throttler::on_display_changed();
                                        return;
                                    }
                                    Err(e) => {
                                        warn!(
                                            "Explorer recovery: D3D11Renderer::new_for_outputs failed: {:?}",
                                            e
                                        );
                                    }
                                }
                            }
                            Err(e) => {
                                warn!(
                                    "Explorer recovery: attempt {} failed to spawn window(s): {:?}",
                                    attempt, e
                                );
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                }
            });
        }
        return 0;
    }

    match msg {
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(windows)]
fn spawn_recovery_listener() -> std::thread::JoinHandle<()> {
    std::thread::spawn(|| unsafe {
        let taskbar_msg = RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr());
        TASKBAR_CREATED_MSG.store(taskbar_msg, std::sync::atomic::Ordering::SeqCst);
        debug!("Registered TaskbarCreated message ID: 0x{:X}", taskbar_msg);

        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = to_wide("NativisRecoveryListenerClass");
        let wnd_class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(recovery_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&wnd_class);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            to_wide("Nativis Recovery Listener").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );

        if hwnd.is_null() {
            warn!("Failed to create TaskbarCreated recovery listener window");
            return;
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    })
}

impl Drop for WorkerWContext {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            let hwnds = self.wallpaper_hwnds.read().clone();
            for hwnd in hwnds {
                if hwnd != 0 {
                    info!(
                        "Closing Nativis Wallpaper window (HWND: 0x{:X})...",
                        hwnd as usize
                    );
                    PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
                }
            }
        }
        #[cfg(windows)]
        if let Some(handle) = self.thread_handle.take() {
            let _ = handle.join();
        }
        #[cfg(windows)]
        drop(self.recovery_thread_handle.take());
    }
}
