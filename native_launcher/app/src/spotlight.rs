//! The desktop spotlight (`window_spotlight.py`, `window_spotlight_paint.py`): the backend's
//! `spotlight` event points at a box on another program's window; one layered, topmost
//! window over that screen dims everything around the box, rings it, and shows a note card
//! beside it. The box's pixels are fully transparent, so a click there reaches the program
//! below. The window never activates, so the program keeps the keyboard; Esc is read from
//! the key state instead.
//!
//! It closes on Esc, the card's X (or Close on the last step), its time limit, or when the
//! target window closes or is minimized. A click beside the box and the card does nothing: one
//! stray click used to end a whole walkthrough. A window that moves or changes size is followed.
//! A new spotlight replaces the one on screen. Every spotlight answers its request id once
//! through `__spotlight_closed [id, result]`: when it is up if nobody waits for the close,
//! else when it closes. A child of `ui` (it sends through the backend pipe).
//!
//! ponytail: Python also fired the workflow triggers `spotlight.step` / `spotlight.closed`;
//! nothing fires them yet. The answer carries the step and the reason they would need.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_LBUTTON};
use windows::Win32::UI::WindowsAndMessaging::*;

const DEFAULT_TTL: Duration = Duration::from_secs(900);
const TICK_MS: u32 = 50;
const TIMER: usize = 1;
const BODY_CHARS: usize = 600;

// showme.css defaults (the dark theme), mixed as the old painter mixed them.
const ACCENT: [u8; 3] = [76, 141, 255];
/// The monitor's glow goes from the accent at its top left to this at its bottom right.
const GLOW_END: [u8; 3] = [150, 92, 255];
const SURFACE: [u8; 3] = [28, 31, 38];
const TEXT: [u8; 3] = [240, 242, 246];
const TEXT_DIM: [u8; 3] = [197, 204, 216];
const TEXT_MUTED: [u8; 3] = [154, 163, 178];
const CARD_BORDER: [u8; 3] = [67, 98, 152];
const BORDER: [u8; 3] = [60, 62, 68];
const DIVIDER: [u8; 3] = [55, 58, 64];
const BTN_BG: [u8; 3] = [42, 44, 51];
const PRIMARY_BG: [u8; 3] = [42, 64, 103];
const PRIMARY_BORDER: [u8; 3] = [62, 108, 190];
/// rgba(0, 0, 0, 0.55), as the in-app spotlight dims.
const DIM_ALPHA: u8 = 140;
const CARD_W: f64 = 360.0;
const HINT: &str = "Click the highlight to go on";

// ------------------------------------------------------------------ the steps and answers

/// A box pinned to the window corner nearest it (`window_spotlight.anchor_box`).
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Anchor {
    pub right: bool,
    pub bottom: bool,
    pub ox: f64,
    pub oy: f64,
    pub w: f64,
    pub h: f64,
}

impl Anchor {
    fn from(v: &Value) -> Anchor {
        let num = |k: &str| v[k].as_f64().unwrap_or(0.0);
        Anchor { right: v["ax"] == "right", bottom: v["ay"] == "bottom", ox: num("ox"), oy: num("oy"), w: num("w"), h: num("h") }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Step {
    pub title: String,
    pub body: String,
    /// The step goes on when the person clicks the highlight, not with Next.
    pub click: bool,
    pub hwnd: isize,
    pub anchor: Anchor,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Button {
    Close,
    Next,
    Back,
}

/// What the spotlight does after a press.
#[derive(Debug, PartialEq)]
pub(super) enum Flow {
    Stay,
    /// Draw the step now at `index`.
    Show,
    Finish(&'static str),
}

/// One spotlight's steps and its answer (`window_spotlight.Spotlight` without the pixels).
#[derive(Debug)]
pub(super) struct Tour {
    pub rid: String,
    wait: bool,
    window: String,
    steps: Vec<Step>,
    pub index: usize,
    answered: bool,
    pub ttl: Duration,
}

/// Python's answer for a window that is not there.
pub(super) fn gone(hwnd: isize) -> Value {
    json!({"ok": false, "error": format!("window {hwnd} is not visible")})
}

impl Tour {
    /// The event's tour, or `(request id, answer)` when there is nothing to show.
    pub fn from_event(data: &Value) -> Result<Tour, (String, Value)> {
        let rid = data["id"].as_str().unwrap_or_default().to_string();
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let steps: Vec<Step> = data["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|s| s.is_object())
            .map(|s| Step {
                title: text(&s["title"]),
                body: text(&s["body"]).chars().take(BODY_CHARS).collect(),
                click: s["click"] == true,
                hwnd: s["hwnd"].as_i64().unwrap_or(0) as isize,
                anchor: Anchor::from(&s["anchor"]),
            })
            .collect();
        if steps.is_empty() {
            return Err((rid, json!({"ok": false, "error": "nothing to show"})));
        }
        let ttl = data["ttl_ms"].as_u64().map_or(DEFAULT_TTL, Duration::from_millis);
        Ok(Tour { rid, wait: data["wait"] == true, window: text(&data["window"]), steps, index: 0, answered: false, ttl })
    }

    pub fn step(&self) -> &Step {
        &self.steps[self.index]
    }

    pub fn total(&self) -> usize {
        self.steps.len()
    }

    fn last(&self) -> bool {
        self.index + 1 >= self.steps.len()
    }

    fn payload(&self, shown: bool, reason: &str) -> Value {
        let mut out = json!({"ok": true, "shown": shown, "hwnd": self.step().hwnd, "window": self.window, "step": self.index + 1, "steps": self.steps.len()});
        if !reason.is_empty() {
            out["reason"] = reason.into();
        }
        out
    }

    fn answer(&mut self, payload: Value) -> Option<Value> {
        if self.answered {
            return None;
        }
        self.answered = true;
        Some(payload)
    }

    /// A step is on screen: the answer for a caller that does not wait for the close.
    pub fn on_shown(&mut self) -> Option<Value> {
        if self.wait {
            return None;
        }
        let payload = self.payload(true, "");
        self.answer(payload)
    }

    /// It closes for `reason`: the answer, unless it was given when it came up.
    pub fn finish(&mut self, reason: &str) -> Option<Value> {
        if !self.wait && self.answered {
            return None;
        }
        let shown = matches!(reason, "done" | "close" | "esc");
        let payload = self.payload(shown, reason);
        self.answer(payload)
    }

    /// A card button let go over itself (`_on_release`).
    pub fn button(&mut self, button: Button) -> Flow {
        match button {
            Button::Close => Flow::Finish(if self.last() { "done" } else { "close" }),
            Button::Next if self.last() => Flow::Finish("done"),
            Button::Next if self.step().click => Flow::Stay,
            Button::Next => {
                self.index += 1;
                Flow::Show
            }
            Button::Back if self.index > 0 => {
                self.index -= 1;
                Flow::Show
            }
            Button::Back => Flow::Stay,
        }
    }

    /// The person clicked the highlight of a click step (`_advance(clicked=True)`).
    pub fn hole_clicked(&mut self) -> Flow {
        if self.last() {
            return Flow::Finish("done");
        }
        self.index += 1;
        Flow::Show
    }
}

/// Put `new` up; the one it replaces comes back with its last answer (`replaced`).
pub(super) fn swap_in<T>(slot: &mut Option<(Tour, T)>, new: (Tour, T)) -> Option<(T, Option<(String, Value)>)> {
    let (mut old, extra) = slot.replace(new)?;
    let answer = old.finish("replaced").map(|a| (old.rid.clone(), a));
    Some((extra, answer))
}

/// `click_in_hole`: (advance, armed). A press inside the hole arms the step and the release
/// inside it advances, so the whole click reaches the program first; a click quicker than one
/// poll is the "pressed since" flag with the pointer in the hole.
pub(super) fn click_in_hole(armed: bool, was_down: bool, down: bool, pressed_since: bool, in_hole: bool) -> (bool, bool) {
    let armed = armed || (down && !was_down && in_hole);
    if armed && !down {
        return (in_hole, false);
    }
    if !down && !was_down && pressed_since && in_hole {
        return (true, false);
    }
    (false, armed)
}

// ------------------------------------------------------------------ geometry

/// One display: `rect` is left, top, right, bottom in physical pixels; `scale` 1.5 at 150%.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Screen {
    pub rect: [i32; 4],
    pub scale: f64,
}

fn round(v: f64) -> i32 {
    v.round_ties_even() as i32
}

/// `project_box`: the anchored box on a window now at `target` (left, top, right, bottom),
/// as x, y, w, h.
pub(super) fn project_box(a: &Anchor, target: [i32; 4]) -> [i32; 4] {
    let [left, top, right, bottom] = target;
    let w = round(a.w).max(8);
    let h = round(a.h).max(8);
    let width = (right - left).max(w);
    let height = (bottom - top).max(h);
    let x = if a.right { f64::from(left + width - w) - a.ox } else { f64::from(left) + a.ox };
    let y = if a.bottom { f64::from(top + height - h) - a.oy } else { f64::from(top) + a.oy };
    let x = round(x).max(left).min(left + width - w);
    let y = round(y).max(top).min(top + height - h);
    [x, y, w, h]
}

/// `pad_hole`, at `s` (1.0 = 100%): air around the box, a circle on a small control.
/// Returns the hole (x, y, w, h) and its corner radius.
pub(super) fn pad_hole(b: [i32; 4], s: f64) -> ([i32; 4], i32) {
    let [x, y, w, h] = b.map(f64::from);
    let circle = w <= 44.0 * s && h <= 44.0 * s;
    let (x, y) = (x - 8.0 * s, y - 8.0 * s);
    let (w, h) = ((w + 16.0 * s).max(24.0 * s), (h + 16.0 * s).max(24.0 * s));
    if circle {
        let size = w.max(h);
        let (x, y) = (x + (w - size) / 2.0, y + (h - size) / 2.0);
        let size = size as i32;
        return ([round(x), round(y), size, size], size / 2);
    }
    ([round(x), round(y), w as i32, h as i32], round(12.0 * s))
}

fn overlaps(x: i32, y: i32, w: i32, h: i32, hole: [i32; 4]) -> bool {
    let [hx, hy, hw, hh] = hole;
    x < hx + hw && x + w > hx && y < hy + hh && y + h > hy
}

/// `place_card`: beside the hole, on its screen, never over it (right, left, below, above).
pub(super) fn place_card(hole: [i32; 4], screen: [i32; 4], card_w: i32, card_h: i32, gap: i32) -> (i32, i32) {
    let [hx, hy, hw, hh] = hole;
    let [left, top, right, bottom] = screen;
    let (cw, ch) = (card_w.max(1), card_h.max(1));
    let fit = |x: i32, y: i32| (x.min(right - cw).max(left), y.min(bottom - ch).max(top));
    let fitted = [(hx + hw + gap, hy), (hx - gap - cw, hy), (hx, hy + hh + gap), (hx, hy - gap - ch)].map(|(x, y)| fit(x, y));
    fitted.into_iter().find(|&(x, y)| !overlaps(x, y, cw, ch, hole)).unwrap_or(fitted[0])
}

/// Where a step's hole lands: the screen under its middle (else the first one) and its scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Frame {
    pub screen: [i32; 4],
    pub scale: f64,
    pub hole: [i32; 4],
    pub radius: i32,
}

pub(super) fn frame(a: &Anchor, target: [i32; 4], screens: &[Screen]) -> Option<Frame> {
    let [x, y, w, h] = project_box(a, target);
    let (mx, my) = (x + w / 2, y + h / 2);
    let on = screens.iter().find(|s| s.rect[0] <= mx && mx < s.rect[2] && s.rect[1] <= my && my < s.rect[3]).or(screens.first())?;
    let (hole, radius) = pad_hole([x, y, w, h], on.scale);
    Some(Frame { screen: on.rect, scale: on.scale, hole, radius })
}

// ------------------------------------------------------------------ the card

/// What GDI measured for one card (pixels at the card's scale).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Sizes {
    pub title_h: i32,
    pub body_h: i32,
    pub count_w: i32,
    pub btn_text_h: i32,
    pub back_w: i32,
    pub next_w: i32,
}

/// The card's parts, relative to its top-left corner; rects are x, y, w, h.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Card {
    pub w: i32,
    pub h: i32,
    pub radius: i32,
    pub icon: [i32; 4],
    pub title: [i32; 4],
    pub body: [i32; 4],
    pub close: [i32; 4],
    pub back: Option<[i32; 4]>,
    pub next: Option<([i32; 4], &'static str)>,
    pub divider_y: Option<i32>,
    pub count: Option<[i32; 4]>,
    /// Where "Click the highlight to go on" starts, on a click step that is not the last.
    pub hint_x: Option<i32>,
}

fn px(v: f64, s: f64) -> i32 {
    (v * s).round() as i32
}

/// The width the title wraps in, beside the icon and the close button.
pub(super) fn title_width(s: f64) -> i32 {
    px(CARD_W, s) - 2 * px(14.0, s) - px(16.0, s) - px(8.0, s) - px(28.0, s) - px(2.0, s)
}

pub(super) fn body_width(s: f64) -> i32 {
    px(CARD_W, s) - 2 * px(14.0, s)
}

/// Next's label: Close on the last step, none on a click step before it, none for one step.
pub(super) fn next_label(index: usize, total: usize, click: bool) -> Option<&'static str> {
    let last = index + 1 >= total;
    match (total > 1, last, click) {
        (false, _, _) => None,
        (true, true, _) => Some("Close"),
        (true, false, true) => None,
        (true, false, false) => Some("Next"),
    }
}

/// `render_card`'s layout at `s` (1.0 = 96 dpi).
pub(super) fn card_layout(index: usize, total: usize, click: bool, s: f64, m: &Sizes) -> Card {
    let w = px(CARD_W, s);
    let inner_x = px(14.0, s);
    let inner_w = w - 2 * inner_x;
    let close = px(28.0, s);
    let icon = px(16.0, s);
    let gap = px(8.0, s);
    let top = px(12.0, s);
    let title_h = m.title_h.max(close - px(4.0, s));
    let body_h = m.body_h.min(px(340.0, s));
    let many = total > 1;
    let last = index + 1 >= total;
    let btn_h = m.btn_text_h + 2 * px(5.0, s) + 2;
    let label = next_label(index, total, click);
    let has_back = many && index > 0;
    let row_h = if has_back || label.is_some() { btn_h.max(px(18.0, s)) } else { px(18.0, s) };
    let steps_h = if many { px(10.0, s) + 1 + px(10.0, s) + row_h } else { 0 };
    let body_y = top + title_h + px(6.0, s);
    let mut card = Card {
        w,
        h: top + title_h + px(6.0, s) + body_h + steps_h + top,
        radius: px(12.0, s),
        icon: [inner_x, top + px(2.0, s), icon, icon],
        title: [inner_x + icon + gap, top, title_width(s), title_h],
        body: [inner_x, body_y, inner_w, body_h],
        close: [w - inner_x + px(6.0, s) - close, top - px(4.0, s), close, close],
        ..Card::default()
    };
    if many {
        let divider = body_y + body_h + px(10.0, s);
        let row = divider + 1 + px(10.0, s);
        card.divider_y = Some(divider);
        card.count = Some([inner_x, row, m.count_w, row_h]);
        if click && !last {
            card.hint_x = Some(inner_x + m.count_w + px(8.0, s));
        }
        let mut right = inner_x + inner_w;
        let by = row + (row_h - btn_h) / 2;
        if let Some(label) = label {
            let bw = m.next_w + 2 * px(12.0, s) + 2;
            right -= bw;
            card.next = Some(([right, by, bw, btn_h], label));
            right -= px(6.0, s);
        }
        if has_back {
            let bw = m.back_w + 2 * px(12.0, s) + 2;
            card.back = Some([right - bw, by, bw, btn_h]);
        }
    }
    card
}

fn inside(r: [i32; 4], x: i32, y: i32) -> bool {
    r[0] <= x && x < r[0] + r[2] && r[1] <= y && y < r[1] + r[3]
}

/// The button under (x, y), card coordinates.
pub(super) fn hit(card: &Card, x: i32, y: i32) -> Option<Button> {
    if inside(card.close, x, y) {
        return Some(Button::Close);
    }
    if card.next.is_some_and(|(r, _)| inside(r, x, y)) {
        return Some(Button::Next);
    }
    card.back.filter(|r| inside(*r, x, y)).map(|_| Button::Back)
}

/// Drop each pair of `mark` that holds text (and, for `**`/`__`, no mark character).
fn unwrap_pairs(text: &str, mark: &str, allow_empty: bool) -> String {
    let banned = mark.chars().next().unwrap_or('`');
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(mark) {
        let after = &rest[at + mark.len()..];
        let Some(end) = after.find(mark) else { break };
        let inner = &after[..end];
        let ok = (allow_empty || !inner.is_empty()) && (mark == "`" || !inner.contains(banned));
        if ok {
            out.push_str(&rest[..at]);
            out.push_str(inner);
            rest = &after[end + mark.len()..];
        } else {
            out.push_str(&rest[..at + mark.len()]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// `plain_text`: paragraphs of plain text from the light markdown the agent writes.
pub(super) fn plain_text(markdown: &str) -> Vec<String> {
    let text = markdown.replace("\r\n", "\n");
    let text = unwrap_pairs(&text, "`", true);
    let text = unwrap_pairs(&text, "**", false);
    let text = unwrap_pairs(&text, "__", false);
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| {
            let trimmed = line.trim_start();
            match trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
                Some(item) => format!("• {}", item.trim_start()),
                None => line.to_string(),
            }
        })
        .collect();
    let mut out = Vec::new();
    let mut para: Vec<&str> = Vec::new();
    for line in lines.iter().map(String::as_str).chain(std::iter::once("")) {
        if line.trim().is_empty() {
            if !para.is_empty() {
                out.push(para.iter().map(|l| l.trim()).collect::<Vec<_>>().join(" "));
                para.clear();
            }
        } else {
            para.push(line);
        }
    }
    out
}

// ------------------------------------------------------------------ pixels

/// A top-down 32-bit premultiplied BGRA picture (`UpdateLayeredWindow`'s format).
pub(super) struct Canvas<'a> {
    pub w: i32,
    pub h: i32,
    pub px: &'a mut [u8],
}

/// Signed distance from (x, y) to a rounded rect's edge: below 0 inside.
fn rounded_sdf(x: f64, y: f64, r: [i32; 4], radius: f64) -> f64 {
    let [rx, ry, rw, rh] = r.map(f64::from);
    let (hx, hy) = (rw / 2.0, rh / 2.0);
    let rad = radius.min(hx).min(hy).max(0.0);
    let qx = (x - (rx + hx)).abs() - (hx - rad);
    let qy = (y - (ry + hy)).abs() - (hy - rad);
    (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - rad
}

/// How much of a pixel at distance `d` lies between distances `a` and `b`.
fn band(d: f64, a: f64, b: f64) -> f64 {
    (b.min(d + 0.5) - a.max(d - 0.5)).clamp(0.0, 1.0)
}

impl Canvas<'_> {
    fn at(&self, x: i32, y: i32) -> Option<usize> {
        (x >= 0 && y >= 0 && x < self.w && y < self.h).then(|| (y as usize * self.w as usize + x as usize) * 4)
    }

    #[cfg(test)]
    pub fn pixel(&self, x: i32, y: i32) -> [u8; 4] {
        self.at(x, y).map_or([0; 4], |i| [self.px[i], self.px[i + 1], self.px[i + 2], self.px[i + 3]])
    }

    /// `rgb` at opacity `a` over the pixel.
    fn over(&mut self, x: i32, y: i32, rgb: [u8; 3], a: f64) {
        let Some(i) = self.at(x, y) else { return };
        if a <= 0.0 {
            return;
        }
        let a = a.min(1.0);
        let keep = 1.0 - a;
        for c in 0..3 {
            self.px[i + c] = (f64::from(rgb[2 - c]) * a + f64::from(self.px[i + c]) * keep).round() as u8;
        }
        self.px[i + 3] = (255.0 * a + f64::from(self.px[i + 3]) * keep).round() as u8;
    }

    /// Every pixel dimmed.
    pub fn fill_dim(&mut self) {
        self.px.as_chunks_mut().0.fill([0, 0, 0, DIM_ALPHA]);
    }

    /// The hole fully clear (clicks pass), the ring just outside it so none of the hole is
    /// covered, a faint white halo and the accent glow fading into the dim.
    pub fn cut_hole(&mut self, hole: [i32; 4], radius: i32, s: f64) {
        let ring = 2.0 * s;
        let halo = 2.0 * s;
        let glow = 14.0 * s;
        let reach = (ring + halo + glow).ceil() as i32 + 2;
        let [hx, hy, hw, hh] = hole;
        for y in hy - reach..hy + hh + reach {
            for x in hx - reach..hx + hw + reach {
                let Some(i) = self.at(x, y) else { continue };
                let d = rounded_sdf(f64::from(x) + 0.5, f64::from(y) + 0.5, hole, f64::from(radius));
                let clear = band(d, f64::NEG_INFINITY, 0.0);
                self.px[i..i + 4].copy_from_slice(&[0, 0, 0, (f64::from(DIM_ALPHA) * (1.0 - clear)).round() as u8]);
                let out = d - ring - halo;
                if out > 0.0 && out < glow {
                    self.over(x, y, ACCENT, 0.55 * (1.0 - out / glow).powi(2));
                }
                self.over(x, y, [255, 255, 255], 0.22 * band(d, ring, ring + halo));
                self.over(x, y, ACCENT, band(d, 0.0, ring));
            }
        }
    }

    /// The glow along the edges of a monitor `whole` in size, on a canvas whose top-left is at
    /// `at` of it: strongest at the very edge, gone [`super::glow::REACH`] further in.
    pub fn edge_glow(&mut self, whole: (i32, i32), at: (i32, i32), s: f64) {
        let reach = super::glow::REACH * s;
        let far = reach.ceil() as i32;
        let (ww, wh) = whole;
        for y in 0..self.h {
            let sy = y + at.1;
            let dy = sy.min(wh - 1 - sy);
            let mut x = 0;
            while x < self.w {
                let sx = x + at.0;
                // The inside of a whole monitor has none: on to its right edge.
                if dy >= far && sx >= far && sx < ww - far {
                    x += ww - far - sx;
                    continue;
                }
                let d = (f64::from(dy.min(sx.min(ww - 1 - sx))) + 0.5) / reach;
                if d < 1.0 {
                    let mix = f64::from(sx + sy) / f64::from((ww + wh).max(1));
                    let rgb = std::array::from_fn(|c| (f64::from(ACCENT[c]) * (1.0 - mix) + f64::from(GLOW_END[c]) * mix).round() as u8);
                    self.over(x, y, rgb, 0.9 * (1.0 - d).powi(2));
                }
                x += 1;
            }
        }
    }

    /// A rounded rect filled with `fill`, with a `border` of `border_w` inside its edge.
    pub fn rounded(&mut self, r: [i32; 4], radius: f64, fill: [u8; 3], border: Option<([u8; 3], f64)>) {
        let [rx, ry, rw, rh] = r;
        for y in ry..ry + rh {
            for x in rx..rx + rw {
                let d = rounded_sdf(f64::from(x) + 0.5, f64::from(y) + 0.5, r, radius);
                self.over(x, y, fill, band(d, f64::NEG_INFINITY, 0.0));
                if let Some((color, width)) = border {
                    self.over(x, y, color, band(d, -width, 0.0));
                }
            }
        }
    }

    /// A filled circle (the card's icon).
    pub fn dot(&mut self, r: [i32; 4], color: [u8; 3]) {
        let radius = f64::from(r[2].min(r[3])) / 2.0;
        self.rounded(r, radius, color, None);
    }

    /// The close cross: two strokes corner to corner, inset by a quarter.
    pub fn cross(&mut self, r: [i32; 4], color: [u8; 3], width: f64) {
        let [rx, ry, rw, rh] = r.map(f64::from);
        let inset = rw.min(rh) * 0.3;
        let (x0, y0, x1, y1) = (rx + inset, ry + inset, rx + rw - inset, ry + rh - inset);
        let seg = |px: f64, py: f64, ax: f64, ay: f64, bx: f64, by: f64| {
            let (dx, dy) = (bx - ax, by - ay);
            let t = (((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
            ((px - ax - t * dx).powi(2) + (py - ay - t * dy).powi(2)).sqrt()
        };
        for y in r[1]..r[1] + r[3] {
            for x in r[0]..r[0] + r[2] {
                let (cx, cy) = (f64::from(x) + 0.5, f64::from(y) + 0.5);
                let d = seg(cx, cy, x0, y0, x1, y1).min(seg(cx, cy, x1, y0, x0, y1));
                self.over(x, y, color, (width / 2.0 + 0.5 - d).clamp(0.0, 1.0));
            }
        }
    }

    pub fn hline(&mut self, x: i32, w: i32, y: i32, color: [u8; 3]) {
        for x in x..x + w {
            self.over(x, y, color, 1.0);
        }
    }

    /// GDI's text leaves alpha 0 where it drew: the card inside its edge is opaque again.
    pub fn opaque(&mut self, r: [i32; 4], radius: f64) {
        let [rx, ry, rw, rh] = r;
        for y in ry..ry + rh {
            for x in rx..rx + rw {
                if rounded_sdf(f64::from(x) + 0.5, f64::from(y) + 0.5, r, radius) <= -1.0 {
                    if let Some(i) = self.at(x, y) {
                        self.px[i + 3] = 255;
                    }
                }
            }
        }
    }
}

fn shift(r: [i32; 4], dx: i32, dy: i32) -> [i32; 4] {
    [r[0] + dx, r[1] + dy, r[2], r[3]]
}

/// The card's shapes at (`cx`, `cy`) of the canvas; its words are GDI's ([`live`]).
pub(super) fn paint_card(c: &mut Canvas, card: &Card, cx: i32, cy: i32, s: f64) {
    let at = |r: [i32; 4]| shift(r, cx, cy);
    c.rounded([cx, cy, card.w, card.h], f64::from(card.radius), SURFACE, Some((CARD_BORDER, s)));
    let icon = card.icon;
    c.dot(at([icon[0] + icon[2] / 4, icon[1] + icon[3] / 4, icon[2] / 2, icon[3] / 2]), ACCENT);
    c.rounded(at(card.close), 8.0 * s, BTN_BG, Some((BORDER, s)));
    let x = card.close;
    let glyph = px(15.0, s);
    c.cross(at([x[0] + (x[2] - glyph) / 2, x[1] + (x[3] - glyph) / 2, glyph, glyph]), TEXT, 2.0 * s * 15.0 / 24.0);
    if let Some(y) = card.divider_y {
        c.hline(cx + card.body[0], card.body[2], cy + y, DIVIDER);
    }
    if let Some(r) = card.back {
        c.rounded(at(r), 8.0 * s, BTN_BG, Some((BORDER, s)));
    }
    if let Some((r, _)) = card.next {
        c.rounded(at(r), 8.0 * s, PRIMARY_BG, Some((PRIMARY_BORDER, s)));
    }
}

// ------------------------------------------------------------------ the window

/// The window on screen for the tour beside it in [`SPOT`].
struct Live {
    hwnd: HWND,
    target: HWND,
    /// Where the target was when this step was drawn.
    target_rect: [i32; 4],
    /// Where it went since: drawn anew there once it stands still for a tick.
    moved: Option<[i32; 4]>,
    hole: [i32; 4],
    /// The overlay's top-left (its screen's) and the card's, in screen pixels.
    origin: (i32, i32),
    card_at: (i32, i32),
    card: Card,
    started: Instant,
    was_down: bool,
    armed: bool,
    pressed: Option<Button>,
}

thread_local! {
    static SPOT: RefCell<Option<(Tour, Live)>> = const { RefCell::new(None) };
    static ANSWERS: Cell<u32> = const { Cell::new(0) };
}

/// Run `f` on the spotlight on screen. Never call into Win32 inside `f`.
fn with_spot<R>(f: impl FnOnce(&mut Tour, &mut Live) -> R) -> Option<R> {
    SPOT.with(|s| s.borrow_mut().as_mut().map(|(tour, live)| f(tour, live)))
}

fn answer_to(rid: &str, answer: Value) {
    let n = ANSWERS.with(|c| {
        c.set(c.get() + 1);
        c.get()
    });
    super::send_call(format!("spotlight-{n}"), "__spotlight_closed".into(), vec![json!(rid), answer]);
}

/// The backend's `spotlight` event.
pub(super) fn open(data: &Value) {
    let tour = match Tour::from_event(data) {
        Ok(tour) => tour,
        Err((rid, answer)) => return answer_to(&rid, answer),
    };
    let first = tour.step().hwnd;
    if live::window_rect(HWND(first as _)).is_none() {
        return answer_to(&tour.rid, gone(first));
    }
    let Some(hwnd) = live::create() else {
        return answer_to(&tour.rid, json!({"ok": false, "error": "the spotlight window could not be made"}));
    };
    let fresh = Live {
        hwnd,
        target: HWND(first as _),
        target_rect: [0; 4],
        moved: None,
        hole: [0; 4],
        origin: (0, 0),
        card_at: (0, 0),
        card: Card::default(),
        started: Instant::now(),
        was_down: live::button_state().0,
        armed: false,
        pressed: None,
    };
    let old = SPOT.with(|s| swap_in(&mut s.borrow_mut(), (tour, fresh)));
    if let Some((old, answer)) = old {
        live::close(old.hwnd);
        if let Some((rid, answer)) = answer {
            answer_to(&rid, answer);
        }
    }
    show_step();
}

/// Draw the tour's current step; an answer goes out when nobody waits for the close.
fn show_step() {
    let Some((hwnd, step, index, total)) = with_spot(|t, l| (l.hwnd, t.step().clone(), t.index, t.total())) else { return };
    let target = HWND(step.hwnd as _);
    live::front(target);
    let Some(rect) = live::window_rect(target) else { return finish("window_closed") };
    let Some(screen) = live::screen_under(&step.anchor, rect) else { return finish("window_closed") };
    let Some(fr) = frame(&step.anchor, rect, &[screen]) else { return finish("window_closed") };
    let Some((card, card_at)) = live::paint(hwnd, &fr, &step, index, total) else { return finish("paint_failed") };
    let answer = with_spot(|t, l| {
        l.target = target;
        l.target_rect = rect;
        l.moved = None;
        l.hole = fr.hole;
        l.origin = (fr.screen[0], fr.screen[1]);
        l.card = card;
        l.card_at = card_at;
        l.armed = false;
        l.pressed = None;
        t.on_shown().map(|a| (t.rid.clone(), a))
    })
    .flatten();
    live::raise(hwnd, true);
    if let Some((rid, answer)) = answer {
        answer_to(&rid, answer);
    }
}

fn finish(reason: &'static str) {
    let Some((mut tour, live)) = SPOT.with(|s| s.borrow_mut().take()) else { return };
    let answer = tour.finish(reason);
    live::close(live.hwnd);
    if let Some(answer) = answer {
        answer_to(&tour.rid, answer);
    }
}

fn act(flow: Flow) {
    match flow {
        Flow::Stay => {}
        Flow::Show => show_step(),
        Flow::Finish(reason) => finish(reason),
    }
}

/// The card button under a point of the overlay's own client area.
fn card_hit(x: i32, y: i32) -> (Option<Button>, bool) {
    with_spot(|_, l| {
        let (cx, cy) = (x + l.origin.0 - l.card_at.0, y + l.origin.1 - l.card_at.1);
        (hit(&l.card, cx, cy), inside([0, 0, l.card.w, l.card.h], cx, cy))
    })
    .unwrap_or((None, false))
}

fn on_press(left: bool, x: i32, y: i32) {
    let (button, on_card) = card_hit(x, y);
    if on_card && left {
        with_spot(|_, l| l.pressed = button);
    }
}

fn on_release(x: i32, y: i32) {
    let (button, _) = card_hit(x, y);
    let pressed = with_spot(|_, l| l.pressed.take()).flatten();
    let Some(button) = button.filter(|b| Some(*b) == pressed) else { return };
    if let Some(flow) = with_spot(|t, _| t.button(button)) {
        act(flow);
    }
}

fn tick() {
    let Some((hwnd, target, rect0, hole, click, started, ttl, was_down, armed)) =
        with_spot(|t, l| (l.hwnd, l.target, l.target_rect, l.hole, t.step().click, l.started, t.ttl, l.was_down, l.armed))
    else {
        return;
    };
    if live::key_down(VK_ESCAPE.0) {
        return finish("esc");
    }
    if started.elapsed() >= ttl {
        return finish("timeout");
    }
    match live::target_state(target) {
        live::Target::Gone => return finish("window_closed"),
        live::Target::Minimized => return finish("window_minimized"),
        live::Target::At(rect) if rect != rect0 => {
            let stands = with_spot(|_, l| l.moved.replace(rect) == Some(rect)).unwrap_or(false);
            return if stands { show_step() } else { live::raise(hwnd, false) };
        }
        live::Target::At(_) => {}
    }
    let (down, pressed_since) = live::button_state();
    let mut armed_now = false;
    if click {
        let (x, y) = live::cursor();
        let [hx, hy, hw, hh] = hole;
        let in_hole = hx <= x && x <= hx + hw && hy <= y && y <= hy + hh;
        let (advance, armed) = click_in_hole(armed, was_down, down, pressed_since, in_hole);
        if advance {
            with_spot(|_, l| {
                l.was_down = false;
                l.armed = false;
            });
            if let Some(flow) = with_spot(|t, _| t.hole_clicked()) {
                act(flow);
            }
            return;
        }
        armed_now = armed;
    }
    with_spot(|_, l| {
        l.was_down = down;
        l.armed = armed_now;
    });
    live::raise(hwnd, false);
}

unsafe extern "system" fn spot_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let point = || ((lp.0 & 0xffff) as u16 as i16 as i32, ((lp.0 >> 16) & 0xffff) as u16 as i16 as i32);
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER if wp.0 == TIMER => {
            tick();
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            let mut at = POINT::default();
            let _ = GetCursorPos(&mut at);
            let origin = with_spot(|_, l| l.origin).unwrap_or_default();
            let over = card_hit(at.x - origin.0, at.y - origin.1).0.is_some();
            let _ = SetCursor(LoadCursorW(None, if over { IDC_HAND } else { IDC_ARROW }).ok());
            return LRESULT(1);
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let (x, y) = point();
            on_press(msg == WM_LBUTTONDOWN, x, y);
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = point();
            on_release(x, y);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// The Win32 side: every call here stays outside [`with_spot`].
mod live {
    use super::*;

    pub enum Target {
        Gone,
        Minimized,
        At([i32; 4]),
    }

    /// A shown, not minimized window's rect, as the backend measured it (`win::window_box`).
    pub fn window_rect(hwnd: HWND) -> Option<[i32; 4]> {
        match target_state(hwnd) {
            Target::At(rect) => unsafe { IsWindowVisible(hwnd).as_bool() }.then_some(rect),
            _ => None,
        }
    }

    /// The step's window above the others: a hole over a covered one shows the wrong program.
    pub fn front(hwnd: HWND) {
        unsafe {
            if !hwnd.is_invalid() && GetForegroundWindow() != hwnd {
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }

    pub fn target_state(hwnd: HWND) -> Target {
        unsafe {
            if !IsWindow(Some(hwnd)).as_bool() {
                return Target::Gone;
            }
            if IsIconic(hwnd).as_bool() {
                return Target::Minimized;
            }
            let mut r = RECT::default();
            if GetWindowRect(hwnd, &mut r).is_err() {
                return Target::Gone;
            }
            Target::At([r.left, r.top, r.right, r.bottom])
        }
    }

    /// The screen under the step's box, with its scale.
    pub fn screen_under(anchor: &Anchor, rect: [i32; 4]) -> Option<Screen> {
        let [x, y, w, h] = project_box(anchor, rect);
        unsafe {
            let mon = MonitorFromPoint(POINT { x: x + w / 2, y: y + h / 2 }, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(mon, &mut info).as_bool() {
                return None;
            }
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let r = info.rcMonitor;
            Some(Screen { rect: [r.left, r.top, r.right, r.bottom], scale: f64::from(dx.max(96)) / 96.0 })
        }
    }

    pub fn create() -> Option<HWND> {
        unsafe {
            let instance: HINSTANCE = GetModuleHandleW(None).ok()?.into();
            let class = w!("DuckyDesktopSpotlight");
            let wc = WNDCLASSW { lpfnWndProc: Some(spot_proc), hInstance: instance, lpszClassName: class, ..Default::default() };
            // A second registration fails harmlessly: the class is there.
            RegisterClassW(&wc);
            let ex = WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
            let hwnd = CreateWindowExW(ex, class, w!("Ducky spotlight"), WS_POPUP, 0, 0, 0, 0, None, None, Some(instance), None).ok()?;
            SetTimer(Some(hwnd), TIMER, TICK_MS, None);
            Some(hwnd)
        }
    }

    pub fn close(hwnd: HWND) {
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER);
            let _ = DestroyWindow(hwnd);
        }
    }

    /// Above every other topmost window, never activated; `show` the first time.
    pub fn raise(hwnd: HWND, show: bool) {
        unsafe {
            if show {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
        }
    }

    pub fn key_down(vk: u16) -> bool {
        unsafe { GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000 != 0 }
    }

    /// (held now, pressed since the last read) for the left button.
    pub fn button_state() -> (bool, bool) {
        let state = unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } as u16;
        (state & 0x8000 != 0, state & 0x0001 != 0)
    }

    pub fn cursor() -> (i32, i32) {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        (p.x, p.y)
    }

    fn colorref(c: [u8; 3]) -> COLORREF {
        COLORREF(u32::from(c[0]) | (u32::from(c[1]) << 8) | (u32::from(c[2]) << 16))
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    struct Fonts {
        title: HFONT,
        body: HFONT,
        small: HFONT,
        button: HFONT,
    }

    impl Fonts {
        fn new(s: f64) -> Fonts {
            let make = |px: f64, weight: i32| unsafe {
                CreateFontW(
                    -((px * s).round() as i32),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    0,
                    w!("Segoe UI"),
                )
            };
            Fonts { title: make(15.0, 600), body: make(13.0, 400), small: make(12.0, 400), button: make(12.5, 600) }
        }
    }

    impl Drop for Fonts {
        fn drop(&mut self) {
            for f in [self.title, self.body, self.small, self.button] {
                unsafe {
                    let _ = DeleteObject(f.into());
                }
            }
        }
    }

    /// `text` drawn (or with `calc`, only measured) in `r` with word wrap: its height.
    fn draw(dc: HDC, font: HFONT, text: &str, r: [i32; 4], color: [u8; 3], calc: bool) -> i32 {
        let mut chars = wide(text);
        if chars.is_empty() {
            return 0;
        }
        let mut rect = RECT { left: r[0], top: r[1], right: r[0] + r[2], bottom: r[1] + r[3] };
        let mut flags = DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL;
        if calc {
            flags |= DT_CALCRECT;
        }
        unsafe {
            SelectObject(dc, font.into());
            SetTextColor(dc, colorref(color));
            DrawTextW(dc, &mut chars, &mut rect, flags);
        }
        rect.bottom - rect.top
    }

    fn width(dc: HDC, font: HFONT, text: &str) -> (i32, i32) {
        let mut size = SIZE::default();
        unsafe {
            SelectObject(dc, font.into());
            let _ = GetTextExtentPoint32W(dc, &wide(text), &mut size);
        }
        (size.cx, size.cy)
    }

    fn paragraphs(dc: HDC, fonts: &Fonts, body: &str, r: [i32; 4], s: f64, calc: bool) -> i32 {
        let mut y = r[1];
        let paras = plain_text(body);
        for (i, para) in paras.iter().enumerate() {
            let left = (r[1] + r[3] - y).max(0);
            if !calc && left == 0 {
                break;
            }
            let h = draw(dc, fonts.body, para, [r[0], y, r[2], if calc { 100_000 } else { left }], TEXT_DIM, calc);
            y += h + if i + 1 < paras.len() { px(8.0, s) } else { 0 };
        }
        y - r[1]
    }

    /// Paint the step on the overlay over its screen: (the card, its screen top-left).
    pub fn paint(hwnd: HWND, fr: &Frame, step: &Step, index: usize, total: usize) -> Option<(Card, (i32, i32))> {
        let [l, t, r, b] = fr.screen;
        let (w, h) = (r - l, b - t);
        if w <= 0 || h <= 0 {
            return None;
        }
        let s = fr.scale;
        let fonts = Fonts::new(s);
        unsafe {
            let screen_dc = GetDC(None);
            let dc = CreateCompatibleDC(Some(screen_dc));
            let info = BITMAPINFO {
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
            let mut bits = std::ptr::null_mut();
            let done = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bmp) if !bits.is_null() => {
                    let old = SelectObject(dc, bmp.into());
                    SetBkMode(dc, TRANSPARENT);
                    let len = w as usize * h as usize * 4;
                    let next = next_label(index, total, step.click);
                    let sizes = Sizes {
                        title_h: draw(dc, fonts.title, &step.title, [0, 0, title_width(s), 100_000], TEXT, true),
                        body_h: paragraphs(dc, &fonts, &step.body, [0, 0, body_width(s), 0], s, true),
                        count_w: width(dc, fonts.small, &format!("{} / {}", index + 1, total)).0,
                        btn_text_h: width(dc, fonts.button, "Ag").1,
                        back_w: width(dc, fonts.button, "Back").0,
                        next_w: next.map_or(0, |label| width(dc, fonts.button, label).0),
                    };
                    let card = card_layout(index, total, step.click, s, &sizes);
                    let (cx, cy) = place_card(fr.hole, fr.screen, card.w, card.h, px(12.0, s));
                    let (lx, ly) = (cx - l, cy - t);
                    {
                        let mut canvas = Canvas { w, h, px: std::slice::from_raw_parts_mut(bits.cast::<u8>(), len) };
                        canvas.fill_dim();
                        // The screen is taken: it glows as it does for the mouse and a Show me.
                        canvas.edge_glow((w, h), (0, 0), s);
                        canvas.cut_hole(shift(fr.hole, -l, -t), fr.radius, s);
                        paint_card(&mut canvas, &card, lx, ly, s);
                    }
                    let at = |r: [i32; 4]| shift(r, lx, ly);
                    draw(dc, fonts.title, &step.title, at(card.title), TEXT, false);
                    paragraphs(dc, &fonts, &step.body, at(card.body), s, false);
                    if let Some(count) = card.count {
                        let c = at(count);
                        let label = format!("{} / {}", index + 1, total);
                        let (_, th) = width(dc, fonts.small, &label);
                        draw(dc, fonts.small, &label, [c[0], c[1] + (c[3] - th) / 2, c[2] + 4, th], TEXT_MUTED, false);
                        if let Some(hint) = card.hint_x {
                            let (hw, _) = width(dc, fonts.small, HINT);
                            draw(dc, fonts.small, HINT, [lx + hint, c[1] + (c[3] - th) / 2, hw + 4, th], ACCENT, false);
                        }
                    }
                    for (r, label) in card.back.map(|r| (r, "Back")).into_iter().chain(card.next) {
                        let r = at(r);
                        let (tw, th) = width(dc, fonts.button, label);
                        draw(dc, fonts.button, label, [r[0] + (r[2] - tw) / 2, r[1] + (r[3] - th) / 2, tw + 2, th], TEXT, false);
                    }
                    let _ = GdiFlush();
                    {
                        let mut canvas = Canvas { w, h, px: std::slice::from_raw_parts_mut(bits.cast::<u8>(), len) };
                        canvas.opaque([lx, ly, card.w, card.h], f64::from(card.radius));
                    }
                    let pos = POINT { x: l, y: t };
                    let size = SIZE { cx: w, cy: h };
                    let src = POINT { x: 0, y: 0 };
                    let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
                    let shown = UpdateLayeredWindow(
                        hwnd,
                        Some(screen_dc),
                        Some(&pos as *const POINT),
                        Some(&size as *const SIZE),
                        Some(dc),
                        Some(&src as *const POINT),
                        COLORREF(0),
                        Some(&blend as *const BLENDFUNCTION),
                        ULW_ALPHA,
                    )
                    .is_ok();
                    SelectObject(dc, old);
                    let _ = DeleteObject(bmp.into());
                    shown.then_some((card, (cx, cy)))
                }
                _ => None,
            };
            let _ = DeleteDC(dc);
            ReleaseDC(None, screen_dc);
            done
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(title: &str, click: bool) -> Value {
        json!({"title": title, "body": "b", "click": click, "hwnd": 42, "anchor": {"ax": "left", "ay": "top", "ox": 20.0, "oy": 8.0, "w": 100.0, "h": 40.0}})
    }

    fn tour(wait: bool, steps: Vec<Value>) -> Tour {
        Tour::from_event(&json!({"id": "r1", "window": "UEFN", "wait": wait, "steps": steps, "ttl_ms": 5000})).unwrap()
    }

    #[test]
    fn a_box_on_one_screen_at_100_percent_lands_where_python_put_it() {
        let screens = [Screen { rect: [0, 0, 1920, 1080], scale: 1.0 }];
        let anchor = Anchor { ox: 20.0, oy: 8.0, w: 100.0, h: 40.0, ..Anchor::default() };
        assert_eq!(project_box(&anchor, [100, 50, 1100, 850]), [120, 58, 100, 40]);
        let fr = frame(&anchor, [100, 50, 1100, 850], &screens).unwrap();
        assert_eq!(fr, Frame { screen: [0, 0, 1920, 1080], scale: 1.0, hole: [112, 50, 116, 56], radius: 12 });
        // A right/bottom anchor keeps its gap to that edge when the window grows.
        let side = Anchor { right: true, bottom: true, ox: 30.0, oy: 10.0, w: 150.0, h: 320.0 };
        let [x, _, w, _] = project_box(&side, [0, 0, 1000, 800]);
        assert_eq!(1000 - (x + w), 30);
        let [x, y, w, h] = project_box(&side, [0, 0, 1400, 900]);
        assert_eq!((1400 - (x + w), 900 - (y + h)), (30, 10));
    }

    #[test]
    fn the_hole_is_padded_like_python_at_100_percent_and_grows_with_the_scale() {
        assert_eq!(pad_hole([100, 100, 50, 20], 1.0), ([92, 92, 66, 36], 12));
        assert_eq!(pad_hole([100, 100, 20, 10], 1.0), ([92, 87, 36, 36], 18));
        // 150%: the same air and corner in physical pixels, 1.5 times as many.
        assert_eq!(pad_hole([100, 100, 100, 40], 1.5), ([88, 88, 124, 64], 18));
    }

    #[test]
    fn a_box_on_the_second_screen_at_150_percent_uses_that_screen() {
        let screens = [Screen { rect: [0, 0, 1920, 1080], scale: 1.0 }, Screen { rect: [1920, 0, 4480, 1440], scale: 1.5 }];
        let anchor = Anchor { ox: 60.0, oy: 30.0, w: 150.0, h: 60.0, ..Anchor::default() };
        let fr = frame(&anchor, [2020, 100, 3420, 1000], &screens).unwrap();
        assert_eq!((fr.screen, fr.scale), ([1920, 0, 4480, 1440], 1.5));
        assert_eq!((fr.hole, fr.radius), ([2068, 118, 174, 84], 18));
        // A box off every screen still gets one (the first), never none.
        assert_eq!(frame(&anchor, [-9000, -9000, -8000, -8000], &screens).unwrap().screen, [0, 0, 1920, 1080]);
        assert!(frame(&anchor, [0, 0, 10, 10], &[]).is_none());
    }

    #[test]
    fn the_note_sits_beside_the_hole_and_stays_on_its_screen() {
        let screen = [0, 0, 800, 600];
        assert_eq!(place_card([100, 100, 40, 20], screen, 200, 120, 12), (152, 100));
        // No room on the right: the left side, still on the screen and off the hole.
        let (x, y) = place_card([700, 100, 80, 20], screen, 200, 120, 12);
        assert!(x >= 0 && x + 200 <= 700 && y >= 0 && y + 120 <= 600);
        // Two screens: a hole at the right edge of the first keeps the note on the first.
        let first = [0, 0, 1920, 1080];
        let (x, y) = place_card([1880, 1000, 30, 60], first, 360, 200, 12);
        assert!(x >= 0 && x + 360 <= 1920 && y >= 0 && y + 200 <= 1080, "({x}, {y})");
        assert!(!overlaps(x, y, 360, 200, [1880, 1000, 30, 60]));
        // 150% on the second screen: the wider note stays inside that screen too.
        let second = [1920, 0, 4480, 1440];
        let card = card_layout(0, 1, false, 1.5, &Sizes { title_h: 30, body_h: 60, ..Sizes::default() });
        assert_eq!(card.w, 540);
        let (x, y) = place_card([4300, 20, 170, 60], second, card.w, card.h, px(12.0, 1.5));
        assert!(x >= 1920 && x + card.w <= 4480 && y >= 0 && y + card.h <= 1440, "({x}, {y})");
        assert!(!overlaps(x, y, card.w, card.h, [4300, 20, 170, 60]));
    }

    #[test]
    fn the_card_has_the_popups_buttons() {
        let sizes = Sizes { title_h: 20, body_h: 40, count_w: 30, btn_text_h: 16, back_w: 30, next_w: 30 };
        let one = card_layout(0, 1, false, 1.0, &sizes);
        assert_eq!((one.w, one.back, one.next, one.count), (360, None, None, None));
        assert_eq!(one.close, [360 - 14 + 6 - 28, 8, 28, 28]);
        assert_eq!(hit(&one, one.close[0] + 14, one.close[1] + 14), Some(Button::Close));
        assert_eq!(hit(&one, 20, 40), None);
        let middle = card_layout(1, 3, false, 1.0, &sizes);
        assert!(middle.h > one.h && middle.back.is_some());
        assert_eq!(middle.next.map(|(_, label)| label), Some("Next"));
        let (next, _) = middle.next.unwrap();
        assert_eq!(next[0] + next[2], 360 - 14, "Next sits at the right edge");
        assert_eq!(hit(&middle, next[0] + 2, next[1] + 2), Some(Button::Next));
        // A click step has no Next before the last step, and a hint instead.
        let clicky = card_layout(0, 2, true, 1.0, &sizes);
        assert_eq!((clicky.next, clicky.hint_x.is_some()), (None, true));
        assert_eq!(card_layout(1, 2, true, 1.0, &sizes).next.map(|(_, l)| l), Some("Close"));
        // 150%: everything 1.5 times as big.
        let big = card_layout(0, 1, false, 1.5, &sizes);
        assert_eq!((big.w, big.close[2], big.radius), (540, 42, 18));
    }

    #[test]
    fn markdown_becomes_plain_paragraphs() {
        assert_eq!(plain_text("Line one\n- item **bold** `code`\n\nSecond para"), vec!["Line one • item bold code", "Second para"]);
        assert_eq!(plain_text("a __b__ c\r\n\r\n\r\n* d"), vec!["a b c", "• d"]);
        assert_eq!(plain_text("  "), Vec::<String>::new());
        assert_eq!(plain_text("2 * 3 is `6"), vec!["2 * 3 is `6"]);
    }

    #[test]
    fn the_dim_is_clear_in_the_hole_and_the_ring_stays_outside_it() {
        let mut px = vec![0u8; 400 * 300 * 4];
        let mut c = Canvas { w: 400, h: 300, px: &mut px };
        c.fill_dim();
        c.cut_hole([100, 100, 120, 80], 12, 1.0);
        assert_eq!(c.pixel(160, 140), [0, 0, 0, 0], "the hole lets clicks through");
        assert_eq!(c.pixel(101, 140)[3], 0, "the hole is clear right to its edge");
        assert_eq!(c.pixel(10, 10), [0, 0, 0, DIM_ALPHA]);
        assert_eq!(c.pixel(160, 99), [ACCENT[2], ACCENT[1], ACCENT[0], 255], "the ring is just outside the top edge");
        let glow = c.pixel(160, 90);
        assert!(glow[3] > DIM_ALPHA && glow[0] > 0, "the glow brightens the dim near the ring: {glow:?}");
        let corner = c.pixel(100, 100);
        assert!(corner[3] > 0, "a rounded corner is not part of the hole");
    }

    #[test]
    fn the_glow_is_strong_at_the_edge_gone_inside_and_the_same_in_strips() {
        let (w, h) = (200, 120);
        let mut whole = vec![0; (w * h * 4) as usize];
        Canvas { w, h, px: &mut whole }.edge_glow((w, h), (0, 0), 1.0);
        let c = Canvas { w, h, px: &mut whole };
        assert!(c.pixel(100, 0)[3] > 200 && c.pixel(100, 15)[3] > 20 && c.pixel(100, 15)[3] < c.pixel(100, 5)[3]);
        assert_eq!(c.pixel(100, 60), [0; 4], "the middle is clear");
        assert!(c.pixel(199, 60)[3] > 200 && c.pixel(0, 119)[3] > 200);
        let mut strip = vec![0; (30 * 60 * 4) as usize];
        Canvas { w: 30, h: 60, px: &mut strip }.edge_glow((w, h), (170, 30), 1.0);
        let part = Canvas { w: 30, h: 60, px: &mut strip };
        assert_eq!((part.pixel(29, 30), part.pixel(3, 10)), (c.pixel(199, 60), c.pixel(173, 40)), "a strip is its part of the whole");
    }

    #[test]
    fn the_card_is_opaque_inside_its_rounded_edge() {
        let mut px = vec![0u8; 400 * 300 * 4];
        let mut c = Canvas { w: 400, h: 300, px: &mut px };
        c.fill_dim();
        let sizes = Sizes { title_h: 20, body_h: 40, ..Sizes::default() };
        let card = card_layout(0, 1, false, 1.0, &sizes);
        paint_card(&mut c, &card, 20, 30, 1.0);
        assert_eq!(c.pixel(20 + 100, 30 + card.h - 20), [SURFACE[2], SURFACE[1], SURFACE[0], 255]);
        assert_eq!(c.pixel(20, 30)[3], DIM_ALPHA, "the corner outside the rounding stays dim");
        // GDI's words clear alpha; the opaque pass puts it back inside the edge only.
        let i = ((30 + 40) * 400 + 20 + 60) * 4;
        c.px[i + 3] = 0;
        c.opaque([20, 30, card.w, card.h], f64::from(card.radius));
        assert_eq!(c.pixel(20 + 60, 30 + 40)[3], 255);
        assert_eq!(c.pixel(20, 30)[3], DIM_ALPHA);
    }

    #[test]
    fn a_caller_that_does_not_wait_hears_once_when_it_is_up() {
        let mut t = tour(false, vec![step("A", false), step("B", false)]);
        assert_eq!(t.on_shown(), Some(json!({"ok": true, "shown": true, "hwnd": 42, "window": "UEFN", "step": 1, "steps": 2})));
        assert_eq!(t.button(Button::Next), Flow::Show);
        assert_eq!(t.on_shown(), None);
        assert_eq!(t.finish("esc"), None);
        assert_eq!(t.ttl, Duration::from_secs(5));
    }

    #[test]
    fn a_caller_that_waits_hears_how_it_closed() {
        let mut t = tour(true, vec![step("A", false), step("B", false), step("C", false)]);
        assert_eq!(t.on_shown(), None);
        assert_eq!(t.button(Button::Back), Flow::Stay);
        assert_eq!(t.button(Button::Next), Flow::Show);
        assert_eq!(t.button(Button::Back), Flow::Show);
        assert_eq!(t.index, 0);
        assert_eq!(t.button(Button::Close), Flow::Finish("close"));
        assert_eq!(t.finish("close"), Some(json!({"ok": true, "shown": true, "hwnd": 42, "window": "UEFN", "step": 1, "steps": 3, "reason": "close"})));
        assert_eq!(t.finish("esc"), None, "one answer per spotlight");
        let mut t = tour(true, vec![step("A", false)]);
        assert_eq!(t.button(Button::Next), Flow::Finish("done"));
        assert_eq!(t.button(Button::Close), Flow::Finish("done"));
        for reason in ["timeout", "window_closed", "window_moved", "window_minimized"] {
            let mut t = tour(true, vec![step("A", false)]);
            assert_eq!(t.finish(reason).unwrap()["shown"], false, "{reason}");
        }
        assert_eq!(tour(true, vec![step("A", false)]).finish("esc").unwrap()["shown"], true);
    }

    #[test]
    fn a_click_step_goes_on_from_the_highlight_not_from_next() {
        let mut t = tour(true, vec![step("A", true), step("B", true)]);
        assert_eq!(t.button(Button::Next), Flow::Stay);
        assert_eq!(t.hole_clicked(), Flow::Show);
        assert_eq!(t.index, 1);
        assert_eq!(t.hole_clicked(), Flow::Finish("done"));
        assert_eq!(click_in_hole(false, false, true, true, true), (false, true));
        assert_eq!(click_in_hole(true, true, false, true, true), (true, false));
        assert_eq!(click_in_hole(true, true, false, true, false), (false, false));
        assert_eq!(click_in_hole(false, false, true, true, false), (false, false));
        assert_eq!(click_in_hole(false, false, false, true, true), (true, false));
        assert_eq!(click_in_hole(false, false, false, false, true), (false, false));
    }

    #[test]
    fn a_second_spotlight_closes_the_first() {
        let mut slot: Option<(Tour, u8)> = None;
        assert!(swap_in(&mut slot, (tour(true, vec![step("A", false)]), 1)).is_none());
        let mut second = Tour::from_event(&json!({"id": "r2", "steps": [step("B", false)]})).unwrap();
        second.wait = true;
        let (old, answer) = swap_in(&mut slot, (second, 2)).unwrap();
        assert_eq!(old, 1);
        assert_eq!(answer, Some(("r1".into(), json!({"ok": true, "shown": false, "hwnd": 42, "window": "UEFN", "step": 1, "steps": 1, "reason": "replaced"}))));
        assert_eq!(slot.as_ref().map(|(t, n)| (t.rid.as_str(), *n)), Some(("r2", 2)));
        // One that already said it was up says nothing more when it is replaced.
        let mut quiet = tour(false, vec![step("A", false)]);
        quiet.on_shown();
        let mut slot = Some((quiet, 0u8));
        assert_eq!(swap_in(&mut slot, (tour(false, vec![step("B", false)]), 1)).unwrap().1, None);
    }

    #[test]
    fn nothing_to_show_or_a_window_gone_answers_as_python() {
        assert_eq!(Tour::from_event(&json!({"id": "r9", "steps": []})).unwrap_err(), ("r9".to_string(), json!({"ok": false, "error": "nothing to show"})));
        assert_eq!(Tour::from_event(&json!({"id": "r9", "steps": ["x"]})).unwrap_err().1["error"], "nothing to show");
        assert_eq!(gone(42), json!({"ok": false, "error": "window 42 is not visible"}));
        let long = "x".repeat(900);
        let t = Tour::from_event(&json!({"id": "r", "steps": [{"body": long, "hwnd": 1}]})).unwrap();
        assert_eq!((t.step().body.chars().count(), t.ttl, t.wait), (BODY_CHARS, DEFAULT_TTL, false));
    }
}
