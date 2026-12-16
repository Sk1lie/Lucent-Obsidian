//! « Batteries des appareils »: one ring per device whose charge Windows or the device tells (connected Bluetooth ones,
//! Logitech HID++ ones), after the user's render: the charge as a green arc round a glass disc, the device glyph
//! (cut from that render) in the middle and the percentage under it, inside the ring. The flyout lists every connected
//! device, those that tell no charge included.

use lucent_render::Quad;
use serde_json::Value;

use super::brand::arc;
use super::data::{flag, num, text};
use super::ui::{AMBER, GREEN, RED, Ui, glyph};
use super::{Act, Cx, DockWidget, Need, Span};
use crate::dock::Measure;
use crate::ui::paint::Align;
use crate::ui::theme::Size;

pub fn make(id: &str) -> Option<Box<dyn DockWidget>> {
    match id {
        "device-battery" => Some(Box::new(Devices)),
        "all-batteries" => Some(Box::new(AllBatteries)),
        _ => None,
    }
}

/// The glyphs, white masks tinted with the theme's text colour (`scripts/gen_device_icons.py`).
const GLYPHS: [(&str, &[u8]); 4] = [
    ("devices:mouse", include_bytes!("../../assets/devices/mouse.png")),
    ("devices:keyboard", include_bytes!("../../assets/devices/keyboard.png")),
    ("devices:audio", include_bytes!("../../assets/devices/audio.png")),
    ("devices:controller", include_bytes!("../../assets/devices/controller.png")),
];

pub fn glyph_png(key: &str) -> Option<&'static [u8]> {
    GLYPHS.iter().find(|(k, _)| *k == key).map(|(_, png)| *png)
}

/// A device kind (`bluetooth::kind_of` vocabulary) -> its glyph; the render's « other device » is the gamepad.
fn glyph_key(kind: &str) -> &'static str {
    match kind {
        "keyboard" => "devices:keyboard",
        "audio" => "devices:audio",
        "mouse" => "devices:mouse",
        _ => "devices:controller",
    }
}

/// Ring colour: green, amber under 30 %, red at 15 % and under; green while charging.
pub fn ring_color(pct: f64, charging: bool) -> lucent_render::Rgba {
    if charging || pct >= 30.0 {
        GREEN
    } else if pct > 15.0 {
        AMBER
    } else {
        RED
    }
}

struct Devices;

/// « 70% », « ~70% » when the device only tells a rough level.
fn percent(dev: &Value) -> String {
    format!("{}{}%", if flag(dev, "about") { "~" } else { "" }, num(dev, "battery").unwrap_or(0.0).clamp(0.0, 100.0).round())
}

impl Devices {
    /// One charge ring of diameter `d` centred on `c` with the device glyph inside; `dev` None = empty track.
    fn ring(ui: &mut Ui, c: (f32, f32), d: f32, dev: Option<&Value>) {
        let t = ui.t().clone();
        let w = (d * 0.11).clamp(2.2, 3.4);
        let r = (d - w) / 2.0;
        // The glass disc inside the ring.
        let inner = (r - w / 2.0 - 0.5).max(3.0);
        ui.quad(Quad::new(c.0 - inner, c.1 - inner, 2.0 * inner, 2.0 * inner, t.card).radius(inner).border(1.0, t.border));
        // Track.
        ui.quad(Quad::new(c.0 - r - w / 2.0, c.1 - r - w / 2.0, 2.0 * r + w, 2.0 * r + w, [0.0; 4]).radius(r + w / 2.0).border(w, t.track));
        let pct = dev.and_then(|v| num(v, "battery")).unwrap_or(0.0).clamp(0.0, 100.0);
        let color = ring_color(pct, dev.is_some_and(|v| flag(v, "charging")));
        if pct > 0.0 {
            let end = 360.0 * pct as f32 / 100.0;
            // A soft glow under the arc, then the arc.
            arc(ui, c, r, 0.0, end, w * 2.2, [color[0], color[1], color[2], 0.18]);
            arc(ui, c, r, 0.0, end, w, color);
        }
        // Device glyph centred cleanly inside the ring (percentage sits beside the ring for legibility).
        let g = (inner * 1.45).clamp(9.0, 20.0);
        let ink = if dev.is_some() { t.text } else { t.faint };
        let key = glyph_key(dev.map_or("mouse", |v| text(v, "kind")));
        ui.loaded_mask(key, [c.0 - g / 2.0, c.1 - g / 2.0, g, g], ink);
    }

    /// Ring + percentage side by side, optically centred inside `[sx, sx + slot_w]`.
    fn slot(ui: &mut Ui, sx: f32, slot_w: f32, cy: f32, tile_h: f32, dev: Option<&Value>) {
        let label = dev.map_or_else(|| "–".to_string(), percent);
        let base_fs = ui.cx.size.font;
        // Quantize to 0.5 px steps so smooth edge-resizing does not fill the glyph cache with sub-pixel sizes.
        let fs = if slot_w < 60.0 { (((slot_w * 0.215) * 2.0).round() / 2.0).clamp(10.0, base_fs) } else { base_fs };
        let label_w = ui.measure(&label, fs, 700);
        let gap = if slot_w < 54.0 { 2.5 } else { 5.0 };
        let max_d = (tile_h - 8.0).clamp(18.0, 32.0);
        let d = max_d.min((slot_w - label_w - gap - 2.0).max(16.0));
        let total = d + gap + label_w;
        let x0 = sx + ((slot_w - total) / 2.0).max(0.0);
        let charging = dev.is_some_and(|v| flag(v, "charging"));
        let ink = if dev.is_none() {
            ui.t().faint
        } else if charging {
            GREEN
        } else {
            ui.t().text
        };
        if ui.rtl() {
            Self::ring(ui, (x0 + label_w + gap + d / 2.0, cy), d, dev);
            ui.label_ltr(&label, fs, 700, x0, label_w + 2.0, cy, Align::Start, ink);
        } else {
            Self::ring(ui, (x0 + d / 2.0, cy), d, dev);
            ui.label_ltr(&label, fs, 700, x0 + d + gap, label_w + 2.0, cy, Align::Start, ink);
        }
    }
}

impl DockWidget for Devices {
    fn tile(&mut self, ui: &mut Ui, r: [f32; 4], _span: Span) {
        if ui.card(r, true) {
            ui.toggle_flyout = true;
        }
        let list: Vec<&Value> = ui.cx.data.get("batteries").as_array().into_iter().flatten().filter(|d| num(d, "battery").is_some()).collect();
        let cy = r[1] + r[3] / 2.0;
        if list.is_empty() && r[2] >= 130.0 {
            // Wide and empty: the dim ring, then why.
            let d = (r[3] - 8.0).clamp(18.0, 32.0);
            let x = ui.at(r, 8.0, d);
            Self::ring(ui, (x + d / 2.0, cy), d, None);
            let w = r[2] - d - 22.0;
            let none = ui.cx.t("devices.none").to_string();
            let (size, faint) = (ui.cx.size.small, ui.t().muted);
            ui.label(&none, size, 500, ui.at(r, d + 14.0, w), w, cy, Align::Start, faint);
            return;
        }
        // Fit as many devices as cleanly fit the current tile width (even 2 devices in a 1x1 pill).
        let pad = 4.0;
        let inner_w = (r[2] - 2.0 * pad).max(20.0);
        let max_slots = (inner_w / 45.0).floor().clamp(1.0, 4.0) as usize;
        let shown = list.len().clamp(1, max_slots);
        let slot_w = inner_w / shown as f32;
        for i in 0..shown {
            // Reading order: the first device at the reading start.
            let k = if ui.rtl() { shown - 1 - i } else { i };
            let sx = r[0] + pad + slot_w * k as f32;
            Self::slot(ui, sx, slot_w, cy, r[3], list.get(i).copied());
        }
    }

    fn flyout_width(&self, _cx: &Cx) -> Option<f32> {
        Some(300.0)
    }

    fn opened(&mut self, acts: &mut Vec<Act>) {
        acts.push(Act::Poke(Need::Batteries));
    }

    fn flyout(&mut self, ui: &mut Ui, r: [f32; 4]) -> f32 {
        let cx = ui.cx;
        let (text_c, muted_c, track) = (cx.theme.text, cx.theme.muted, cx.theme.track);
        let data = cx.data.get("batteries");
        let mut y = r[1];
        ui.label(cx.t("widget.device-battery.name"), cx.size.font, 600, r[0], r[2], y + 10.0, Align::Start, text_c);
        y += 28.0;
        let devices = data.as_array().map_or(&[][..], Vec::as_slice);
        if devices.is_empty() {
            let key = if data.is_null() { "common.loading" } else { "devices.emptyHint" };
            y += 4.0;
            y += ui.wrapped(cx.t(key), 12.0, 400, r[0], r[2], y, 17.0, muted_c) + 10.0;
        }
        // shortcut: ten devices fit the card; scroll it if anyone has more.
        for d in devices.iter().take(10) {
            let b = [r[0], y, r[2], 42.0];
            let (g, cy) = (22.0, y + 21.0);
            match text(d, "kind") {
                // No drawing for these: a controller would be wrong.
                "phone" | "computer" | "other" => ui.glyph(glyph::BLUETOOTH, 18.0, ui.at(b, 2.0, g) + g / 2.0, cy, text_c),
                kind => {
                    ui.loaded_mask(glyph_key(kind), [ui.at(b, 2.0, g), cy - g / 2.0, g, g], text_c);
                }
            }
            let (x, w) = (34.0, r[2] - 34.0);
            let level = num(d, "battery");
            let charging = flag(d, "charging");
            let pw = if charging { 44.0 } else { 52.0 };
            let cw = if level.is_some() { if charging { pw + 12.0 } else { pw } } else { 0.0 };
            ui.label(text(d, "name"), 12.5, 600, ui.at(b, x, w - cw), w - cw, y + 13.0, Align::Start, text_c);
            match level {
                Some(pct) => {
                    let c = ring_color(pct, charging);
                    if charging {
                        let bx = if cx.rtl { ui.at(b, r[2] - cw + pw, 12.0) + 6.0 } else { ui.at(b, r[2] - cw, 12.0) + 6.0 };
                        ui.glyph(glyph::BOLT, 11.0, bx, y + 13.0, GREEN);
                    }
                    let px = if cx.rtl { ui.at(b, r[2] - cw, pw) } else { ui.at(b, r[2] - pw, pw) };
                    ui.label_ltr(&percent(d), 12.5, 600, px, pw, y + 13.0, if cx.rtl { Align::Start } else { Align::End }, text_c);
                    ui.progress([ui.at(b, x, w), y + 27.0, w, 4.0], pct as f32 / 100.0, c);
                }
                None => {
                    ui.label(cx.t("devices.noLevel"), 11.0, 400, ui.at(b, x, w), w, y + 29.0, Align::Start, muted_c);
                }
            }
            y += 42.0;
        }
        ui.quad(Quad::new(r[0], y + 4.0, r[2], 1.0, track));
        y += 10.0;
        let b = [r[0], y, r[2], 30.0];
        if ui.row(b) {
            ui.act(Act::Open("ms-settings:bluetooth".into()));
            ui.close_flyout = true;
        }
        ui.label(cx.t("devices.settings"), cx.size.small, 500, ui.at(b, 8.0, b[2] - 16.0), b[2] - 16.0, y + 15.0, Align::Start, text_c);
        y + 30.0 - r[1]
    }

    fn needs(&self, _open: bool) -> Vec<Need> {
        vec![Need::Batteries]
    }
}

// ---------------------------------------------------------------------------------------------
// Unified adaptive widget: laptop battery + wireless peripherals (Span::Auto)
// ---------------------------------------------------------------------------------------------

struct AllBatteries;

/// One battery slot shown on the adaptive `all-batteries` tile.
#[derive(Clone, Debug)]
struct BatterySlot {
    /// `None` = laptop battery; `Some(kind)` = peripheral (`mouse`, `audio`, `keyboard`, `controller`…).
    peripheral_kind: Option<String>,
    pct: f64,
    charging: bool,
    about: bool,
}

impl BatterySlot {
    fn label(&self) -> String {
        format!("{}{}%", if self.about { "~" } else { "" }, self.pct.clamp(0.0, 100.0).round())
    }
}

fn collect_battery_slots(data: &super::Data) -> Vec<BatterySlot> {
    let mut slots = Vec::new();
    if let Some(sample) = data.sample() {
        if let Some(pct) = num(sample, "batteryPercent") {
            slots.push(BatterySlot {
                peripheral_kind: None,
                pct: pct.clamp(0.0, 100.0),
                charging: flag(sample, "charging"),
                about: false,
            });
        }
    }
    for d in data.get("batteries").as_array().into_iter().flatten() {
        if let Some(pct) = num(d, "battery") {
            slots.push(BatterySlot {
                peripheral_kind: Some(text(d, "kind").to_string()),
                pct: pct.clamp(0.0, 100.0),
                charging: flag(d, "charging"),
                about: flag(d, "about"),
            });
        }
    }
    slots
}

/// Computes the exact adaptive width of `all-batteries` for `count` active devices (clamped to 1..=5).
/// Automatically grows when peripherals connect and shrinks when they disconnect.
pub fn adaptive_battery_width(count: usize, size: &Size) -> f32 {
    let shown = count.clamp(1, 5);
    let tile_h = super::tile_height(size);
    let ring_d = (tile_h - 8.0).clamp(18.0, 30.0);
    // Ring + 5 px gap + "100%" (~33 px scaled with font) + 8 px inter-slot breathing room.
    let label_w = (size.font * 2.55).max(28.0);
    let slot_w = (ring_d + 5.0 + label_w + 8.0).round();
    let pad = 6.0;
    pad * 2.0 + shown as f32 * slot_w
}

impl AllBatteries {
    fn draw_ring(ui: &mut Ui, c: (f32, f32), d: f32, slot: Option<&BatterySlot>) {
        let t = ui.t().clone();
        let w = (d * 0.11).clamp(2.2, 3.4);
        let r = (d - w) / 2.0;
        let inner = (r - w / 2.0 - 0.5).max(3.0);
        ui.quad(Quad::new(c.0 - inner, c.1 - inner, 2.0 * inner, 2.0 * inner, t.card).radius(inner).border(1.0, t.border));
        ui.quad(Quad::new(c.0 - r - w / 2.0, c.1 - r - w / 2.0, 2.0 * r + w, 2.0 * r + w, [0.0; 4]).radius(r + w / 2.0).border(w, t.track));

        let pct = slot.map_or(0.0, |s| s.pct.clamp(0.0, 100.0));
        let charging = slot.is_some_and(|s| s.charging);
        let color = ring_color(pct, charging);
        if pct > 0.0 {
            let end = 360.0 * pct as f32 / 100.0;
            arc(ui, c, r, 0.0, end, w * 2.2, [color[0], color[1], color[2], 0.18]);
            arc(ui, c, r, 0.0, end, w, color);
        }

        let g = (inner * 1.42).clamp(9.0, 20.0);
        let ink = if slot.is_some() { t.text } else { t.faint };
        match slot {
            Some(BatterySlot { peripheral_kind: None, charging, .. }) => {
                // Laptop battery glyph (bolt when charging, battery/laptop icon otherwise).
                let ch = if *charging { glyph::BOLT } else { '\u{E7F8}' };
                ui.glyph(ch, (g * 0.82).clamp(9.0, 15.0), c.0, c.1, if *charging { GREEN } else { ink });
            }
            Some(BatterySlot { peripheral_kind: Some(kind), .. }) => {
                ui.loaded_mask(glyph_key(kind), [c.0 - g / 2.0, c.1 - g / 2.0, g, g], ink);
            }
            None => {
                ui.glyph(glyph::BATTERY, (g * 0.82).clamp(9.0, 15.0), c.0, c.1, ink);
            }
        }
    }

    fn draw_slot(ui: &mut Ui, sx: f32, slot_w: f32, cy: f32, tile_h: f32, slot: Option<&BatterySlot>) {
        let label = slot.map_or_else(|| "–".to_string(), BatterySlot::label);
        let base_fs = ui.cx.size.font;
        let fs = if slot_w < 60.0 { (((slot_w * 0.215) * 2.0).round() / 2.0).clamp(10.0, base_fs) } else { base_fs };
        let label_w = ui.measure(&label, fs, 700);
        let gap = if slot_w < 54.0 { 2.5 } else { 5.0 };
        let max_d = (tile_h - 8.0).clamp(18.0, 30.0);
        let d = max_d.min((slot_w - label_w - gap - 2.0).max(16.0));
        let total = d + gap + label_w;
        let x0 = sx + ((slot_w - total) / 2.0).max(0.0);
        let charging = slot.is_some_and(|s| s.charging);
        let ink = if slot.is_none() {
            ui.t().faint
        } else if charging {
            GREEN
        } else {
            ui.t().text
        };
        if ui.rtl() {
            Self::draw_ring(ui, (x0 + label_w + gap + d / 2.0, cy), d, slot);
            ui.label_ltr(&label, fs, 700, x0, label_w + 2.0, cy, Align::Start, ink);
        } else {
            Self::draw_ring(ui, (x0 + d / 2.0, cy), d, slot);
            ui.label_ltr(&label, fs, 700, x0 + d + gap, label_w + 2.0, cy, Align::Start, ink);
        }
    }
}

impl DockWidget for AllBatteries {
    fn width(&mut self, cx: &Cx, _m: &mut dyn Measure, _span: Span, size: &Size) -> f32 {
        let count = collect_battery_slots(cx.data).len();
        adaptive_battery_width(count, size)
    }

    fn tile(&mut self, ui: &mut Ui, r: [f32; 4], _span: Span) {
        if ui.card(r, true) {
            ui.toggle_flyout = true;
        }
        let slots = collect_battery_slots(ui.cx.data);
        let cy = r[1] + r[3] / 2.0;
        let pad = 6.0;
        let inner_w = (r[2] - 2.0 * pad).max(20.0);
        let shown = slots.len().clamp(1, 5);
        let slot_w = inner_w / shown as f32;
        for i in 0..shown {
            let k = if ui.rtl() { shown - 1 - i } else { i };
            let sx = r[0] + pad + slot_w * k as f32;
            Self::draw_slot(ui, sx, slot_w, cy, r[3], slots.get(i));
        }
    }

    fn flyout_width(&self, _cx: &Cx) -> Option<f32> {
        Some(312.0)
    }

    fn opened(&mut self, acts: &mut Vec<Act>) {
        acts.push(Act::Poke(Need::Batteries));
    }

    fn flyout(&mut self, ui: &mut Ui, r: [f32; 4]) -> f32 {
        let cx = ui.cx;
        let (text_c, muted_c, track) = (cx.theme.text, cx.theme.muted, cx.theme.track);
        let mut y = r[1];
        ui.label(cx.t("widget.all-batteries.name"), cx.size.font, 600, r[0], r[2], y + 10.0, Align::Start, text_c);
        y += 28.0;

        // 1. Laptop battery section (if present)
        let laptop = cx.data.sample().and_then(|s| Some((num(s, "batteryPercent")?, flag(s, "charging"))));
        if let Some((pct, charging)) = laptop {
            let pct = pct.clamp(0.0, 100.0);
            let b = [r[0], y, r[2], 44.0];
            let cy = y + 22.0;
            ui.glyph(if charging { glyph::CHARGING } else { '\u{E7F8}' }, 19.0, ui.at(b, 2.0, 22.0) + 11.0, cy, if charging { GREEN } else { text_c });
            let (x, w) = (34.0, r[2] - 34.0);
            let lbl = cx.t("allBatteries.laptop");
            let pct_txt = format!("{}%", pct.round());
            let pw = 48.0;
            let cw = if charging { pw + 12.0 } else { pw };
            ui.label(lbl, 12.5, 600, ui.at(b, x, w - cw), w - cw, y + 13.0, Align::Start, text_c);
            if charging {
                let bx = if cx.rtl { ui.at(b, r[2] - cw + pw, 12.0) + 6.0 } else { ui.at(b, r[2] - cw, 12.0) + 6.0 };
                ui.glyph(glyph::BOLT, 11.0, bx, y + 13.0, GREEN);
            }
            let px = if cx.rtl { ui.at(b, r[2] - cw, pw) } else { ui.at(b, r[2] - pw, pw) };
            ui.label_ltr(&pct_txt, 12.5, 600, px, pw, y + 13.0, if cx.rtl { Align::Start } else { Align::End }, text_c);
            ui.progress([ui.at(b, x, w), y + 28.0, w, 4.0], pct as f32 / 100.0, ring_color(pct, charging));
            y += 46.0;
            ui.quad(Quad::new(r[0], y, r[2], 1.0, track));
            y += 8.0;
        }

        // 2. Wireless peripherals
        let data = cx.data.get("batteries");
        let devices = data.as_array().map_or(&[][..], Vec::as_slice);
        if devices.is_empty() && laptop.is_none() {
            let key = if data.is_null() { "common.loading" } else { "devices.emptyHint" };
            y += 4.0;
            y += ui.wrapped(cx.t(key), 12.0, 400, r[0], r[2], y, 17.0, muted_c) + 10.0;
        } else if devices.is_empty() {
            y += ui.wrapped(cx.t("devices.none"), 11.5, 400, r[0], r[2], y, 16.0, muted_c) + 8.0;
        }
        for d in devices.iter().take(10) {
            let b = [r[0], y, r[2], 42.0];
            let (g, cy) = (22.0, y + 21.0);
            match text(d, "kind") {
                "phone" | "computer" | "other" => ui.glyph(glyph::BLUETOOTH, 18.0, ui.at(b, 2.0, g) + g / 2.0, cy, text_c),
                kind => {
                    ui.loaded_mask(glyph_key(kind), [ui.at(b, 2.0, g), cy - g / 2.0, g, g], text_c);
                }
            }
            let (x, w) = (34.0, r[2] - 34.0);
            let level = num(d, "battery");
            let charging = flag(d, "charging");
            let pw = if charging { 44.0 } else { 52.0 };
            let cw = if level.is_some() { if charging { pw + 12.0 } else { pw } } else { 0.0 };
            ui.label(text(d, "name"), 12.5, 600, ui.at(b, x, w - cw), w - cw, y + 13.0, Align::Start, text_c);
            match level {
                Some(pct) => {
                    let c = ring_color(pct, charging);
                    if charging {
                        let bx = if cx.rtl { ui.at(b, r[2] - cw + pw, 12.0) + 6.0 } else { ui.at(b, r[2] - cw, 12.0) + 6.0 };
                        ui.glyph(glyph::BOLT, 11.0, bx, y + 13.0, GREEN);
                    }
                    let px = if cx.rtl { ui.at(b, r[2] - cw, pw) } else { ui.at(b, r[2] - pw, pw) };
                    ui.label_ltr(&percent(d), 12.5, 600, px, pw, y + 13.0, if cx.rtl { Align::Start } else { Align::End }, text_c);
                    ui.progress([ui.at(b, x, w), y + 27.0, w, 4.0], pct as f32 / 100.0, c);
                }
                None => {
                    ui.label(cx.t("devices.noLevel"), 11.0, 400, ui.at(b, x, w), w, y + 29.0, Align::Start, muted_c);
                }
            }
            y += 42.0;
        }

        ui.quad(Quad::new(r[0], y + 4.0, r[2], 1.0, track));
        y += 10.0;
        if laptop.is_some() {
            let bp = [r[0], y, r[2], 28.0];
            if ui.row(bp) {
                ui.act(Act::Open("ms-settings:powersleep".into()));
                ui.close_flyout = true;
            }
            ui.label(cx.t("allBatteries.powerSettings"), cx.size.small, 500, ui.at(bp, 8.0, bp[2] - 16.0), bp[2] - 16.0, y + 14.0, Align::Start, text_c);
            y += 30.0;
        }
        let b = [r[0], y, r[2], 28.0];
        if ui.row(b) {
            ui.act(Act::Open("ms-settings:bluetooth".into()));
            ui.close_flyout = true;
        }
        ui.label(cx.t("devices.settings"), cx.size.small, 500, ui.at(b, 8.0, b[2] - 16.0), b[2] - 16.0, y + 14.0, Align::Start, text_c);
        y + 28.0 - r[1]
    }

    fn needs(&self, open: bool) -> Vec<Need> {
        if lucent_core::win32::power::has_battery() || open {
            vec![Need::Telemetry, Need::Batteries]
        } else {
            vec![Need::Batteries]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_has_a_glyph_and_the_ring_warns_when_low() {
        for k in ["mouse", "keyboard", "audio", "controller", "other", "phone"] {
            assert!(glyph_png(glyph_key(k)).is_some(), "{k}");
        }
        assert_eq!(ring_color(80.0, false), GREEN);
        assert_eq!(ring_color(25.0, false), AMBER);
        assert_eq!(ring_color(10.0, false), RED);
        assert_eq!(ring_color(10.0, true), GREEN);
    }

    #[test]
    fn all_batteries_width_expands_and_shrinks_with_devices() {
        let size = crate::ui::theme::size("medium");
        let w0 = adaptive_battery_width(0, &size);
        let w1 = adaptive_battery_width(1, &size);
        let w2 = adaptive_battery_width(2, &size);
        let w3 = adaptive_battery_width(3, &size);
        let w5 = adaptive_battery_width(5, &size);
        let w7 = adaptive_battery_width(7, &size);
        // 0 devices keeps 1 compact slot; adding devices grows width strictly; disconnecting shrinks back.
        assert_eq!(w0, w1);
        assert!(w2 > w1);
        assert!(w3 > w2);
        assert!(w5 > w3);
        assert_eq!(w7, w5, "capped at 5 slots on the dock tile");

        // Verify slot collection combines laptop telemetry + peripheral batteries dynamically.
        let mut data = super::super::Data::default();
        assert_eq!(collect_battery_slots(&data).len(), 0);
        data.apply("telemetry:sample", serde_json::json!({ "batteryPercent": 82, "charging": false }));
        assert_eq!(collect_battery_slots(&data).len(), 1);
        data.apply("batteries", serde_json::json!([
            { "name": "Mouse", "kind": "mouse", "battery": 65, "charging": false },
            { "name": "Headset", "kind": "audio", "battery": 40, "charging": true },
            { "name": "Unknown", "kind": "other", "battery": null, "charging": false }
        ]));
        let slots = collect_battery_slots(&data);
        assert_eq!(slots.len(), 3);
        assert!(slots[0].peripheral_kind.is_none());
        assert_eq!(slots[1].peripheral_kind.as_deref(), Some("mouse"));
        assert_eq!(slots[2].peripheral_kind.as_deref(), Some("audio"));
        // Disconnect headset -> shrinks from 3 slots back to 2.
        data.apply("batteries", serde_json::json!([
            { "name": "Mouse", "kind": "mouse", "battery": 65, "charging": false }
        ]));
        assert_eq!(collect_battery_slots(&data).len(), 2);
        assert!(adaptive_battery_width(2, &size) < adaptive_battery_width(3, &size));
    }
}
