//! New sizes and shapes: resampling, turning, affine / perspective / quad transforms.

use crate::img::{Img, Res};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Filter {
    Nearest,
    Lanczos,
    Bilinear,
    Bicubic,
    Box,
    Hamming,
}

impl Filter {
    /// Pillow's numbers for `Image.Resampling`.
    pub fn from_code(code: i64) -> Res<Filter> {
        Ok(match code {
            0 => Filter::Nearest,
            1 => Filter::Lanczos,
            2 => Filter::Bilinear,
            3 => Filter::Bicubic,
            4 => Filter::Box,
            5 => Filter::Hamming,
            other => return Err(format!("Unknown resampling filter ({other})")),
        })
    }

    fn support(self) -> f64 {
        match self {
            Filter::Nearest => 0.0,
            Filter::Box => 0.5,
            Filter::Bilinear | Filter::Hamming => 1.0,
            Filter::Bicubic => 2.0,
            Filter::Lanczos => 3.0,
        }
    }

    fn weight(self, x: f64) -> f64 {
        let sinc = |x: f64| if x == 0.0 { 1.0 } else { (x * std::f64::consts::PI).sin() / (x * std::f64::consts::PI) };
        match self {
            Filter::Nearest => 0.0,
            Filter::Box => f64::from(x > -0.5 && x <= 0.5),
            Filter::Bilinear => (1.0 - x.abs()).max(0.0),
            Filter::Hamming => match x.abs() {
                0.0 => 1.0,
                a if a >= 1.0 => 0.0,
                a => sinc(a) * (0.54 + 0.46 * (a * std::f64::consts::PI).cos()),
            },
            Filter::Bicubic => {
                const A: f64 = -0.5;
                let x = x.abs();
                if x < 1.0 {
                    ((A + 2.0) * x - (A + 3.0)) * x * x + 1.0
                } else if x < 2.0 {
                    (((x - 5.0) * x + 8.0) * x - 4.0) * A
                } else {
                    0.0
                }
            }
            Filter::Lanczos => {
                if (-3.0..3.0).contains(&x) {
                    sinc(x) * sinc(x / 3.0)
                } else {
                    0.0
                }
            }
        }
    }
}

const BITS: u32 = 22;

/// For each output pixel: the first input pixel and the whole-number weights from there on.
fn weights(size: usize, from: f64, to: f64, out: usize, filter: Filter) -> Vec<(usize, Vec<i32>)> {
    let scale = (to - from) / out as f64;
    let wide = scale.max(1.0);
    let (support, narrow) = (filter.support() * wide, 1.0 / wide);
    (0..out)
        .map(|i| {
            let center = from + (i as f64 + 0.5) * scale;
            let start = ((center - support + 0.5) as i64).max(0) as usize;
            let end = ((center + support + 0.5) as i64).clamp(start as i64, size as i64) as usize;
            let raw: Vec<f64> = (start..end).map(|x| filter.weight((x as f64 - center + 0.5) * narrow)).collect();
            let sum: f64 = raw.iter().sum();
            let whole = |w: f64| {
                let v = if sum != 0.0 { w / sum } else { w } * (1u32 << BITS) as f64;
                (if v < 0.0 { v - 0.5 } else { v + 0.5 }) as i32
            };
            (start, raw.into_iter().map(whole).collect())
        })
        .collect()
}

#[inline]
fn clip(v: i64) -> u8 {
    (v >> BITS).clamp(0, 255) as u8
}

/// The `[x0, y0, x1, y1]` part of the picture at a new size.
pub fn resize(img: &Img, w: usize, h: usize, filter: Filter, [x0, y0, x1, y1]: [f64; 4]) -> Res<Img> {
    if w == 0 || h == 0 {
        return Err("height and width must be > 0".into());
    }
    if x0 < 0.0 || y0 < 0.0 || x1 > img.w as f64 || y1 > img.h as f64 || x1 <= x0 || y1 <= y0 {
        return Err("Box can't exceed original image size and can't be empty".into());
    }
    let n = img.bands();
    if filter == Filter::Nearest {
        let mut out = Img::blank(img.mode, w, h)?;
        let pick = |i: usize, from: f64, span: f64, out: usize, size: usize| {
            ((from + (i as f64 + 0.5) * span / out as f64) as usize).min(size - 1)
        };
        let xs: Vec<usize> = (0..w).map(|x| pick(x, x0, x1 - x0, w, img.w) * n).collect();
        for (y, row) in out.data.chunks_exact_mut(w * n).enumerate() {
            let from = img.row(pick(y, y0, y1 - y0, h, img.h));
            for (d, x) in row.chunks_exact_mut(n).zip(&xs) {
                d.copy_from_slice(&from[*x..x + n]);
            }
        }
        return Ok(out);
    }
    if img.mode.has_alpha() {
        return Ok(sample(&img.premultiplied(), w, h, filter, [x0, y0, x1, y1])?.unpremultiplied());
    }
    sample(img, w, h, filter, [x0, y0, x1, y1])
}

fn sample(img: &Img, w: usize, h: usize, filter: Filter, [x0, y0, x1, y1]: [f64; 4]) -> Res<Img> {
    if w > img.w && h < img.h {
        // Wider and shorter: the height first, so the widening has fewer rows to do.
        let short = sample(img, img.w, h, filter, [0.0, y0, img.w as f64, y1])?;
        return sample(&short, w, h, filter, [x0, 0.0, x1, h as f64]);
    }
    let n = img.bands();
    let across = (w != img.w || x0 != 0.0 || x1 != w as f64).then(|| weights(img.w, x0, x1, w, filter));
    let down = (h != img.h || y0 != 0.0 || y1 != h as f64).then(|| weights(img.h, y0, y1, h, filter));
    let half = 1i64 << (BITS - 1);
    let mut mid = std::borrow::Cow::Borrowed(img);
    if let Some(across) = across {
        let mut out = Img::blank(img.mode, w, img.h)?;
        for (y, row) in out.data.chunks_exact_mut(w * n).enumerate() {
            let from = img.row(y);
            for (d, (start, ks)) in row.chunks_exact_mut(n).zip(&across) {
                let mut acc = [half; 4];
                for (p, k) in from[start * n..].chunks_exact(n).zip(ks) {
                    for (a, v) in acc.iter_mut().zip(p) {
                        *a += *v as i64 * *k as i64;
                    }
                }
                d.iter_mut().zip(acc).for_each(|(d, a)| *d = clip(a));
            }
        }
        mid = std::borrow::Cow::Owned(out);
    }
    if let Some(down) = down {
        let stride = w * n;
        let mut out = Img::blank(img.mode, w, h)?;
        let mut acc = vec![0i64; stride];
        for (row, (start, ks)) in out.data.chunks_exact_mut(stride).zip(&down) {
            acc.fill(half);
            for (i, k) in ks.iter().enumerate() {
                for (a, v) in acc.iter_mut().zip(mid.row(start + i)) {
                    *a += *v as i64 * *k as i64;
                }
            }
            row.iter_mut().zip(&acc).for_each(|(d, a)| *d = clip(*a));
        }
        return Ok(out);
    }
    Ok(mid.into_owned())
}

/// Pillow's numbers for `Image.Transpose`.
pub fn transpose(img: &Img, how: i64) -> Res<Img> {
    let (w, h, n) = (img.w, img.h, img.bands());
    let swap = matches!(how, 2 | 4 | 5 | 6);
    let mut out = Img::blank(img.mode, if swap { h } else { w }, if swap { w } else { h })?;
    let from = |x: usize, y: usize| match how {
        0 => (w - 1 - x, y),             // left <-> right
        1 => (x, h - 1 - y),             // top <-> bottom
        2 => (w - 1 - y, x),             // 90 degrees, counter-clockwise
        3 => (w - 1 - x, h - 1 - y),     // 180
        4 => (y, h - 1 - x),             // 270
        5 => (y, x),                     // transpose
        _ => (w - 1 - y, h - 1 - x),     // transverse
    };
    if !(0..=6).contains(&how) {
        return Err(format!("no transpose method {how}"));
    }
    for y in 0..out.h {
        for x in 0..out.w {
            let (sx, sy) = from(x, y);
            let (d, s) = (out.at(x, y), img.at(sx, sy));
            out.data[d..d + n].copy_from_slice(&img.data[s..s + n]);
        }
    }
    Ok(out)
}

/// How an output pixel's middle maps back onto the source.
#[derive(Clone, Copy, Debug)]
pub enum Map {
    Affine([f64; 6]),
    Perspective([f64; 8]),
    Quad([f64; 8]),
}

impl Map {
    #[inline]
    fn back(&self, x: f64, y: f64) -> (f64, f64) {
        match self {
            Map::Affine(a) => (a[0] * x + a[1] * y + a[2], a[3] * x + a[4] * y + a[5]),
            Map::Perspective(a) => {
                let d = a[6] * x + a[7] * y + 1.0;
                ((a[0] * x + a[1] * y + a[2]) / d, (a[3] * x + a[4] * y + a[5]) / d)
            }
            Map::Quad(a) => (a[0] + a[1] * x + a[2] * y + a[3] * x * y, a[4] + a[5] * x + a[6] * y + a[7] * x * y),
        }
    }
}

/// The source at `x`, `y`, or nothing outside it.
#[inline]
fn read<const N: usize>(img: &Img, filter: Filter, x: f64, y: f64, out: &mut [u8]) {
    let (w, h) = (img.w as i64, img.h as i64);
    if !(x >= 0.0 && x < w as f64 && y >= 0.0 && y < h as f64) {
        return;
    }
    let at = |x: i64, y: i64| (y.clamp(0, h - 1) * w + x.clamp(0, w - 1)) as usize * N;
    let pixel = |i: usize| -> [f64; N] {
        let p = &img.data[i..i + N];
        std::array::from_fn(|b| p[b] as f64)
    };
    if filter == Filter::Nearest {
        let i = at(x as i64, y as i64);
        return out.copy_from_slice(&img.data[i..i + N]);
    }
    let (x, y) = (x - 0.5, y - 0.5);
    let (fx, fy) = (x.floor(), y.floor());
    let (dx, dy) = (x - fx, y - fy);
    let (x, y) = (fx as i64, fy as i64);
    let cut = |v: f64| v.clamp(0.0, 255.0) as u8;
    if filter == Filter::Bicubic {
        let cube = |v: [f64; 4], d: f64| {
            let p2 = v[2] - v[0];
            let p3 = 2.0 * (v[0] - v[1]) + v[2] - v[3];
            let p4 = -v[0] + v[1] - v[2] + v[3];
            v[1] + d * (p2 + d * (p3 + d * p4))
        };
        let lines = [-1, 0, 1, 2].map(|row| {
            let p = [-1, 0, 1, 2].map(|c| pixel(at(x + c, y + row)));
            let line: [f64; N] = std::array::from_fn(|b| cube([p[0][b], p[1][b], p[2][b], p[3][b]], dx));
            line
        });
        for (b, o) in out.iter_mut().enumerate() {
            *o = cut(cube([lines[0][b], lines[1][b], lines[2][b], lines[3][b]], dy));
        }
        return;
    }
    let [a, b, c, d] = [at(x, y), at(x + 1, y), at(x, y + 1), at(x + 1, y + 1)].map(pixel);
    for (i, o) in out.iter_mut().enumerate() {
        let (top, low) = (a[i] + (b[i] - a[i]) * dx, c[i] + (d[i] - c[i]) * dx);
        *o = cut(top + (low - top) * dy);
    }
}

fn map_box<const N: usize>(img: &Img, out: &mut Img, [x0, y0, x1, y1]: [i64; 4], map: &Map, filter: Filter) {
    for y in y0.max(0)..y1.min(out.h as i64) {
        for x in x0.max(0)..x1.min(out.w as i64) {
            let (sx, sy) = map.back((x - x0) as f64 + 0.5, (y - y0) as f64 + 0.5);
            let i = out.at(x as usize, y as usize);
            read::<N>(img, filter, sx, sy, &mut out.data[i..i + N]);
        }
    }
}

/// Fill `out`'s `boxes` from `img`, each through its own map. Pixels that map outside the
/// source keep what `out` holds.
pub fn transform(img: &Img, mut out: Img, boxes: &[([i64; 4], Map)], filter: Filter) -> Res<Img> {
    if out.mode != img.mode {
        return Err("mode mismatch".into());
    }
    if matches!(filter, Filter::Lanczos | Filter::Box | Filter::Hamming) {
        return Err("a transform takes NEAREST, BILINEAR or BICUBIC".into());
    }
    let soft = img.mode.has_alpha() && filter != Filter::Nearest;
    let source = if soft { std::borrow::Cow::Owned(img.premultiplied()) } else { std::borrow::Cow::Borrowed(img) };
    if soft {
        out = out.premultiplied();
    }
    for (part, map) in boxes {
        match img.bands() {
            1 => map_box::<1>(&source, &mut out, *part, map, filter),
            2 => map_box::<2>(&source, &mut out, *part, map, filter),
            3 => map_box::<3>(&source, &mut out, *part, map, filter),
            _ => map_box::<4>(&source, &mut out, *part, map, filter),
        }
    }
    Ok(if soft { out.unpremultiplied() } else { out })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::img::Mode;

    fn grey(w: usize, h: usize, data: &[u8]) -> Img {
        Img::from_bytes(Mode::L, w, h, data.to_vec()).unwrap()
    }

    fn whole(img: &Img) -> [f64; 4] {
        [0.0, 0.0, img.w as f64, img.h as f64]
    }

    #[test]
    fn half_the_size_averages() {
        let img = grey(4, 1, &[0, 100, 200, 100]);
        assert_eq!(resize(&img, 2, 1, Filter::Box, whole(&img)).unwrap().data, [50, 150]);
        assert_eq!(resize(&img, 4, 1, Filter::Lanczos, whole(&img)).unwrap(), img);
        assert_eq!(resize(&img, 2, 1, Filter::Nearest, whole(&img)).unwrap().data, [100, 100]);
        assert!(resize(&img, 0, 1, Filter::Box, whole(&img)).is_err());
    }

    #[test]
    fn hidden_colors_stay_hidden() {
        let img = Img::from_bytes(Mode::Rgba, 2, 1, vec![255, 0, 0, 255, 0, 255, 0, 0]).unwrap();
        assert_eq!(resize(&img, 1, 1, Filter::Box, whole(&img)).unwrap().data, [255, 0, 0, 128]);
    }

    #[test]
    fn quarter_turns() {
        let img = grey(2, 1, &[1, 2]);
        let left = transpose(&img, 2).unwrap();
        assert_eq!((left.w, left.h, left.data.clone()), (1, 2, vec![2, 1]));
        assert_eq!(transpose(&left, 4).unwrap(), img);
        assert_eq!(transpose(&img, 3).unwrap().data, [2, 1]);
    }

    #[test]
    fn a_shift_leaves_the_fill_behind() {
        let img = grey(3, 1, &[10, 20, 30]);
        let fill = Img::filled(Mode::L, 3, 1, &[7]).unwrap();
        let moved = transform(&img, fill, &[([0, 0, 3, 1], Map::Affine([1.0, 0.0, -1.0, 0.0, 1.0, 0.0]))], Filter::Bilinear).unwrap();
        assert_eq!(moved.data, [7, 10, 20]);
    }
}
