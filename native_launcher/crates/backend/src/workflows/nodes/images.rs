//! Image steps on this PC (`automations/imageops.py`): resize, crop, convert, split /
//! combine alpha and channels, put images together, and render text to an image. Each
//! writes its result into the run's folder for the node.

use std::path::Path;

use image::imageops::FilterType;
use image::{DynamicImage, GrayImage, ImageFormat, Luma, Rgba, RgbaImage};
use serde_json::{json, Value};

use super::files::{file_ref, path_of, with_url};
use super::Fields;

const MAX_SIDE: i64 = 16384;
const FONTS: [&str; 3] = ["segoeui.ttf", "arial.ttf", "DejaVuSans.ttf"];

pub const TYPES: [&str; 9] = ["image.resize", "image.crop", "image.convert", "image.split_alpha", "image.combine_alpha", "image.split_channels", "image.combine_channels", "image.concat", "image.text"];

fn name_of(path: &str) -> String {
    super::files::name_of(path)
}

fn title(key: &str) -> String {
    let mut chars = key.chars();
    chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
}

/// `_open`: the image on a pin, turned upright by its EXIF orientation.
#[allow(clippy::disallowed_methods)] // the run's blocking thread
fn open(inputs: &Fields, pin: &str, what: &str) -> Result<DynamicImage, String> {
    let path = path_of(inputs.get(pin).unwrap_or(&Value::Null));
    if path.is_empty() {
        return Err(format!("Nothing in {what}: wire an image in or pick one in the details."));
    }
    if !Path::new(&path).is_file() {
        return Err(format!("{what} {} isn't on this PC any more.", name_of(&path)));
    }
    let mut decoder = image::ImageReader::open(&path).map_err(|e| e.to_string())?.with_guessed_format().map_err(|e| e.to_string())?.into_decoder().map_err(|e| e.to_string())?;
    use image::ImageDecoder;
    let orientation = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    img.apply_orientation(orientation);
    Ok(img)
}

/// `_size`: a whole number 0..16384 from the pin, else the details; 0 when unset or not a number.
fn size(inputs: &Fields, cfg: &Fields, key: &str) -> Result<u32, String> {
    for raw in [inputs.get(key), cfg.get(key)].into_iter().flatten() {
        let parsed = match raw {
            Value::Null => continue,
            Value::String(s) if s.is_empty() => continue,
            Value::Number(n) => n.as_f64(),
            Value::Bool(b) => Some(*b as i64 as f64),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        };
        let Some(value) = parsed.filter(|v| v.is_finite()).map(|v| v.trunc() as i64) else { continue };
        if !(0..=MAX_SIDE).contains(&value) {
            return Err(format!("{} must be between 0 and {MAX_SIDE}.", title(key)));
        }
        return Ok(value as u32);
    }
    Ok(0)
}

/// `_save`: png, jpg or webp into the node's folder.
#[allow(clippy::disallowed_methods)]
fn save(img: &DynamicImage, folder: &Path, name: &str, fmt: &str, quality: u32, data_dir: &Path) -> Result<Value, String> {
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let target = match fmt {
        "jpg" => {
            let target = folder.join(format!("{name}.jpg"));
            let file = std::fs::File::create(&target).map_err(|e| e.to_string())?;
            let rgb = DynamicImage::ImageRgb8(img.to_rgb8());
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(std::io::BufWriter::new(file), quality.clamp(1, 100) as u8);
            encoder.encode_image(&rgb).map_err(|e| e.to_string())?;
            target
        }
        // ponytail: `image` writes lossless WebP only, so Quality doesn't change a WebP.
        "webp" => {
            let target = folder.join(format!("{name}.webp"));
            DynamicImage::ImageRgba8(img.to_rgba8()).save_with_format(&target, ImageFormat::WebP).map_err(|e| e.to_string())?;
            target
        }
        _ => {
            let target = folder.join(format!("{name}.png"));
            img.save_with_format(&target, ImageFormat::Png).map_err(|e| e.to_string())?;
            target
        }
    };
    Ok(with_url(data_dir, &file_ref(&target.to_string_lossy(), "image")))
}

fn ok(outputs: Value, result: Option<Value>) -> Fields {
    let mut step: Fields = [("ok".to_string(), json!(true)), ("outputs".to_string(), outputs)].into_iter().collect();
    if let Some(result) = result {
        step.insert("result".into(), result);
    }
    step
}

fn py_round(v: f64) -> u32 {
    let r = v.round();
    (if (v - v.trunc()).abs() == 0.5 && r % 2.0 != 0.0 { r - v.signum() } else { r }) as u32
}

fn resize(cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let img = open(inputs, "image", "Image")?;
    let (mut width, mut height) = (size(inputs, cfg, "width")?, size(inputs, cfg, "height")?);
    if width == 0 && height == 0 {
        return Err("Set a width, a height or both.".into());
    }
    if width == 0 {
        width = py_round(img.width() as f64 * height as f64 / img.height() as f64).max(1);
    }
    if height == 0 {
        height = py_round(img.height() as f64 * width as f64 / img.width() as f64).max(1);
    }
    let out = match super::super::graph::text(cfg.get("mode")).as_str() {
        "stretch" => img.resize_exact(width, height, FilterType::Lanczos3),
        "fill" => img.resize_to_fill(width, height, FilterType::Lanczos3),
        // `thumbnail`: inside the box, never larger than it was.
        _ if img.width() <= width && img.height() <= height => img,
        _ => img.resize(width, height, FilterType::Lanczos3),
    };
    let saved = save(&out, folder, "image", "png", 90, data_dir)?;
    Ok(ok(json!({"image": saved}), Some(json!({"width": out.width(), "height": out.height()}))))
}

fn crop(cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let img = open(inputs, "image", "Image")?;
    let (x, y) = (size(inputs, cfg, "x")?, size(inputs, cfg, "y")?);
    let width = Some(size(inputs, cfg, "width")? as i64).filter(|w| *w > 0).unwrap_or(img.width() as i64 - x as i64);
    let height = Some(size(inputs, cfg, "height")? as i64).filter(|h| *h > 0).unwrap_or(img.height() as i64 - y as i64);
    if x >= img.width() || y >= img.height() || width <= 0 || height <= 0 {
        return Err(format!("That crop is outside the {}×{} image.", img.width(), img.height()));
    }
    let w = (img.width() as i64).min(x as i64 + width) - x as i64;
    let h = (img.height() as i64).min(y as i64 + height) - y as i64;
    let out = img.crop_imm(x, y, w as u32, h as u32);
    let saved = save(&out, folder, "image", "png", 90, data_dir)?;
    Ok(ok(json!({"image": saved}), Some(json!({"width": out.width(), "height": out.height()}))))
}

fn convert(cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let img = open(inputs, "image", "Image")?;
    let fmt = Some(super::super::graph::text(cfg.get("format"))).filter(|f| !f.is_empty()).unwrap_or_else(|| "png".into());
    let quality = Some(size(inputs, cfg, "quality")?).filter(|q| *q > 0).unwrap_or(90);
    Ok(ok(json!({"image": save(&img, folder, "image", &fmt, quality, data_dir)?}), None))
}

fn channel(img: &RgbaImage, c: usize) -> DynamicImage {
    DynamicImage::ImageLuma8(GrayImage::from_fn(img.width(), img.height(), |x, y| Luma([img.get_pixel(x, y)[c]])))
}

fn split_alpha(inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let img = open(inputs, "image", "Image")?.to_rgba8();
    let color = DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(img.clone()).to_rgb8());
    Ok(ok(json!({"color": save(&color, folder, "color", "png", 90, data_dir)?, "alpha": save(&channel(&img, 3), folder, "alpha", "png", 90, data_dir)?}), None))
}

fn combine_alpha(inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let color = open(inputs, "color", "Color")?.to_rgb8();
    let mut alpha = open(inputs, "alpha", "Alpha")?.to_luma8();
    if alpha.dimensions() != color.dimensions() {
        alpha = image::imageops::resize(&alpha, color.width(), color.height(), FilterType::Lanczos3);
    }
    let out = RgbaImage::from_fn(color.width(), color.height(), |x, y| {
        let p = color.get_pixel(x, y);
        Rgba([p[0], p[1], p[2], alpha.get_pixel(x, y)[0]])
    });
    Ok(ok(json!({"image": save(&DynamicImage::ImageRgba8(out), folder, "image", "png", 90, data_dir)?}), None))
}

fn split_channels(inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let img = open(inputs, "image", "Image")?.to_rgba8();
    let mut outputs = Fields::new();
    for (c, name) in ["red", "green", "blue", "alpha"].into_iter().enumerate() {
        outputs.insert(name.into(), save(&channel(&img, c), folder, name, "png", 90, data_dir)?);
    }
    Ok(ok(Value::Object(outputs), None))
}

fn combine_channels(inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let names = ["red", "green", "blue", "alpha"];
    let mut bands: Vec<Option<GrayImage>> = Vec::new();
    for name in names {
        let wired = !path_of(inputs.get(name).unwrap_or(&Value::Null)).is_empty();
        bands.push(if wired { Some(open(inputs, name, &title(name))?.to_luma8()) } else { None });
    }
    let Some(first) = bands.iter().flatten().next() else { return Err("Wire at least one channel in.".into()) };
    let (w, h) = first.dimensions();
    let bands: Vec<GrayImage> = bands
        .into_iter()
        .enumerate()
        .map(|(i, band)| match band {
            Some(b) if b.dimensions() == (w, h) => b,
            Some(b) => image::imageops::resize(&b, w, h, FilterType::Lanczos3),
            None => GrayImage::from_pixel(w, h, Luma([if i == 3 { 255 } else { 0 }])),
        })
        .collect();
    let out = RgbaImage::from_fn(w, h, |x, y| Rgba([0, 1, 2, 3].map(|i| bands[i].get_pixel(x, y)[0])));
    Ok(ok(json!({"image": save(&DynamicImage::ImageRgba8(out), folder, "image", "png", 90, data_dir)?}), None))
}

fn concat(cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let items = match inputs.get("images") {
        Some(Value::Array(items)) => items.clone(),
        Some(v) if super::super::expr::truthy(v) => vec![v.clone()],
        _ => Vec::new(),
    };
    let mut images = Vec::new();
    for item in items.iter().filter(|i| !path_of(i).is_empty()) {
        let one: Fields = [("image".to_string(), item.clone())].into_iter().collect();
        images.push(open(&one, "image", "Image")?.to_rgba8());
    }
    if images.is_empty() {
        return Err("Nothing in Images: wire several images in.".into());
    }
    let gap = size(inputs, cfg, "gap")?;
    let direction = Some(super::super::graph::text(cfg.get("direction"))).filter(|d| !d.is_empty()).unwrap_or_else(|| "row".into());
    let columns = match direction.as_str() {
        "row" => images.len(),
        "column" => 1,
        _ => Some(size(inputs, cfg, "columns")? as usize).filter(|c| *c > 0).unwrap_or_else(|| py_round((images.len() as f64).sqrt() + 0.49) as usize).max(1),
    };
    let rows: Vec<&[RgbaImage]> = images.chunks(columns).collect();
    let cell_w: Vec<u32> = (0..columns).map(|c| rows.iter().filter_map(|r| r.get(c)).map(|i| i.width()).max().unwrap_or(0)).collect();
    let row_h: Vec<u32> = rows.iter().map(|r| r.iter().map(|i| i.height()).max().unwrap_or(0)).collect();
    let width = cell_w.iter().map(|w| *w as i64).sum::<i64>() + gap as i64 * (columns as i64 - 1);
    let height = row_h.iter().map(|h| *h as i64).sum::<i64>() + gap as i64 * (rows.len() as i64 - 1);
    if width > MAX_SIDE || height > MAX_SIDE {
        return Err(format!("That would be {width}×{height}; keep it under {MAX_SIDE} on each side."));
    }
    let mut out = RgbaImage::new(width as u32, height as u32);
    let mut y = 0i64;
    for (r, row) in rows.iter().enumerate() {
        let mut x = 0i64;
        for (c, img) in row.iter().enumerate() {
            image::imageops::replace(&mut out, img, x, y);
            x += cell_w[c] as i64 + gap as i64;
        }
        y += row_h[r] as i64 + gap as i64;
    }
    let saved = save(&DynamicImage::ImageRgba8(out), folder, "image", "png", 90, data_dir)?;
    Ok(ok(json!({"image": saved}), Some(json!({"width": width, "height": height}))))
}

/// `ImageColor.getrgb` for hex colors and the common names.
/// ponytail: Pillow knows ~140 CSS names and rgb()/hsl(); add them when someone types one.
fn color(raw: &str, fallback: &str) -> Result<Rgba<u8>, String> {
    let text = Some(raw.trim()).filter(|t| !t.is_empty()).unwrap_or(fallback).to_string();
    let bad = || format!("{text} isn't a color (try #ffcc00 or white).");
    let named = match text.to_lowercase().as_str() {
        "white" => Some([255, 255, 255, 255]),
        "black" => Some([0, 0, 0, 255]),
        "red" => Some([255, 0, 0, 255]),
        "green" => Some([0, 128, 0, 255]),
        "lime" => Some([0, 255, 0, 255]),
        "blue" => Some([0, 0, 255, 255]),
        "yellow" => Some([255, 255, 0, 255]),
        "orange" => Some([255, 165, 0, 255]),
        "purple" => Some([128, 0, 128, 255]),
        "gray" | "grey" => Some([128, 128, 128, 255]),
        "transparent" => Some([0, 0, 0, 0]),
        _ => None,
    };
    if let Some(rgba) = named {
        return Ok(Rgba(rgba));
    }
    let hex = text.strip_prefix('#').ok_or_else(bad)?;
    let digits: Vec<u8> = hex.chars().map(|c| c.to_digit(16).map(|d| d as u8)).collect::<Option<_>>().ok_or_else(bad)?;
    let pair = |i: usize| digits[i] * 16 + digits[i + 1];
    Ok(Rgba(match digits.len() {
        3 => [digits[0] * 17, digits[1] * 17, digits[2] * 17, 255],
        4 => [digits[0] * 17, digits[1] * 17, digits[2] * 17, digits[3] * 17],
        6 => [pair(0), pair(2), pair(4), 255],
        8 => [pair(0), pair(2), pair(4), pair(6)],
        _ => return Err(bad()),
    }))
}

#[allow(clippy::disallowed_methods)]
fn font() -> Result<ab_glyph::FontVec, String> {
    let windows = std::env::var("WINDIR").map(|w| Path::new(&w).join("Fonts")).ok();
    for name in FONTS {
        for dir in windows.iter().map(|d| d.as_path()).chain([Path::new("/usr/share/fonts/truetype/dejavu")]) {
            if let Ok(bytes) = std::fs::read(dir.join(name)) {
                if let Ok(found) = ab_glyph::FontVec::try_from_vec(bytes) {
                    return Ok(found);
                }
            }
        }
    }
    Err("No font found to draw the text with.".into())
}

/// `render_text`: centred lines on a transparent (or coloured) canvas.
fn render_text(cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    use ab_glyph::{Font, PxScale, ScaleFont};
    let text = match inputs.get("text") {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(other) => crate::store::pyjson::pystr(other),
    };
    if text.trim().is_empty() {
        return Err("Nothing in Text: wire text in or type it in the details.".into());
    }
    let px = Some(size(inputs, cfg, "size")?).filter(|s| *s > 0).unwrap_or(64) as f32;
    let width = Some(size(inputs, cfg, "width")?).filter(|w| *w > 0).unwrap_or(1024);
    let height = Some(size(inputs, cfg, "height")?).filter(|h| *h > 0).unwrap_or(512);
    let background = super::super::graph::text(cfg.get("background")).trim().to_string();
    let fill_bg = if background.is_empty() { Rgba([0, 0, 0, 0]) } else { color(&background, "#00000000")? };
    let ink = color(&super::super::graph::text(cfg.get("color")), "white")?;
    let face = font()?;
    let scaled = face.as_scaled(PxScale::from(px));
    let line_h = scaled.height() + scaled.line_gap();
    let lines: Vec<&str> = text.split('\n').collect();
    let widths: Vec<f32> = lines.iter().map(|l| l.chars().map(|c| scaled.h_advance(scaled.glyph_id(c))).sum()).collect();
    let block_h = line_h * lines.len() as f32;
    let mut out = RgbaImage::from_pixel(width, height, fill_bg);
    let top = (height as f32 - block_h) / 2.0;
    for (i, line) in lines.iter().enumerate() {
        let mut x = (width as f32 - widths[i]) / 2.0;
        let baseline = top + i as f32 * line_h + scaled.ascent();
        for ch in line.chars() {
            let id = scaled.glyph_id(ch);
            let glyph = id.with_scale_and_position(PxScale::from(px), ab_glyph::point(x, baseline));
            x += scaled.h_advance(id);
            let Some(drawn) = face.outline_glyph(glyph) else { continue };
            let bounds = drawn.px_bounds();
            drawn.draw(|gx, gy, cover| {
                let (px_x, px_y) = (bounds.min.x as i64 + gx as i64, bounds.min.y as i64 + gy as i64);
                if px_x < 0 || px_y < 0 || px_x >= width as i64 || px_y >= height as i64 {
                    return;
                }
                let under = *out.get_pixel(px_x as u32, px_y as u32);
                let a = cover.clamp(0.0, 1.0) * ink[3] as f32 / 255.0;
                let blend = |i: usize| (ink[i] as f32 * a + under[i] as f32 * (1.0 - a)).round() as u8;
                let alpha = (255.0 * a + under[3] as f32 * (1.0 - a)).round() as u8;
                out.put_pixel(px_x as u32, px_y as u32, Rgba([blend(0), blend(1), blend(2), alpha]));
            });
        }
    }
    Ok(ok(json!({"image": save(&DynamicImage::ImageRgba8(out), folder, "image", "png", 90, data_dir)?}), None))
}

/// One image step, or None when `ntype` isn't one.
pub fn run(ntype: &str, cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Option<Result<Fields, String>> {
    Some(match ntype {
        "image.resize" => resize(cfg, inputs, folder, data_dir),
        "image.crop" => crop(cfg, inputs, folder, data_dir),
        "image.convert" => convert(cfg, inputs, folder, data_dir),
        "image.split_alpha" => split_alpha(inputs, folder, data_dir),
        "image.combine_alpha" => combine_alpha(inputs, folder, data_dir),
        "image.split_channels" => split_channels(inputs, folder, data_dir),
        "image.combine_channels" => combine_channels(inputs, folder, data_dir),
        "image.concat" => concat(cfg, inputs, folder, data_dir),
        "image.text" => render_text(cfg, inputs, folder, data_dir),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resizes_crops_and_joins() {
        let dir = std::env::temp_dir().join(format!("wf-img-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("in.png");
        RgbaImage::from_pixel(40, 20, Rgba([10, 20, 30, 128])).save(&src).unwrap();
        let inputs: Fields = [("image".to_string(), json!(src.to_string_lossy())), ("images".to_string(), json!([src.to_string_lossy(), src.to_string_lossy()]))].into_iter().collect();
        let cfg = |v: Value| v.as_object().unwrap().clone();
        let got = run("image.resize", &cfg(json!({"width": 20})), &inputs, &dir, &dir).unwrap().unwrap();
        assert_eq!(got["result"], json!({"width": 20, "height": 10}));
        let got = run("image.crop", &cfg(json!({"x": 30})), &inputs, &dir, &dir).unwrap().unwrap();
        assert_eq!(got["result"], json!({"width": 10, "height": 20}));
        assert_eq!(run("image.crop", &cfg(json!({"x": 40})), &inputs, &dir, &dir).unwrap(), Err("That crop is outside the 40×20 image.".into()));
        let got = run("image.concat", &cfg(json!({"gap": 2})), &inputs, &dir, &dir).unwrap().unwrap();
        assert_eq!(got["result"], json!({"width": 82, "height": 20}));
        assert_eq!(color("#fc0", "white").unwrap(), Rgba([255, 204, 0, 255]));
        assert!(color("nope", "white").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
