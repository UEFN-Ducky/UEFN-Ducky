//! A picture in memory: its mode, its size and its interleaved bytes.

pub type Res<T> = Result<T, String>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Black and white, one byte (0 or 255) per pixel.
    One,
    L,
    La,
    Rgb,
    Rgba,
    Hsv,
}

impl Mode {
    pub fn parse(name: &str) -> Res<Mode> {
        Ok(match name {
            "1" => Mode::One,
            "L" => Mode::L,
            "LA" => Mode::La,
            "RGB" => Mode::Rgb,
            "RGBA" => Mode::Rgba,
            "HSV" => Mode::Hsv,
            other => return Err(format!("picture mode {other:?} is not supported (1, L, LA, RGB, RGBA and HSV are)")),
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::One => "1",
            Mode::L => "L",
            Mode::La => "LA",
            Mode::Rgb => "RGB",
            Mode::Rgba => "RGBA",
            Mode::Hsv => "HSV",
        }
    }

    pub fn bands(self) -> usize {
        match self {
            Mode::One | Mode::L => 1,
            Mode::La => 2,
            Mode::Rgb | Mode::Hsv => 3,
            Mode::Rgba => 4,
        }
    }

    pub fn has_alpha(self) -> bool {
        matches!(self, Mode::La | Mode::Rgba)
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct Img {
    pub mode: Mode,
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

/// Both sides and the bytes: a 32-bit pixel buffer of this many bytes is 16k x 16k.
const MAX_BYTES: usize = 1 << 30;

pub fn byte_count(mode: Mode, w: usize, h: usize) -> Res<usize> {
    w.checked_mul(h)
        .and_then(|n| n.checked_mul(mode.bands()))
        .filter(|n| *n <= MAX_BYTES)
        .ok_or_else(|| format!("a {w} x {h} picture is too big"))
}

/// `a * b / 255`, rounded.
#[inline]
pub fn mul255(a: u32, b: u32) -> u32 {
    div255(a * b)
}

/// `v / 255`, rounded.
#[inline]
pub fn div255(v: u32) -> u32 {
    let t = v + 128;
    ((t >> 8) + t) >> 8
}

/// `under` with `over` on top, `mask` of 255 parts.
#[inline]
pub fn mix(mask: u8, under: u8, over: u8) -> u8 {
    div255(under as u32 * (255 - mask as u32) + over as u32 * mask as u32) as u8
}

#[inline]
pub fn luma(r: u8, g: u8, b: u8) -> u8 {
    ((r as u32 * 19595 + g as u32 * 38470 + b as u32 * 7471 + 0x8000) >> 16) as u8
}

fn rgb_to_hsv(r: u8, g: u8, b: u8) -> [u8; 3] {
    let (max, min) = (r.max(g).max(b), r.min(g).min(b));
    if max == min {
        return [0, 0, max];
    }
    let span = (max - min) as f32;
    let part = |c: u8| ((max - c) as f32 / span) as f64;
    let h = if r == max {
        part(b) - part(g)
    } else if g == max {
        2.0 + part(r) - part(b)
    } else {
        4.0 + part(g) - part(r)
    };
    // Stored as f32 on the way, like Pillow's: it decides which side of a whole number they fall.
    let h = ((h as f32) as f64 / 6.0 + 1.0).fract() as f32;
    [(h as f64 * 255.0) as u8, ((span / max as f32) as f64 * 255.0) as u8, max]
}

fn hsv_to_rgb(h: u8, s: u8, v: u8) -> [u8; 3] {
    if s == 0 {
        return [v, v, v];
    }
    let turn = h as f64 * 6.0 / 255.0;
    let (sector, f) = (turn.floor(), (turn - turn.floor()) as f32 as f64);
    let (fs, fv) = ((s as f64 / 255.0) as f32 as f64, v as f64);
    let to = |x: f64| x.round().clamp(0.0, 255.0) as u8;
    let (p, q, t) = (to(fv * (1.0 - fs)), to(fv * (1.0 - fs * f)), to(fv * (1.0 - fs * (1.0 - f))));
    match sector as u32 % 6 {
        0 => [v, t, p],
        1 => [q, v, p],
        2 => [p, v, t],
        3 => [p, q, v],
        4 => [t, p, v],
        _ => [v, p, q],
    }
}

impl Img {
    pub fn blank(mode: Mode, w: usize, h: usize) -> Res<Img> {
        Ok(Img { mode, w, h, data: vec![0; byte_count(mode, w, h)?] })
    }

    pub fn filled(mode: Mode, w: usize, h: usize, ink: &[u8]) -> Res<Img> {
        if ink.len() != mode.bands() {
            return Err(format!("a {} color needs {} values, not {}", mode.name(), mode.bands(), ink.len()));
        }
        let n = byte_count(mode, w, h)?;
        let data = if ink.iter().all(|v| *v == ink[0]) { vec![ink[0]; n] } else { ink.repeat(w * h) };
        Ok(Img { mode, w, h, data })
    }

    pub fn from_bytes(mode: Mode, w: usize, h: usize, data: Vec<u8>) -> Res<Img> {
        if data.len() != byte_count(mode, w, h)? {
            return Err(format!("a {w} x {h} {} picture is {} bytes, not {}", mode.name(), w * h * mode.bands(), data.len()));
        }
        Ok(Img { mode, w, h, data })
    }

    #[inline]
    pub fn bands(&self) -> usize {
        self.mode.bands()
    }

    #[inline]
    pub fn at(&self, x: usize, y: usize) -> usize {
        (y * self.w + x) * self.bands()
    }

    pub fn row(&self, y: usize) -> &[u8] {
        let stride = self.w * self.bands();
        &self.data[y * stride..(y + 1) * stride]
    }

    /// One band as an L picture.
    pub fn band(&self, index: usize) -> Res<Img> {
        if index >= self.bands() {
            return Err(format!("a {} picture has no band {index}", self.mode.name()));
        }
        let data = self.data.iter().skip(index).step_by(self.bands()).copied().collect();
        Ok(Img { mode: if self.mode == Mode::One { Mode::One } else { Mode::L }, w: self.w, h: self.h, data })
    }

    pub fn merge(mode: Mode, bands: &[&Img]) -> Res<Img> {
        let first = bands.first().ok_or("merge needs pictures")?;
        if bands.len() != mode.bands() {
            return Err(format!("wrong number of bands: {} needs {}", mode.name(), mode.bands()));
        }
        if bands.iter().any(|b| b.bands() != 1) {
            return Err("mode mismatch: every band must be an L picture".into());
        }
        if bands.iter().any(|b| (b.w, b.h) != (first.w, first.h)) {
            return Err("size mismatch: every band must have the same size".into());
        }
        let mut out = Img::blank(mode, first.w, first.h)?;
        let n = bands.len();
        for (i, band) in bands.iter().enumerate() {
            for (to, from) in out.data.iter_mut().skip(i).step_by(n).zip(&band.data) {
                *to = *from;
            }
        }
        Ok(out)
    }

    /// Alpha as an L picture: solid when there is none.
    pub fn alpha(&self) -> Img {
        match self.mode {
            Mode::La => self.band(1),
            Mode::Rgba => self.band(3),
            _ => Img::filled(Mode::L, self.w, self.h, &[255]),
        }
        .expect("a picture's own size and bands")
    }

    pub fn convert(&self, mode: Mode) -> Img {
        if mode == self.mode {
            return self.clone();
        }
        let mut data = Vec::with_capacity(self.w * self.h * mode.bands());
        for p in self.data.chunks_exact(self.bands()) {
            // Every pixel as RGBA first; grey stays exact because r = g = b.
            let grey = matches!(self.mode, Mode::One | Mode::L | Mode::La);
            let [r, g, b, a] = match self.mode {
                Mode::One | Mode::L => [p[0], p[0], p[0], 255],
                Mode::La => [p[0], p[0], p[0], p[1]],
                Mode::Rgb => [p[0], p[1], p[2], 255],
                Mode::Rgba => [p[0], p[1], p[2], p[3]],
                Mode::Hsv => {
                    let c = hsv_to_rgb(p[0], p[1], p[2]);
                    [c[0], c[1], c[2], 255]
                }
            };
            let l = if grey { r } else { luma(r, g, b) };
            match mode {
                // ponytail: a plain threshold, where Pillow dithers; add dithering when a caller needs it.
                Mode::One => data.push(if l >= 128 { 255 } else { 0 }),
                Mode::L => data.push(l),
                Mode::La => data.extend([l, a]),
                Mode::Rgb => data.extend([r, g, b]),
                Mode::Rgba => data.extend([r, g, b, a]),
                Mode::Hsv => data.extend(rgb_to_hsv(r, g, b)),
            }
        }
        Img { mode, w: self.w, h: self.h, data }
    }

    /// Colors multiplied by alpha, so resampling doesn't bleed hidden colors in.
    pub fn premultiplied(&self) -> Img {
        let mut out = self.clone();
        if self.mode.has_alpha() {
            let n = self.bands();
            for p in out.data.chunks_exact_mut(n) {
                let a = p[n - 1] as u32;
                for c in &mut p[..n - 1] {
                    *c = mul255(*c as u32, a) as u8;
                }
            }
        }
        out
    }

    pub fn unpremultiplied(mut self) -> Img {
        if self.mode.has_alpha() {
            let n = self.bands();
            for p in self.data.chunks_exact_mut(n) {
                let a = p[n - 1] as u32;
                if a != 0 && a != 255 {
                    for c in &mut p[..n - 1] {
                        *c = (255 * *c as u32 / a).min(255) as u8;
                    }
                }
            }
        }
        self
    }

    /// `[x0, y0, x1, y1]`; what lies outside the picture comes back as zeros.
    pub fn crop(&self, [x0, y0, x1, y1]: [i64; 4]) -> Res<Img> {
        if x1 < x0 || y1 < y0 {
            return Err("the crop box ends before it starts".into());
        }
        let mut out = Img::blank(self.mode, (x1 - x0) as usize, (y1 - y0) as usize)?;
        out.put(self, -x0, -y0);
        Ok(out)
    }

    /// Copy `src` (same mode) in with its top left corner at `x`, `y`, clipped.
    pub fn put(&mut self, src: &Img, x: i64, y: i64) {
        let n = self.bands();
        let (from, to) = (x.max(0), (x + src.w as i64).min(self.w as i64));
        if from >= to {
            return;
        }
        for sy in 0..src.h as i64 {
            let ty = y + sy;
            if ty < 0 || ty >= self.h as i64 {
                continue;
            }
            let (a, b) = (self.at(from as usize, ty as usize), (to - from) as usize * n);
            let s = src.at((from - x) as usize, sy as usize);
            self.data[a..a + b].copy_from_slice(&src.data[s..s + b]);
        }
    }

    /// The box around everything that isn't zero (around what isn't see-through, when
    /// `alpha_only` and the picture has alpha).
    pub fn bbox(&self, alpha_only: bool) -> Option<[usize; 4]> {
        let n = self.bands();
        let from = if alpha_only && self.mode.has_alpha() { n - 1 } else { 0 };
        let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0, 0);
        for y in 0..self.h {
            let row = self.row(y);
            let hit = |p: &[u8]| p[from..].iter().any(|v| *v != 0);
            let Some(first) = row.chunks_exact(n).position(hit) else { continue };
            let last = row.chunks_exact(n).rposition(hit).unwrap_or(first);
            x0 = x0.min(first);
            x1 = x1.max(last + 1);
            y0 = y0.min(y);
            y1 = y + 1;
        }
        (x1 > 0).then_some([x0, y0, x1, y1])
    }

    /// 256 counts per band; `mask` counts only where it isn't zero.
    pub fn histogram(&self, mask: Option<&Img>) -> Res<Vec<u64>> {
        let n = self.bands();
        let mut out = vec![0u64; 256 * n];
        if let Some(m) = mask {
            if (m.w, m.h) != (self.w, self.h) || m.bands() != 1 {
                return Err("the mask must be an L picture of the same size".into());
            }
        }
        for (i, p) in self.data.chunks_exact(n).enumerate() {
            if mask.is_some_and(|m| m.data[i] == 0) {
                continue;
            }
            for (b, v) in p.iter().enumerate() {
                out[b * 256 + *v as usize] += 1;
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grey_and_hsv_match_what_plugins_saved_before() {
        let red = Img::filled(Mode::Rgb, 1, 1, &[200, 100, 50]).unwrap();
        assert_eq!(red.convert(Mode::L).data, [124]);
        assert_eq!(red.convert(Mode::Hsv).data, [14, 191, 200]);
        let white = Img::filled(Mode::Rgb, 1, 1, &[9, 9, 9]).unwrap();
        assert_eq!(white.convert(Mode::Hsv).convert(Mode::Rgb).data, [9, 9, 9]);
    }

    #[test]
    fn crop_past_the_edge_is_empty_there() {
        let img = Img::filled(Mode::L, 2, 2, &[7]).unwrap();
        assert_eq!(img.crop([-1, 0, 1, 1]).unwrap().data, [0, 7]);
        assert_eq!(img.crop([1, 1, 3, 3]).unwrap().data, [7, 0, 0, 0]);
        assert!(img.crop([2, 0, 1, 1]).is_err());
    }

    #[test]
    fn bbox_looks_at_alpha_only_when_asked() {
        let mut img = Img::filled(Mode::Rgba, 3, 3, &[9, 9, 9, 0]).unwrap();
        assert_eq!(img.bbox(true), None);
        assert_eq!(img.bbox(false), Some([0, 0, 3, 3]));
        let i = img.at(1, 2);
        img.data[i + 3] = 1;
        assert_eq!(img.bbox(true), Some([1, 2, 2, 3]));
    }
}
