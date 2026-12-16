//! Screenshot, Eyedropper & Offline OCR widget:
//! - 1×1 tile: LMB opens flyout (RMB stays standard dock menu).
//! - 2×1 tile: quick mode buttons directly on the tile (Region, Window, Screen, Eyedropper).
//! - Flyout: Region / Window / Screen / Eyedropper / Recognize text (OCR), toggles for clipboard copy
//!   and saving to Pictures\Screenshots, Open folder button, and last picked color (#RRGGBB + rgb()).

use lucent_render::Quad;

use super::data::text;
use super::ui::{Ui, glyph};
use super::{Act, Cx, DockWidget, Span, span_width};
use crate::dock::Measure;
use crate::snip::SnipMode;
use crate::ui::paint::Align;
use crate::ui::theme::{Size, hex};

pub fn make(id: &str) -> Option<Box<dyn DockWidget>> {
    (id == "screenshot").then(|| Box::new(Screenshot) as Box<dyn DockWidget>)
}

struct Screenshot;

impl DockWidget for Screenshot {
    fn width(&mut self, _cx: &Cx, _m: &mut dyn Measure, span: Span, size: &Size) -> f32 {
        span_width(size, span)
    }

    fn tile(&mut self, ui: &mut Ui, r: [f32; 4], span: Span) {
        let cy = r[1] + r[3] / 2.0;
        let t = ui.t().clone();
        if span == Span::One {
            if ui.card(r, true) {
                ui.toggle_flyout = true;
            }
            ui.glyph(glyph::PHOTO, 17.0, r[0] + r[2] / 2.0, cy, t.text);
            return;
        }

        // 2×1: quick action buttons directly on the tile (Region, Window, Screen, Eyedropper), plus clicking the card opens flyout.
        let card_clicked = ui.card(r, true);
        let btns: [(SnipMode, char); 4] = [
            (SnipMode::Region, '\u{E7A8}'),     // Crop / Region
            (SnipMode::Window, '\u{E737}'),     // Window
            (SnipMode::FullScreen, '\u{E7F4}'), // Screen / Display
            (SnipMode::Eyedropper, '\u{EF3C}'), // Eyedropper
        ];
        let pad = 6.0;
        let gap = 4.0;
        let bw = ((r[2] - 2.0 * pad - gap * 3.0) / 4.0).max(20.0);
        let bh = (r[3] - 10.0).clamp(22.0, 32.0);
        let mut any_btn = false;
        for (i, (mode, icon)) in btns.iter().enumerate() {
            let bx = ui.at(r, pad + i as f32 * (bw + gap), bw);
            let br = [bx, cy - bh / 2.0, bw, bh];
            let hover = ui.hovered(br);
            if hover {
                ui.quad(Quad::new(br[0], br[1], br[2], br[3], t.card_hover).radius(7.0));
            }
            ui.glyph(*icon, 14.5, br[0] + br[2] / 2.0, cy, if hover { t.accent } else { t.text });
            if ui.clicked(br) {
                any_btn = true;
                ui.act(Act::Snip(*mode));
            }
        }
        if card_clicked && !any_btn {
            ui.toggle_flyout = true;
        }
    }

    fn flyout_width(&self, _cx: &Cx) -> Option<f32> {
        Some(308.0)
    }

    fn flyout(&mut self, ui: &mut Ui, r: [f32; 4]) -> f32 {
        let cx = ui.cx;
        let t = cx.theme.clone();
        let copy_on = cx.settings.screenshot_copy;
        let save_on = cx.settings.screenshot_save;
        let folder = cx.settings.screenshot_folder.clone();
        let mut y = r[1];

        ui.label(cx.t("widget.screenshot.name"), cx.size.font, 600, r[0], r[2], y + 10.0, Align::Start, t.text);
        y += 28.0;

        // 5 capture modes
        let modes: [(SnipMode, char, &'static str); 5] = [
            (SnipMode::Region, '\u{E7A8}', "screenshot.region"),
            (SnipMode::Window, '\u{E737}', "screenshot.window"),
            (SnipMode::FullScreen, '\u{E7F4}', "screenshot.screen"),
            (SnipMode::Eyedropper, '\u{EF3C}', "screenshot.picker"),
            (SnipMode::Ocr, '\u{E8C1}', "screenshot.ocr"),
        ];
        let gap = 6.0;
        let col_w = (r[2] - gap) / 2.0;
        for (idx, (mode, icon, key)) in modes.iter().enumerate() {
            let full = idx == 4;
            let row = idx / 2;
            let col = idx % 2;
            let bw = if full { r[2] } else { col_w };
            let bx = r[0] + if full { 0.0 } else { col as f32 * (col_w + gap) };
            let by = y + row as f32 * 38.0;
            let br = [bx, by, bw, 32.0];
            let hover = ui.hovered(br);
            ui.quad(Quad::new(br[0], br[1], br[2], br[3], if hover { t.card_hover } else { t.track }).radius(9.0));
            ui.glyph(*icon, 14.0, br[0] + 18.0, br[1] + 16.0, if hover { t.accent } else { t.text });
            ui.label(cx.t(key), 12.0, 600, br[0] + 32.0, br[2] - 38.0, br[1] + 16.0, Align::Start, t.text);
            if ui.clicked(br) {
                ui.close_flyout = true;
                ui.act(Act::Snip(*mode));
            }
        }
        y += 3.0 * 38.0 + 4.0;

        ui.hairline(r[0], y, r[2]);
        y += 10.0;

        // Toggle: Copy to clipboard
        ui.label(cx.t("screenshot.copyToggle"), 12.0, 500, r[0], r[2] - 44.0, y + 12.0, Align::Start, t.text);
        if ui.toggle(r[0] + r[2] - 36.0, y + 12.0, copy_on) {
            ui.act(Act::ScreenshotOpts(!copy_on, save_on));
        }
        y += 30.0;

        // Toggle: Save to Pictures\Screenshots
        ui.label(cx.t("screenshot.saveToggle"), 12.0, 500, r[0], r[2] - 44.0, y + 12.0, Align::Start, t.text);
        if ui.toggle(r[0] + r[2] - 36.0, y + 12.0, save_on) {
            ui.act(Act::ScreenshotOpts(copy_on, !save_on));
        }
        y += 32.0;

        // Button: Open screenshots folder
        let open_r = [r[0], y, r[2], 30.0];
        if ui.row(open_r) {
            let dir = lucent_core::win32::screen_grab::resolve_folder(&folder);
            let _ = std::fs::create_dir_all(&dir);
            ui.act(Act::OpenPath(dir.to_string_lossy().into_owned()));
            ui.close_flyout = true;
        }
        ui.glyph(glyph::FOLDER, 14.0, open_r[0] + 14.0, y + 15.0, t.muted);
        ui.label(cx.t("screenshot.openFolder"), 12.0, 500, open_r[0] + 30.0, open_r[2] - 38.0, y + 15.0, Align::Start, t.text);
        y += 34.0;

        // Last eyedropper value (#RRGGBB and rgb(...))
        let last = cx.data.get("screenshot:color");
        let hex_str = text(last, "hex").to_string();
        let rgb_str = text(last, "rgb").to_string();
        if !hex_str.is_empty() {
            ui.hairline(r[0], y, r[2]);
            y += 8.0;
            let pr = [r[0], y, r[2], 38.0];
            ui.panel(pr);
            let sw_c = hex(&hex_str).unwrap_or(t.accent);
            ui.quad(Quad::new(pr[0] + 8.0, pr[1] + 8.0, 22.0, 22.0, sw_c).radius(6.0).border(1.0, t.border));
            ui.label_ltr(&hex_str, 12.5, 700, pr[0] + 38.0, 74.0, pr[1] + 19.0, Align::Start, t.text);
            ui.label_ltr(&rgb_str, 11.5, 500, pr[0] + 114.0, pr[2] - 122.0, pr[1] + 19.0, Align::Start, t.muted);
            if ui.clicked(pr) {
                ui.act(Act::CopyText(hex_str));
            }
            y += 42.0;
        }

        y - r[1]
    }
}
