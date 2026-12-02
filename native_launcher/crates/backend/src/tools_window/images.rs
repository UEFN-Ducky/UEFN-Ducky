//! A popup capture's buttons, the numbered copy the AI reads, and the picture a tool hands a
//! model (`uefn_popups.find_buttons` / `annotate`, `app_popups.find_buttons_any`,
//! `model_picture`). Pure: pixels in, values out, on every system.

use serde_json::{json, Value};

use crate::sandbox::capture::{png, Picture};

const MIN_BUTTON_W: usize = 36;
const MIN_BUTTON_H: usize = 14;
/// What a tool sends a model unless asked for full size (`MODEL_SIDE`).
pub const MODEL_SIDE: u32 = 1280;
/// About 4.7 MB once base64: under Anthropic's 5 MB (`MAX_BYTES`).
pub const MAX_BYTES: usize = 3_500_000;

/// One button: its box in the capture and its centre as 0..1 of the capture.
#[derive(Clone, Debug, PartialEq)]
pub struct Button {
    pub x0: i64,
    pub y0: i64,
    pub x1: i64,
    pub y1: i64,
    pub nx: f64,
    pub ny: f64,
    pub primary: bool,
}

impl Button {
    pub fn row(&self, n: usize) -> Value {
        json!({"n": n, "nx": self.nx, "ny": self.ny, "primary": self.primary})
    }
}

fn px(p: &Picture, x: usize, y: usize) -> [u8; 3] {
    let at = (y * p.width as usize + x) * 3;
    [p.rgb[at], p.rgb[at + 1], p.rgb[at + 2]]
}

fn is_blue([r, g, b]: [u8; 3]) -> bool {
    b >= 150 && i32::from(b) - i32::from(r) >= 70 && g >= 60
}

fn luma([r, g, b]: [u8; 3]) -> f64 {
    0.299 * f64::from(r) + 0.587 * f64::from(g) + 0.114 * f64::from(b)
}

/// `round(v, 4)`. ponytail: half away from zero, where Python rounds a true half to even.
fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// PIL's `convert("L").getextrema()`.
pub fn luma_extrema(p: &Picture) -> (i32, i32) {
    let (mut lo, mut hi) = (255, 0);
    for c in p.rgb.as_chunks::<3>().0 {
        let l = ((u32::from(c[0]) * 19595 + u32::from(c[1]) * 38470 + u32::from(c[2]) * 7471 + 0x8000) >> 16) as i32;
        lo = lo.min(l);
        hi = hi.max(l);
    }
    (lo, hi)
}

/// `_background`: the dialog's own fill, from the bottom band's most common shade.
pub fn background(p: &Picture) -> f64 {
    let (w, h) = (p.width as usize, p.height as usize);
    let mut counts: Vec<(i64, usize)> = Vec::new();
    for y in ((h as f64 * 0.6) as usize..h).step_by(2) {
        for x in (0..w).step_by(3) {
            let key = luma(px(p, x, y)) as i64 / 2;
            match counts.iter_mut().find(|(k, _)| *k == key) {
                Some((_, n)) => *n += 1,
                None => counts.push((key, 1)),
            }
        }
    }
    let mut best: Option<(i64, usize)> = None;
    for (k, n) in counts {
        if best.is_none_or(|(_, m)| n > m) {
            best = Some((k, n));
        }
    }
    best.map_or(36.0, |(k, _)| (k * 2 + 1) as f64)
}

fn lit(p: &Picture, bg: f64, x: usize, y: usize) -> bool {
    let c = px(p, x, y);
    is_blue(c) || luma(c) >= bg + 9.0
}

/// `find_buttons`: solid runs along the bottom half of a Slate dialog, left to right.
pub fn find_buttons(p: &Picture) -> Vec<Button> {
    let (w, h) = (p.width as usize, p.height as usize);
    if w == 0 || h < 3 {
        return Vec::new();
    }
    let bg = background(p);
    let mut best: Vec<(usize, usize)> = Vec::new();
    let mut best_y: i64 = -1;
    for y in (h as f64 * 0.5) as usize..h - 2 {
        let mut runs = Vec::new();
        let mut start: Option<usize> = None;
        for x in 0..w {
            if lit(p, bg, x, y) {
                start.get_or_insert(x);
            } else if let Some(s) = start.take() {
                if x - s >= MIN_BUTTON_W {
                    runs.push((s, x - 1));
                }
            }
        }
        if let Some(s) = start {
            if w - s >= MIN_BUTTON_W {
                runs.push((s, w - 1));
            }
        }
        runs.retain(|(a, b)| ((b - a) as f64) < w as f64 * 0.6);
        if runs.len() > best.len() || (runs.len() == best.len() && !runs.is_empty() && y as i64 > best_y && best_y < 0) {
            best = runs;
            best_y = y as i64;
        }
    }
    let mut out = Vec::new();
    for (x0, x1) in best {
        let cx = (x0 + x1) / 2;
        let (mut y0, mut y1) = (best_y as usize, best_y as usize);
        while y0 > 0 && lit(p, bg, cx, y0 - 1) {
            y0 -= 1;
        }
        while y1 < h - 1 && lit(p, bg, cx, y1 + 1) {
            y1 += 1;
        }
        if y1 - y0 + 1 < MIN_BUTTON_H {
            continue;
        }
        let cy = (y0 + y1) / 2;
        let blue = (x0..=x1).step_by(3).filter(|x| is_blue(px(p, *x, cy))).count();
        out.push(Button {
            x0: x0 as i64,
            y0: y0 as i64,
            x1: x1 as i64,
            y1: y1 as i64,
            nx: round4((x0 + x1) as f64 / 2.0 / w as f64),
            ny: round4(cy as f64 / h as f64),
            primary: blue * 3 >= (x1 - x0) / 2,
        });
    }
    out
}

/// `find_buttons_any`: filled or outlined buttons (a top and a bottom edge of one width
/// 12..70 px apart), the row holding the most of them; else [`find_buttons`].
pub fn find_buttons_any(p: &Picture) -> Vec<Button> {
    let (w, h) = (p.width as usize, p.height as usize);
    if w == 0 || h < 2 {
        return Vec::new();
    }
    let bg = background(p);
    let runs = |y: usize| {
        let mut out = Vec::new();
        let mut start: Option<usize> = None;
        for x in 0..=w {
            let on = x < w && lit(p, bg, x, y);
            if on && start.is_none() {
                start = Some(x);
            } else if !on {
                if let Some(s) = start.take() {
                    if x - s >= 36 && ((x - s) as f64) < w as f64 * 0.6 {
                        out.push((s, x - 1));
                    }
                }
            }
        }
        out
    };
    let first = (h as f64 * 0.4) as usize;
    let by_row: Vec<Vec<(usize, usize)>> = (first..h - 1).map(runs).collect();
    let row_at = |y: usize| by_row.get(y.wrapping_sub(first)).filter(|_| y >= first);
    let mut found: Vec<Button> = Vec::new();
    for (i, row) in by_row.iter().enumerate() {
        let y = first + i;
        for &(x0, x1) in row {
            if found.iter().any(|b| b.x0 - 14 <= x0 as i64 && x0 as i64 <= b.x1 && b.y0 <= y as i64 && y as i64 <= b.y1) {
                continue;
            }
            let mut matched = None;
            for y2 in y + 12..(h - 1).min(y + 71) {
                for &(a0, a1) in row_at(y2).into_iter().flatten() {
                    if a0.abs_diff(x0) <= 6 && a1.abs_diff(x1) <= 6 {
                        matched = Some(y2);
                    }
                }
            }
            let Some(y2) = matched else { continue };
            let cy = (y + y2) / 2;
            let blue = (x0..=x1).step_by(3).filter(|xx| is_blue(px(p, *xx, cy)) || is_blue(px(p, *xx, y))).count();
            found.push(Button {
                x0: x0 as i64 - 8,
                y0: y as i64,
                x1: x1 as i64 + 8,
                y1: y2 as i64,
                nx: round4((x0 + x1) as f64 / 2.0 / w as f64),
                ny: round4(cy as f64 / h as f64),
                primary: blue * 3 >= (x1 - x0) / 3,
            });
        }
    }
    if found.is_empty() {
        return find_buttons(p);
    }
    let mut rows: Vec<(i64, Vec<Button>)> = Vec::new();
    for b in found {
        let at = b.ny * h as f64;
        match rows.iter_mut().find(|(k, _)| (*k as f64 - at).abs() < 10.0) {
            Some((_, row)) => row.push(b),
            None => rows.push((at as i64, vec![b])),
        }
    }
    let key = |r: &Vec<Button>| (r.len(), r.iter().map(|b| b.ny).fold(f64::MIN, f64::max));
    let mut best: Option<Vec<Button>> = None;
    for (_, row) in rows {
        if best.as_ref().is_none_or(|b| {
            let (bn, by) = key(b);
            let (n, y) = key(&row);
            n > bn || (n == bn && y > by)
        }) {
            best = Some(row);
        }
    }
    let mut row = best.unwrap_or_default();
    row.sort_by_key(|b| b.x0);
    row
}

// ------------------------------------------------------------------ drawing

/// Each digit as 3×5 bits, row by row (top bit first).
const DIGITS: [[u8; 5]; 10] = [
    [7, 5, 5, 5, 7],
    [2, 6, 2, 2, 7],
    [7, 1, 7, 4, 7],
    [7, 1, 7, 1, 7],
    [5, 5, 7, 1, 1],
    [7, 4, 7, 1, 7],
    [7, 4, 7, 5, 7],
    [7, 1, 1, 1, 1],
    [7, 5, 7, 5, 7],
    [7, 5, 7, 1, 7],
];
const PINK: [u8; 3] = [255, 64, 160];
const WHITE: [u8; 3] = [255, 255, 255];

fn put(p: &mut Picture, x: i64, y: i64, c: [u8; 3]) {
    if x >= 0 && y >= 0 && (x as u32) < p.width && (y as u32) < p.height {
        let at = (y as usize * p.width as usize + x as usize) * 3;
        p.rgb[at..at + 3].copy_from_slice(&c);
    }
}

fn fill(p: &mut Picture, (x0, y0, x1, y1): (i64, i64, i64, i64), c: [u8; 3]) {
    for y in y0..=y1 {
        for x in x0..=x1 {
            put(p, x, y, c);
        }
    }
}

/// `annotate`: a copy with each button boxed and numbered, for the AI to read.
/// ponytail: the number is a 3×5 digit font at 2×, not PIL's default font.
pub fn annotate(p: &Picture, buttons: &[Button]) -> Picture {
    let mut out = Picture { width: p.width, height: p.height, rgb: p.rgb.clone() };
    for (i, b) in buttons.iter().enumerate() {
        let (l, t, r, bt) = (b.x0 - 2, b.y0 - 2, b.x1 + 2, b.y1 + 2);
        fill(&mut out, (l, t, r, t + 1), PINK);
        fill(&mut out, (l, bt - 1, r, bt), PINK);
        fill(&mut out, (l, t, l + 1, bt), PINK);
        fill(&mut out, (r - 1, t, r, bt), PINK);
        let tag = (b.x0 - 2, (b.y0 - 16).max(0), b.x0 + 14, (b.y0 - 2).max(14));
        let text = (i + 1).to_string();
        let tag = (tag.0, tag.1, tag.2.max(tag.0 + 4 + text.len() as i64 * 8), tag.3);
        fill(&mut out, tag, PINK);
        for (k, ch) in text.bytes().enumerate() {
            let glyph = DIGITS[(ch - b'0') as usize];
            let (gx, gy) = (tag.0 + 4 + k as i64 * 8, tag.1 + 2);
            for (row, bits) in glyph.iter().enumerate() {
                for col in 0..3 {
                    if bits >> (2 - col) & 1 == 1 {
                        fill(&mut out, (gx + col * 2, gy + row as i64 * 2, gx + col * 2 + 1, gy + row as i64 * 2 + 1), WHITE);
                    }
                }
            }
        }
    }
    out
}

/// `img.thumbnail((side, side))`'s size: the long side at `side`, the aspect kept.
pub fn thumb_size(width: u32, height: u32, side: u32) -> (u32, u32) {
    if width.max(height) <= side {
        return (width, height);
    }
    let scale = f64::from(side) / f64::from(width.max(height));
    (((f64::from(width) * scale).round() as u32).max(1), ((f64::from(height) * scale).round() as u32).max(1))
}

/// An area-average downscale to `width`×`height`.
/// ponytail: a box filter, where PIL's thumbnail is LANCZOS; sharp enough to read a dialog.
pub fn scaled(p: &Picture, width: u32, height: u32) -> Picture {
    if (width, height) == (p.width, p.height) {
        return Picture { width, height, rgb: p.rgb.clone() };
    }
    let (sw, sh) = (p.width as usize, p.height as usize);
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for y in 0..height as usize {
        let (ya, yb) = (y * sh / height as usize, ((y + 1) * sh / height as usize).max(y * sh / height as usize + 1).min(sh));
        for x in 0..width as usize {
            let (xa, xb) = (x * sw / width as usize, ((x + 1) * sw / width as usize).max(x * sw / width as usize + 1).min(sw));
            let mut sum = [0u64; 3];
            for yy in ya..yb {
                for xx in xa..xb {
                    let c = px(p, xx, yy);
                    for k in 0..3 {
                        sum[k] += u64::from(c[k]);
                    }
                }
            }
            let n = ((yb - ya) * (xb - xa)).max(1) as u64;
            rgb.extend(sum.map(|s| ((s + n / 2) / n) as u8));
        }
    }
    Picture { width, height, rgb }
}

/// `model_picture`'s PNG: the capture's own bytes when they already fit, else scaled to
/// `MODEL_SIDE`. ponytail: still over `MAX_BYTES`, it halves again (Python saves a JPEG;
/// the crate has no JPEG encoder).
pub fn model_png(p: &Picture, raw: &[u8]) -> Vec<u8> {
    if p.width.max(p.height) <= MODEL_SIDE && raw.len() <= MAX_BYTES {
        return raw.to_vec();
    }
    let mut side = MODEL_SIDE;
    loop {
        let (w, h) = thumb_size(p.width, p.height, side);
        let out = png(&scaled(p, w, h));
        if out.len() <= MAX_BYTES || side <= 160 {
            return out;
        }
        side /= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dark dialog with two lit buttons near its bottom, the right one blue.
    fn dialog() -> Picture {
        let (w, h) = (300u32, 120u32);
        let mut p = Picture { width: w, height: h, rgb: vec![36; (w * h * 3) as usize] };
        fill(&mut p, (40, 90, 119, 109), [90, 90, 90]);
        fill(&mut p, (180, 90, 259, 109), [20, 110, 230]);
        p
    }

    #[test]
    fn two_buttons_left_to_right_the_blue_one_primary() {
        let p = dialog();
        assert!((35.0..=37.0).contains(&background(&p)));
        let found = find_buttons(&p);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!((found[0].x0, found[0].y0, found[0].x1, found[0].y1), (40, 90, 119, 109));
        assert!(!found[0].primary && found[1].primary);
        assert_eq!((found[1].nx, found[1].ny), (0.7317, 0.825));
        let any = find_buttons_any(&p);
        assert_eq!(any.len(), 2);
        assert_eq!((any[0].x0, any[0].x1), (32, 127));
    }

    #[test]
    fn an_empty_dialog_has_no_buttons() {
        let p = Picture { width: 80, height: 40, rgb: vec![36; 80 * 40 * 3] };
        assert!(find_buttons(&p).is_empty());
        assert!(find_buttons_any(&p).is_empty());
        assert_eq!(luma_extrema(&p), (36, 36));
    }

    #[test]
    fn annotation_boxes_and_numbers_without_resizing() {
        let p = dialog();
        let out = annotate(&p, &find_buttons(&p));
        assert_eq!((out.width, out.height), (p.width, p.height));
        assert_eq!(px(&out, 38, 88), PINK);
        assert_ne!(out.rgb, p.rgb);
    }

    #[test]
    fn thumbnails_keep_the_aspect() {
        assert_eq!(thumb_size(2560, 1440, 1280), (1280, 720));
        assert_eq!(thumb_size(800, 600, 1280), (800, 600));
        let small = scaled(&dialog(), 150, 60);
        assert_eq!(small.rgb.len(), 150 * 60 * 3);
        assert_eq!(px(&small, 0, 0), [36, 36, 36]);
    }
}
