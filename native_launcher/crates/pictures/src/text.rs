//! Text: a font at a size, how much room a line takes, and drawing it.

use crate::img::{Img, Mode, Res};
use crate::ops::{paste, Source};
use ab_glyph::{point, Font, FontVec, GlyphId, PxScale, VariableFont};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const NO_FONT: &str = "this computer has no font to draw text with";

/// The font for text that names none: one the computer has (Ducky ships no font files).
static SYSTEM: LazyLock<Option<Vec<u8>>> = LazyLock::new(|| {
    const FIRST: [&str; 9] = [
        "segoeui.ttf", "arial.ttf", "Helvetica.ttc", "Arial.ttf", "DejaVuSans.ttf", "LiberationSans-Regular.ttf",
        "NotoSans-Regular.ttf", "Ubuntu-R.ttf", "FreeSans.ttf",
    ];
    let mut found = Vec::new();
    let windows = std::env::var_os("WINDIR").map(|w| PathBuf::from(w).join("Fonts"));
    let own = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/fonts"));
    let shared = ["/System/Library/Fonts", "/Library/Fonts", "/usr/share/fonts", "/usr/local/share/fonts"].map(PathBuf::from);
    windows.into_iter().chain(shared).chain(own).for_each(|dir| fonts_in(&dir, 4, &mut found));
    let place = |p: &PathBuf| FIRST.iter().position(|n| p.file_name().is_some_and(|f| f == *n)).unwrap_or(FIRST.len());
    found.sort_by_key(|p| (place(p), p.clone()));
    let works = |data: &Vec<u8>| FontVec::try_from_vec(data.clone()).is_ok_and(|f| f.glyph_id('A').0 != 0);
    found.iter().filter_map(|p| std::fs::read(p).ok()).find(works)
});

fn fonts_in(dir: &Path, deep: u8, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
        if matches!(ext.as_str(), "ttf" | "ttc" | "otf") {
            found.push(path);
        } else if deep > 0 && path.is_dir() {
            fonts_in(&path, deep - 1, found);
        }
    }
}

pub struct Face {
    font: FontVec,
    /// Pixels per em, as `ImageFont.truetype(size=)` counts them.
    size: f32,
}

pub struct Axis {
    pub name: String,
    pub tag: [u8; 4],
    pub min: f32,
    pub default: f32,
    pub max: f32,
}

/// Room around a line's start on the baseline: what is drawn, and how far the pen goes.
#[derive(Debug, PartialEq, Clone, Copy)]
pub struct Room {
    pub x0: i64,
    pub y0: i64,
    pub x1: i64,
    pub y1: i64,
    pub advance: f32,
}

impl Face {
    /// `data` empty: the computer's own font.
    pub fn load(data: &[u8], index: u32, size: f32) -> Res<Face> {
        let data = if data.is_empty() { SYSTEM.as_deref().ok_or(NO_FONT)? } else { data };
        if !(size > 0.0 && size <= 10_000.0) {
            return Err(format!("font size must be greater than 0, not {size}"));
        }
        let plain = match data.get(..4) {
            Some(b"wOF2") => wuff::decompress_woff2(data).map_err(|_| "cannot open resource".to_string())?,
            Some(b"wOFF") => wuff::decompress_woff1(data).map_err(|_| "cannot open resource".to_string())?,
            _ => data.to_vec(),
        };
        let font = FontVec::try_from_vec_and_index(plain, index).map_err(|_| "unknown file format".to_string())?;
        Ok(Face { font, size })
    }

    pub fn axes(&self) -> Vec<Axis> {
        let named = |v: ab_glyph::VariationAxis| Axis {
            name: v.name.unwrap_or_else(|| String::from_utf8_lossy(&v.tag).into_owned()),
            tag: v.tag,
            min: v.min_value,
            default: v.default_value,
            max: v.max_value,
        };
        self.font.variations().into_iter().map(named).collect()
    }

    pub fn set_axes(&mut self, values: &[f32]) {
        for (axis, value) in self.axes().iter().zip(values) {
            self.font.set_variation(&axis.tag, *value);
        }
    }

    fn per_unit(&self) -> f32 {
        self.size / self.font.units_per_em().unwrap_or(1000.0)
    }

    /// ab_glyph sizes a font by its height, everyone else by its em.
    fn scale(&self) -> PxScale {
        PxScale::from(self.font.height_unscaled() * self.per_unit())
    }

    /// Pixels above and below the baseline that any line gets.
    pub fn metrics(&self) -> (i64, i64) {
        let k = self.per_unit();
        ((self.font.ascent_unscaled() * k).ceil() as i64, (-self.font.descent_unscaled() * k).ceil() as i64)
    }

    /// Each glyph and where its pen stands: whole-pixel steps and no kerning, so a line is as
    /// wide as it was with Pillow and saved work keeps its layout.
    fn layout(&self, text: &str) -> (Vec<(GlyphId, f32)>, f32) {
        let k = self.per_unit();
        let (mut x, mut out) = (0.0f32, Vec::new());
        for c in text.chars().filter(|c| !c.is_control()) {
            let id = self.font.glyph_id(c);
            out.push((id, x));
            x += (self.font.h_advance_unscaled(id) * k).round();
        }
        (out, x)
    }

    pub fn room(&self, text: &str, stroke: i64) -> Room {
        let (glyphs, advance) = self.layout(text);
        let mut room = Room { x0: 0, y0: i64::MAX, x1: advance.ceil() as i64, y1: i64::MIN, advance };
        for (id, x) in glyphs {
            if let Some(o) = self.font.outline_glyph(id.with_scale_and_position(self.scale(), point(x, 0.0))) {
                let b = o.px_bounds();
                room.x0 = room.x0.min(b.min.x as i64);
                room.x1 = room.x1.max(b.max.x as i64);
                room.y0 = room.y0.min(b.min.y as i64);
                room.y1 = room.y1.max(b.max.y as i64);
            }
        }
        if room.y0 > room.y1 {
            (room.y0, room.y1) = (0, 0);
        } else if stroke > 0 {
            room = Room { x0: room.x0 - stroke, y0: room.y0 - stroke, x1: room.x1 + stroke, y1: room.y1 + stroke, ..room };
        }
        room
    }

    /// The pen's start for `anchor` (`la`, `mm`, `rs`...) on a point, before that point is added.
    pub fn origin(&self, room: &Room, anchor: &str) -> Res<(f32, f32)> {
        let bad = || format!("bad anchor specified: {anchor}");
        let (up, down) = self.metrics();
        let mut letters = anchor.chars();
        let (Some(h), Some(v), None) = (letters.next(), letters.next(), letters.next()) else { return Err(bad()) };
        let x = match h {
            'l' => 0.0,
            'm' => (-room.advance / 2.0).floor(),
            'r' => -room.advance,
            _ => return Err(bad()),
        };
        let y = match v {
            'a' => up as f32,
            't' => -room.y0 as f32,
            'm' => ((up - down) as f32 / 2.0 + 0.5).floor(),
            's' => 0.0,
            'b' => -room.y1 as f32,
            'd' => -down as f32,
            _ => return Err(bad()),
        };
        Ok((x, y))
    }

    /// The line's coverage and its top left corner, pen starting at `x`, `y`.
    pub fn mask(&self, text: &str, x: f32, y: f32, stroke: i64) -> Res<(Img, i64, i64)> {
        let room = self.room(text, stroke);
        let (left, top) = (x.floor() as i64 + room.x0, y.floor() as i64 + room.y0);
        let (w, h) = ((room.x1 - room.x0 + 1).max(0) as usize, (room.y1 - room.y0 + 1).max(0) as usize);
        let mut mask = Img::blank(Mode::L, w, h)?;
        let scale = self.scale();
        for (id, step) in self.layout(text).0 {
            let at = point(x - left as f32 + step, y - top as f32);
            let Some(glyph) = self.font.outline_glyph(id.with_scale_and_position(scale, at)) else { continue };
            let from = glyph.px_bounds().min;
            glyph.draw(|gx, gy, cover| {
                let (px, py) = (from.x as i64 + gx as i64, from.y as i64 + gy as i64);
                if px >= 0 && py >= 0 && px < w as i64 && py < h as i64 {
                    let d = &mut mask.data[py as usize * w + px as usize];
                    *d = (*d).max((cover * 255.0 + 0.5).clamp(0.0, 255.0) as u8);
                }
            });
        }
        if stroke > 0 {
            mask = thicker(&mask, stroke);
        }
        Ok((mask, left, top))
    }

    /// Draw one line. The ink replaces what is under it, alpha included, as far as it covers.
    pub fn draw(&self, img: &mut Img, text: &str, at: (f32, f32), ink: &[u8], stroke: Option<(i64, &[u8])>) -> Res<()> {
        let n = img.bands();
        let mut put = |width: i64, ink: &[u8]| {
            let (mask, x, y) = self.mask(text, at.0, at.1, width)?;
            let ink = ink.get(..n).ok_or("the text color has too few values")?;
            paste(img, Source::Ink(ink), [x, y], [mask.w as i64, mask.h as i64], Some(&mask))
        };
        if let Some((width, ink)) = stroke.filter(|(w, _)| *w > 0) {
            put(width, ink)?;
        }
        put(0, ink)
    }
}

/// Every pixel takes the strongest coverage within `r` of it.
fn thicker(mask: &Img, r: i64) -> Img {
    let mut out = mask.clone();
    let (w, h) = (mask.w as i64, mask.h as i64);
    for y in 0..h {
        for x in 0..w {
            let v = mask.data[(y * w + x) as usize];
            if v == 0 {
                continue;
            }
            for dy in -r..=r {
                let reach = ((r * r - dy * dy) as f64).sqrt() as i64;
                if y + dy < 0 || y + dy >= h {
                    continue;
                }
                for px in (x - reach).max(0)..=(x + reach).min(w - 1) {
                    let d = &mut out.data[((y + dy) * w + px) as usize];
                    *d = (*d).max(v);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The computer's font, or None on a machine without any (then the error must say so).
    fn face() -> Option<Face> {
        Face::load(&[], 0, 24.0).inspect_err(|e| assert_eq!(e, NO_FONT)).ok()
    }

    #[test]
    fn the_computers_font_draws_where_it_says() {
        let Some(face) = face() else { return };
        let room = face.room("Play", 0);
        assert!(room.advance > 30.0 && room.advance < 60.0, "{room:?}");
        assert!(room.y0 < -10 && room.y1 > 0, "P goes up and y goes down: {room:?}");
        let mut img = Img::blank(Mode::Rgba, 80, 40).unwrap();
        face.draw(&mut img, "Play", (4.0, 28.0), &[255, 0, 0, 255], None).unwrap();
        let [x0, y0, x1, y1] = img.bbox(true).unwrap().map(|v| v as i64);
        assert!(x0 >= 4 + room.x0 && x1 <= 5 + room.x1, "{x0}..{x1} in {room:?}");
        assert_eq!((y0, y1), (28 + room.y0, 28 + room.y1));
    }

    #[test]
    fn an_empty_line_takes_no_room_and_bad_input_says_so() {
        assert!(Face::load(b"not a font", 0, 12.0).is_err());
        let Some(face) = face() else { return };
        assert_eq!(face.room("", 0), Room { x0: 0, y0: 0, x1: 0, y1: 0, advance: 0.0 });
        assert!(face.origin(&face.room("A", 0), "zz").is_err());
        assert!(Face::load(&[], 0, 0.0).is_err());
    }

    #[test]
    fn a_stroke_goes_all_the_way_round() {
        let Some(face) = face() else { return };
        let (plain, wide) = (face.room("I", 0), face.room("I", 3));
        assert_eq!((wide.x0, wide.y0, wide.y1), (plain.x0 - 3, plain.y0 - 3, plain.y1 + 3));
    }
}
