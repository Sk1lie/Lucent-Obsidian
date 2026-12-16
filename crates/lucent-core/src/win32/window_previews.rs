//! Taskbar-style window previews for the dock's app icons: every open top-level window of an app,
//! rendered with `PrintWindow(PW_RENDERFULLCONTENT)` (GPU / DirectComposition content included),
//! cropped to the DWM frame and scaled down to a small PNG. Minimized windows have nothing to
//! render, so they come back without a thumbnail (the card shows the app icon instead); hung
//! windows are skipped rather than blocking on WM_PRINT.
//! Focus / close only ever act on a window the dock currently lists as an app window.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GetDC, ReleaseDC, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, IsHungAppWindow, IsIconic, SW_RESTORE, ShowWindow,
};

use super::apps_enum;

/// `PW_RENDERFULLCONTENT`: include DirectComposition / GPU content (browsers, UWP).
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
/// Thumbnail box (physical pixels); the card shows it at half size for crisp HiDPI.
const MAX_W: u32 = 400;
const MAX_H: u32 = 240;
/// Larger windows are not captured (bounded memory for the DIB).
const MAX_SIDE: i32 = 8192;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowPreview {
    pub hwnd: i64,
    pub title: String,
    pub is_minimized: bool,
    pub is_active: bool,
    /// PNG data URL, or None (minimized, hung, or the window rendered nothing).
    pub thumbnail: Option<String>,
}

/// Largest size with the same aspect ratio that fits in `max_w` x `max_h` (never upscales).
pub fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (0, 0);
    }
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    (((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1))
}

/// A frame where (almost) every pixel is black: the window drew nothing (e.g. still loading).
pub fn is_blank(bgra: &[u8]) -> bool {
    let total = bgra.len() / 4;
    if total == 0 {
        return true;
    }
    let lit = bgra.chunks_exact(4).filter(|p| p[0].max(p[1]).max(p[2]) > 10).count();
    lit * 50 < total
}

fn hwnd_of(raw: i64) -> HWND {
    HWND(raw as isize as *mut core::ffi::c_void)
}

/// Render `hwnd` into a scaled PNG data URL.
fn capture(hwnd: HWND) -> Option<String> {
    unsafe {
        if IsIconic(hwnd).as_bool() || IsHungAppWindow(hwnd).as_bool() {
            return None;
        }
        let mut outer = RECT::default();
        GetWindowRect(hwnd, &mut outer).ok()?;
        let (w, h) = (outer.right - outer.left, outer.bottom - outer.top);
        if w <= 0 || h <= 0 || w > MAX_SIDE || h > MAX_SIDE {
            return None;
        }
        // Visible frame inside the window rect (drops Windows 10/11's invisible resize borders).
        let mut frame = RECT::default();
        let crop = if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut frame as *mut RECT as *mut _, std::mem::size_of::<RECT>() as u32).is_ok() {
            let l = (frame.left - outer.left).clamp(0, w - 1);
            let t = (frame.top - outer.top).clamp(0, h - 1);
            (l, t, (frame.right - frame.left).clamp(1, w - l), (frame.bottom - frame.top).clamp(1, h - t))
        } else {
            (0, 0, w, h)
        };

        let screen = GetDC(None);
        let dc = CreateCompatibleDC(Some(screen));
        ReleaseDC(None, screen);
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
        let (cl, ct, cw, ch) = crop;
        let (tw, th) = fit(cw as u32, ch as u32, MAX_W, MAX_H);
        let small = if printed && !bits.is_null() && tw > 0 && th > 0 {
            // Downsample directly from the GDI DIB buffer into the small thumbnail, avoiding two
            // full-resolution (up to ~33 MB each at 4K) intermediate allocations.
            let raw = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
            let mut out = vec![0u8; (tw * th * 4) as usize];
            let (tw_u, th_u) = (tw as usize, th as usize);
            let (cw_u, ch_u, w_u, cl_u, ct_u) = (cw as usize, ch as usize, w as usize, cl as usize, ct as usize);
            for dy in 0..th_u {
                let y0 = ct_u + dy * ch_u / th_u;
                let y1 = (ct_u + ((dy + 1) * ch_u).div_ceil(th_u)).max(y0 + 1).min(ct_u + ch_u);
                for dx in 0..tw_u {
                    let x0 = cl_u + dx * cw_u / tw_u;
                    let x1 = (cl_u + ((dx + 1) * cw_u).div_ceil(tw_u)).max(x0 + 1).min(cl_u + cw_u);
                    let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
                    for sy in y0..y1 {
                        let row = sy * w_u;
                        for sx in x0..x1 {
                            let idx = (row + sx) * 4;
                            b += raw[idx] as u64;
                            g += raw[idx + 1] as u64;
                            r += raw[idx + 2] as u64;
                            n += 1;
                        }
                    }
                    let dst = (dy * tw_u + dx) * 4;
                    out[dst] = (r / n) as u8;
                    out[dst + 1] = (g / n) as u8;
                    out[dst + 2] = (b / n) as u8;
                    out[dst + 3] = 255;
                }
            }
            Some(out)
        } else {
            None
        };
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        let out = small?;
        if is_blank(&out) {
            return None;
        }
        let small = image::RgbaImage::from_raw(tw, th, out)?;
        let mut png = Vec::new();
        small.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).ok()?;
        Some(format!("data:image/png;base64,{}", STANDARD.encode(png)))
    }
}

/// Every open window of the dock entry `app_id`, with a fresh thumbnail each.
pub fn previews(app_id: &str) -> Vec<WindowPreview> {
    let Some(app) = apps_enum::list_apps().into_iter().find(|a| a.id == app_id) else { return Vec::new() };
    app.windows
        .into_iter()
        .map(|w| WindowPreview {
            thumbnail: capture(hwnd_of(w.hwnd)),
            hwnd: w.hwnd,
            title: w.title,
            is_minimized: w.is_minimized,
            is_active: w.is_active,
        })
        .collect()
}

/// Only windows the dock lists as app windows can be focused / closed from a preview.
pub use apps_enum::listed;

/// Bring that window to the front, restoring it when minimized.
pub fn focus(hwnd: i64) -> Result<(), String> {
    if !listed(hwnd) {
        return Err("window is not an open app window".into());
    }
    let h = hwnd_of(hwnd);
    unsafe {
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
    }
    apps_enum::focus(h);
    Ok(())
}

/// Ask the window to close (the app may still prompt to save, or hide to the tray): SC_CLOSE, like the taskbar.
pub fn close(hwnd: i64) -> Result<(), String> {
    apps_enum::close_window(hwnd)
}

// ---------------------------------------------------------------------------------------------
// Live previews: DWM thumbnails composited into the dock window over the PNG placeholders
// ---------------------------------------------------------------------------------------------

/// (destination window, source window, HTHUMBNAIL) currently registered.
static LIVE: once_cell::sync::Lazy<parking_lot::Mutex<Vec<(isize, i64, isize)>>> = once_cell::sync::Lazy::new(|| parking_lot::Mutex::new(Vec::new()));

/// Largest rect with the source's aspect ratio centred in `boxed` (never upscaled past 1:1).
pub fn fit_in(boxed: RECT, src_w: i32, src_h: i32) -> RECT {
    let (bw, bh) = (boxed.right - boxed.left, boxed.bottom - boxed.top);
    let (w, h) = fit(src_w.max(0) as u32, src_h.max(0) as u32, bw.max(0) as u32, bh.max(0) as u32);
    let (w, h) = (w as i32, h as i32);
    let left = boxed.left + (bw - w) / 2;
    let top = boxed.top + (bh - h) / 2;
    RECT { left, top, right: left + w, bottom: top + h }
}

/// Show live thumbnails of `items` (listed app windows; boxes in client px / `scale`, CSS px in the Tauri dock)
/// inside the window `dest`; its other live thumbnails are removed. An empty list removes them all.
pub fn set_live(dest: isize, scale: f64, mut items: Vec<(i64, [f64; 4])>) -> Result<(), String> {
    if !items.is_empty() {
        let listed_now: Vec<i64> = apps_enum::list_apps().iter().flat_map(|a| a.windows.iter().map(|w| w.hwnd)).collect();
        items.retain(|(h, _)| listed_now.contains(h));
    }
    show_live(dest, scale, items)
}

/// `set_live` for windows that were just listed (the Alt+Tab switcher): no second enumeration.
pub fn show_live(dest: isize, scale: f64, items: Vec<(i64, [f64; 4])>) -> Result<(), String> {
    use windows::Win32::Graphics::Dwm::{
        DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE, DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
        DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
    };
    let mut live = LIVE.lock();
    let wanted: Vec<(i64, [f64; 4])> = items.into_iter().filter(|(h, _)| !unsafe { IsIconic(hwnd_of(*h)).as_bool() }).collect();
    live.retain(|(d, h, thumb)| {
        let keep = *d != dest || wanted.iter().any(|(w, _)| w == h);
        if !keep {
            unsafe {
                let _ = DwmUnregisterThumbnail(*thumb);
            }
        }
        keep
    });
    if wanted.is_empty() {
        return Ok(());
    }
    let dest_hwnd = HWND(dest as *mut core::ffi::c_void);
    for (hwnd, r) in wanted {
        let source = hwnd_of(hwnd);
        let thumb = match live.iter().find(|(d, h, _)| *d == dest && *h == hwnd) {
            Some((_, _, t)) => *t,
            None => match unsafe { DwmRegisterThumbnail(dest_hwnd, source) } {
                Ok(t) => {
                    live.push((dest, hwnd, t));
                    t
                }
                Err(_) => continue,
            },
        };
        // Crop Windows 10/11's invisible resize borders, as the PNG capture does.
        let mut outer = RECT::default();
        let mut frame = RECT::default();
        unsafe {
            if GetWindowRect(source, &mut outer).is_err() {
                continue;
            }
            if DwmGetWindowAttribute(source, DWMWA_EXTENDED_FRAME_BOUNDS, &mut frame as *mut RECT as *mut _, std::mem::size_of::<RECT>() as u32).is_err() {
                frame = outer;
            }
        }
        let src = RECT { left: frame.left - outer.left, top: frame.top - outer.top, right: frame.right - outer.left, bottom: frame.bottom - outer.top };
        let boxed = RECT {
            left: (r[0] * scale).round() as i32,
            top: (r[1] * scale).round() as i32,
            right: ((r[0] + r[2]) * scale).round() as i32,
            bottom: ((r[1] + r[3]) * scale).round() as i32,
        };
        let props = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_RECTSOURCE | DWM_TNP_VISIBLE | DWM_TNP_OPACITY | DWM_TNP_SOURCECLIENTAREAONLY,
            rcDestination: fit_in(boxed, src.right - src.left, src.bottom - src.top),
            rcSource: src,
            opacity: 255,
            fVisible: true.into(),
            fSourceClientAreaOnly: false.into(),
        };
        unsafe {
            let _ = DwmUpdateThumbnailProperties(thumb, &props);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{fit, fit_in, is_blank};
    use windows::Win32::Foundation::RECT;

    #[test]
    fn live_thumbnails_are_centred_in_their_box() {
        let boxed = RECT { left: 100, top: 50, right: 500, bottom: 290 };
        let r = fit_in(boxed, 1920, 1080);
        assert_eq!((r.left, r.top, r.right, r.bottom), (100, 57, 500, 282));
        let tall = fit_in(boxed, 1080, 1920);
        assert_eq!((tall.left, tall.top, tall.right - tall.left, tall.bottom - tall.top), (232, 50, 135, 240));
    }

    #[test]
    fn thumbnails_keep_the_aspect_ratio_and_never_upscale() {
        assert_eq!(fit(1920, 1080, 400, 240), (400, 225));
        assert_eq!(fit(1080, 1920, 400, 240), (135, 240));
        assert_eq!(fit(300, 200, 400, 240), (300, 200));
        assert_eq!(fit(0, 100, 400, 240), (0, 0));
    }

    #[test]
    fn black_frames_count_as_blank() {
        assert!(is_blank(&[0u8; 400]));
        let mut lit = vec![0u8; 400];
        lit[0..12].copy_from_slice(&[200, 200, 200, 255, 90, 90, 90, 255, 30, 30, 30, 255]);
        assert!(!is_blank(&lit));
        assert!(is_blank(&[]));
    }
}
