//! Ping & Download Speedtest widget: live IPv4 ICMP latency tile (1×1 readout, 2×1 readout +
//! 30-sample sparkline with packet-loss gaps/red markers) and flyout with target switcher,
//! 60-sample statistics (avg, min–max, jitter, loss %) and Cloudflare download speedtest.

use lucent_core::win32::ping::LOSS_SENTINEL;
use lucent_render::{Quad, Rgba};

use super::brand::polyline;
use super::caret::Caret;
use super::data::{flag, num, text};
use super::ui::{AMBER, GREEN, KeyIn, RED, Ui, glyph, inside, text_w};
use super::{Act, Cx, DockWidget, Need, Span, span_width};
use crate::dock::Measure;
use crate::ui::paint::Align;
use crate::ui::theme::{Size, with_alpha};

pub fn make(id: &str) -> Option<Box<dyn DockWidget>> {
    (id == "ping").then(|| Box::new(PingWidget::default()) as Box<dyn DockWidget>)
}

/// Colour by latency thresholds: < 40 ms green, 40–100 ms amber, > 100 ms or packet loss red.
pub fn ping_color(ms: Option<u16>, last_loss: bool, fallback: Rgba) -> Rgba {
    if last_loss {
        return RED;
    }
    match ms {
        Some(v) if v < 40 => GREEN,
        Some(v) if v <= 100 => AMBER,
        Some(_) => RED,
        None => fallback,
    }
}

/// Splits raw ping samples into contiguous valid runs and packet-loss indices (`LOSS_SENTINEL`).
pub fn spark_segments(samples: &[u16]) -> (Vec<Vec<(usize, u16)>>, Vec<usize>) {
    let mut runs: Vec<Vec<(usize, u16)>> = Vec::new();
    let mut losses: Vec<usize> = Vec::new();
    let mut cur: Vec<(usize, u16)> = Vec::new();
    for (i, &v) in samples.iter().enumerate() {
        if v == LOSS_SENTINEL {
            if !cur.is_empty() {
                runs.push(std::mem::take(&mut cur));
            }
            losses.push(i);
        } else {
            cur.push((i, v));
        }
    }
    if !cur.is_empty() {
        runs.push(cur);
    }
    (runs, losses)
}

#[derive(Default)]
struct PingWidget {
    host_buf: String,
    host_synced: String,
    host_focused: bool,
    caret: Caret,
}

impl PingWidget {
    fn sync_host(&mut self, settings_host: &str) {
        if !self.host_focused && self.host_synced != settings_host {
            self.host_buf = settings_host.to_string();
            self.host_synced = settings_host.to_string();
            self.caret.sync(&self.host_buf);
        }
    }

    fn draw_spark(ui: &mut Ui, r: [f32; 4], samples: &[u16], line_color: Rgba) {
        let slice = if samples.len() > 30 { &samples[samples.len() - 30..] } else { samples };
        if slice.is_empty() {
            return;
        }
        let (runs, losses) = spark_segments(slice);
        let max_v = slice
            .iter()
            .copied()
            .filter(|&v| v != LOSS_SENTINEL)
            .max()
            .unwrap_or(50)
            .max(40) as f32;
        let denom = (slice.len().saturating_sub(1)).max(1) as f32;
        let x_of = |idx: usize| r[0] + (idx as f32 / denom) * r[2];
        let y_of = |v: u16| r[1] + r[3] - 2.0 - (v as f32 / max_v).clamp(0.0, 1.0) * (r[3] - 4.0);

        for run in &runs {
            if run.len() >= 2 {
                let pts: Vec<(f32, f32)> = run.iter().map(|&(i, v)| (x_of(i), y_of(v))).collect();
                polyline(ui, &pts, 1.6, line_color);
            } else if let Some(&(i, v)) = run.first() {
                let (px, py) = (x_of(i), y_of(v));
                ui.quad(Quad::new(px - 1.5, py - 1.5, 3.0, 3.0, line_color).radius(1.5));
            }
        }
        // Red markers for lost packets at the bottom of the sparkline.
        for idx in losses {
            let px = x_of(idx);
            ui.quad(Quad::new(px - 1.5, r[1] + r[3] - 4.0, 3.0, 4.0, RED).radius(1.5));
        }
    }
}

fn read_samples(v: &serde_json::Value) -> Vec<u16> {
    v.get("samples")
        .and_then(|a| a.as_array())
        .map(|arr| arr.iter().filter_map(|x| x.as_u64().map(|n| n.min(u16::MAX as u64) as u16)).collect())
        .unwrap_or_default()
}

impl DockWidget for PingWidget {
    fn width(&mut self, _cx: &Cx, m: &mut dyn Measure, span: Span, size: &Size) -> f32 {
        if span == Span::One {
            (8.0 + 10.0 + 6.0 + text_w(m, "999 ms", size.small, 700) + 8.0).max(span_width(size, Span::One))
        } else {
            span_width(size, span)
        }
    }

    fn tile(&mut self, ui: &mut Ui, r: [f32; 4], span: Span) {
        if ui.card(r, true) {
            ui.toggle_flyout = true;
        }
        let s = ui.cx.data.get("ping:state");
        let last_loss = flag(s, "lastLoss");
        let current = num(s, "currentMs").map(|v| v.round() as u16);
        let muted = ui.t().muted;
        let color = ping_color(current, last_loss, muted);
        let readout = if last_loss {
            ui.cx.t("ping.lossShort").to_string()
        } else if let Some(ms) = current {
            format!("{ms} ms")
        } else {
            "– ms".to_string()
        };

        let cy = r[1] + r[3] / 2.0;
        let font = ui.cx.size.font;
        let small = ui.cx.size.small;

        if span == Span::One {
            let dot_x = ui.at(r, 9.0, 6.0);
            ui.quad(Quad::new(dot_x, cy - 3.0, 6.0, 6.0, color).radius(3.0));
            let tx = ui.at(r, 19.0, r[2] - 25.0);
            ui.label_ltr(&readout, small, 700, tx, r[2] - 25.0, cy, Align::Start, color);
        } else {
            // 2×1+: readout + target label on the start half, 30-sample sparkline on the end half.
            let left_w = (r[2] * 0.46).clamp(58.0, 96.0);
            let target_lbl = {
                let l = text(s, "label");
                if !l.is_empty() {
                    l.to_string()
                } else {
                    ui.cx.settings.ping_target.clone()
                }
            };
            let lx = ui.at(r, 10.0, left_w - 10.0);
            ui.label_ltr(&readout, font, 700, lx, left_w - 10.0, cy - crate::widgets::ls(6.5), Align::Start, color);
            ui.label(&target_lbl, (small - 1.5).max(9.0), 500, lx, left_w - 10.0, cy + crate::widgets::ls(7.5), Align::Start, muted);

            let spark_w = (r[2] - left_w - 14.0).max(24.0);
            let spark_x = ui.at(r, left_w + 4.0, spark_w);
            let spark_r = [spark_x, r[1] + 6.0, spark_w, (r[3] - 12.0).max(12.0)];
            let samples = read_samples(s);
            Self::draw_spark(ui, spark_r, &samples, color);
        }
    }

    fn flyout_width(&self, _cx: &Cx) -> Option<f32> {
        Some(312.0)
    }

    fn wants_focus(&self) -> bool {
        self.host_focused
    }

    fn closed(&mut self) {
        self.host_focused = false;
    }

    fn flyout(&mut self, ui: &mut Ui, r: [f32; 4]) -> f32 {
        let cx = ui.cx;
        let t = cx.theme.clone();
        let cur_target = cx.settings.ping_target.clone();
        let cur_host = cx.settings.ping_host.clone();
        let cur_interval = cx.settings.ping_interval;
        self.sync_host(&cur_host);

        let s = cx.data.get("ping:state").clone();
        let st = cx.data.get("ping:speedtest").clone();
        let mut y = r[1];

        // Header: title + resolved IP + interval toggle pill
        ui.label(cx.t("widget.ping.name"), cx.size.font, 600, r[0], r[2] - 72.0, y + 10.0, Align::Start, t.text);
        let ip = text(&s, "resolvedIp");
        let interval_lbl = format!("{cur_interval}s");
        let (_, clicked_iv) = ui.pill_button(r[0] + r[2], y + 10.0, &interval_lbl, 11.0, true);
        if clicked_iv {
            let next = match cur_interval {
                1 => 2,
                2 => 5,
                _ => 1,
            };
            ui.act(Act::PingConfig(cur_target.clone(), cur_host.clone(), next));
        }
        y += 24.0;
        if !ip.is_empty() {
            ui.label_ltr(ip, 11.0, 500, r[0], r[2], y + 6.0, Align::Start, t.muted);
            y += 16.0;
        }

        // Target selector pills
        let targets: [(&str, &str); 4] = [
            ("1.1.1.1", "1.1.1.1"),
            ("8.8.8.8", "8.8.8.8"),
            ("gateway", cx.t("ping.gateway")),
            ("custom", cx.t("ping.custom")),
        ];
        let gap = 5.0;
        let pw = (r[2] - gap * 3.0) / 4.0;
        for (i, (id, lbl)) in targets.iter().enumerate() {
            let b = [r[0] + i as f32 * (pw + gap), y, pw, 26.0];
            let active = cur_target == *id;
            let bg = if active { t.accent } else if ui.hovered(b) { t.card_hover } else { t.track };
            let ink = if active { crate::ui::theme::ink_on(t.accent) } else { t.text };
            ui.quad(Quad::new(b[0], b[1], b[2], b[3], bg).radius(8.0));
            ui.label(lbl, 11.0, 600, b[0], b[2], b[1] + 13.0, Align::Center, ink);
            if ui.clicked(b) && !active {
                self.host_focused = *id == "custom";
                ui.act(Act::PingConfig((*id).to_string(), self.host_buf.clone(), cur_interval));
            }
        }
        y += 32.0;

        // Custom host input when "custom" target is active
        if cur_target == "custom" {
            let field_w = r[2] - 66.0;
            let field_r = [r[0], y, field_w, 30.0];
            let apply_r = [r[0] + field_w + 6.0, y, 60.0, 30.0];

            if let Some((px, py, crate::dock::Button::Left)) = ui.input.press {
                self.host_focused = inside(field_r, (px, py));
            }
            if self.host_focused {
                for key in ui.keys() {
                    match key {
                        KeyIn::Enter => {
                            self.host_focused = false;
                            self.host_synced = self.host_buf.clone();
                            ui.act(Act::PingConfig("custom".into(), self.host_buf.clone(), cur_interval));
                        }
                        KeyIn::Escape => {
                            self.host_focused = false;
                        }
                        k => {
                            self.caret.key(&mut self.host_buf, &k);
                        }
                    }
                }
            }
            let caret = self.host_focused.then_some(&mut self.caret);
            ui.text_field(field_r, &self.host_buf, "example.com", caret, 12.0);
            let hover_a = ui.hovered(apply_r);
            ui.quad(Quad::new(apply_r[0], apply_r[1], apply_r[2], apply_r[3], if hover_a { t.card_hover } else { t.accent }).radius(8.0));
            ui.label(cx.t("ping.apply"), 11.5, 600, apply_r[0], apply_r[2], apply_r[1] + 15.0, Align::Center, if hover_a { t.text } else { crate::ui::theme::ink_on(t.accent) });
            if ui.clicked(apply_r) {
                self.host_focused = false;
                self.host_synced = self.host_buf.clone();
                ui.act(Act::PingConfig("custom".into(), self.host_buf.clone(), cur_interval));
            }
            y += 36.0;
        }

        // Sparkline box (60 samples)
        let last_loss = flag(&s, "lastLoss");
        let current = num(&s, "currentMs").map(|v| v.round() as u16);
        let color = ping_color(current, last_loss, t.accent);
        let chart_r = [r[0], y, r[2], 46.0];
        ui.panel(chart_r);
        let samples = read_samples(&s);
        if samples.is_empty() {
            ui.label(cx.t("common.loading"), 11.5, 500, chart_r[0], chart_r[2], chart_r[1] + 23.0, Align::Center, t.muted);
        } else {
            Self::draw_spark(ui, [chart_r[0] + 8.0, chart_r[1] + 6.0, chart_r[2] - 16.0, chart_r[3] - 12.0], &samples, color);
        }
        y += 54.0;

        // Statistics grid (Current / Average / Min–Max / Jitter / Loss)
        let stat_cur = if last_loss {
            cx.t("ping.lossShort").to_string()
        } else {
            current.map_or_else(|| "–".into(), |v| format!("{v} ms"))
        };
        let stat_avg = num(&s, "avgMs").map_or_else(|| "–".into(), |v| format!("{v:.1} ms"));
        let stat_minmax = match (num(&s, "minMs"), num(&s, "maxMs")) {
            (Some(lo), Some(hi)) => format!("{}–{} ms", lo.round() as u16, hi.round() as u16),
            _ => "–".into(),
        };
        let stat_jitter = num(&s, "jitterMs").map_or_else(|| "–".into(), |v| format!("{v:.1} ms"));
        let loss_pct = num(&s, "lossPct").unwrap_or(0.0);
        let stat_loss = format!("{loss_pct:.1}%");

        let rows: [(&str, String, Rgba); 5] = [
            (cx.t("ping.current"), stat_cur, color),
            (cx.t("ping.avg"), stat_avg, t.text),
            (cx.t("ping.minMax"), stat_minmax, t.text),
            (cx.t("ping.jitter"), stat_jitter, t.text),
            (cx.t("ping.loss"), stat_loss, if loss_pct > 0.0 { RED } else { GREEN }),
        ];
        let cell_w = (r[2] - 6.0) / 2.0;
        let cell_h = 36.0;
        for (idx, (lbl, val, ink)) in rows.iter().enumerate() {
            let col = idx % 2;
            let row = idx / 2;
            let w = if idx == 4 { r[2] } else { cell_w };
            let cx0 = r[0] + if idx == 4 { 0.0 } else { col as f32 * (cell_w + 6.0) };
            let cy0 = y + row as f32 * (cell_h + 5.0);
            ui.panel([cx0, cy0, w, cell_h]);
            ui.label(lbl, 10.5, 500, cx0 + 8.0, w - 16.0, cy0 + 11.0, Align::Start, t.muted);
            ui.label_ltr(val, 12.5, 700, cx0 + 8.0, w - 16.0, cy0 + 25.0, Align::Start, *ink);
        }
        y += 3.0 * (cell_h + 5.0) + 4.0;

        // Error banner if DNS/gateway failed
        let err_msg = text(&s, "error");
        if !err_msg.is_empty() {
            ui.label(err_msg, 11.0, 500, r[0], r[2], y + 8.0, Align::Start, RED);
            y += 18.0;
        }

        // Download Speedtest section
        ui.hairline(r[0], y, r[2]);
        y += 8.0;
        let st_running = flag(&st, "running");
        let st_prog = num(&st, "progress").unwrap_or(0.0) as f32;
        let st_mbps = num(&st, "mbps");
        let st_err = text(&st, "error");

        let btn_r = [r[0], y, r[2], 32.0];
        let btn_bg = if st_running {
            with_alpha(RED, if ui.hovered(btn_r) { 0.9 } else { 0.78 })
        } else if ui.hovered(btn_r) {
            t.card_hover
        } else {
            t.track
        };
        let btn_ink = if st_running { crate::ui::theme::ink_on(RED) } else { t.text };
        ui.quad(Quad::new(btn_r[0], btn_r[1], btn_r[2], btn_r[3], btn_bg).radius(9.0));
        let btn_lbl = if st_running { cx.t("ping.cancel") } else { cx.t("ping.speedtest") };
        ui.glyph(if st_running { glyph::CLOSE } else { glyph::DOWNLOAD }, 13.0, btn_r[0] + 18.0, btn_r[1] + 16.0, btn_ink);
        ui.label(btn_lbl, 12.5, 600, btn_r[0] + 32.0, btn_r[2] - 42.0, btn_r[1] + 16.0, Align::Start, btn_ink);
        if ui.clicked(btn_r) {
            if st_running {
                ui.act(Act::SpeedtestCancel);
            } else {
                ui.act(Act::SpeedtestStart);
            }
        }
        y += 38.0;

        if st_running || st_mbps.is_some() || !st_err.is_empty() {
            if st_running {
                ui.progress_ltr([r[0], y, r[2], 5.0], st_prog, t.accent);
                y += 11.0;
            }
            if let Some(mbps) = st_mbps {
                let speed_txt = format!("{mbps:.1} Mbps");
                ui.label(cx.t("ping.download"), 11.5, 500, r[0], r[2] * 0.5, y + 9.0, Align::Start, t.muted);
                ui.label_ltr(&speed_txt, 13.0, 700, r[0] + r[2] * 0.5, r[2] * 0.5, y + 9.0, Align::End, GREEN);
                y += 20.0;
            }
            if !st_err.is_empty() {
                ui.label(st_err, 11.0, 500, r[0], r[2], y + 8.0, Align::Start, RED);
                y += 18.0;
            }
        }

        y - r[1]
    }

    fn needs(&self, _open: bool) -> Vec<Need> {
        vec![Need::Ping]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_follows_latency_thresholds_and_loss() {
        let fb = [0.5; 4];
        assert_eq!(ping_color(Some(12), false, fb), GREEN);
        assert_eq!(ping_color(Some(39), false, fb), GREEN);
        assert_eq!(ping_color(Some(40), false, fb), AMBER);
        assert_eq!(ping_color(Some(100), false, fb), AMBER);
        assert_eq!(ping_color(Some(101), false, fb), RED);
        assert_eq!(ping_color(Some(15), true, fb), RED);
        assert_eq!(ping_color(None, true, fb), RED);
        assert_eq!(ping_color(None, false, fb), fb);
    }

    #[test]
    fn spark_splits_on_loss_sentinel_and_records_markers() {
        let samples = [12, 18, LOSS_SENTINEL, 25, LOSS_SENTINEL, LOSS_SENTINEL, 30, 32];
        let (runs, losses) = spark_segments(&samples);
        assert_eq!(runs, vec![vec![(0, 12), (1, 18)], vec![(3, 25)], vec![(6, 30), (7, 32)]]);
        assert_eq!(losses, vec![2, 4, 5]);
    }
}
