//! Pure Win32 + GDI fullscreen snip overlay (ShareX-style):
//! - Instant start (< 15 ms), 0 VRAM, 1:1 physical pixels across multi-monitor setups (including negative coords).
//! - Created strictly on demand (Region / Window / Eyedropper / OCR) and destroyed immediately upon completion.

use std::sync::atomic::{AtomicBool, Ordering};

use lucent_core::win32::screen_grab::{
    self, VirtualCapture, WindowCandidate, format_color, normalize_rect,
};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, CreatePen, CreateSolidBrush, DIB_RGB_COLORS, DT_CENTER,
    DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, FrameRect,
    GetDC, HBITMAP, HDC, InvalidateRect, LineTo, MoveToEx, PAINTSTRUCT, PS_SOLID, ReleaseDC,
    SRCCOPY, SelectObject, SetBkMode, SetTextColor, StretchBlt, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, VK_ESCAPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetCursorPos, GetMessageW, GetWindowLongPtrW, HWND_TOPMOST, IDC_CROSS, LoadCursorW, MSG,
    PostQuitMessage, RegisterClassW, SW_SHOW, SWP_NOMOVE, SWP_NOSIZE, SetCursor,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
    WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT,
    WM_RBUTTONDOWN, WM_SETCURSOR, WNDCLASSW, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::w;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnipMode {
    Region,
    Window,
    FullScreen,
    Eyedropper,
    Ocr,
}

pub enum SnipOutcome {
    Image { bgra: Vec<u8>, width: u32, height: u32 },
    OcrImage { bgra: Vec<u8>, width: u32, height: u32 },
    Color { r: u8, g: u8, b: u8 },
    Cancelled,
}

static ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn is_active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// Runs the snip flow synchronously on the caller's thread (call from a dedicated worker thread!).
/// Captures the virtual screen, optionally shows the Win32+GDI overlay, and frees everything before returning.
pub fn run(mode: SnipMode) -> Result<SnipOutcome, String> {
    if ACTIVE.swap(true, Ordering::SeqCst) {
        return Ok(SnipOutcome::Cancelled);
    }
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ACTIVE.store(false, Ordering::SeqCst);
        }
    }
    let _reset = Reset;

    let capture = screen_grab::capture_virtual_screen()?;
    if mode == SnipMode::FullScreen {
        return Ok(SnipOutcome::Image {
            bgra: capture.bgra,
            width: capture.width,
            height: capture.height,
        });
    }

    let own_pid = unsafe { GetCurrentProcessId() };
    let windows = if mode == SnipMode::Window {
        screen_grab::list_visible_windows(own_pid)
    } else {
        Vec::new()
    };

    run_overlay(mode, capture, windows)
}

struct DibSurface {
    dc: HDC,
    bmp: HBITMAP,
    old: windows::Win32::Graphics::Gdi::HGDIOBJ,
}

impl DibSurface {
    unsafe fn from_bgra(screen_dc: HDC, w: i32, h: i32, src: &[u8], dim: bool) -> Option<Self> {
        let dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        if dc.is_invalid() {
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(bmp) = (unsafe { CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }) else {
            unsafe { let _ = DeleteDC(dc); }
            return None;
        };
        let old = unsafe { SelectObject(dc, bmp.into()) };
        if !bits.is_null() {
            let len = (w as usize) * (h as usize) * 4;
            let dst = unsafe { std::slice::from_raw_parts_mut(bits as *mut u8, len) };
            if dim {
                // 50% dimmed freeze-frame for fast zero-alpha BitBlt painting.
                for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                    d[0] = s[0] >> 1;
                    d[1] = s[1] >> 1;
                    d[2] = s[2] >> 1;
                    d[3] = 255;
                }
            } else {
                dst.copy_from_slice(&src[..len]);
            }
        }
        Some(Self { dc, bmp, old })
    }

    unsafe fn blank(screen_dc: HDC, w: i32, h: i32) -> Option<Self> {
        let dc = unsafe { CreateCompatibleDC(Some(screen_dc)) };
        if dc.is_invalid() {
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let Ok(bmp) = (unsafe { CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }) else {
            unsafe { let _ = DeleteDC(dc); }
            return None;
        };
        let old = unsafe { SelectObject(dc, bmp.into()) };
        Some(Self { dc, bmp, old })
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

struct OverlayState {
    mode: SnipMode,
    capture: VirtualCapture,
    windows: Vec<WindowCandidate>,
    bright: DibSurface,
    dimmed: DibSurface,
    backbuf: DibSurface,
    dragging: bool,
    start: (i32, i32),
    cursor: (i32, i32),
    hovered_win: Option<usize>,
    outcome: Option<SnipOutcome>,
}

impl OverlayState {
    fn bounds(&self) -> [i32; 4] {
        [self.capture.origin_x, self.capture.origin_y, self.capture.width as i32, self.capture.height as i32]
    }

    fn update_hovered_window(&mut self) {
        if self.mode != SnipMode::Window {
            return;
        }
        let vx = self.capture.origin_x + self.cursor.0;
        let vy = self.capture.origin_y + self.cursor.1;
        self.hovered_win = self.windows.iter().position(|w| {
            let [x, y, rw, rh] = w.rect;
            vx >= x && vx < x + rw && vy >= y && vy < y + rh
        });
    }

    fn paint(&self, paint_dc: HDC) {
        let w = self.capture.width as i32;
        let h = self.capture.height as i32;
        let dc = self.backbuf.dc;
        unsafe {
            // 1. Base layer: bright for eyedropper, dimmed for region/window/OCR.
            let base = if self.mode == SnipMode::Eyedropper { self.bright.dc } else { self.dimmed.dc };
            let _ = BitBlt(dc, 0, 0, w, h, Some(base), 0, 0, SRCCOPY);

            match self.mode {
                SnipMode::Region | SnipMode::Ocr => {
                    if self.dragging {
                        let local_bounds = [0, 0, w, h];
                        if let Some([rx, ry, rw, rh]) = normalize_rect(self.start.0, self.start.1, self.cursor.0, self.cursor.1, local_bounds) {
                            let _ = BitBlt(dc, rx, ry, rw, rh, Some(self.bright.dc), rx, ry, SRCCOPY);
                            draw_frame(dc, rx, ry, rw, rh, COLORREF(0x00FF840A)); // #0A84FF in BGR
                            let label = format!("{rw} × {rh}");
                            let pill_y = if ry >= 32 { ry - 28 } else { ry + 6 };
                            draw_badge(dc, rx.clamp(4, (w - 110).max(4)), pill_y, &label, None);
                        }
                    }
                }
                SnipMode::Window => {
                    if let Some(idx) = self.hovered_win {
                        let [wx, wy, ww, wh] = self.windows[idx].rect;
                        let lx = (wx - self.capture.origin_x).clamp(0, w);
                        let ly = (wy - self.capture.origin_y).clamp(0, h);
                        let rx = (wx + ww - self.capture.origin_x).clamp(0, w);
                        let ry = (wy + wh - self.capture.origin_y).clamp(0, h);
                        let (cw, ch) = (rx - lx, ry - ly);
                        if cw > 1 && ch > 1 {
                            let _ = BitBlt(dc, lx, ly, cw, ch, Some(self.bright.dc), lx, ly, SRCCOPY);
                            draw_frame(dc, lx, ly, cw, ch, COLORREF(0x00FF840A));
                            let label = format!("{cw} × {ch}");
                            let pill_y = if ly >= 32 { ly - 28 } else { ly + 8 };
                            draw_badge(dc, lx.clamp(4, (w - 110).max(4)), pill_y, &label, None);
                        }
                    }
                }
                SnipMode::Eyedropper => {
                    let (cx, cy) = self.cursor;
                    let sample_n = 15i32; // 15x15 pixels -> 120x120 px at 8x zoom
                    let zoom = 8i32;
                    let loupe = sample_n * zoom;
                    let half = sample_n / 2;
                    let lx = if cx + 22 + loupe < w { cx + 22 } else { (cx - 22 - loupe).max(4) };
                    let ly = if cy + 22 + loupe + 34 < h { cy + 22 } else { (cy - 22 - loupe - 34).max(4) };

                    let bg = CreateSolidBrush(COLORREF(0x001E1E1E));
                    let outer = RECT { left: lx - 2, top: ly - 2, right: lx + loupe + 2, bottom: ly + loupe + 2 };
                    FillRect(dc, &outer, bg);
                    let _ = DeleteObject(bg.into());

                    let sx = (cx - half).clamp(0, (w - sample_n).max(0));
                    let sy = (cy - half).clamp(0, (h - sample_n).max(0));
                    let _ = StretchBlt(dc, lx, ly, loupe, loupe, Some(self.bright.dc), sx, sy, sample_n, sample_n, SRCCOPY);

                    // Crosshair on center pixel
                    let px0 = lx + (cx - sx) * zoom;
                    let py0 = ly + (cy - sy) * zoom;
                    draw_frame(dc, px0, py0, zoom, zoom, COLORREF(0x00FFFFFF));
                    let pen = CreatePen(PS_SOLID, 1, COLORREF(0x00FF840A));
                    let old_p = SelectObject(dc, pen.into());
                    let _ = MoveToEx(dc, lx, py0 + zoom / 2, None);
                    let _ = LineTo(dc, px0, py0 + zoom / 2);
                    let _ = MoveToEx(dc, px0 + zoom, py0 + zoom / 2, None);
                    let _ = LineTo(dc, lx + loupe, py0 + zoom / 2);
                    let _ = MoveToEx(dc, px0 + zoom / 2, ly, None);
                    let _ = LineTo(dc, px0 + zoom / 2, py0);
                    let _ = MoveToEx(dc, px0 + zoom / 2, py0 + zoom, None);
                    let _ = LineTo(dc, px0 + zoom / 2, ly + loupe);
                    SelectObject(dc, old_p);
                    let _ = DeleteObject(pen.into());

                    if let Some((r, g, b)) = self.capture.pixel_rgb(cx, cy) {
                        let (hex, _) = format_color(r, g, b);
                        let swatch = COLORREF(((b as u32) << 16) | ((g as u32) << 8) | (r as u32));
                        draw_badge(dc, lx - 2, ly + loupe + 6, &hex, Some(swatch));
                    }
                }
                SnipMode::FullScreen => {}
            }

            // Blit backbuffer to window DC in one shot (zero flicker).
            let _ = BitBlt(paint_dc, 0, 0, w, h, Some(dc), 0, 0, SRCCOPY);
        }
    }
}

unsafe fn draw_frame(dc: HDC, x: i32, y: i32, w: i32, h: i32, color: COLORREF) {
    let brush = unsafe { CreateSolidBrush(color) };
    let r1 = RECT { left: x, top: y, right: x + w, bottom: y + h };
    let r2 = RECT { left: x + 1, top: y + 1, right: x + w - 1, bottom: y + h - 1 };
    unsafe {
        FrameRect(dc, &r1, brush);
        if w > 3 && h > 3 {
            FrameRect(dc, &r2, brush);
        }
        let _ = DeleteObject(brush.into());
    }
}

unsafe fn draw_badge(dc: HDC, x: i32, y: i32, text: &str, swatch: Option<COLORREF>) {
    let sw = if swatch.is_some() { 18 } else { 0 };
    let bw = (text.len() as i32 * 8 + 20 + sw).max(88);
    let bh = 24;
    let rect = RECT { left: x, top: y, right: x + bw, bottom: y + bh };
    unsafe {
        let bg = CreateSolidBrush(COLORREF(0x001E1E1E));
        FillRect(dc, &rect, bg);
        let _ = DeleteObject(bg.into());
        let border = CreateSolidBrush(COLORREF(0x00555555));
        FrameRect(dc, &rect, border);
        let _ = DeleteObject(border.into());
        if let Some(c) = swatch {
            let sb = CreateSolidBrush(c);
            let sr = RECT { left: x + 6, top: y + 5, right: x + 20, bottom: y + 19 };
            FillRect(dc, &sr, sb);
            let _ = DeleteObject(sb.into());
        }
        use windows::Win32::Graphics::Gdi::{FONT_CHARSET, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FONT_QUALITY};
        let font = CreateFontW(15, 0, 0, 0, 600, 0, 0, 0, FONT_CHARSET(0), FONT_OUTPUT_PRECISION(0), FONT_CLIP_PRECISION(0), FONT_QUALITY(0), 0, w!("Segoe UI"));
        let old_f = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00FFFFFF));
        let mut tr = RECT { left: x + sw, top: y, right: x + bw, bottom: y + bh };
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(dc, &mut wide, &mut tr, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        SelectObject(dc, old_f);
        let _ = DeleteObject(font.into());
    }
}

fn run_overlay(mode: SnipMode, capture: VirtualCapture, windows: Vec<WindowCandidate>) -> Result<SnipOutcome, String> {
    unsafe {
        let screen_dc = GetDC(None);
        let (w, h) = (capture.width as i32, capture.height as i32);
        let bright = DibSurface::from_bgra(screen_dc, w, h, &capture.bgra, false);
        let dimmed = DibSurface::from_bgra(screen_dc, w, h, &capture.bgra, true);
        let backbuf = DibSurface::blank(screen_dc, w, h);
        ReleaseDC(None, screen_dc);
        let (Some(bright), Some(dimmed), Some(backbuf)) = (bright, dimmed, backbuf) else {
            return Err("failed to allocate GDI overlay surfaces".into());
        };

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let cursor = (pt.x - capture.origin_x, pt.y - capture.origin_y);

        let mut state = Box::new(OverlayState {
            mode,
            capture,
            windows,
            bright,
            dimmed,
            backbuf,
            dragging: false,
            start: cursor,
            cursor,
            hovered_win: None,
            outcome: None,
        });
        state.update_hovered_window();

        let instance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class_name = w!("LucentSnipOverlay");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(snip_wnd_proc),
            hInstance: instance,
            lpszClassName: class_name,
            hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let ox = state.capture.origin_x;
        let oy = state.capture.origin_y;
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class_name,
            w!("Lucent Snip"),
            WS_POPUP,
            ox,
            oy,
            w,
            h,
            None,
            None,
            Some(instance),
            None,
        )
        .map_err(|e| format!("CreateWindowExW failed: {e}"))?;

        let ptr = (&mut *state as *mut OverlayState) as isize;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), ox, oy, w, h, SWP_NOMOVE | SWP_NOSIZE);
        let _ = SetForegroundWindow(hwnd);
        let _ = InvalidateRect(Some(hwnd), None, false);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = DestroyWindow(hwnd);
        Ok(state.outcome.take().unwrap_or(SnipOutcome::Cancelled))
    }
}

fn mouse_xy(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
}

unsafe extern "system" fn snip_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if ptr == 0 {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *(ptr as *mut OverlayState) };
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_SETCURSOR => {
            if let Ok(c) = unsafe { LoadCursorW(None, IDC_CROSS) } {
                unsafe { SetCursor(Some(c)) };
            }
            LRESULT(1)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = unsafe { BeginPaint(hwnd, &mut ps) };
            st.paint(dc);
            unsafe { let _ = EndPaint(hwnd, &ps); }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            st.cursor = mouse_xy(lparam);
            st.update_hovered_window();
            unsafe { let _ = InvalidateRect(Some(hwnd), None, false); }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            st.cursor = mouse_xy(lparam);
            match st.mode {
                SnipMode::Region | SnipMode::Ocr => {
                    st.dragging = true;
                    st.start = st.cursor;
                    unsafe { SetCapture(hwnd) };
                    unsafe { let _ = InvalidateRect(Some(hwnd), None, false); }
                }
                SnipMode::Window => {
                    st.update_hovered_window();
                    if let Some(idx) = st.hovered_win {
                        let cand = &st.windows[idx];
                        let captured = screen_grab::capture_window(cand.hwnd)
                            .or_else(|| st.capture.crop_virtual(cand.rect));
                        if let Some((bgra, width, height)) = captured {
                            st.outcome = Some(SnipOutcome::Image { bgra, width, height });
                        }
                    }
                    unsafe { PostQuitMessage(0) };
                }
                SnipMode::Eyedropper => {
                    if let Some((r, g, b)) = st.capture.pixel_rgb(st.cursor.0, st.cursor.1) {
                        st.outcome = Some(SnipOutcome::Color { r, g, b });
                    }
                    unsafe { PostQuitMessage(0) };
                }
                SnipMode::FullScreen => unsafe { PostQuitMessage(0) },
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if st.dragging {
                st.dragging = false;
                let _ = unsafe { ReleaseCapture() };
                st.cursor = mouse_xy(lparam);
                let ax = st.capture.origin_x + st.start.0;
                let ay = st.capture.origin_y + st.start.1;
                let bx = st.capture.origin_x + st.cursor.0;
                let by = st.capture.origin_y + st.cursor.1;
                if let Some(rect) = normalize_rect(ax, ay, bx, by, st.bounds()) {
                    if let Some((bgra, width, height)) = st.capture.crop_virtual(rect) {
                        st.outcome = Some(if st.mode == SnipMode::Ocr {
                            SnipOutcome::OcrImage { bgra, width, height }
                        } else {
                            SnipOutcome::Image { bgra, width, height }
                        });
                    }
                }
                unsafe { PostQuitMessage(0) };
            }
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            st.outcome = Some(SnipOutcome::Cancelled);
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == VK_ESCAPE.0 as usize => {
            st.outcome = Some(SnipOutcome::Cancelled);
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}
