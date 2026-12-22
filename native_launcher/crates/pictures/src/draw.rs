//! Lines and filled shapes. Every shape becomes runs of pixels per row first, so a pixel two
//! parts of one shape share is painted once.

use crate::img::{mix, Img, Res};

/// Runs of pixels, `(row, from, to)` with both ends in; in order and apart once `tidy`.
#[derive(Default, Clone, Debug)]
pub struct Spans(Vec<(i64, i64, i64)>);

/// Coordinates past this are off every picture; it keeps a stray 1e30 from looping for hours.
const FAR: f64 = 1_000_000.0;

fn whole(v: f64) -> i64 {
    v.clamp(-FAR, FAR) as i64
}

/// To the nearest whole number; a half goes away from 0 (`far`) or towards it.
fn near(v: f64, far: bool) -> i64 {
    whole(if far { (v.abs() + 0.5).floor() } else { (v.abs() - 0.5).ceil() }.copysign(v))
}

impl Spans {
    fn add(&mut self, y: i64, x0: i64, x1: i64) {
        if x0 <= x1 {
            self.0.push((y, x0, x1));
        }
    }

    fn join(&mut self, other: Spans) {
        self.0.extend(other.0);
    }

    fn tidy(mut self) -> Spans {
        self.0.sort_unstable();
        self.0.dedup_by(|next, last| {
            let touch = next.0 == last.0 && next.1 <= last.2 + 1;
            if touch {
                last.2 = last.2.max(next.2);
            }
            touch
        });
        self
    }

    /// What of `self` lies inside `other` (or outside it).
    fn cut(self, other: Spans, inside: bool) -> Spans {
        let (mut out, holes) = (Spans::default(), other.tidy().0);
        for (y, a, b) in self.tidy().0 {
            let row = &holes[holes.partition_point(|h| h.0 < y)..];
            let row = row.iter().take_while(|h| h.0 == y);
            if inside {
                row.for_each(|(_, p, q)| out.add(y, a.max(*p), b.min(*q)));
                continue;
            }
            let mut from = a;
            for (_, p, q) in row {
                out.add(y, from, b.min(p - 1));
                from = from.max(q + 1);
            }
            out.add(y, from, b);
        }
        out
    }

    /// Paint the runs. `blend`: the ink is RGBA and mixes in by its alpha on an RGB picture.
    pub fn paint(self, img: &mut Img, ink: &[u8], blend: bool) -> Res<()> {
        let n = img.bands();
        if ink.len() < n {
            return Err(format!("a {} color needs {n} values", img.mode.name()));
        }
        let cover = if blend && ink.len() == n + 1 { ink[n] } else { 255 };
        // Only see-through ink shows a pixel painted twice.
        let runs = if cover == 255 { self.0 } else { self.tidy().0 };
        for (y, a, b) in runs {
            let (a, b) = (a.max(0), (b + 1).min(img.w as i64));
            if y < 0 || y >= img.h as i64 || a >= b {
                continue;
            }
            let (from, to) = (img.at(a as usize, y as usize), img.at(b as usize - 1, y as usize) + n);
            for p in img.data[from..to].chunks_exact_mut(n) {
                match cover {
                    255 => p.copy_from_slice(&ink[..n]),
                    c => p.iter_mut().zip(ink).for_each(|(d, s)| *d = mix(c, *d, *s)),
                }
            }
        }
        Ok(())
    }
}

pub fn points(at: &[(f64, f64)]) -> Spans {
    let mut out = Spans::default();
    at.iter().for_each(|(x, y)| out.add(whole(*y), whole(*x), whole(*x)));
    out
}

fn thin(out: &mut Spans, (x0, y0): (i64, i64), (x1, y1): (i64, i64)) {
    if y0 == y1 {
        return out.add(y0, x0.min(x1), x0.max(x1));
    }
    let (dx, dy) = ((x1 - x0).abs(), -(y1 - y0).abs());
    let (sx, sy) = ((x1 - x0).signum(), (y1 - y0).signum());
    let (mut x, mut y, mut err) = (x0, y0, dx + dy);
    loop {
        out.add(y, x, x);
        if (x, y) == (x1, y1) {
            return;
        }
        let twice = 2 * err;
        if twice >= dy {
            err += dy;
            x += sx;
        }
        if twice <= dx {
            err += dx;
            y += sy;
        }
    }
}

pub fn polygon(at: &[(f64, f64)]) -> Spans {
    let pts: Vec<(i64, i64)> = at.iter().map(|(x, y)| (whole(*x), whole(*y))).collect();
    let mut out = Spans::default();
    let edges: Vec<_> = pts.iter().copied().zip(pts.iter().copied().cycle().skip(1)).collect();
    let (Some(top), Some(low)) = (pts.iter().map(|p| p.1).min(), pts.iter().map(|p| p.1).max()) else { return out };
    for ((x0, y), (x1, _)) in edges.iter().filter(|(a, b)| a.1 == b.1) {
        out.add(*y, *x0.min(x1), *x0.max(x1));
    }
    let mut hits: Vec<f64> = Vec::new();
    for y in top..=low {
        hits.clear();
        for ((x0, y0), (x1, y1)) in edges.iter().filter(|((_, a), (_, b))| a != b && *a.min(b) <= y && y <= *a.max(b)) {
            let x = *x0 as f64 + (y - y0) as f64 * (x1 - x0) as f64 / (y1 - y0) as f64;
            hits.push(x);
            // An edge ends here and the next one starts: count the corner for both.
            if y == *y0.max(y1) && y < low {
                hits.push(x);
            }
        }
        hits.sort_by(f64::total_cmp);
        for pair in hits.chunks_exact(2) {
            out.add(y, near(pair[0], true), near(pair[1], false));
        }
    }
    out
}

/// A polygon's rim, `width` pixels in from its edge.
pub fn polygon_rim(at: &[(f64, f64)], width: i64) -> Spans {
    let mut closed = at.to_vec();
    closed.extend(at.first());
    if width <= 1 {
        return line(&closed, 1, false);
    }
    line(&closed, width * 2 - 1, true).cut(polygon(at), true)
}

pub fn line(at: &[(f64, f64)], width: i64, round_joints: bool) -> Spans {
    let mut out = Spans::default();
    for pair in at.windows(2) {
        let [(x0, y0), (x1, y1)] = [pair[0], pair[1]].map(|(x, y)| (whole(x), whole(y)));
        if width <= 1 {
            thin(&mut out, (x0, y0), (x1, y1));
            continue;
        }
        let (dx, dy) = ((x1 - x0) as f64, (y1 - y0) as f64);
        let length = dx.hypot(dy);
        if length == 0.0 {
            out.add(y0, x0, x0);
            continue;
        }
        let half = (width - 1) as f64 / 2.0;
        let (less, more) = (half.floor() / length, half.ceil() / length);
        let (x_less, x_more) = (near(less * dy, false), near(more * dy, false));
        let (y_less, y_more) = (near(less * dx, false), near(more * dx, true));
        out.join(polygon(&[
            ((x0 - x_less) as f64, (y0 + y_more) as f64),
            ((x1 - x_less) as f64, (y1 + y_more) as f64),
            ((x1 + x_more) as f64, (y1 - y_less) as f64),
            ((x0 + x_more) as f64, (y0 - y_less) as f64),
        ]));
    }
    if round_joints && width > 2 && at.len() > 2 {
        let (less, more) = ((width - 1) / 2, width / 2);
        for (x, y) in at[1..at.len() - 1].iter().map(|(x, y)| (whole(*x), whole(*y))) {
            out.join(oval([x - less, y - less, x + more, y + more], None));
        }
    }
    out
}

/// A quarter of an ellipse's rim, walked from its side to its top, each step to the pixel
/// nearest the true curve. Counted in half pixels from the middle, so that odd and even sizes
/// both have one. Per row: its height, the farthest and the nearest `x` on the rim.
fn quarter(a: i64, b: i64) -> Vec<(i64, i64, i64)> {
    if a < 0 || b < 0 {
        return Vec::new();
    }
    let (a2, b2) = ((a * a) as i128, (b * b) as i128);
    let off = |(x, y): (i64, i64)| (a2 * (y * y) as i128 + b2 * (x * x) as i128 - a2 * b2).abs();
    let (mut x, mut y) = (a, b % 2);
    let mut rows = vec![(y, x, x)];
    while (x, y) != (a % 2, b) && y <= b {
        let mut next = (x, y + 2);
        if x > 1 {
            for step in [(x - 2, y + 2), (x - 2, y)] {
                if off(step) < off(next) {
                    next = step;
                }
            }
        }
        (x, y) = next;
        match rows.last_mut() {
            Some(row) if row.0 == y => row.2 = x,
            _ => rows.push((y, x, x)),
        }
    }
    rows
}

/// An ellipse inside a box, or its rim `width` pixels wide.
fn oval([x0, y0, x1, y1]: [i64; 4], width: Option<i64>) -> Spans {
    let mut out = Spans::default();
    let (a, b) = (x1 - x0, y1 - y0);
    let width = width.unwrap_or(a + b);
    if width < 1 {
        return out;
    }
    let inner = quarter(a - 2 * (width - 1), b - 2 * (width - 1));
    for (y, far, _) in quarter(a, b) {
        let near = inner.get(y as usize / 2).map_or(a % 2, |row| row.2);
        for y in [y0 + (b + y) / 2, y0 + (b - y) / 2] {
            out.add(y, x0 + (a - far) / 2, x0 + (a - near) / 2);
            out.add(y, x0 + (a + near) / 2, x0 + (a + far) / 2);
        }
    }
    out
}

fn boxed(b: [f64; 4]) -> Res<[i64; 4]> {
    let b = b.map(whole);
    if b[2] < b[0] {
        return Err("x1 must be greater than or equal to x0".into());
    }
    if b[3] < b[1] {
        return Err("y1 must be greater than or equal to y0".into());
    }
    Ok(b)
}

pub fn ellipse(b: [f64; 4], width: Option<i64>) -> Res<Spans> {
    Ok(oval(boxed(b)?, width))
}

fn block([x0, y0, x1, y1]: [i64; 4]) -> Spans {
    let mut out = Spans::default();
    (y0..=y1).for_each(|y| out.add(y, x0, x1));
    out
}

pub fn rectangle(b: [f64; 4], width: Option<i64>) -> Res<Spans> {
    let b = boxed(b)?;
    Ok(match width {
        None => block(b),
        Some(w) => block(b).cut(block([b[0] + w, b[1] + w, b[2] - w, b[3] - w]), false),
    })
}

/// `corners`: which are round, from the top left clockwise.
pub fn rounded(b: [f64; 4], radius: f64, corners: [bool; 4], width: Option<i64>) -> Res<Spans> {
    let [x0, y0, x1, y1] = boxed(b.map(f64::round_ties_even))?;
    let all = corners == [true; 4];
    let mut d = whole(radius * 2.0).max(0);
    let full_x = all && d >= x1 - x0 - 1;
    if full_x {
        d = x1 - x0;
    }
    let full_y = all && d >= y1 - y0 - 1;
    if full_y {
        d = y1 - y0;
    }
    if full_x && full_y {
        return ellipse(b, width);
    }
    if d == 0 || corners == [false; 4] {
        return rectangle(b, width);
    }
    // The round corners take their first `r + 1` rows and columns; bars fill the rest.
    let r = d / 2;
    let mut out = Spans::default();
    for (i, (cx, cy)) in [(x0, y0), (x1 - d, y0), (x1 - d, y1 - d), (x0, y1 - d)].into_iter().enumerate() {
        if corners[i] {
            let own = block([
                if i == 1 || i == 2 { x1 - r } else { x0 },
                if i >= 2 { y1 - r } else { y0 },
                if i == 1 || i == 2 { x1 } else { x0 + r },
                if i >= 2 { y1 } else { y0 + r },
            ]);
            out.join(oval([cx, cy, cx + d, cy + d], width).cut(own, true));
        }
    }
    let past = |i: usize| if corners[i] { r + 1 } else { 0 };
    match width {
        None => {
            out.join(block([x0 + r + 1, y0, x1 - r - 1, y1]));
            out.join(block([x0, y0 + past(0), x0 + r, y1 - past(3)]));
            out.join(block([x1 - r, y0 + past(1), x1, y1 - past(2)]));
        }
        Some(w) => {
            let w = w - 1;
            out.join(block([x0 + past(0), y0, x1 - past(1), y0 + w]));
            out.join(block([x0 + past(3), y1 - w, x1 - past(2), y1]));
            out.join(block([x0, y0 + past(0), x0 + w, y1 - past(3)]));
            out.join(block([x1 - w, y0 + past(1), x1, y1 - past(2)]));
        }
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Arc,
    Slice,
    Chord,
}

/// The part of an ellipse between two angles (degrees, clockwise from the right).
pub fn part(kind: Part, b: [f64; 4], start: f64, end: f64, width: Option<i64>) -> Res<Spans> {
    let edges = boxed(b)?;
    let b = edges.map(|v| v as f64);
    let sweep = if end - start >= 360.0 { 360.0 } else { (end - start).rem_euclid(360.0) };
    let (cx, cy) = ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0);
    let (rx, ry) = ((b[2] - b[0]) / 2.0, (b[3] - b[1]) / 2.0);
    let rim_point = |deg: f64| (cx + rx * deg.to_radians().cos(), cy + ry * deg.to_radians().sin());
    let (p, q) = (rim_point(start), rim_point(start + sweep));
    let inside = |x: f64, y: f64| {
        if sweep >= 360.0 {
            return true;
        }
        if kind == Part::Chord {
            let side = (q.0 - p.0) * (y - p.1) - (q.1 - p.1) * (x - p.0);
            return side <= 0.0;
        }
        let turn = (((y - cy) / ry.max(0.5)).atan2((x - cx) / rx.max(0.5)).to_degrees() - start).rem_euclid(360.0);
        turn <= sweep
    };
    let sliver = |band: Spans| {
        let mut out = Spans::default();
        for (y, a, z) in band.0 {
            (a..=z).filter(|x| inside(*x as f64, y as f64)).for_each(|x| out.add(y, x, x));
        }
        out
    };
    let mut out = sliver(oval(edges, width));
    let Some(w) = width else { return Ok(out) };
    if sweep < 360.0 {
        match kind {
            Part::Arc => {}
            Part::Slice => out.join(line(&[p, (cx, cy), q], w, false)),
            Part::Chord => out.join(line(&[p, q], w, false)),
        }
    }
    Ok(out)
}

/// Recolor the patch around `x`, `y` whose colors are within `thresh` of the one there (or up
/// to `border`).
pub fn flood(img: &mut Img, x: i64, y: i64, ink: &[u8], border: Option<&[u8]>, thresh: f64) -> Res<()> {
    let n = img.bands();
    if ink.len() != n {
        return Err(format!("a {} color needs {n} values", img.mode.name()));
    }
    if x < 0 || y < 0 || x >= img.w as i64 || y >= img.h as i64 {
        return Ok(());
    }
    let far = |a: &[u8], b: &[u8]| a.iter().zip(b).map(|(a, b)| a.abs_diff(*b) as f64).sum::<f64>();
    let seed = img.data[img.at(x as usize, y as usize)..][..n].to_vec();
    if far(&seed, ink) <= thresh && border.is_none() {
        return Ok(());
    }
    let mut seen = vec![false; img.w * img.h];
    let mut todo = vec![(x as usize, y as usize)];
    seen[y as usize * img.w + x as usize] = true;
    while let Some((x, y)) = todo.pop() {
        let i = img.at(x, y);
        img.data[i..i + n].copy_from_slice(ink);
        let around = [(x.wrapping_sub(1), y), (x + 1, y), (x, y.wrapping_sub(1)), (x, y + 1)];
        for (px, py) in around.into_iter().filter(|(px, py)| *px < img.w && *py < img.h) {
            if std::mem::replace(&mut seen[py * img.w + px], true) {
                continue;
            }
            let here = &img.data[img.at(px, py)..][..n];
            let fill = match border {
                Some(border) => here != border && here != ink,
                None => far(here, &seed) <= thresh,
            };
            if fill {
                todo.push((px, py));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::img::Mode;

    fn drawn(spans: Spans) -> Vec<String> {
        let mut img = Img::blank(Mode::L, 7, 7).unwrap();
        spans.paint(&mut img, &[1], false).unwrap();
        (0..7).map(|y| img.row(y).iter().map(|v| if *v > 0 { '#' } else { '.' }).collect()).collect()
    }

    #[test]
    fn shapes_include_their_last_row_and_column() {
        assert_eq!(drawn(rectangle([1.0, 1.0, 3.0, 2.0], None).unwrap())[..4], [".......", ".###...", ".###...", "......."]);
        let ring = drawn(rectangle([0.0, 0.0, 4.0, 4.0], Some(1)).unwrap());
        assert_eq!(ring[..5], ["#####..", "#...#..", "#...#..", "#...#..", "#####.."]);
        assert_eq!(drawn(polygon(&[(0.0, 0.0), (4.0, 0.0), (0.0, 4.0)]))[..5], ["#####..", "####...", "###....", "##.....", "#......"]);
    }

    #[test]
    fn a_circle_is_even_on_every_side() {
        let out = drawn(ellipse([0.0, 0.0, 6.0, 6.0], None).unwrap());
        assert_eq!(out, ["..###..", ".#####.", "#######", "#######", "#######", ".#####.", "..###.."]);
        assert!(ellipse([5.0, 0.0, 1.0, 6.0], None).is_err());
    }

    #[test]
    fn overlapping_parts_blend_once() {
        let mut img = Img::blank(Mode::Rgb, 5, 5).unwrap();
        line(&[(0.0, 2.0), (4.0, 2.0), (0.0, 2.0)], 1, false).paint(&mut img, &[200, 200, 200, 128], true).unwrap();
        assert_eq!(img.row(2)[..3], [100, 100, 100]);
    }

    #[test]
    fn a_flood_stops_at_another_color() {
        let mut img = Img::from_bytes(Mode::L, 5, 1, vec![0, 3, 90, 0, 0]).unwrap();
        flood(&mut img, 0, 0, &[255], None, 5.0).unwrap();
        assert_eq!(img.data, [255, 255, 90, 0, 0]);
    }
}
