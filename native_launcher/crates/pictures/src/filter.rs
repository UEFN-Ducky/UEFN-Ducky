//! Blur, sharpen, small kernels, and the darkest / middle / brightest of a neighbourhood.

use crate::img::{Img, Res};

/// The box radius that, three times over, comes out as a Gaussian of `sigma`.
fn box_radius(sigma: f64, passes: f64) -> f64 {
    let s2 = sigma * sigma / passes;
    let l = (((12.0 * s2 + 1.0).sqrt() - 1.0) / 2.0).floor();
    let a = (2.0 * l + 1.0) * (l * (l + 1.0) - 3.0 * s2) / (6.0 * (s2 - (l + 1.0) * (l + 1.0)));
    l + a
}

/// `passes` running averages over a line of `N`-band pixels; the edges repeat. `wide` is the
/// line with room for the repeats, kept between lines.
fn blur_line<const N: usize>(line: &mut [u8], wide: &mut Vec<[u8; N]>, radius: f64, passes: usize) {
    let r = radius as usize;
    // In f32, as Pillow counts it: at a radius of 0.25 the last bit shows.
    let ww = ((1u32 << 24) as f32 / (radius as f32 * 2.0 + 1.0)) as u32;
    let fw = ((1u32 << 24) - (r as u32 * 2 + 1) * ww) / 2;
    for _ in 0..passes {
        let pixels = line.chunks_exact(N).map(|p| std::array::from_fn(|b| p[b]));
        let (first, last) = (std::array::from_fn(|b| line[b]), std::array::from_fn(|b| line[line.len() - N + b]));
        wide.clear();
        wide.extend(std::iter::repeat_n(first, r + 1).chain(pixels).chain(std::iter::repeat_n(last, r + 1)));
        let mut acc = [0u32; N];
        for p in &wide[1..r * 2 + 2] {
            acc.iter_mut().zip(p).for_each(|(a, v)| *a += *v as u32);
        }
        // Pixel i stands at i + r + 1 in `wide`; its window and the two pixels beside that.
        for (i, d) in line.chunks_exact_mut(N).enumerate() {
            let (left, leaving, coming) = (wide[i], wide[i + 1], wide[i + r * 2 + 2]);
            for b in 0..N {
                let v = acc[b].wrapping_mul(ww).wrapping_add((left[b] as u32 + coming[b] as u32) * fw);
                d[b] = (v.wrapping_add(1 << 23) >> 24) as u8;
                acc[b] = acc[b] + coming[b] as u32 - leaving[b] as u32;
            }
        }
    }
}

fn blur_all<const N: usize>(img: &mut Img, radius: f64, passes: usize) {
    let (stride, mut wide) = (img.w * N, Vec::new());
    img.data.chunks_exact_mut(stride).for_each(|row| blur_line::<N>(row, &mut wide, radius, passes));
}

fn flipped(img: &Img) -> Img {
    let n = img.bands();
    let mut out = Img { w: img.h, h: img.w, data: vec![0; img.data.len()], mode: img.mode };
    for y in 0..img.h {
        for (x, p) in img.row(y).chunks_exact(n).enumerate() {
            let i = (x * img.h + y) * n;
            out.data[i..i + n].copy_from_slice(p);
        }
    }
    out
}

fn blur_rows(img: &mut Img, radius: f64, passes: usize) {
    if radius <= 0.0 || img.data.is_empty() {
        return;
    }
    match img.bands() {
        1 => blur_all::<1>(img, radius, passes),
        2 => blur_all::<2>(img, radius, passes),
        3 => blur_all::<3>(img, radius, passes),
        _ => blur_all::<4>(img, radius, passes),
    }
}

pub fn box_blur(img: &Img, rx: f64, ry: f64, passes: usize) -> Res<Img> {
    if !(rx >= 0.0 && ry >= 0.0) {
        return Err("radius must be >= 0".into());
    }
    // Past the picture's own size every pixel is already the average of its line.
    let (rx, ry) = (rx.min(img.w as f64), ry.min(img.h as f64));
    let mut out = img.clone();
    blur_rows(&mut out, rx, passes);
    if ry > 0.0 {
        let mut turned = flipped(&out);
        blur_rows(&mut turned, ry, passes);
        out = flipped(&turned);
    }
    Ok(out)
}

pub fn gaussian(img: &Img, rx: f64, ry: f64) -> Res<Img> {
    if !(rx >= 0.0 && ry >= 0.0) {
        return Err("radius must be >= 0".into());
    }
    box_blur(img, box_radius(rx, 3.0), box_radius(ry, 3.0), 3)
}

pub fn unsharp(img: &Img, radius: f64, percent: i32, threshold: i32) -> Res<Img> {
    let soft = gaussian(img, radius, radius)?;
    let mut out = img.clone();
    for (d, s) in out.data.iter_mut().zip(&soft.data) {
        let diff = *d as i32 - *s as i32;
        if diff.abs() > threshold {
            *d = (*d as i32 + diff * percent / 100).clamp(0, 255) as u8;
        }
    }
    Ok(out)
}

/// A 3x3 or 5x5 kernel, listed from the row below up. The rim keeps its pixels.
pub fn kernel(img: &Img, side: usize, k: &[f32], scale: f32, offset: f32) -> Res<Img> {
    if !matches!(side, 3 | 5) || k.len() != side * side {
        return Err("bad kernel size".into());
    }
    if scale == 0.0 {
        return Err("a kernel's scale can't be 0".into());
    }
    let (n, r) = (img.bands(), side / 2);
    let mut out = img.clone();
    if img.w < side || img.h < side {
        return Ok(out);
    }
    for y in r..img.h - r {
        for x in r..img.w - r {
            let d = img.at(x, y);
            for b in 0..n {
                let mut sum = offset + 0.5;
                for (row, ks) in k.chunks_exact(side).enumerate() {
                    let from = img.at(x - r, y + r - row) + b;
                    sum += ks.iter().enumerate().map(|(i, k)| k / scale * img.data[from + i * n] as f32).sum::<f32>();
                }
                out.data[d + b] = sum.clamp(0.0, 255.0) as u8;
            }
        }
    }
    Ok(out)
}

/// The brightest (or darkest) of each line's `size` neighbours: a queue of candidates.
fn extreme_rows(img: &mut Img, r: i64, brightest: bool) {
    let (n, stride, len) = (img.bands(), img.w * img.bands(), img.w as i64);
    let mut queue = std::collections::VecDeque::<(i64, u8)>::new();
    for row in img.data.chunks_exact_mut(stride.max(1)) {
        for b in 0..n {
            let line: Vec<u8> = row.iter().skip(b).step_by(n).copied().collect();
            queue.clear();
            for i in -r..len + r {
                let v = line[i.clamp(0, len - 1) as usize];
                while queue.back().is_some_and(|(_, q)| if brightest { *q <= v } else { *q >= v }) {
                    queue.pop_back();
                }
                queue.push_back((i, v));
                let x = i - r;
                while queue.front().is_some_and(|(at, _)| *at < x - r) {
                    queue.pop_front();
                }
                if x >= 0 {
                    row[x as usize * n + b] = queue[0].1;
                }
            }
        }
    }
}

/// The value at place `rank` when each `size` x `size` neighbourhood is sorted.
pub fn rank(img: &Img, size: usize, rank: usize) -> Res<Img> {
    if size.is_multiple_of(2) {
        return Err("bad filter size".into());
    }
    if rank >= size * size {
        return Err("bad rank value".into());
    }
    let r = (size / 2) as i64;
    let mut out = img.clone();
    if size == 1 || img.data.is_empty() {
        return Ok(out);
    }
    if rank == 0 || rank == size * size - 1 {
        extreme_rows(&mut out, r, rank != 0);
        let mut turned = flipped(&out);
        extreme_rows(&mut turned, r, rank != 0);
        return Ok(flipped(&turned));
    }
    let n = img.bands();
    let (w, h) = (img.w as i64, img.h as i64);
    for b in 0..n {
        for y in 0..h {
            let rows: Vec<&[u8]> = (y - r..=y + r).map(|yy| img.row(yy.clamp(0, h - 1) as usize)).collect();
            let mut counts = [0i32; 256];
            let step = |x: i64, by: i32, counts: &mut [i32; 256]| {
                let i = x.clamp(0, w - 1) as usize * n + b;
                rows.iter().for_each(|row| counts[row[i] as usize] += by);
            };
            (-r..=r).for_each(|x| step(x, 1, &mut counts));
            for x in 0..w {
                let mut left = rank as i32;
                let found = counts.iter().position(|c| {
                    left -= c;
                    left < 0
                });
                let d = out.at(x as usize, y as usize) + b;
                out.data[d] = found.unwrap_or(255) as u8;
                step(x + r + 1, 1, &mut counts);
                step(x - r, -1, &mut counts);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::img::Mode;

    fn dot() -> Img {
        let mut img = Img::blank(Mode::L, 7, 7).unwrap();
        img.data[3 * 7 + 3] = 255;
        img
    }

    #[test]
    fn a_flat_picture_blurs_to_itself() {
        let img = Img::filled(Mode::Rgb, 9, 5, &[10, 200, 255]).unwrap();
        for radius in [0.0, 0.4, 1.0, 2.5, 40.0] {
            assert_eq!(gaussian(&img, radius, radius).unwrap(), img, "radius {radius}");
        }
        assert!(gaussian(&img, -1.0, 0.0).is_err());
    }

    #[test]
    fn a_dot_spreads_the_same_way_all_round() {
        let out = gaussian(&dot(), 1.0, 1.0).unwrap();
        assert_eq!(out.data[2 * 7 + 3], out.data[3 * 7 + 2]);
        assert_eq!(out.data[2 * 7 + 3], out.data[4 * 7 + 3]);
        assert!(out.data[3 * 7 + 3] > out.data[2 * 7 + 3] && out.data[2 * 7 + 3] > 0);
    }

    #[test]
    fn brightest_grows_darkest_shrinks_middle_drops_a_speck() {
        let img = dot();
        let big = rank(&img, 3, 8).unwrap();
        assert_eq!(big.data.iter().filter(|v| **v == 255).count(), 9);
        assert_eq!(rank(&big, 3, 0).unwrap(), img);
        assert!(rank(&img, 3, 4).unwrap().data.iter().all(|v| *v == 0));
        assert!(rank(&img, 4, 0).is_err());
    }

    #[test]
    fn a_kernel_reads_the_row_below_first() {
        let mut img = Img::blank(Mode::L, 3, 3).unwrap();
        img.data[2 * 3] = 100; // below, left
        let k = [-1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(kernel(&img, 3, &k, 1.0, 128.0).unwrap().data[4], 28);
    }
}
