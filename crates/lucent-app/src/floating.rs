//! Floating pictures: a GIF or picture from `widget_media` kept above every window in a thin glass frame.
//! Dragging it moves it, the wheel resizes it, a right-click closes it. Kept in `kv.floating_pictures`.

use std::time::Instant;

use lucent_core::i18n::Lang;
use lucent_core::storage::media;
use lucent_render::{Gpu, Quad};
use serde_json::{Value, json};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;

use crate::panel::{Panel, Style};
use crate::ui::icons::{self, Media};
use crate::widgets::Data;

/// Tallest a floating picture may be drawn (CSS px).
const MAX_H: f32 = 1200.0;
/// Decode height, and RAM a GIF's decoded frames may take (past it every other frame goes, its time doubled).
const DECODE_H: u32 = 360;
const FRAME_BUDGET: usize = 32 << 20;
const MIN_H: f32 = 64.0;
const RADIUS: f32 = 14.0;
/// The glass rim around the picture, CSS px.
const RIM: f32 = 3.0;

/// One floating picture as saved: its media file, card top-left (screen px) and height (CSS px).
#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    pub name: String,
    pub pos: (i32, i32),
    pub h: f32,
}

pub fn parse(raw: &str) -> Vec<Saved> {
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(raw) else { return Vec::new() };
    list.iter()
        .filter_map(|v| {
            let name = v.get("name")?.as_str().filter(|n| media::valid_name(n))?;
            let pos = (v.get("x")?.as_i64()? as i32, v.get("y")?.as_i64()? as i32);
            Some(Saved { name: name.into(), pos, h: (v.get("h")?.as_f64()? as f32).clamp(MIN_H, MAX_H) })
        })
        .collect()
}

pub fn to_json(list: &[Saved]) -> String {
    Value::Array(list.iter().map(|s| json!({ "name": s.name, "x": s.pos.0, "y": s.pos.1, "h": s.h })).collect()).to_string()
}

pub enum Out {
    None,
    /// Moved or resized: save the list.
    Changed,
    Close,
}

pub struct Floater {
    pub panel: Panel,
    pub name: String,
    media: Media,
    frame: usize,
    pub due: Option<Instant>,
    h: f32,
}

impl Floater {
    pub fn new(event_loop: &ActiveEventLoop, gpus: &mut Vec<Gpu>, saved: &Saved, lang: Lang) -> Result<Floater, String> {
        let (bytes, _) = media::read(&saved.name).ok_or("picture unreadable")?;
        // shortcut: decoded on the UI thread (a long GIF stalls it about a second); move to the pictures thread if it shows.
        let media = icons::load_media(&bytes, DECODE_H).filter(|m| !m.frames.is_empty()).ok_or("picture undecodable")?;
        let media = thin(media);
        let h = saved.h.clamp(MIN_H, MAX_H);
        let mut panel = Panel::new(event_loop, gpus, saved.pos, card(&media, h), RADIUS, lang, "LucentFloatingPicture", false)?;
        panel.set_media(media.w, media.h, &media.frames[0].0);
        panel.show();
        let due = (media.frames.len() > 1).then(|| Instant::now() + media.frames[0].1);
        Ok(Floater { panel, name: saved.name.clone(), media, frame: 0, due, h })
    }

    pub fn saved(&self) -> Saved {
        Saved { name: self.name.clone(), pos: self.panel.pos, h: self.h }
    }

    pub fn event(&mut self, event: &WindowEvent) -> Out {
        match event {
            WindowEvent::Moved(p) => {
                self.panel.moved((p.x, p.y));
                Out::Changed
            }
            // Only its right-click removes a picture: a WM_CLOSE from outside (taskkill, an installer) must not
            // delete the user's file; the app's own exit keeps the list for the next start.
            WindowEvent::CloseRequested => Out::None,
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } => {
                crate::overlay::drag_keeping_clip(&self.panel.window);
                Out::None
            }
            WindowEvent::MouseInput { state: ElementState::Released, button: MouseButton::Right, .. } => Out::Close,
            WindowEvent::MouseWheel { delta, .. } => {
                let lines = match delta {
                    MouseScrollDelta::LineDelta(_, y) => *y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / 40.0,
                };
                self.h = (self.h * 1.1f32.powf(lines)).clamp(MIN_H, MAX_H);
                self.panel.resize(card(&self.media, self.h));
                self.panel.redraw();
                Out::Changed
            }
            _ => Out::None,
        }
    }

    /// Next GIF frame when due.
    pub fn tick(&mut self, now: Instant) {
        let Some(due) = self.due.filter(|d| now >= *d) else { return };
        self.frame = (self.frame + 1) % self.media.frames.len();
        let (px, delay) = &self.media.frames[self.frame];
        self.panel.set_media(self.media.w, self.media.h, px);
        self.due = Some((due + *delay).max(now));
        self.panel.redraw();
    }

    pub fn draw(&mut self, style: &Style, data: &Data) {
        self.panel.draw(style, data, |ui, r| {
            let q = Quad::new(r[0] + RIM, r[1] + RIM, r[2] - 2.0 * RIM, r[3] - 2.0 * RIM, [0.0; 4]);
            ui.quad(q.radius(RADIUS - RIM).media(0.0, [0.0, 0.0, 1.0, 1.0]));
            ui.quad(Quad::new(r[0], r[1], r[2], r[3], [0.0; 4]).radius(RADIUS).border(1.0, [1.0, 1.0, 1.0, 0.18]));
        });
    }
}

/// Every other frame dropped (its display time doubled) until the frames fit `FRAME_BUDGET`.
fn thin(mut m: Media) -> Media {
    let frame = (m.w * m.h * 4) as usize;
    while m.frames.len() > 1 && m.frames.len() * frame > FRAME_BUDGET {
        m.frames = m.frames.chunks(2).map(|c| (c[0].0.clone(), c.iter().map(|f| f.1).sum())).collect();
    }
    m
}

/// The card: the picture at height `h` (aspect kept) plus the rim.
fn card(m: &Media, h: f32) -> (f32, f32) {
    let w = h * m.w as f32 / m.h.max(1) as f32;
    (w + 2.0 * RIM, h + 2.0 * RIM)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_gif_is_thinned_to_the_budget_and_keeps_its_length() {
        let px = vec![0u8; 800 * 450 * 4];
        let frames = (0..400).map(|_| (px.clone(), std::time::Duration::from_millis(40))).collect();
        let m = thin(Media { w: 800, h: 450, frames });
        assert!(m.frames.len() * 800 * 450 * 4 <= FRAME_BUDGET && m.frames.len() >= 10, "{}", m.frames.len());
        let total: std::time::Duration = m.frames.iter().map(|f| f.1).sum();
        assert_eq!(total, std::time::Duration::from_millis(16_000));
    }

    #[test]
    fn the_saved_list_round_trips_and_drops_bad_entries() {
        let list = vec![Saved { name: "frame-123.gif".into(), pos: (-40, 200), h: 240.0 }];
        assert_eq!(parse(&to_json(&list)), list);
        // A path, a missing field and an absurd height: only the valid one stays, clamped.
        let raw = r#"[{"name":"..\\x.gif","x":0,"y":0,"h":100},{"name":"frame-1.png","x":5},{"name":"frame-2.png","x":1,"y":2,"h":99999}]"#;
        assert_eq!(parse(raw), vec![Saved { name: "frame-2.png".into(), pos: (1, 2), h: MAX_H }]);
        assert!(parse("not json").is_empty());
    }
}
