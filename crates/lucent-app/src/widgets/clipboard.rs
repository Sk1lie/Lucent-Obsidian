//! Clipboard history + embedded QR generator (ClipboardWidget.tsx): lucent-core's listener (started on demand)
//! pushes `clipboard:changed`; a row pastes into the app that was in front, opens as QR, pins or deletes.
//! Password-manager copies never reach the list. QR matrix is built lazily only while the QR view is open and freed
//! immediately on flyout close (0 extra threads, 0 idle RAM).

use chrono::TimeZone;
use lucent_core::win32::clipboard;
use lucent_render::Quad;
use serde_json::Value;

use super::caret::Caret;
use super::data::{flag, num, text};
use super::format;
use super::ui::{KeyIn, QR_MAX_BYTES, QrError, QrMatrix, RED, Ui, build_qr, draw_qr_icon, glyph, inside};
use super::{Act, Cx, DockWidget, Need, Span, span_width};
use crate::dock::Measure;
use crate::ui::paint::Align;
use crate::ui::theme::{Size, with_alpha};

pub fn make(id: &str) -> Option<Box<dyn DockWidget>> {
    (id == "clipboard").then(|| Box::new(Clipboard::default()) as Box<dyn DockWidget>)
}

#[derive(Default)]
struct Clipboard {
    qr_open: bool,
    qr_text: String,
    qr_caret: Caret,
    qr_focused: bool,
    qr_cached_for: String,
    qr_cached: Option<Result<QrMatrix, QrError>>,
}

impl Clipboard {
    fn ensure_qr(&mut self) {
        if self.qr_cached.is_none() || self.qr_cached_for != self.qr_text {
            self.qr_cached_for = self.qr_text.clone();
            self.qr_cached = Some(build_qr(&self.qr_text));
        }
    }

    fn set_qr_text(&mut self, value: String) {
        self.qr_text = value;
        self.qr_caret.sync(&self.qr_text);
        self.qr_cached = None;
        self.ensure_qr();
    }

    fn pull_clipboard_qr(&mut self, fallback: Option<String>) {
        if let Some(clip) = clipboard::read_text().or(fallback) {
            self.set_qr_text(clip);
        } else {
            self.ensure_qr();
        }
    }
}

fn items<'a>(cx: &Cx<'a>) -> Vec<&'a Value> {
    cx.data.get("clipboard:changed").as_array().into_iter().flatten().collect()
}

/// « Image 640 × 480 », the text's first line, or « Nothing copied yet ».
fn summary(cx: &Cx, item: Option<&Value>) -> String {
    match item {
        None => cx.t("clipboard.empty").into(),
        Some(i) if text(i, "kind") == "image" => image_label(cx, i),
        Some(i) => text(i, "text").lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string(),
    }
}

fn image_label(cx: &Cx, i: &Value) -> String {
    let n = |k| num(i, k).unwrap_or(0.0).to_string();
    cx.tf("clipboard.image", &[("w", &n("width")), ("h", &n("height"))])
}

impl DockWidget for Clipboard {
    fn width(&mut self, _cx: &Cx, m: &mut dyn Measure, span: Span, size: &Size) -> f32 {
        // 1x1: icon + count (`fit`), sized for two digits so 9 -> 10 never resizes it.
        if span == Span::One { 8.0 + 17.0 + 6.0 + super::ui::text_w(m, "88", size.font, 600) + 8.0 + 2.0 } else { span_width(size, span) }
    }

    fn tile(&mut self, ui: &mut Ui, r: [f32; 4], span: Span) {
        let cx = ui.cx;
        if ui.card(r, true) {
            ui.toggle_flyout = true;
        }
        let list = items(cx);
        let cy = r[1] + r[3] / 2.0;
        let (text_c, muted, accent) = (cx.theme.text, cx.theme.muted, cx.theme.accent);
        let font = cx.size.font;
        if span == Span::One {
            ui.glyph(glyph::PASTE, 17.0, ui.at(r, 8.0, 17.0) + 8.5, cy, accent);
            let w = r[2] - 31.0 - 8.0;
            ui.label_ltr(&list.len().to_string(), font, 600, ui.at(r, 31.0, w), w, cy, Align::End, text_c);
            return;
        }
        ui.glyph(glyph::PASTE, 17.0, ui.at(r, 10.0, 17.0) + 8.5, cy, accent);
        let x = 10.0 + 17.0 + 8.0;
        let w = r[2] - x - 10.0;
        let latest = list.iter().find(|i| !flag(i, "pinned")).or(list.first()).copied();
        ui.label(cx.t("widget.clipboard.name"), font, 600, ui.at(r, x, w), w, cy - crate::widgets::ls(7.0), Align::Start, text_c);
        ui.label(&summary(cx, latest), cx.size.small, 400, ui.at(r, x, w), w, cy + crate::widgets::ls(8.0), Align::Start, muted);
    }

    fn flyout_width(&self, _cx: &Cx) -> Option<f32> {
        Some(360.0)
    }

    fn closed(&mut self) {
        self.qr_open = false;
        self.qr_focused = false;
        self.qr_cached = None;
        self.qr_cached_for.clear();
        self.qr_text.clear();
    }

    fn wants_focus(&self) -> bool {
        self.qr_open && self.qr_focused
    }

    fn flyout(&mut self, ui: &mut Ui, r: [f32; 4]) -> f32 {
        let cx = ui.cx;
        let t = cx.theme.clone();
        let (text_c, muted_c, faint, track) = (t.text, t.muted, t.faint, t.track);
        let list = items(cx);
        let (pinned, recent): (Vec<&Value>, Vec<&Value>) = list.iter().partition(|i| flag(i, "pinned"));
        let mut y = r[1];

        // Header: title + QR toggle pill (and Clear pill when in history mode).
        let title = if self.qr_open { cx.t("widget.qr.name") } else { cx.t("widget.clipboard.name") };
        ui.label(title, cx.size.font, 600, r[0], r[2] - 110.0, y + 10.0, Align::Start, text_c);

        let qr_w = 50.0;
        let qr_h = 20.5;
        let qr_x = if cx.rtl { r[0] } else { r[0] + r[2] - qr_w };
        let qr_btn = [qr_x, y + 10.0 - qr_h / 2.0, qr_w, qr_h];
        let qr_hover = ui.hovered(qr_btn);
        let qr_bg = if self.qr_open {
            with_alpha(t.accent, if qr_hover { 0.28 } else { 0.20 })
        } else if qr_hover {
            t.card_hover
        } else {
            t.track
        };
        let mut qr_quad = Quad::new(qr_btn[0], qr_btn[1], qr_btn[2], qr_btn[3], qr_bg).radius(6.0);
        if self.qr_open {
            qr_quad = qr_quad.border(1.0, with_alpha(t.accent, 0.7));
        }
        ui.quad(qr_quad);
        let qr_ink = if self.qr_open { t.accent } else { text_c };
        draw_qr_icon(ui, [qr_btn[0] + 7.0, qr_btn[1] + 4.25, 12.0, 12.0], qr_ink);
        ui.label_ltr("QR", 11.5, 600, qr_btn[0] + 22.0, qr_btn[2] - 24.0, qr_btn[1] + qr_btn[3] / 2.0, Align::Start, qr_ink);
        if ui.clicked(qr_btn) {
            if self.qr_open {
                self.qr_open = false;
                self.qr_focused = false;
            } else {
                let latest_text = list
                    .iter()
                    .find(|i| text(i, "kind") != "image")
                    .map(|i| {
                        let id = num(i, "id").unwrap_or(0.0) as u64;
                        clipboard::item_text(id).unwrap_or_else(|| text(i, "text").to_string())
                    });
                self.qr_open = true;
                self.qr_focused = false;
                self.pull_clipboard_qr(latest_text);
            }
        }

        if !self.qr_open && !recent.is_empty() {
            let clear_anchor = if cx.rtl { qr_btn[0] + qr_btn[2] + 6.0 } else { qr_btn[0] - 6.0 };
            let (_, hit) = ui.pill_button(clear_anchor, y + 10.0, cx.t("clipboard.clear"), 11.5, !cx.rtl);
            if hit {
                ui.act(Act::ClipClear);
            }
        }
        y += 26.0;

        if self.qr_open {
            self.ensure_qr();
            let qr_box = [r[0] + (r[2] - 204.0) / 2.0, y, 204.0, 204.0];
            match self.qr_cached.as_ref() {
                Some(Ok(matrix)) => {
                    ui.qr_code(qr_box, matrix);
                }
                Some(Err(QrError::TooLong)) => {
                    ui.panel(qr_box);
                    let msg = cx.tf("qr.tooLong", &[("max", &QR_MAX_BYTES.to_string())]);
                    ui.wrapped(&msg, 12.0, 500, qr_box[0] + 14.0, qr_box[2] - 28.0, qr_box[1] + 68.0, 17.0, RED);
                }
                Some(Err(QrError::Encode)) => {
                    ui.panel(qr_box);
                    ui.wrapped(cx.t("qr.error"), 12.0, 500, qr_box[0] + 14.0, qr_box[2] - 28.0, qr_box[1] + 82.0, 17.0, RED);
                }
                _ => {
                    ui.panel(qr_box);
                    ui.wrapped(cx.t("qr.empty"), 12.0, 500, qr_box[0] + 14.0, qr_box[2] - 28.0, qr_box[1] + 82.0, 17.0, muted_c);
                }
            }
            y += 214.0;

            let field_r = [r[0], y, r[2], 32.0];
            if let Some((px, py, crate::dock::Button::Left)) = ui.input.press {
                self.qr_focused = inside(field_r, (px, py));
            }
            if self.qr_focused {
                for k in ui.keys() {
                    match k {
                        KeyIn::Escape | KeyIn::Enter => self.qr_focused = false,
                        other => {
                            self.qr_caret.key(&mut self.qr_text, &other);
                        }
                    }
                }
            }
            let caret = self.qr_focused.then_some(&mut self.qr_caret);
            ui.text_field(field_r, &self.qr_text, cx.t("qr.placeholder"), caret, 12.0);
            y += 38.0;

            let btn_r = [r[0], y, r[2], 30.0];
            let hover = ui.hovered(btn_r);
            ui.quad(Quad::new(btn_r[0], btn_r[1], btn_r[2], btn_r[3], if hover { t.card_hover } else { t.track }).radius(9.0));
            ui.glyph(glyph::PASTE, 13.5, btn_r[0] + 16.0, btn_r[1] + 15.0, if hover { t.accent } else { text_c });
            ui.label(cx.t("qr.fromClipboard"), 12.0, 600, btn_r[0] + 30.0, btn_r[2] - 38.0, btn_r[1] + 15.0, Align::Start, text_c);
            if ui.clicked(btn_r) {
                self.pull_clipboard_qr(None);
            }
            y += 34.0;
            return y - r[1];
        }

        if list.is_empty() {
            ui.label(cx.t("clipboard.emptyHint"), 12.0, 400, r[0], r[2], y + 24.0, Align::Center, muted_c);
            y += 48.0;
        } else {
            // Rows: section label, then items (text 44 px, image 84 px).
            let row_h = |i: &Value| if text(i, "kind") == "image" { 84.0 } else { 44.0 };
            let mut rows: Vec<(Option<&'static str>, Option<&Value>)> = Vec::new();
            if !pinned.is_empty() {
                rows.push((Some("clipboard.pinned"), None));
                rows.extend(pinned.iter().map(|i| (None, Some(*i))));
                if !recent.is_empty() {
                    rows.push((Some("clipboard.recent"), None));
                }
            }
            rows.extend(recent.iter().map(|i| (None, Some(*i))));
            let content: f32 = rows.iter().map(|(l, i)| if l.is_some() { 22.0 } else { row_h(i.unwrap()) }).sum();
            let view = content.min(340.0);
            let tf = cx.settings.time_format.clone();
            let mut open_qr_for: Option<String> = None;
            ui.scroll(1, [r[0], y, r[2], view], content, |ui, off| {
                let mut ry = y - off;
                for (label, item) in &rows {
                    if let Some(l) = label {
                        ui.label(cx.t(l), 11.0, 600, r[0] + 6.0, r[2] - 12.0, ry + 12.0, Align::Start, muted_c);
                        ry += 22.0;
                        continue;
                    }
                    let i = item.unwrap();
                    let is_image = text(i, "kind") == "image";
                    let h = row_h(i);
                    let b = [r[0], ry, r[2], h - 2.0];
                    if ry + h < y || ry > y + view {
                        ry += h;
                        continue;
                    }
                    let id = num(i, "id").unwrap_or(0.0) as u64;
                    let hovered = ui.hovered(b);
                    let btn = 24.0;
                    let qr_b = [ui.at(b, b[2] - 6.0 - 3.0 * btn - 4.0, btn), ry + 6.0, btn, btn];
                    let pin_b = [ui.at(b, b[2] - 6.0 - 2.0 * btn - 2.0, btn), ry + 6.0, btn, btn];
                    let del_b = [ui.at(b, b[2] - 6.0 - btn, btn), ry + 6.0, btn, btn];
                    let on_buttons = (!is_image && ui.hovered(qr_b)) || ui.hovered(pin_b) || ui.hovered(del_b);
                    if hovered {
                        let c = cx.theme.card_hover;
                        ui.quad(Quad::new(b[0], b[1], b[2], b[3], c).radius(8.0));
                    }
                    let x = 8.0;
                    let btns_w = if !is_image && hovered { 3.0 * btn + 4.0 } else { 2.0 * btn + 2.0 };
                    let w = b[2] - x - btns_w - 14.0;
                    let at = num(i, "at").unwrap_or(0.0) as i64;
                    let when = chrono::Local.timestamp_millis_opt(at).single().map(|t| format::time(cx.lang, &tf, &t)).unwrap_or_default();
                    if is_image {
                        let thumb = text(i, "thumb");
                        let tr = [ui.at(b, x, 96.0), ry + 6.0, 96.0, 54.0];
                        ui.quad(Quad::new(tr[0], tr[1], tr[2], tr[3], track).radius(6.0));
                        // shortcut: thumbnails use the 64 px icon layers (a little soft at 96 px); give them picture layers if it shows.
                        ui.app_icon(thumb, [tr[0] + 21.0, tr[1], 54.0, 54.0]);
                        let meta = format!("{} · {when}", image_label(cx, i));
                        ui.label(&meta, 10.5, 400, ui.at(b, x, w), w, ry + 72.0, Align::Start, faint);
                    } else {
                        let first = text(i, "text").replace(['\r', '\n', '\t'], " ");
                        ui.label(first.trim(), 12.5, 500, ui.at(b, x, w), w, ry + 14.0, Align::Start, text_c);
                        let chars = num(i, "chars").unwrap_or(0.0) as usize;
                        let mut meta = when;
                        if chars > text(i, "text").chars().count() {
                            meta = format!("{meta} · {}", cx.tf("clipboard.chars", &[("n", &chars.to_string())]));
                        }
                        ui.label(&meta, 10.5, 400, ui.at(b, x, w), w, ry + 31.0, Align::Start, faint);
                    }
                    // QR (text items), pin and delete show on hover (pinned items keep the pin visible).
                    if !is_image && hovered {
                        let qh = ui.hovered(qr_b);
                        if qh {
                            ui.quad(Quad::new(qr_b[0], qr_b[1], qr_b[2], qr_b[3], cx.theme.track).radius(6.0));
                        }
                        draw_qr_icon(ui, [qr_b[0] + 5.0, qr_b[1] + 5.0, 14.0, 14.0], if qh { cx.theme.accent } else { muted_c });
                        if ui.clicked(qr_b) {
                            open_qr_for = Some(clipboard::item_text(id).unwrap_or_else(|| text(i, "text").to_string()));
                        }
                    }
                    let pinned = flag(i, "pinned");
                    if hovered || pinned {
                        let g = if pinned { glyph::UNPIN } else { glyph::PIN };
                        if ui.icon_button(pin_b, g, 12.0, if pinned { cx.theme.accent } else { muted_c }, None) {
                            ui.act(Act::ClipPin(id, !pinned));
                        }
                    }
                    if hovered && ui.icon_button(del_b, glyph::DELETE, 12.0, with_alpha(muted_c, 0.9), None) {
                        ui.act(Act::ClipDelete(id));
                    }
                    // The rest of the row pastes into the app that was in front.
                    if !on_buttons && ui.clicked(b) {
                        ui.act(Act::ClipPaste(id));
                        ui.close_flyout = true;
                    }
                    ry += h;
                }
            });
            if let Some(txt) = open_qr_for {
                self.qr_open = true;
                self.qr_focused = false;
                self.set_qr_text(txt);
            }
            y += view + 6.0;
        }
        y - r[1]
    }

    fn needs(&self, _open: bool) -> Vec<Need> {
        vec![Need::Clipboard]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_builds_matrix_with_horizontal_rle_and_enforces_limit() {
        let m = build_qr("https://example.com/lucent").expect("valid QR");
        assert!(m.size >= 21);
        assert!(!m.runs.is_empty());

        let code = qrcode::QrCode::with_error_correction_level(b"https://example.com/lucent", qrcode::EcLevel::M).unwrap();
        let colors = code.to_colors();
        let dark_count = colors.iter().filter(|&&c| c == qrcode::Color::Dark).count();
        assert!(m.runs.len() < dark_count, "RLE must merge adjacent dark modules ({} runs vs {} dark)", m.runs.len(), dark_count);

        let mut reconstructed = vec![false; m.size * m.size];
        for &(row, col, len) in &m.runs {
            assert!(len >= 1 && col + len <= m.size);
            for c in col..col + len {
                reconstructed[row * m.size + c] = true;
            }
        }
        for i in 0..colors.len() {
            assert_eq!(reconstructed[i], colors[i] == qrcode::Color::Dark, "module mismatch at {i}");
        }

        assert_eq!(build_qr("   "), Err(QrError::Empty));
        let too_long = "a".repeat(QR_MAX_BYTES + 1);
        assert_eq!(build_qr(&too_long), Err(QrError::TooLong));
    }

    #[test]
    fn closing_clipboard_flyout_clears_qr_state_and_cache() {
        let mut c = Clipboard::default();
        c.qr_open = true;
        c.qr_focused = true;
        c.set_qr_text("https://lucent.app".into());
        assert!(c.wants_focus());
        assert!(c.qr_cached.is_some());

        c.closed();
        assert!(!c.qr_open);
        assert!(!c.wants_focus());
        assert!(c.qr_cached.is_none());
        assert!(c.qr_text.is_empty());
    }
}
