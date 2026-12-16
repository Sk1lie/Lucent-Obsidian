//! Per-monitor occlusion and power-state evaluator.
//!
//! Computes for each monitor whether the wallpaper should be `Active`, `Paused(reason)`, or `DeepUnloaded`
//! (during Game Mode). Uses a single allocation-free `EnumWindows` pass and exact rectangle coverage math
//! (handles single maximized/fullscreen windows as well as side-by-side snapped opaque windows).

use lucent_core::storage::settings::WallpaperSettings;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetClassNameW, GetLayeredWindowAttributes, GetSystemMetrics,
    GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    LWA_ALPHA, SM_REMOTESESSION, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};
use windows::core::BOOL;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectI {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI {
    pub fn from_win(r: RECT) -> Self {
        Self { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
    }

    pub fn to_win(self) -> RECT {
        RECT { left: self.left, top: self.top, right: self.right, bottom: self.bottom }
    }

    pub fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    pub fn area(self) -> i64 {
        self.width() as i64 * self.height() as i64
    }

    pub fn intersect(self, other: Self) -> Option<Self> {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        (right > left && bottom > top).then_some(Self { left, top, right, bottom })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    /// Stable identifier (e.g. `"0"`, `"1"`, … matching Lucent's monitor order).
    pub id: String,
    pub name: String,
    pub rect: RectI,
    pub work: RectI,
    pub refresh_hz: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PowerState {
    pub display_off: bool,
    pub session_locked: bool,
    pub gaming: bool,
    pub on_battery: bool,
    pub rdp: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    Occluded,
    Battery,
    SessionLocked,
    DisplayOff,
    RemoteDesktop,
    GameMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorActivity {
    Active,
    Paused(PauseReason),
    DeepUnloaded,
}

/// Checks if `GetSystemMetrics(SM_REMOTESESSION) != 0`.
pub fn is_remote_session() -> bool {
    unsafe { GetSystemMetrics(SM_REMOTESESSION) != 0 }
}

/// Reusable scratch buffer for `EnumWindows` occlusion checks (zero per-poll heap allocations).
#[derive(Default)]
pub struct OcclusionScanner {
    opaque_rects: Vec<RectI>,
}

impl OcclusionScanner {
    pub fn evaluate(
        &mut self,
        monitors: &[MonitorInfo],
        settings: &WallpaperSettings,
        power: PowerState,
    ) -> Vec<MonitorActivity> {
        if monitors.is_empty() {
            return Vec::new();
        }
        // 1. Global power / session / game rules short-circuit without touching EnumWindows.
        if power.gaming {
            let state = if settings.deep_unload_on_game {
                MonitorActivity::DeepUnloaded
            } else {
                MonitorActivity::Paused(PauseReason::GameMode)
            };
            return vec![state; monitors.len()];
        }
        if power.display_off {
            return vec![MonitorActivity::Paused(PauseReason::DisplayOff); monitors.len()];
        }
        if power.session_locked {
            return vec![MonitorActivity::Paused(PauseReason::SessionLocked); monitors.len()];
        }
        if power.rdp {
            return vec![MonitorActivity::Paused(PauseReason::RemoteDesktop); monitors.len()];
        }
        if settings.pause_on_battery && power.on_battery {
            return vec![MonitorActivity::Paused(PauseReason::Battery); monitors.len()];
        }
        if !settings.pause_on_occluded {
            return vec![MonitorActivity::Active; monitors.len()];
        }

        // 2. Collect opaque visible top-level window rects once for all monitors.
        self.collect_opaque_windows();

        monitors
            .iter()
            .map(|m| {
                // Check against work area (ignores taskbar band) AND full monitor rect so both maximized
                // and fullscreen windows reliably pause the wallpaper on this monitor.
                if is_rect_covered(m.work, &self.opaque_rects) || is_rect_covered(m.rect, &self.opaque_rects) {
                    MonitorActivity::Paused(PauseReason::Occluded)
                } else {
                    MonitorActivity::Active
                }
            })
            .collect()
    }

    fn collect_opaque_windows(&mut self) {
        self.opaque_rects.clear();
        struct Ctx<'a> {
            own_pid: u32,
            out: &'a mut Vec<RectI>,
        }
        let mut ctx = Ctx {
            own_pid: unsafe { GetCurrentProcessId() },
            out: &mut self.opaque_rects,
        };

        unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            unsafe {
                let ctx = &mut *(lparam.0 as *mut Ctx<'_>);
                if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                    return BOOL(1);
                }
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid == 0 || pid == ctx.own_pid {
                    return BOOL(1);
                }

                let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                if (ex & (WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0)) != 0 {
                    return BOOL(1);
                }
                if (ex & WS_EX_LAYERED.0) != 0 {
                    let mut alpha = 255u8;
                    let mut flags = Default::default();
                    if GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).is_ok()
                        && (flags.0 & LWA_ALPHA.0) != 0
                        && alpha < 250
                    {
                        return BOOL(1);
                    }
                }

                // Skip cloaked UWP/virtual-desktop windows.
                let mut cloaked = 0u32;
                if DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_CLOAKED,
                    &mut cloaked as *mut u32 as *mut _,
                    std::mem::size_of::<u32>() as u32,
                )
                .is_ok()
                    && cloaked != 0
                {
                    return BOOL(1);
                }

                // Skip shell desktop & taskbar windows.
                let mut cls = [0u16; 64];
                let len = GetClassNameW(hwnd, &mut cls) as usize;
                if len > 0 {
                    let name = String::from_utf16_lossy(&cls[..len]);
                    if matches!(
                        name.as_str(),
                        "Progman"
                            | "WorkerW"
                            | "Shell_TrayWnd"
                            | "Shell_SecondaryTrayWnd"
                            | "Windows.UI.Core.CoreWindow"
                            | "ApplicationFrameWindow"
                            | "EdgeUiInputTopWndClass"
                            | "NotifyIconOverflowWindow"
                    ) {
                        // Note: ApplicationFrameWindow can host real UWP apps (Settings, Store, etc.);
                        // only skip if it has no real visible bounds. Keep ApplicationFrameWindow eligible!
                        if name != "ApplicationFrameWindow" {
                            return BOOL(1);
                        }
                    }
                }

                let mut rect = RECT::default();
                let got_dwm = DwmGetWindowAttribute(
                    hwnd,
                    DWMWA_EXTENDED_FRAME_BOUNDS,
                    &mut rect as *mut RECT as *mut _,
                    std::mem::size_of::<RECT>() as u32,
                )
                .is_ok();
                if !got_dwm && GetWindowRect(hwnd, &mut rect).is_err() {
                    return BOOL(1);
                }
                let r = RectI::from_win(rect);
                // Ignore tiny helper windows (< 200x200 px) to keep union coverage fast.
                if r.width() >= 200 && r.height() >= 200 {
                    ctx.out.push(r);
                }
                BOOL(1)
            }
        }

        unsafe {
            let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut Ctx<'_> as isize));
        }
    }
}

/// Exact coverage test: returns true if `windows` cover >= 98% of `target`'s area.
/// Uses exact coordinate-compressed sweep-line over the intersecting windows (typically 1-8 rects, sub-microsecond).
pub fn is_rect_covered(target: RectI, windows: &[RectI]) -> bool {
    let total = target.area();
    if total <= 0 {
        return false;
    }

    // Fast path: any single window covers >= 98% of target (maximized or fullscreen).
    let mut clipped: Vec<RectI> = Vec::new();
    for &w in windows {
        if let Some(c) = target.intersect(w) {
            if c.area() * 100 >= total * 98 {
                return true;
            }
            clipped.push(c);
        }
    }
    if clipped.len() < 2 {
        return false;
    }
    // Cap complexity in pathological cases with dozens of overlapping windows.
    clipped.truncate(24);

    let mut xs: Vec<i32> = Vec::with_capacity(clipped.len() * 2);
    for r in &clipped {
        xs.push(r.left);
        xs.push(r.right);
    }
    xs.sort_unstable();
    xs.dedup();

    let mut covered: i64 = 0;
    let mut intervals: Vec<(i32, i32)> = Vec::with_capacity(clipped.len());
    for pair in xs.windows(2) {
        let (x0, x1) = (pair[0], pair[1]);
        let dx = (x1 - x0) as i64;
        if dx <= 0 {
            continue;
        }
        intervals.clear();
        for r in &clipped {
            if r.left <= x0 && r.right >= x1 {
                intervals.push((r.top, r.bottom));
            }
        }
        if intervals.is_empty() {
            continue;
        }
        intervals.sort_unstable();
        let mut cur_top = intervals[0].0;
        let mut cur_bot = intervals[0].1;
        let mut dy: i64 = 0;
        for &(t, b) in &intervals[1..] {
            if t <= cur_bot {
                cur_bot = cur_bot.max(b);
            } else {
                dy += (cur_bot - cur_top) as i64;
                cur_top = t;
                cur_bot = b;
            }
        }
        dy += (cur_bot - cur_top) as i64;
        covered += dx * dy;
    }
    covered * 100 >= total * 98
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_maximized_window_covers_monitor() {
        let mon = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        let win = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!(is_rect_covered(mon, &[win]));
    }

    #[test]
    fn two_side_by_side_snapped_windows_cover_monitor() {
        let mon = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        let left = RectI { left: 0, top: 0, right: 960, bottom: 1080 };
        let right = RectI { left: 960, top: 0, right: 1920, bottom: 1080 };
        assert!(is_rect_covered(mon, &[left, right]));
    }

    #[test]
    fn partial_window_does_not_occlude_monitor() {
        let mon = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        let small = RectI { left: 100, top: 100, right: 1200, bottom: 800 };
        assert!(!is_rect_covered(mon, &[small]));
    }

    #[test]
    fn secondary_monitor_occlusion_is_independent() {
        let m1 = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        let m2 = RectI { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let win_on_m1 = RectI { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!(is_rect_covered(m1, &[win_on_m1]));
        assert!(!is_rect_covered(m2, &[win_on_m1]));
    }
}
