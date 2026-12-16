//! Phone Link widget (Variant A — LAN HTTP + WebSocket + QR):
//! - Zero background threads until the user explicitly turns the switch On while the widget is in the dock.
//! - Reuses the shared horizontal-RLE QR renderer (`ui.qr_code`) from Phase 3.
//! - Supports drag-and-drop of files onto the tile to share them with the connected phone.

use lucent_render::Quad;

use super::data::{flag, num, text};
use super::ui::{GREEN, QrMatrix, RED, Ui, build_qr, glyph};
use super::{Act, Cx, DockWidget, Need, Span, span_width};
use crate::dock::Measure;
use crate::ui::paint::Align;
use crate::ui::theme::Size;

pub fn make(id: &str) -> Option<Box<dyn DockWidget>> {
    (id == "phone-link").then(|| Box::new(PhoneLinkWidget::default()) as Box<dyn DockWidget>)
}

#[derive(Default)]
struct PhoneLinkWidget {
    cached_url: String,
    cached_qr: Option<QrMatrix>,
}

impl PhoneLinkWidget {
    fn qr_for(&mut self, url: &str) -> Option<&QrMatrix> {
        if url.is_empty() {
            self.cached_qr = None;
            self.cached_url.clear();
            return None;
        }
        if self.cached_qr.is_none() || self.cached_url != url {
            self.cached_url = url.to_string();
            self.cached_qr = build_qr(url).ok();
        }
        self.cached_qr.as_ref()
    }
}

/// Phone glyph (Segoe Fluent Icons `CellPhone` U+E8EA).
const GLYPH_PHONE: char = '\u{E8EA}';

impl DockWidget for PhoneLinkWidget {
    fn width(&mut self, _cx: &Cx, _m: &mut dyn Measure, _span: Span, size: &Size) -> f32 {
        span_width(size, Span::One)
    }

    fn tile(&mut self, ui: &mut Ui, r: [f32; 4], _span: Span) {
        if ui.card(r, true) {
            ui.toggle_flyout = true;
        }
        let s = ui.cx.data.get("phone_link:state");
        let running = flag(s, "running");
        let clients = num(s, "connectedClients").unwrap_or(0.0) as usize;
        let t = ui.t().clone();
        let cy = r[1] + r[3] / 2.0;
        ui.glyph(GLYPH_PHONE, 17.0, r[0] + r[2] / 2.0, cy, if running { t.text } else { t.muted });
        if running {
            let dot_c = if clients > 0 { GREEN } else { t.accent };
            ui.quad(Quad::new(r[0] + r[2] - 11.0, r[1] + 6.0, 6.0, 6.0, dot_c).radius(3.0));
        }
    }

    fn flyout_width(&self, _cx: &Cx) -> Option<f32> {
        Some(308.0)
    }

    fn closed(&mut self) {
        self.cached_qr = None;
        self.cached_url.clear();
    }

    fn flyout(&mut self, ui: &mut Ui, r: [f32; 4]) -> f32 {
        let cx = ui.cx;
        let t = cx.theme.clone();
        let s = cx.data.get("phone_link:state").clone();
        let running = flag(&s, "running");
        let clients = num(&s, "connectedClients").unwrap_or(0.0) as usize;
        let shared = num(&s, "sharedCount").unwrap_or(0.0) as usize;
        let base_url = text(&s, "url").to_string();
        let qr_url = text(&s, "qrUrl").to_string();
        let err = text(&s, "error").to_string();
        let folder = cx.settings.phone_link_folder.clone();
        let mut y = r[1];

        // Header + On/Off switch
        ui.label(cx.t("widget.phone-link.name"), cx.size.font, 600, r[0], r[2] - 46.0, y + 12.0, Align::Start, t.text);
        if ui.toggle(r[0] + r[2] - 36.0, y + 12.0, running) {
            ui.act(Act::PhoneLinkToggle(!running));
        }
        y += 30.0;

        if !err.is_empty() {
            y += ui.wrapped(&err, 11.5, 500, r[0], r[2], y, 16.0, RED) + 6.0;
        }

        if !running {
            y += ui.wrapped(cx.t("phoneLink.offHint"), 12.0, 400, r[0], r[2], y, 17.0, t.muted) + 8.0;
            y += ui.wrapped(cx.t("phoneLink.firewallHint"), 11.0, 400, r[0], r[2], y, 15.0, t.faint) + 4.0;
            return y - r[1];
        }

        // Connection status pill
        let status_dot = if clients > 0 { GREEN } else { t.accent };
        let status_txt = if clients > 0 {
            cx.tf("phoneLink.connected", &[("n", &clients.to_string())])
        } else {
            cx.t("phoneLink.waiting").to_string()
        };
        ui.quad(Quad::new(r[0] + 2.0, y + 6.0, 7.0, 7.0, status_dot).radius(3.5));
        ui.label(&status_txt, 12.0, 600, r[0] + 15.0, r[2] - 15.0, y + 9.5, Align::Start, if clients > 0 { GREEN } else { t.text });
        y += 20.0;
        if !base_url.is_empty() {
            ui.label_ltr(&base_url, 11.0, 500, r[0], r[2], y + 6.0, Align::Start, t.muted);
            y += 18.0;
        }

        // QR code (shared RLE helper)
        if let Some(matrix) = self.qr_for(&qr_url) {
            let qr_box = [r[0] + (r[2] - 196.0) / 2.0, y, 196.0, 196.0];
            ui.qr_code(qr_box, matrix);
            y += 204.0;
        }

        // Quick actions row: Send PC clipboard & Reset token
        let gap = 6.0;
        let bw = (r[2] - gap) / 2.0;
        let b1 = [r[0], y, bw, 30.0];
        let b2 = [r[0] + bw + gap, y, bw, 30.0];
        let h1 = ui.hovered(b1);
        ui.quad(Quad::new(b1[0], b1[1], b1[2], b1[3], if h1 { t.card_hover } else { t.track }).radius(9.0));
        ui.glyph(glyph::PASTE, 13.0, b1[0] + 14.0, b1[1] + 15.0, if h1 { t.accent } else { t.text });
        ui.label(cx.t("phoneLink.sendClip"), 11.5, 600, b1[0] + 26.0, b1[2] - 30.0, b1[1] + 15.0, Align::Start, t.text);
        if ui.clicked(b1) {
            ui.act(Act::PhoneLinkSendClipboard);
        }

        let h2 = ui.hovered(b2);
        ui.quad(Quad::new(b2[0], b2[1], b2[2], b2[3], if h2 { t.card_hover } else { t.track }).radius(9.0));
        ui.glyph(glyph::REFRESH, 13.0, b2[0] + 14.0, b2[1] + 15.0, if h2 { t.accent } else { t.text });
        ui.label(cx.t("phoneLink.resetToken"), 11.5, 600, b2[0] + 26.0, b2[2] - 30.0, b2[1] + 15.0, Align::Start, t.text);
        if ui.clicked(b2) {
            ui.act(Act::PhoneLinkResetToken);
        }
        y += 36.0;

        // Open downloads folder row
        let open_r = [r[0], y, r[2], 28.0];
        if ui.row(open_r) {
            let dir = lucent_core::phone_link::resolve_folder(&folder);
            let _ = std::fs::create_dir_all(&dir);
            ui.act(Act::OpenPath(dir.to_string_lossy().into_owned()));
            ui.close_flyout = true;
        }
        ui.glyph(glyph::FOLDER, 13.5, open_r[0] + 12.0, y + 14.0, t.muted);
        ui.label(cx.t("phoneLink.openFolder"), 12.0, 500, open_r[0] + 28.0, open_r[2] - 36.0, y + 14.0, Align::Start, t.text);
        y += 32.0;

        // Drop-to-phone hint + shared files counter
        let drop_hint = if shared > 0 {
            cx.tf("phoneLink.sharedCount", &[("n", &shared.to_string())])
        } else {
            cx.t("phoneLink.dropHint").to_string()
        };
        y += ui.wrapped(&drop_hint, 11.0, 400, r[0], r[2], y, 15.0, t.muted) + 4.0;
        y += ui.wrapped(cx.t("phoneLink.firewallHint"), 10.5, 400, r[0], r[2], y, 14.0, t.faint) + 2.0;

        y - r[1]
    }

    fn needs(&self, _open: bool) -> Vec<Need> {
        vec![Need::PhoneLink]
    }
}
