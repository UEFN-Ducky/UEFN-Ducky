//! Putting pictures together: paste, composite, blend, channel arithmetic, lookup tables.

use crate::img::{mix, Img, Mode, Res};

/// Where `mask` lets it through, put `src` (a picture or one color) on `dst` at `x`, `y`.
pub enum Source<'a> {
    Picture(&'a Img),
    Ink(&'a [u8]),
}

pub fn paste(dst: &mut Img, src: Source, [x, y]: [i64; 2], [w, h]: [i64; 2], mask: Option<&Img>) -> Res<()> {
    let n = dst.bands();
    match &src {
        Source::Picture(p) if p.mode != dst.mode => return Err(format!("mode mismatch: {} on {}", p.mode.name(), dst.mode.name())),
        Source::Picture(p) if (p.w as i64, p.h as i64) != (w, h) => return Err("images do not match".into()),
        Source::Ink(ink) if ink.len() != n => return Err(format!("a {} color needs {n} values", dst.mode.name())),
        _ => {}
    }
    if mask.is_some_and(|m| (m.w as i64, m.h as i64) != (w, h)) {
        return Err("images do not match".into());
    }
    let mask_at = mask.map(|m| (m, m.bands(), m.bands() - 1));
    let (x0, x1) = (x.max(0), (x + w).min(dst.w as i64));
    for ty in y.max(0)..(y + h).min(dst.h as i64) {
        let sy = (ty - y) as usize;
        for tx in x0..x1 {
            let sx = (tx - x) as usize;
            let t = dst.at(tx as usize, ty as usize);
            let from = match &src {
                Source::Picture(p) => &p.data[p.at(sx, sy)..][..n],
                Source::Ink(ink) => ink,
            };
            let to = &mut dst.data[t..t + n];
            match mask_at.map(|(m, step, a)| m.data[(sy * m.w + sx) * step + a]) {
                None | Some(255) => to.copy_from_slice(from),
                Some(0) => {}
                Some(cover) => to.iter_mut().zip(from).for_each(|(d, s)| *d = mix(cover, *d, *s)),
            }
        }
    }
    Ok(())
}

/// `over` on `under`, both RGBA, by their own alpha.
pub fn alpha_composite(under: &Img, over: &Img) -> Res<Img> {
    if under.mode != over.mode || !under.mode.has_alpha() {
        return Err("image has wrong mode: both must be RGBA (or both LA)".into());
    }
    if (under.w, under.h) != (over.w, over.h) {
        return Err("images do not match".into());
    }
    let n = under.bands();
    let mut out = under.clone();
    let round = |v: u32| ((v >> 8) + v) >> 8;
    for (d, s) in out.data.chunks_exact_mut(n).zip(over.data.chunks_exact(n)) {
        let (sa, da) = (s[n - 1] as u32, d[n - 1] as u32);
        if sa == 0 {
            continue;
        }
        let whole = sa * 255 + da * (255 - sa);
        let k1 = sa * 255 * 255 * 128 / whole;
        let k2 = 255 * 128 - k1;
        for i in 0..n - 1 {
            d[i] = (round(s[i] as u32 * k1 + d[i] as u32 * k2 + (0x80 << 7)) >> 7) as u8;
        }
        d[n - 1] = round(whole + 0x80) as u8;
    }
    Ok(out)
}

fn same<'a>(a: &'a Img, b: &'a Img) -> Res<()> {
    if a.mode != b.mode {
        return Err(format!("mode mismatch: {} and {}", a.mode.name(), b.mode.name()));
    }
    Ok(())
}

pub fn blend(a: &Img, b: &Img, part: f32) -> Res<Img> {
    same(a, b)?;
    if (a.w, a.h) != (b.w, b.h) {
        return Err("images do not match".into());
    }
    let mut out = a.clone();
    for (d, s) in out.data.iter_mut().zip(&b.data) {
        *d = (*d as f32 + part * (*s as f32 - *d as f32)).clamp(0.0, 255.0) as u8;
    }
    Ok(out)
}

/// ImageChops: both cut to the smaller size, band by band.
pub fn chop(name: &str, a: &Img, b: &Img, scale: f32, offset: f32) -> Res<Img> {
    same(a, b)?;
    let f: fn(i32, i32) -> i32 = match name {
        "multiply" => |a, b| a * b / 255,
        "screen" => |a, b| 255 - (255 - a) * (255 - b) / 255,
        "lighter" => |a, b| a.max(b),
        "darker" => |a, b| a.min(b),
        "difference" => |a, b| (a - b).abs(),
        "add_modulo" => |a, b| (a + b) & 255,
        "subtract_modulo" => |a, b| (a - b) & 255,
        "soft_light" => |a, b| (255 - a) * (a * b) / 65536 + a * (255 - (255 - a) * (255 - b) / 255) / 255,
        "hard_light" => |a, b| if b < 128 { a * b / 127 } else { 255 - (255 - b) * (255 - a) / 127 },
        "overlay" => |a, b| if a < 128 { a * b / 127 } else { 255 - (255 - a) * (255 - b) / 127 },
        "logical_and" => |a, b| if a != 0 && b != 0 { 255 } else { 0 },
        "logical_or" => |a, b| if a != 0 || b != 0 { 255 } else { 0 },
        "logical_xor" => |a, b| if (a != 0) != (b != 0) { 255 } else { 0 },
        "add" | "subtract" => |_, _| 0,
        other => return Err(format!("no channel operation {other:?}")),
    };
    let mut out = Img::blank(a.mode, a.w.min(b.w), a.h.min(b.h))?;
    let stride = out.w * out.bands();
    let sign = if name == "subtract" { -1.0 } else { 1.0 };
    let sum = name == "add" || name == "subtract";
    for y in 0..out.h {
        let (ra, rb) = (&a.row(y)[..stride], &b.row(y)[..stride]);
        for (i, d) in out.data[y * stride..(y + 1) * stride].iter_mut().enumerate() {
            let (va, vb) = (ra[i] as i32, rb[i] as i32);
            *d = if sum {
                ((va as f32 + sign * vb as f32) / scale + offset) as i32
            } else {
                f(va, vb)
            }
            .clamp(0, 255) as u8;
        }
    }
    Ok(out)
}

pub fn invert(a: &Img) -> Img {
    Img { data: a.data.iter().map(|v| 255 - v).collect(), ..*a }
}

/// Everything moved by `dx`, `dy`, coming back in on the other side.
pub fn roll(a: &Img, dx: i64, dy: i64) -> Res<Img> {
    let mut out = Img::blank(a.mode, a.w, a.h)?;
    if a.data.is_empty() {
        return Ok(out);
    }
    let (w, h) = (a.w as i64, a.h as i64);
    let (dx, dy) = (dx.rem_euclid(w), dy.rem_euclid(h));
    for (x, y) in [(dx, dy), (dx - w, dy), (dx, dy - h), (dx - w, dy - h)] {
        out.put(a, x, y);
    }
    Ok(out)
}

/// Every value through its band's 256-entry table (one table serves all bands).
pub fn point(a: &Img, table: &[u8]) -> Res<Img> {
    let n = a.bands();
    if table.len() != 256 && table.len() != 256 * n {
        return Err(format!("wrong number of lut entries: {} for {}", table.len(), a.mode.name()));
    }
    let mut out = a.clone();
    let per_band = table.len() / 256;
    for (i, v) in out.data.iter_mut().enumerate() {
        *v = table[(i % n % per_band) * 256 + *v as usize];
    }
    Ok(out)
}

/// The colors and how often each is there, or None past `most`.
pub fn colors(a: &Img, most: usize) -> Option<Vec<(u32, Vec<u8>)>> {
    let mut seen: std::collections::HashMap<&[u8], u32> = std::collections::HashMap::new();
    for p in a.data.chunks_exact(a.bands()) {
        *seen.entry(p).or_insert(0) += 1;
        if seen.len() > most {
            return None;
        }
    }
    let mut out: Vec<_> = seen.into_iter().map(|(p, n)| (n, p.to_vec())).collect();
    out.sort();
    Some(out)
}

/// At most `most` colors, picked to suit the picture. The pixels stay full color.
pub fn quantize(a: &Img, most: usize) -> Res<Img> {
    let rgba = a.convert(Mode::Rgba);
    let most = most.clamp(2, 256);
    if colors(&rgba, most).is_some() {
        return Ok(a.clone());
    }
    let net = color_quant::NeuQuant::new(10, most.max(64), &rgba.data);
    let mut out = rgba;
    for p in out.data.as_chunks_mut::<4>().0 {
        net.map_pixel(p);
    }
    Ok(out.convert(a.mode))
}

/// xorshift64*: noise needs no secrets, only no pattern.
struct Dice(u64);

impl Dice {
    fn unit(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Grey noise around 128, `sigma` wide.
pub fn noise(w: usize, h: usize, sigma: f64, seed: u64) -> Res<Img> {
    let mut out = Img::blank(Mode::L, w, h)?;
    let mut dice = Dice(seed | 1);
    for pair in out.data.chunks_mut(2) {
        let (u, v) = (dice.unit().max(1e-300), dice.unit());
        let r = (-2.0 * u.ln()).sqrt() * sigma;
        let turn = std::f64::consts::TAU * v;
        for (d, n) in pair.iter_mut().zip([r * turn.cos(), r * turn.sin()]) {
            *d = (128.0 + n).clamp(0.0, 255.0) as u8;
        }
    }
    Ok(out)
}

pub fn linear_gradient() -> Res<Img> {
    Img::from_bytes(Mode::L, 256, 256, (0..=255u8).flat_map(|y| [y; 256]).collect())
}

pub fn radial_gradient() -> Res<Img> {
    let at = |x: i32, y: i32| ((((x - 128).pow(2) + (y - 128).pow(2)) as f64 * 2.0).sqrt() as i32).min(255) as u8;
    Img::from_bytes(Mode::L, 256, 256, (0..256).flat_map(|y| (0..256).map(move |x| at(x, y))).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(mode: Mode, ink: &[u8]) -> Img {
        Img::filled(mode, 1, 1, ink).unwrap()
    }

    #[test]
    fn half_red_over_solid_blue() {
        let out = alpha_composite(&px(Mode::Rgba, &[0, 0, 255, 255]), &px(Mode::Rgba, &[255, 0, 0, 128])).unwrap();
        assert_eq!(out.data, [128, 0, 127, 255]);
        let clear = alpha_composite(&px(Mode::Rgba, &[1, 2, 3, 0]), &px(Mode::Rgba, &[4, 5, 6, 0])).unwrap();
        assert_eq!(clear.data, [1, 2, 3, 0]);
    }

    #[test]
    fn a_paste_past_the_edge_is_clipped() {
        let mut img = Img::filled(Mode::L, 3, 1, &[0]).unwrap();
        let bar = Img::filled(Mode::L, 3, 1, &[9]).unwrap();
        paste(&mut img, Source::Picture(&bar), [2, 0], [3, 1], None).unwrap();
        assert_eq!(img.data, [0, 0, 9]);
        let half = Img::filled(Mode::L, 3, 1, &[128]).unwrap();
        paste(&mut img, Source::Ink(&[255]), [-2, 0], [3, 1], Some(&half)).unwrap();
        assert_eq!(img.data, [128, 0, 9]);
    }

    #[test]
    fn a_roll_comes_back_in() {
        let img = Img::from_bytes(Mode::L, 3, 1, vec![1, 2, 3]).unwrap();
        assert_eq!(roll(&img, 1, 0).unwrap().data, [3, 1, 2]);
        assert_eq!(roll(&img, -1, 5).unwrap().data, [2, 3, 1]);
    }

    #[test]
    fn sums_scale_then_shift() {
        let (a, b) = (px(Mode::L, &[200]), px(Mode::L, &[100]));
        assert_eq!(chop("add", &a, &b, 1.0, 0.0).unwrap().data, [255]);
        assert_eq!(chop("add", &a, &b, 2.0, 0.0).unwrap().data, [150]);
        assert_eq!(chop("subtract", &b, &a, 1.0, 128.0).unwrap().data, [28]);
        assert!(chop("add", &a, &px(Mode::Rgb, &[1, 2, 3]), 1.0, 0.0).is_err());
    }
}
