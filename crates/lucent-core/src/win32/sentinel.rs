//! Hidden top-level "sentinel" window running its own message loop.
//!
//! It owns everything that must react even when the webviews are wedged:
//! * global emergency hotkey Ctrl+Alt+Shift+R (RegisterHotKey)
//! * WM_QUERYENDSESSION / WM_ENDSESSION (logoff / shutdown) -> restore taskbar
//! * "TaskbarCreated" broadcast (Explorer restart) -> re-apply taskbar mode
//! * EVENT_SYSTEM_FOREGROUND WinEvent hook -> last external foreground window
//! * opt-in Alt+Space search hotkey (`searchHotkey`), registered and released on this thread
//! * the work-area appbars of « Réserver l'espace » (appbar.rs), which need a thread that pumps messages

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU32, Ordering};

use once_cell::sync::OnceCell;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey,
    UnregisterHotKey, VK_SNAPSHOT, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, EVENT_SYSTEM_FOREGROUND, GetMessageW,
    MSG, RegisterClassW, RegisterWindowMessageW, TranslateMessage, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_ENDSESSION, WM_HOTKEY, WM_QUERYENDSESSION, WNDCLASSW,
    WM_CLOSE, WS_EX_TOOLWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TRANSPARENT, WS_POPUP, LWA_ALPHA,
    SetLayeredWindowAttributes, ShowWindow, SW_SHOWNOACTIVATE, DestroyWindow, PostThreadMessageW, WM_QUIT, WM_DEVICECHANGE,
    DEVICE_NOTIFY_WINDOW_HANDLE, PBT_POWERSETTINGCHANGE, WM_POWERBROADCAST, PostMessageW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_APP,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Power::{POWERBROADCAST_SETTING, RegisterPowerSettingNotification, UnregisterPowerSettingNotification};
use windows::Win32::System::RemoteDesktop::{NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification};
use windows::Win32::UI::WindowsAndMessaging::{WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK};
use windows::core::GUID;

/// `GUID_CONSOLE_DISPLAY_STATE` (`{6FE69556-704A-47A0-8F24-C28D936FDA47}`): 0 = off, 1 = on, 2 = dimmed.
const GUID_CONSOLE_DISPLAY_STATE: GUID = GUID::from_u128(0x6fe69556_704a_47a0_8f24_c28d936fda47);

use super::brightness;

/// `dbt.h`: a device (here a volume, broadcast to every top-level window) arrived / was removed.
const DBT_DEVICEARRIVAL: u32 = 0x8000;
const DBT_DEVICEREMOVECOMPLETE: u32 = 0x8004;
use windows::core::w;

use super::taskbar;

pub const HOTKEY_RESTORE_ID: i32 = 0x4C42; // "LB"
pub const HOTKEY_SEARCH_ID: i32 = 0x4C53; // "LS"
pub const HOTKEY_REPORT_ID: i32 = 0x4C52; // "LR"
pub const HOTKEY_SNIP_ID: i32 = 0x4C54; // "LT"
pub const HOTKEY_OCR_ID: i32 = 0x4C55; // "LU"
pub const HOTKEY_PICKER_ID: i32 = 0x4C56; // "LV"
/// Apply the wanted appbars (`appbar::sync`) on this thread.
const WM_APP_APPBARS: u32 = WM_APP + 0x30;
/// Register (wParam 1) or release (0) Alt+Space on this thread: a hotkey belongs to the thread of its window.
const WM_APP_SEARCH_HOTKEY: u32 = WM_APP + 0x32;
/// Re-register the screenshot / OCR / eyedropper hotkeys on this thread.
const WM_APP_SCREENSHOT_HOTKEYS: u32 = WM_APP + 0x33;

#[derive(Debug, Clone, Copy)]
pub enum SentinelEvent {
    EmergencyRestore,
    SessionEnding,
    /// WM_CLOSE (e.g. a graceful `taskkill`): restore and quit the whole app.
    CloseRequested,
    TaskbarRecreated,
    /// A volume arrived or left (WM_DEVICECHANGE): the USB widget re-lists its drives.
    DevicesChanged,
    /// The laptop panel's brightness changed outside Lucent (Fn keys, Windows' slider), in percent.
    BrightnessChanged(u32),
    ForegroundChanged(isize),
    /// Alt+Space (`searchHotkey`): open Lucent search.
    SearchHotkey,
    /// Ctrl+Alt+Shift+B: snapshot Lucent's state, then open the bug report.
    BugReportHotkey,
    /// The PC woke from sleep or hibernation.
    Resumed,
    /// The console display power state changed (`true` = on / dimmed, `false` = off).
    DisplayPower(bool),
    /// The user session was locked (`true`, Win+L) or unlocked (`false`).
    SessionLocked(bool),
    /// Configured global screenshot region hotkey pressed.
    ScreenshotHotkey,
    /// Configured global OCR hotkey pressed.
    OcrHotkey,
    /// Configured global eyedropper hotkey pressed.
    PickerHotkey,
}

type Callback = Box<dyn Fn(SentinelEvent) + Send + Sync>;

static CALLBACK: OnceCell<Callback> = OnceCell::new();
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
/// Sentinel thread id (0 = not running), for `stop`.
static THREAD_ID: AtomicU32 = AtomicU32::new(0);
/// The sentinel window (0 = not running yet), for messages from other threads.
static HWND_SENTINEL: AtomicIsize = AtomicIsize::new(0);
/// `searchHotkey` as last set, applied by the sentinel once it runs.
static SEARCH_WANTED: AtomicBool = AtomicBool::new(false);
/// 0 off, 1 registered, 2 another program holds Alt+Space (PowerToys Run, a launcher).
static SEARCH_STATE: AtomicU8 = AtomicU8::new(0);
static SCREENSHOT_HOTKEYS: once_cell::sync::Lazy<parking_lot::Mutex<[String; 3]>> =
    once_cell::sync::Lazy::new(|| parking_lot::Mutex::new([String::new(), String::new(), String::new()]));
static SCREENSHOT_STATES: [AtomicU8; 3] = [AtomicU8::new(0), AtomicU8::new(0), AtomicU8::new(0)];

/// Parses a hotkey preset string into `(modifiers, vk)`. Returns `None` for `""` / `"off"` / unknown.
pub fn parse_hotkey_preset(preset: &str) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    match preset.trim().to_ascii_lowercase().as_str() {
        "" | "off" => None,
        "alt+shift+s" => Some((MOD_ALT | MOD_SHIFT | MOD_NOREPEAT, u32::from(b'S'))),
        "ctrl+shift+s" => Some((MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT, u32::from(b'S'))),
        "ctrl+alt+s" => Some((MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, u32::from(b'S'))),
        "printscreen" => Some((MOD_NOREPEAT, u32::from(VK_SNAPSHOT.0))),
        "alt+shift+o" => Some((MOD_ALT | MOD_SHIFT | MOD_NOREPEAT, u32::from(b'O'))),
        "ctrl+shift+o" => Some((MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT, u32::from(b'O'))),
        "ctrl+alt+o" => Some((MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, u32::from(b'O'))),
        "alt+shift+c" => Some((MOD_ALT | MOD_SHIFT | MOD_NOREPEAT, u32::from(b'C'))),
        "ctrl+shift+c" => Some((MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT, u32::from(b'C'))),
        "ctrl+alt+c" => Some((MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, u32::from(b'C'))),
        _ => None,
    }
}

/// Updates the 3 screenshot hotkeys (region, OCR, eyedropper) on the existing sentinel thread (0 new threads).
pub fn set_screenshot_hotkeys(snip: &str, ocr: &str, picker: &str) {
    {
        let mut hk = SCREENSHOT_HOTKEYS.lock();
        hk[0] = snip.trim().to_string();
        hk[1] = ocr.trim().to_string();
        hk[2] = picker.trim().to_string();
    }
    let hwnd = HWND_SENTINEL.load(Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            let _ = SendMessageTimeoutW(
                HWND(hwnd as *mut core::ffi::c_void),
                WM_APP_SCREENSHOT_HOTKEYS,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                1000,
                None,
            );
        }
    }
}

/// Returns `("off" | "on" | "taken")` for `(region, ocr, eyedropper)`.
pub fn screenshot_hotkey_status() -> (&'static str, &'static str, &'static str) {
    let f = |i: usize| match SCREENSHOT_STATES[i].load(Ordering::SeqCst) {
        1 => "on",
        2 => "taken",
        _ => "off",
    };
    (f(0), f(1), f(2))
}

fn apply_screenshot_hotkeys(hwnd: HWND) {
    let presets = SCREENSHOT_HOTKEYS.lock().clone();
    let ids = [HOTKEY_SNIP_ID, HOTKEY_OCR_ID, HOTKEY_PICKER_ID];
    for i in 0..3 {
        unsafe {
            let _ = UnregisterHotKey(Some(hwnd), ids[i]);
        }
        let state = match parse_hotkey_preset(&presets[i]) {
            None => 0,
            Some((mods, vk)) => {
                if unsafe { RegisterHotKey(Some(hwnd), ids[i], mods, vk) }.is_ok() {
                    1
                } else {
                    2
                }
            }
        };
        SCREENSHOT_STATES[i].store(state, Ordering::SeqCst);
    }
}

/// Let the sentinel thread apply the wanted appbars (no-op until it runs; it syncs once at start).
pub fn post_appbar_sync() {
    let hwnd = HWND_SENTINEL.load(Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut core::ffi::c_void)), WM_APP_APPBARS, WPARAM(0), LPARAM(0));
        }
    }
}

/// Register or release Alt+Space now (waits up to a second for the sentinel thread). See `search_hotkey_status`.
pub fn set_search_hotkey(on: bool) {
    SEARCH_WANTED.store(on, Ordering::SeqCst);
    let hwnd = HWND_SENTINEL.load(Ordering::SeqCst);
    if hwnd != 0 {
        unsafe {
            let _ = SendMessageTimeoutW(HWND(hwnd as *mut core::ffi::c_void), WM_APP_SEARCH_HOTKEY, WPARAM(on as usize), LPARAM(0), SMTO_ABORTIFHUNG, 1000, None);
        }
    }
}

/// "off" | "on" | "taken" (another program registered Alt+Space first).
pub fn search_hotkey_status() -> &'static str {
    match SEARCH_STATE.load(Ordering::SeqCst) {
        1 => "on",
        2 => "taken",
        _ => "off",
    }
}

/// Sentinel thread: (re-)register Alt+Space, or release it. NOREPEAT: holding the keys opens search once.
fn apply_search_hotkey(hwnd: HWND, on: bool) {
    unsafe {
        let _ = UnregisterHotKey(Some(hwnd), HOTKEY_SEARCH_ID);
    }
    let state = match on {
        false => 0,
        true if unsafe { RegisterHotKey(Some(hwnd), HOTKEY_SEARCH_ID, MOD_ALT | MOD_NOREPEAT, VK_SPACE.0 as u32) }.is_ok() => 1,
        true => 2,
    };
    SEARCH_STATE.store(state, Ordering::SeqCst);
}

/// Last foreground window that does not belong to lucent.
pub fn last_external_foreground() -> isize {
    super::last_external_foreground()
}

fn dispatch(event: SentinelEvent) {
    if let Some(cb) = CALLBACK.get() {
        cb(event);
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_RESTORE_ID => {
            taskbar::restore();
            dispatch(SentinelEvent::EmergencyRestore);
            LRESULT(0)
        }
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_REPORT_ID => {
            dispatch(SentinelEvent::BugReportHotkey);
            LRESULT(0)
        }
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_SEARCH_ID => {
            dispatch(SentinelEvent::SearchHotkey);
            LRESULT(0)
        }
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_SNIP_ID => {
            dispatch(SentinelEvent::ScreenshotHotkey);
            LRESULT(0)
        }
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_OCR_ID => {
            dispatch(SentinelEvent::OcrHotkey);
            LRESULT(0)
        }
        WM_HOTKEY if wparam.0 as i32 == HOTKEY_PICKER_ID => {
            dispatch(SentinelEvent::PickerHotkey);
            LRESULT(0)
        }
        WM_APP_APPBARS => {
            super::appbar::sync();
            LRESULT(0)
        }
        WM_APP_SEARCH_HOTKEY => {
            apply_search_hotkey(hwnd, wparam.0 != 0);
            LRESULT(0)
        }
        WM_APP_SCREENSHOT_HOTKEYS => {
            apply_screenshot_hotkeys(hwnd);
            LRESULT(0)
        }
        WM_QUERYENDSESSION => {
            taskbar::restore();
            dispatch(SentinelEvent::SessionEnding);
            LRESULT(1)
        }
        WM_ENDSESSION => {
            taskbar::restore();
            LRESULT(0)
        }
        WM_DEVICECHANGE if matches!(wparam.0 as u32, DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE) => {
            dispatch(SentinelEvent::DevicesChanged);
            LRESULT(1)
        }
        // PBT_APMRESUMEAUTOMATIC (0x12): every wake, with or without a user at the keyboard.
        WM_POWERBROADCAST if wparam.0 as u32 == 0x12 => {
            dispatch(SentinelEvent::Resumed);
            LRESULT(1)
        }
        WM_POWERBROADCAST if wparam.0 as u32 == PBT_POWERSETTINGCHANGE && lparam.0 != 0 => {
            let setting = unsafe { &*(lparam.0 as *const POWERBROADCAST_SETTING) };
            if setting.PowerSetting == brightness::VIDEO_CURRENT_BRIGHTNESS && setting.DataLength >= 4 {
                let value = unsafe { std::ptr::read_unaligned(setting.Data.as_ptr() as *const u32) };
                dispatch(SentinelEvent::BrightnessChanged(value.min(100)));
            } else if setting.PowerSetting == GUID_CONSOLE_DISPLAY_STATE && setting.DataLength >= 4 {
                let state = unsafe { std::ptr::read_unaligned(setting.Data.as_ptr() as *const u32) };
                // 0 = display off, 1 = display on, 2 = display dimmed.
                dispatch(SentinelEvent::DisplayPower(state != 0));
            }
            LRESULT(1)
        }
        WM_WTSSESSION_CHANGE => {
            match wparam.0 as u32 {
                WTS_SESSION_LOCK => dispatch(SentinelEvent::SessionLocked(true)),
                WTS_SESSION_UNLOCK => dispatch(SentinelEvent::SessionLocked(false)),
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            taskbar::restore();
            dispatch(SentinelEvent::CloseRequested);
            LRESULT(0)
        }
        _ => {
            let created = TASKBAR_CREATED_MSG.load(Ordering::SeqCst);
            if created != 0 && msg == created {
                dispatch(SentinelEvent::TaskbarRecreated);
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

unsafe extern "system" fn foreground_hook(
    _hook: HWINEVENTHOOK,
    _event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    // OBJID_WINDOW == 0; WINEVENT_SKIPOWNPROCESS already filters lucent's own windows.
    if id_object == 0 && !hwnd.is_invalid() {
        super::set_last_external_foreground(hwnd.0 as isize);
        dispatch(SentinelEvent::ForegroundChanged(hwnd.0 as isize));
    }
}

/// End the sentinel's message loop (app exit). Restoration never depends on it: every exit path
/// restores the taskbar itself.
pub fn stop() {
    let tid = THREAD_ID.swap(0, Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

/// Spawn the sentinel thread. If the hotkey is already owned by another program the failure is
/// logged and the rest of the sentinel (session-end + Explorer restart handling) still runs.
pub fn start(callback: Callback) {
    let _ = CALLBACK.set(callback);
    std::thread::Builder::new()
        .name("lucent-sentinel".into())
        .spawn(|| unsafe {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let class_name = w!("LucentSentinelWindow");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: instance.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassW(&wc);
            TASKBAR_CREATED_MSG.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::SeqCst);

            // A real top-level window: HWND_MESSAGE windows do not receive WM_QUERYENDSESSION or
            // broadcast messages such as TaskbarCreated. It is *visible* (1x1, fully transparent,
            // off-screen, click-through, never activated) so a graceful `taskkill` still has a
            // window to send WM_CLOSE to while the dock and toast are hidden behind a fullscreen app.
            let hwnd = match CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
                class_name,
                w!("lucent sentinel"),
                WS_POPUP,
                -32000,
                -32000,
                1,
                1,
                None,
                None,
                Some(instance.into()),
                None,
            ) {
                Ok(h) => h,
                Err(err) => {
                    eprintln!("[lucent] sentinel window creation failed: {err}");
                    return;
                }
            };

            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

            if let Err(err) = RegisterHotKey(
                Some(hwnd),
                HOTKEY_RESTORE_ID,
                MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT,
                u32::from(b'R'),
            ) {
                eprintln!("[lucent] could not register Ctrl+Alt+Shift+R: {err}");
            }
            // Bug report: snapshot taken on the press, before anything opens (a glitch is still on screen).
            if let Err(err) = RegisterHotKey(Some(hwnd), HOTKEY_REPORT_ID, MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT, u32::from(b'B')) {
                eprintln!("[lucent] could not register Ctrl+Alt+Shift+B: {err}");
            }

            // Out of context: Windows posts the event to this thread's queue, nothing is loaded
            // into other processes.
            let hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(foreground_hook),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            );
            THREAD_ID.store(GetCurrentThreadId(), Ordering::SeqCst);
            HWND_SENTINEL.store(hwnd.0 as isize, Ordering::SeqCst);
            // Whatever was asked before this thread ran: Alt+Space, screenshot hotkeys, and the reserved bands.
            apply_search_hotkey(hwnd, SEARCH_WANTED.load(Ordering::SeqCst));
            apply_screenshot_hotkeys(hwnd);
            super::appbar::sync();
            // Laptop panel brightness pushed by Windows (Fn keys): no polling. Desktops never send it.
            let brightness_note = RegisterPowerSettingNotification(HANDLE(hwnd.0), &brightness::VIDEO_CURRENT_BRIGHTNESS, DEVICE_NOTIFY_WINDOW_HANDLE).ok();
            // Monitor on/off notifications for instant wallpaper pause when display sleeps.
            let display_note = RegisterPowerSettingNotification(HANDLE(hwnd.0), &GUID_CONSOLE_DISPLAY_STATE, DEVICE_NOTIFY_WINDOW_HANDLE).ok();
            let wts_registered = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION).is_ok();

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            // `stop` (app exit): the hook, the hotkey and the window are released on this thread.
            if wts_registered {
                let _ = WTSUnRegisterSessionNotification(hwnd);
            }
            if let Some(note) = display_note {
                let _ = UnregisterPowerSettingNotification(note);
            }
            if let Some(note) = brightness_note {
                let _ = UnregisterPowerSettingNotification(note);
            }
            if !hook.is_invalid() {
                let _ = UnhookWinEvent(hook);
            }
            HWND_SENTINEL.store(0, Ordering::SeqCst);
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_RESTORE_ID);
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_SEARCH_ID);
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_REPORT_ID);
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_SNIP_ID);
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_OCR_ID);
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_PICKER_ID);
            let _ = DestroyWindow(hwnd);
        })
        .expect("spawn sentinel thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_screenshot_hotkey_presets() {
        assert_eq!(parse_hotkey_preset(""), None);
        assert_eq!(parse_hotkey_preset("off"), None);
        assert_eq!(parse_hotkey_preset("invalid"), None);
        assert_eq!(parse_hotkey_preset("Alt+Shift+S"), Some((MOD_ALT | MOD_SHIFT | MOD_NOREPEAT, b'S' as u32)));
        assert_eq!(parse_hotkey_preset("ctrl+shift+s"), Some((MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT, b'S' as u32)));
        assert_eq!(parse_hotkey_preset("ctrl+alt+s"), Some((MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, b'S' as u32)));
        assert_eq!(parse_hotkey_preset("PrintScreen"), Some((MOD_NOREPEAT, VK_SNAPSHOT.0 as u32)));
        assert_eq!(parse_hotkey_preset("alt+shift+o"), Some((MOD_ALT | MOD_SHIFT | MOD_NOREPEAT, b'O' as u32)));
        assert_eq!(parse_hotkey_preset("ctrl+shift+c"), Some((MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT, b'C' as u32)));
    }
}
