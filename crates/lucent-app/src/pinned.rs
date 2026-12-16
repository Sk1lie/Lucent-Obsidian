//! Pinned widgets: a dock widget pulled off the bar and dropped anywhere on screen keeps living there, in a glass card
//! of its tile size, above every window. Dragged anywhere on the card (past 5 px, so its own clicks still work), a
//! right-click puts it back on the dock. Kept in `kv.pinned_widgets`. The media widget floats as the LiveIsland instead.

use std::time::{Duration, Instant};

use lucent_core::i18n::Lang;
use lucent_render::Gpu;
use serde_json::{Value, json};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::ActiveEventLoop;

use crate::panel::{Frame, Panel, Style};
use crate::ui::theme::Size;
use crate::widgets::{self, DockWidget, Item, Need};
use crate::widgets::data::Data;

pub const KV: &str = "pinned_widgets";
/// Pointer travel (CSS px) before a press on the card becomes a move.
const MOVE_PX: f32 = 5.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    pub item: Item,
    /// Card top-left, screen px.
    pub pos: (i32, i32),
}

pub fn parse(raw: &str) -> Vec<Saved> {
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(raw) else { return Vec::new() };
    list.iter()
        .filter_map(|v| {
            let pos = (v.get("x")?.as_i64()? as i32, v.get("y")?.as_i64()? as i32);
            // The item goes through the layout sanitizer (unknown widgets, bad spans dropped).
            let item = widgets::layout(Some(&v.get("item")?.to_string()), &[]).into_iter().next()?;
            Some(Saved { item, pos })
        })
        .collect()
}

pub fn to_json(list: &[Saved]) -> String {
    let v: Vec<Value> = list
        .iter()
        .map(|s| {
            let item: Value = serde_json::from_str(&widgets::layout_json(std::slice::from_ref(&s.item))).unwrap_or(Value::Null);
            json!({ "x": s.pos.0, "y": s.pos.1, "item": item })
        })
        .collect();
    Value::Array(v).to_string()
}

/// Card size for `item` at the dock's `size`, CSS px.
pub fn card(item: &Item, size: &Size) -> (f32, f32) {
    (item.width.unwrap_or_else(|| widgets::span_width(size, item.span)), widgets::tile_height(size))
}

pub enum Out {
    None,
    /// Moved: save soon.
    Moved,
    /// Back to the dock.
    Close,
}

/// The media player's large card, CSS px.
const BIG: (f32, f32) = (340.0, 150.0);

pub struct Pinned {
    pub panel: Panel,
    pub item: Item,
    widget: Box<dyn DockWidget>,
    press: Option<(f32, f32)>,
    pub save_at: Option<Instant>,
    /// Its content changes then with no event (a clock), redraw.
    pub wake: Option<Instant>,
    /// The playing cover painted behind the card (solid themes under « Ambiance Musique »).
    pub cover: Option<String>,
    /// The media player's large card (a click switches).
    big: bool,
}

impl Pinned {
    pub fn new(event_loop: &ActiveEventLoop, gpus: &mut Vec<Gpu>, saved: &Saved, size: &Size, lang: Lang, exclude: bool) -> Result<Pinned, String> {
        let widget = widgets::make(&saved.item.widget).ok_or_else(|| format!("unknown widget {}", saved.item.widget))?;
        let c = card(&saved.item, size);
        let mut panel = Panel::new(event_loop, gpus, saved.pos, c, (c.1 * 0.36).round(), lang, "LucentObsidianPinned", exclude)?;
        panel.instance = saved.item.instance.clone();
        // The music widget pulled off the bar stays over every other app.
        crate::overlay::keep_on_top(panel.hwnd, saved.item.widget == "media");
        panel.show();
        Ok(Pinned { panel, item: saved.item.clone(), widget, press: None, save_at: None, wake: None, cover: None, big: false })
    }

    pub fn saved(&self) -> Saved {
        Saved { item: self.item.clone(), pos: self.panel.pos }
    }

    pub fn needs(&self) -> Vec<Need> {
        self.widget.needs(false)
    }

    pub fn event(&mut self, event: &WindowEvent) -> Out {
        match event {
            WindowEvent::Moved(p) => {
                self.panel.moved((p.x, p.y));
                self.save_at = Some(Instant::now() + Duration::from_millis(80));
                return Out::Moved;
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Right, .. } => return Out::Close,
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                self.press = (*state == ElementState::Pressed).then_some(self.panel.input.cursor);
            }
            WindowEvent::CursorMoved { .. } => {
                self.panel.window_event(event, None);
                if let Some(at) = self.press {
                    let c = self.panel.input.cursor;
                    if self.panel.input.active.is_none() && (c.0 - at.0).hypot(c.1 - at.1) > MOVE_PX {
                        // Windows' move loop eats the release: the widget never sees this press as a click.
                        self.press = None;
                        self.panel.input.down = false;
                        self.panel.input.press_at = None;
                        self.panel.input.press = None;
                        crate::overlay::drag_keeping_clip(&self.panel.window);
                    }
                }
                self.panel.redraw();
                return Out::None;
            }
            _ => {}
        }
        if self.panel.window_event(event, None) {
            self.panel.redraw();
        }
        Out::None
    }

    pub fn draw(&mut self, style: &Style, data: &Data) -> Frame {
        let (widget, span) = (&mut self.widget, self.item.span);
        // « Ambiance Musique » on a solid theme: the card shows the blurred cover, like the bar behind its tiles.
        let cover = self.cover.clone();
        let radius = self.panel.radius;
        let big = self.big;
        let mut toggle = false;
        let frame = self.panel.draw(style, data, |ui, r| {
            if let Some(c) = cover.as_deref() {
                ui.picture_blurred(&crate::island::cover_key(c), c, r, radius, 4.0);
            }
            if !(big && widget.expanded(ui, r)) {
                widget.tile(ui, r, span);
            }
            toggle = std::mem::take(&mut ui.toggle_flyout);
        });
        // A click on the media card switches between the bar tile and the large player.
        if toggle && self.item.widget == "media" {
            self.big = !self.big;
            let c = if self.big { (BIG.0, BIG.1) } else { card(&self.item, &style.size) };
            self.panel.radius = if self.big { 22.0 } else { (c.1 * 0.36).round() };
            self.panel.resize(c);
            self.panel.redraw();
        }
        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::widgets::Span;

    #[test]
    fn the_saved_list_round_trips_and_drops_unknown_widgets() {
        let list = vec![Saved { item: Item { instance: "cpu-1".into(), widget: "cpu".into(), span: Span::One, width: None }, pos: (-300, 40) }];
        assert_eq!(parse(&to_json(&list)), list);
        assert!(parse(r#"[{"x":1,"y":2,"item":[{"instanceId":"a","widgetId":"nope","span":"1x1"}]}]"#).is_empty());
        assert!(parse("garbage").is_empty());
    }
}
