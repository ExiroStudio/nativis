use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};
use std::sync::Arc;
#[cfg(windows)]
use tracing::debug;
use tracing::info;

// Batch 2: Platform events sent from throttler → conductor via nativis_core::PlatformEvent.
// nativis-core is already a dependency of this crate; nativis-runtime is NOT (avoids cycle).
use crossbeam_channel::Sender;
use nativis_core::platform::PlatformEvent;

#[cfg(windows)]
use windows::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST},
    System::{
        Power::POWERBROADCAST_SETTING,
        SystemServices::GUID_CONSOLE_DISPLAY_STATE,
        Threading::{GetCurrentProcess, SetProcessWorkingSetSize},
    },
    UI::{
        Shell::{
            SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
        },
        WindowsAndMessaging::{
            FindWindowExW, GetClassNameW, GetForegroundWindow, GetShellWindow, GetSystemMetrics,
            GetWindowRect, IsIconic, SM_CMONITORS, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
            SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
        },
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PauseReason {
    None = 0,
    D3DFullscreen = 1,
    PresentationMode = 2,
    DisplayOff = 3,
    SessionLocked = 4,
    DesktopOccluded = 5,
}

impl From<u8> for PauseReason {
    fn from(v: u8) -> Self {
        match v {
            1 => PauseReason::D3DFullscreen,
            2 => PauseReason::PresentationMode,
            3 => PauseReason::DisplayOff,
            4 => PauseReason::SessionLocked,
            5 => PauseReason::DesktopOccluded,
            _ => PauseReason::None,
        }
    }
}

pub struct ThrottlerState {
    pub paused: AtomicBool,
    pub reason: AtomicU8,
    pub display_off: AtomicBool,
    pub session_locked: AtomicBool,
    pub pending_resume_trace: AtomicBool,
    pub wallpaper_hwnd: AtomicIsize,
    pub progman_hwnd: AtomicIsize,
    pub workerw_hwnd: AtomicIsize,
    pub event_sender: parking_lot::RwLock<Option<Sender<PlatformEvent>>>,
}

impl ThrottlerState {
    pub fn new(wallpaper_hwnd: isize, progman_hwnd: isize, workerw_hwnd: isize) -> Self {
        Self {
            paused: AtomicBool::new(false),
            reason: AtomicU8::new(PauseReason::None as u8),
            display_off: AtomicBool::new(false),
            session_locked: AtomicBool::new(false),
            pending_resume_trace: AtomicBool::new(false),
            wallpaper_hwnd: AtomicIsize::new(wallpaper_hwnd),
            progman_hwnd: AtomicIsize::new(progman_hwnd),
            workerw_hwnd: AtomicIsize::new(workerw_hwnd),
            event_sender: parking_lot::RwLock::new(None),
        }
    }

    pub fn set_paused(&self, new_reason: PauseReason) {
        let prev_paused = self.paused.swap(true, Ordering::SeqCst);
        self.reason.store(new_reason as u8, Ordering::SeqCst);

        if !prev_paused {
            self.pending_resume_trace.store(false, Ordering::Release);
            info!(
                "Throttler: Desktop rendering PAUSED (reason: {:?})",
                new_reason
            );
            if nativis_core::frame_trace::is_enabled() {
                nativis_core::frame_trace::record_comment(format!(
                    "throttler event=pause reason={:?} t={}",
                    new_reason,
                    nativis_core::frame_trace::now_ticks()
                ));
            }
            // Notify conductor directly so orchestrator loop can block with 0.00% CPU
            if let Some(ref sender) = *self.event_sender.read() {
                let _ = sender.send(PlatformEvent::Pause);
            }
            // Working set trim specifically when entering paused state:
            // Release memory pages back to OS while application/game is in focus
            #[cfg(windows)]
            unsafe {
                let process = GetCurrentProcess();
                let _ = SetProcessWorkingSetSize(process, usize::MAX, usize::MAX);
            }
        }
    }

    pub fn set_resumed(&self) {
        let prev_paused = self.paused.swap(false, Ordering::SeqCst);
        self.reason.store(PauseReason::None as u8, Ordering::SeqCst);

        if prev_paused {
            info!("Throttler: Desktop rendering RESUMED");
            if nativis_core::frame_trace::is_enabled() {
                self.pending_resume_trace.store(true, Ordering::Release);
                nativis_core::frame_trace::record_comment(format!(
                    "throttler event=resume reason=None t={}",
                    nativis_core::frame_trace::now_ticks()
                ));
            }
            // Notify conductor to resume media loop and re-present last frame
            if let Some(ref sender) = *self.event_sender.read() {
                let _ = sender.send(PlatformEvent::Resume);
            }
        }
    }

    #[cfg(windows)]
    pub fn evaluate(&self) {
        // 1. Check Display State (Screen Off / Sleep)
        if self.display_off.load(Ordering::Relaxed) {
            self.set_paused(PauseReason::DisplayOff);
            return;
        }

        // 2. Check Session Lock
        if self.session_locked.load(Ordering::Relaxed) {
            self.set_paused(PauseReason::SessionLocked);
            return;
        }

        // 3. Check Direct3D Full Screen & Presentation Mode via Shell API
        unsafe {
            if let Ok(user_state) = SHQueryUserNotificationState() {
                if user_state == QUNS_RUNNING_D3D_FULL_SCREEN {
                    self.set_paused(PauseReason::D3DFullscreen);
                    return;
                }
                if user_state == QUNS_PRESENTATION_MODE {
                    self.set_paused(PauseReason::PresentationMode);
                    return;
                }
            }
        }

        // 4. Check Foreground Window Occlusion
        unsafe {
            let fg = GetForegroundWindow();
            let fg_val = fg.0 as isize;
            let wp_val = self.wallpaper_hwnd.load(Ordering::Relaxed);
            let progman_val = self.progman_hwnd.load(Ordering::Relaxed);
            let workerw_val = self.workerw_hwnd.load(Ordering::Relaxed);

            // If foreground is desktop, workerw, or null -> desktop is visible!
            if fg_val == 0 || fg_val == wp_val || fg_val == progman_val || fg_val == workerw_val {
                self.set_resumed();
                return;
            }

            // Shell Window (Progman / Explorer desktop root)
            let shell_win = GetShellWindow();
            if fg == shell_win {
                self.set_resumed();
                return;
            }

            // Whitelist desktop shell classes: WorkerW, Progman, and Taskbar
            let mut class_buf = [0u16; 64];
            let len = GetClassNameW(fg, &mut class_buf);
            if len > 0 {
                let class_name = String::from_utf16_lossy(&class_buf[..len as usize]);
                if class_name == "WorkerW"
                    || class_name == "Progman"
                    || class_name == "Shell_TrayWnd"
                    || class_name == "Shell_SecondaryTrayWnd"
                {
                    self.set_resumed();
                    return;
                }
            }

            // Check if foreground window contains SHELLDLL_DefView (desktop icon container)
            let defview = FindWindowExW(
                fg,
                HWND::default(),
                windows::core::w!("SHELLDLL_DefView"),
                windows::core::PCWSTR::null(),
            );
            if defview.is_ok() {
                self.set_resumed();
                return;
            }

            // If foreground is minimized -> desktop is visible!
            if IsIconic(fg).as_bool() {
                self.set_resumed();
                return;
            }

            // Check if foreground window covers all monitors or virtual screen
            if is_window_covering_screen(fg) {
                self.set_paused(PauseReason::DesktopOccluded);
                return;
            }
        }

        self.set_resumed();
    }

    #[cfg(not(windows))]
    pub fn evaluate(&self) {}
}

#[cfg(windows)]
unsafe fn is_window_covering_screen(hwnd: HWND) -> bool {
    let mut rect = RECT::default();
    if GetWindowRect(hwnd, &mut rect).is_err() {
        return false;
    }

    let num_monitors = GetSystemMetrics(SM_CMONITORS);
    if num_monitors > 1 {
        // Multi-monitor: check if window covers virtual screen bounds
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vcx = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vcy = GetSystemMetrics(SM_CYVIRTUALSCREEN);

        rect.left <= vx && rect.top <= vy && rect.right >= (vx + vcx) && rect.bottom >= (vy + vcy)
    } else {
        // Single monitor setup: check against monitor bounds with invisible sizing border margin tolerance
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };

        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return false;
        }

        rect.left <= mi.rcMonitor.left
            && rect.top <= mi.rcMonitor.top
            && rect.right >= mi.rcMonitor.right
            && rect.bottom >= mi.rcMonitor.bottom
    }
}

static GLOBAL_THROTTLER: parking_lot::RwLock<Option<Arc<ThrottlerState>>> =
    parking_lot::RwLock::new(None);

#[derive(Clone)]
pub struct Throttler {
    state: Arc<ThrottlerState>,
}

impl Throttler {
    pub fn new(wallpaper_hwnd: isize, progman_hwnd: isize, workerw_hwnd: isize) -> Self {
        let state = Arc::new(ThrottlerState::new(
            wallpaper_hwnd,
            progman_hwnd,
            workerw_hwnd,
        ));
        *GLOBAL_THROTTLER.write() = Some(Arc::clone(&state));
        Self { state }
    }

    pub fn is_paused(&self) -> bool {
        self.state.paused.load(Ordering::Relaxed)
    }

    pub fn pause_reason(&self) -> PauseReason {
        self.state.reason.load(Ordering::Relaxed).into()
    }

    pub fn set_wallpaper_hwnd(&self, hwnd: isize) {
        self.state.wallpaper_hwnd.store(hwnd, Ordering::SeqCst);
    }

    pub fn set_event_sender(&self, sender: Sender<PlatformEvent>) {
        // Store first, then inspect: a concurrent evaluate() either sees the sender
        // (and sends itself) or already flipped `paused` (and we send here). At worst a
        // duplicate Pause is sent, which the conductor treats idempotently; a lost one
        // would leave the engine decoding under a fullscreen game.
        *self.state.event_sender.write() = Some(sender.clone());
        if self.state.paused.load(Ordering::SeqCst) {
            let _ = sender.send(PlatformEvent::Pause);
        }
    }

    pub fn evaluate(&self) {
        self.state.evaluate();
    }

    pub fn take_pending_resume_trace(&self) -> bool {
        self.state
            .pending_resume_trace
            .swap(false, Ordering::AcqRel)
    }
}

#[cfg(windows)]
pub fn on_power_broadcast(lparam: isize) {
    if lparam == 0 {
        return;
    }
    unsafe {
        let pbs = &*(lparam as *const POWERBROADCAST_SETTING);
        if pbs.PowerSetting == GUID_CONSOLE_DISPLAY_STATE {
            if let Some(state) = GLOBAL_THROTTLER.read().as_ref() {
                let display_state = *(pbs.Data.as_ptr() as *const u32);
                debug!("Throttler: Power setting display state: {}", display_state);
                if display_state == 0 {
                    // Display Off -> Pause immediately
                    state.display_off.store(true, Ordering::SeqCst);
                    state.set_paused(PauseReason::DisplayOff);
                } else {
                    // Display On or Dimmed -> Clear flag and re-evaluate
                    state.display_off.store(false, Ordering::SeqCst);
                    state.evaluate();
                }
            }
        }
    }
}

#[cfg(windows)]
pub fn on_session_change(wparam: usize) {
    if let Some(state) = GLOBAL_THROTTLER.read().as_ref() {
        if wparam == WTS_SESSION_LOCK as usize {
            debug!("Throttler: Windows session locked");
            state.session_locked.store(true, Ordering::SeqCst);
            state.set_paused(PauseReason::SessionLocked);
        } else if wparam == WTS_SESSION_UNLOCK as usize {
            debug!("Throttler: Windows session unlocked");
            state.session_locked.store(false, Ordering::SeqCst);
            state.evaluate();
        }
    }
}

#[cfg(windows)]
pub fn on_display_changed() {
    if let Some(state) = GLOBAL_THROTTLER.read().as_ref() {
        state.evaluate();
        if let Some(ref sender) = *state.event_sender.read() {
            let _ = sender.send(PlatformEvent::Redraw);
        }
    }
}

/// WinEvent foreground hook callback.
///
/// # Safety
/// Must only be invoked by Windows `SetWinEventHook` on a valid UI/message-pump thread.
#[cfg(windows)]
pub unsafe extern "system" fn winevent_proc(
    _hwineventhook: windows::Win32::UI::Accessibility::HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _idobject: i32,
    _idchild: i32,
    _ideventthread: u32,
    _dwmseventtime: u32,
) {
    if let Some(state) = GLOBAL_THROTTLER.read().as_ref() {
        state.evaluate();
    }
}
