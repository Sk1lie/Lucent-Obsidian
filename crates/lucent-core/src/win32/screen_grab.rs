//! On-demand virtual screen & window capture via GDI (`BitBlt` / `PrintWindow`), PNG export,
//! and coordinate / color helpers. Zero background threads, zero VRAM.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_Pictures, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow, IsIconic,
    IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

/// Full virtual desktop snapshot in top-down 32-bit BGRA (physical pixels).
pub struct VirtualCapture {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl VirtualCapture {
    pub fn pixel_rgb(&self, local_x: i32, local_y: i32) -> Option<(u8, u8, u8)> {
        if local_x < 0 || local_y < 0 || local_x as u32 >= self.width || local_y as u32 >= self.height {
            return None;
        }
        let idx = ((local_y as usize) * (self.width as usize) + (local_x as usize)) * 4;
        if idx + 3 >= self.bgra.len() {
            return None;
        }
        Some((self.bgra[idx + 2], self.bgra[idx + 1], self.bgra[idx]))
    }

    pub fn crop_virtual(&self, rect: [i32; 4]) -> Option<(Vec<u8>, u32, u32)> {
        let lx = (rect[0] - self.origin_x).clamp(0, self.width as i32) as u32;
        let ly = (rect[1] - self.origin_y).clamp(0, self.height as i32) as u32;
        let rx = (rect[0] + rect[2] - self.origin_x).clamp(0, self.width as i32) as u32;
        let ry = (rect[1] + rect[3] - self.origin_y).clamp(0, self.height as i32) as u32;
        if rx <= lx || ry <= ly {
            return None;
        }
        let (w, h) = (rx - lx, ry - ly);
        crop_bgra(&self.bgra, self.width, self.height, lx, ly, w, h).map(|b| (b, w, h))
    }
}

/// Captures the entire virtual screen (all monitors, including negative virtual coordinates)
/// using a single GDI `BitBlt`. Immediately releases all GDI handles before returning.
pub fn capture_virtual_screen() -> Result<VirtualCapture, String> {
    unsafe {
        let origin_x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let origin_y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if w <= 0 || h <= 0 {
            return Err("virtual screen metrics returned empty bounds".into());
        }

        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return Err("GetDC(NULL) failed".into());
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen_dc);
            return Err("CreateCompatibleDC failed".into());
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bitmap = match CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(b) => b,
            Err(e) => {
                let _ = DeleteDC(mem_dc);
                ReleaseDC(None, screen_dc);
                return Err(format!("CreateDIBSection failed: {e}"));
            }
        };

        let old = SelectObject(mem_dc, bitmap.into());
        let ok = BitBlt(mem_dc, 0, 0, w, h, Some(screen_dc), origin_x, origin_y, SRCCOPY | CAPTUREBLT).is_ok();
        let bgra = if ok && !bits.is_null() {
            let len = (w as usize) * (h as usize) * 4;
            let mut out = std::slice::from_raw_parts(bits as *const u8, len).to_vec();
            // Ensure opaque alpha for downstream PNG/OCR/DIB consumers.
            for px in out.chunks_exact_mut(4) {
                px[3] = 255;
            }
            Some(out)
        } else {
            None
        };

        SelectObject(mem_dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);

        let bgra = bgra.ok_or_else(|| "BitBlt virtual screen capture failed".to_string())?;
        Ok(VirtualCapture { origin_x, origin_y, width: w as u32, height: h as u32, bgra })
    }
}

/// Top-level visible window candidate in Z-order (topmost first).
#[derive(Debug, Clone)]
pub struct WindowCandidate {
    pub hwnd: isize,
    /// `[x, y, w, h]` in virtual-screen physical pixels (`DWMWA_EXTENDED_FRAME_BOUNDS`).
    pub rect: [i32; 4],
    pub title: String,
}

/// Lists visible, non-minimized, non-cloaked top-level windows in Z-order, excluding `exclude_pid`.
pub fn list_visible_windows(exclude_pid: u32) -> Vec<WindowCandidate> {
    struct Ctx {
        exclude_pid: u32,
        out: Vec<WindowCandidate>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == ctx.exclude_pid {
                return BOOL(1);
            }
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if ex & WS_EX_TOOLWINDOW.0 != 0 {
                return BOOL(1);
            }
            let mut cloaked = 0u32;
            if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4).is_ok() && cloaked != 0 {
                return BOOL(1);
            }
            let mut r = RECT::default();
            let got = DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut r as *mut RECT as *mut _,
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok()
                || GetWindowRect(hwnd, &mut r).is_ok();
            if !got || r.right - r.left < 16 || r.bottom - r.top < 16 {
                return BOOL(1);
            }
            let title_len = GetWindowTextLengthW(hwnd);
            let title = if title_len > 0 {
                let mut buf = vec![0u16; (title_len + 1) as usize];
                let n = GetWindowTextW(hwnd, &mut buf) as usize;
                String::from_utf16_lossy(&buf[..n])
            } else {
                String::new()
            };
            ctx.out.push(WindowCandidate {
                hwnd: hwnd.0 as isize,
                rect: [r.left, r.top, r.right - r.left, r.bottom - r.top],
                title,
            });
        }
        BOOL(1)
    }

    let mut ctx = Ctx { exclude_pid, out: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM((&mut ctx as *mut Ctx) as isize));
    }
    ctx.out
}

/// Captures a single window via `PrintWindow(PW_RENDERFULLCONTENT)` and crops out Windows 10/11's
/// invisible resize borders using `DWMWA_EXTENDED_FRAME_BOUNDS`.
pub fn capture_window(hwnd_raw: isize) -> Option<(Vec<u8>, u32, u32)> {
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    unsafe {
        if hwnd.is_invalid() || IsIconic(hwnd).as_bool() || IsHungAppWindow(hwnd).as_bool() {
            return None;
        }
        let mut outer = RECT::default();
        GetWindowRect(hwnd, &mut outer).ok()?;
        let (w, h) = (outer.right - outer.left, outer.bottom - outer.top);
        if w <= 0 || h <= 0 || w > 8192 || h > 8192 {
            return None;
        }

        let mut frame = RECT::default();
        let (cl, ct, cw, ch) = if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut frame as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
        {
            let l = (frame.left - outer.left).clamp(0, w - 1);
            let t = (frame.top - outer.top).clamp(0, h - 1);
            (l, t, (frame.right - frame.left).clamp(1, w - l), (frame.bottom - frame.top).clamp(1, h - t))
        } else {
            (0, 0, w, h)
        };

        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        ReleaseDC(None, screen);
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
        let Ok(bitmap) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return None;
        };
        let old = SelectObject(dc, bitmap.into());
        let printed = PrintWindow(hwnd, dc, PW_RENDERFULLCONTENT).as_bool();
        let result = if printed && !bits.is_null() {
            let raw = std::slice::from_raw_parts(bits as *const u8, (w as usize) * (h as usize) * 4);
            let mut cropped = crop_bgra(raw, w as u32, h as u32, cl as u32, ct as u32, cw as u32, ch as u32)?;
            for px in cropped.chunks_exact_mut(4) {
                px[3] = 255;
            }
            Some((cropped, cw as u32, ch as u32))
        } else {
            None
        };
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        result
    }
}

/// Crops a top-down 32-bit BGRA image buffer.
pub fn crop_bgra(src: &[u8], src_w: u32, src_h: u32, x: u32, y: u32, w: u32, h: u32) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || x + w > src_w || y + h > src_h {
        return None;
    }
    let expected = (src_w as usize) * (src_h as usize) * 4;
    if src.len() < expected {
        return None;
    }
    let mut out = Vec::with_capacity((w as usize) * (h as usize) * 4);
    let stride = (src_w as usize) * 4;
    let row_len = (w as usize) * 4;
    let x_off = (x as usize) * 4;
    for row in y as usize..(y + h) as usize {
        let start = row * stride + x_off;
        out.extend_from_slice(&src[start..start + row_len]);
    }
    Some(out)
}

/// Normalizes a drag selection `(ax, ay) -> (bx, by)` in virtual-screen coordinates (supporting
/// negative multi-monitor coordinates and inverted drag directions), clamped to `bounds = [ox, oy, w, h]`.
/// Returns `Some([x, y, w, h])` if both width and height are >= 2 px.
pub fn normalize_rect(ax: i32, ay: i32, bx: i32, by: i32, bounds: [i32; 4]) -> Option<[i32; 4]> {
    let min_x = bounds[0];
    let min_y = bounds[1];
    let max_x = bounds[0].saturating_add(bounds[2].max(0));
    let max_y = bounds[1].saturating_add(bounds[3].max(0));
    let x0 = ax.min(bx).clamp(min_x, max_x);
    let y0 = ay.min(by).clamp(min_y, max_y);
    let x1 = ax.max(bx).clamp(min_x, max_x);
    let y1 = ay.max(by).clamp(min_y, max_y);
    let (w, h) = (x1 - x0, y1 - y0);
    (w >= 2 && h >= 2).then_some([x0, y0, w, h])
}

/// Formats an RGB pixel as `("#RRGGBB", "rgb(R, G, B)")`.
pub fn format_color(r: u8, g: u8, b: u8) -> (String, String) {
    (format!("#{r:02X}{g:02X}{b:02X}"), format!("rgb({r}, {g}, {b})"))
}

/// Default folder: `%USERPROFILE%\Pictures\Screenshots` (localized Windows Pictures folder).
pub fn default_screenshots_folder() -> PathBuf {
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None) {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const core::ffi::c_void));
            if let Some(dir) = s {
                return PathBuf::from(dir).join("Screenshots");
            }
        }
    }
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Pictures")
        .join("Screenshots")
}

/// Resolves the active screenshots folder from the setting (blank = default `Pictures\Screenshots`).
pub fn resolve_folder(configured: &str) -> PathBuf {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        default_screenshots_folder()
    } else {
        PathBuf::from(trimmed)
    }
}

/// Encodes a top-down BGRA buffer to PNG and writes it to `folder\Screenshot_YYYY-MM-DD_HH-MM-SS.png`.
pub fn save_png(bgra: &[u8], w: u32, h: u32, folder: &Path) -> Result<PathBuf, String> {
    if w == 0 || h == 0 || bgra.len() < (w as usize) * (h as usize) * 4 {
        return Err("invalid image buffer".into());
    }
    std::fs::create_dir_all(folder).map_err(|e| format!("create folder failed: {e}"))?;
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
    let mut path = folder.join(format!("Screenshot_{stamp}.png"));
    let mut suffix = 1u32;
    while path.exists() {
        path = folder.join(format!("Screenshot_{stamp}_{suffix}.png"));
        suffix += 1;
    }

    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px in bgra[..(w as usize) * (h as usize) * 4].chunks_exact(4) {
        rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
    }
    let img = image::RgbaImage::from_raw(w, h, rgba).ok_or("failed to build RGBA image")?;
    img.save_with_format(&path, image::ImageFormat::Png).map_err(|e| format!("save PNG failed: {e}"))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_hex_and_rgb_colors() {
        assert_eq!(format_color(0x0A, 0x84, 0xFF), ("#0A84FF".into(), "rgb(10, 132, 255)".into()));
        assert_eq!(format_color(0, 0, 0), ("#000000".into(), "rgb(0, 0, 0)".into()));
        assert_eq!(format_color(255, 128, 15), ("#FF800F".into(), "rgb(255, 128, 15)".into()));
    }

    #[test]
    fn normalizes_selection_with_negative_multimonitor_coords() {
        // Left monitor at -1920..0, right monitor at 0..2560 (total width 4480, height 1440)
        let bounds = [-1920, -200, 4480, 1440];
        // Inverted drag spanning across negative left monitor to primary monitor
        let r = normalize_rect(200, 300, -400, -50, bounds).expect("valid rect");
        assert_eq!(r, [-400, -50, 600, 350]);
        // Clamped past bounds
        let c = normalize_rect(-2500, -500, -1800, 100, bounds).expect("clamped rect");
        assert_eq!(c, [-1920, -200, 120, 300]);
        // Too small (1 px) rejected
        assert_eq!(normalize_rect(10, 10, 11, 20, bounds), None);
    }

    #[test]
    fn crops_bgra_region_accurately() {
        // 3x2 image, each pixel encoded with its (x, y) coordinates
        let mut src = Vec::new();
        for y in 0..2u8 {
            for x in 0..3u8 {
                src.extend_from_slice(&[x, y, x + y, 255]);
            }
        }
        let cropped = crop_bgra(&src, 3, 2, 1, 0, 2, 2).expect("crop");
        assert_eq!(cropped, vec![
            1, 0, 1, 255,  2, 0, 2, 255,
            1, 1, 2, 255,  2, 1, 3, 255,
        ]);
    }
}
