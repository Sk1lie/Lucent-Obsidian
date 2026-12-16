//! Desktop window attachment for Windows 10 and Windows 11 (including 24H2 / 25H2 Raised Desktop).
//!
//! Spawns / locates the shell background host behind `SHELLDLL_DefView`, creates lightweight opaque child
//! windows positioned strictly over each monitor's virtual desktop rect, and cleanly restores Windows'
//! static wallpaper when detached or on exit.

use std::sync::Once;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{MapWindowPoints, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow, ValidateRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows, FindWindowExW, FindWindowW,
    HWND_BOTTOM, IsWindow, RegisterClassW, SMTO_NORMAL, SW_HIDE, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOMOVE, SWP_SHOWWINDOW,
    SendMessageTimeoutW, SetParent, SetWindowPos, ShowWindow, WM_ERASEBKGND, WM_PAINT, WNDCLASSW,
    WS_CHILD, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_VISIBLE,
};
use windows::core::{BOOL, PCWSTR, w};

const CLASS_NAME: PCWSTR = w!("LucentWallpaperHost");
static REGISTER_CLASS: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachMode {
    /// Windows 10 and Windows 11 <= 23H2: parented to the sibling `WorkerW` behind the `WorkerW` holding `SHELLDLL_DefView`.
    ClassicWorkerW,
    /// Windows 11 24H2+ Raised Desktop: parented directly to `Progman`, placed immediately below `SHELLDLL_DefView` in Z-order.
    RaisedProgman,
}

#[derive(Debug, Clone, Copy)]
pub struct DesktopHost {
    pub parent: HWND,
    /// On RaisedProgman, our child windows are positioned right after `insert_after` (`SHELLDLL_DefView`) so icons remain on top.
    pub insert_after: Option<HWND>,
    pub mode: AttachMode,
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // Avoid GDI background erase & paint flashes; DXGI / DirectComposition owns the entire client area.
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            unsafe {
                let _ = ValidateRect(Some(hwnd), None);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn ensure_window_class() {
    REGISTER_CLASS.call_once(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
    });
}

/// Locate (and spawn if needed) the Windows shell background host behind desktop icons.
pub fn locate_desktop_host() -> Result<DesktopHost, String> {
    unsafe {
        let progman = FindWindowW(w!("Progman"), None)
            .map_err(|_| "Progman desktop window not found".to_string())?;

        // Ask Explorer to spawn the background WorkerW layer (standard undocumented message 0x052C).
        let mut res = 0usize;
        let _ = SendMessageTimeoutW(progman, 0x052C, WPARAM(0xD), LPARAM(1), SMTO_NORMAL, 1000, Some(&mut res));
        // Classic Win10 also responds to (0, 0) if (0xD, 1) was ignored.
        let _ = SendMessageTimeoutW(progman, 0x052C, WPARAM(0), LPARAM(0), SMTO_NORMAL, 500, Some(&mut res));

        // 1. Check Windows 11 24H2+ Raised Desktop layout first: SHELLDLL_DefView is a direct child of Progman,
        //    and a WorkerW sibling sits behind it inside Progman.
        if let Ok(defview) = FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), None) {
            if !defview.is_invalid() {
                // Check if there is a background WorkerW child inside Progman (24H2 raised desktop).
                if let Ok(bg_worker) = FindWindowExW(Some(progman), Some(defview), w!("WorkerW"), None) {
                    if !bg_worker.is_invalid() {
                        return Ok(DesktopHost {
                            parent: progman,
                            insert_after: Some(defview),
                            mode: AttachMode::RaisedProgman,
                        });
                    }
                }
                // Some Win11 builds keep SHELLDLL_DefView inside Progman and spawn a top-level WorkerW behind Progman.
                if let Ok(top_worker) = FindWindowExW(None, Some(progman), w!("WorkerW"), None) {
                    if !top_worker.is_invalid() {
                        return Ok(DesktopHost {
                            parent: top_worker,
                            insert_after: None,
                            mode: AttachMode::ClassicWorkerW,
                        });
                    }
                }
                // Fallback: parent directly inside Progman behind SHELLDLL_DefView.
                return Ok(DesktopHost {
                    parent: progman,
                    insert_after: Some(defview),
                    mode: AttachMode::RaisedProgman,
                });
            }
        }

        // 2. Classic Win10 / Win11 <= 23H2: enumerate top-level windows to find the WorkerW hosting SHELLDLL_DefView,
        //    then grab the next sibling WorkerW right behind it.
        let mut worker_behind = HWND::default();
        unsafe extern "system" fn find_worker_cb(top: HWND, lparam: LPARAM) -> BOOL {
            unsafe {
                if let Ok(defview) = FindWindowExW(Some(top), None, w!("SHELLDLL_DefView"), None) {
                    if !defview.is_invalid() {
                        if let Ok(next_worker) = FindWindowExW(None, Some(top), w!("WorkerW"), None) {
                            if !next_worker.is_invalid() {
                                *(lparam.0 as *mut HWND) = next_worker;
                                return BOOL(0);
                            }
                        }
                    }
                }
                BOOL(1)
            }
        }
        let _ = EnumWindows(Some(find_worker_cb), LPARAM(&mut worker_behind as *mut HWND as isize));

        if !worker_behind.is_invalid() {
            return Ok(DesktopHost {
                parent: worker_behind,
                insert_after: None,
                mode: AttachMode::ClassicWorkerW,
            });
        }

        Err("Could not locate desktop WorkerW/Progman host behind SHELLDLL_DefView".into())
    }
}

/// Convert a virtual desktop monitor `RECT` into client coordinates of `parent`.
pub fn screen_rect_to_parent(parent: HWND, screen: RECT) -> (i32, i32, i32, i32) {
    let mut pts = [
        POINT { x: screen.left, y: screen.top },
        POINT { x: screen.right, y: screen.bottom },
    ];
    unsafe {
        MapWindowPoints(None, Some(parent), &mut pts);
    }
    let x = pts[0].x;
    let y = pts[0].y;
    let w = (pts[1].x - pts[0].x).max(1);
    let h = (pts[1].y - pts[0].y).max(1);
    (x, y, w, h)
}

/// Owned child HWND mounted behind desktop icons on a single monitor.
pub struct WallpaperWindow {
    pub hwnd: HWND,
    pub width: u32,
    pub height: u32,
}

impl WallpaperWindow {
    pub fn create(host: DesktopHost, monitor_rect: RECT) -> Result<Self, String> {
        ensure_window_class();
        let (x, y, w, h) = screen_rect_to_parent(host.parent, monitor_rect);
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
                CLASS_NAME,
                w!("Lucent Wallpaper"),
                WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS,
                x,
                y,
                w,
                h,
                Some(host.parent),
                None,
                Some(hinst.into()),
                None,
            )
            .map_err(|e| format!("CreateWindowExW failed: {e}"))?;

            let _ = SetParent(hwnd, Some(host.parent));
            let after = host.insert_after.unwrap_or(HWND_BOTTOM);
            let _ = SetWindowPos(
                hwnd,
                Some(after),
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            Ok(Self { hwnd, width: w as u32, height: h as u32 })
        }
    }

    pub fn reposition(&mut self, host: DesktopHost, monitor_rect: RECT) {
        let (x, y, w, h) = screen_rect_to_parent(host.parent, monitor_rect);
        self.width = w as u32;
        self.height = h as u32;
        unsafe {
            if !IsWindow(Some(self.hwnd)).as_bool() {
                return;
            }
            let after = host.insert_after.unwrap_or(HWND_BOTTOM);
            let _ = SetWindowPos(
                self.hwnd,
                Some(after),
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }

    pub fn set_visible(&self, visible: bool) {
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                let _ = ShowWindow(self.hwnd, if visible { SW_SHOWNOACTIVATE } else { SW_HIDE });
            }
        }
    }

    pub fn is_alive(&self) -> bool {
        unsafe { IsWindow(Some(self.hwnd)).as_bool() }
    }

    pub fn ensure_z_order(&self, host: DesktopHost) {
        if let Some(after) = host.insert_after {
            unsafe {
                if IsWindow(Some(self.hwnd)).as_bool() && IsWindow(Some(after)).as_bool() {
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(after),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    );
                }
            }
        }
    }
}

impl Drop for WallpaperWindow {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_invalid() && IsWindow(Some(self.hwnd)).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }
}

/// Repaint the native Windows desktop background cleanly after wallpaper windows are destroyed.
pub fn refresh_desktop_background() {
    unsafe {
        if let Ok(progman) = FindWindowW(w!("Progman"), None) {
            let _ = RedrawWindow(
                Some(progman),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW | RDW_FRAME,
            );
        }
        let mut prev: Option<HWND> = None;
        while let Ok(worker) = FindWindowExW(None, prev, w!("WorkerW"), None) {
            if worker.is_invalid() {
                break;
            }
            let _ = RedrawWindow(
                Some(worker),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW,
            );
            prev = Some(worker);
        }
    }
}
