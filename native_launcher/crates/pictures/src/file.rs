//! Picture files: what one is, its pixels, and writing one.

use crate::img::{byte_count, Img, Mode, Res};
use image::codecs::{gif, png, webp};
use image::{AnimationDecoder, DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat, ImageReader};
use serde_json::{json, Value};
use std::io::Cursor;

/// The formats by the names Pillow gives them.
const NAMES: [(ImageFormat, &str); 8] = [
    (ImageFormat::Png, "PNG"),
    (ImageFormat::Jpeg, "JPEG"),
    (ImageFormat::WebP, "WEBP"),
    (ImageFormat::Gif, "GIF"),
    (ImageFormat::Bmp, "BMP"),
    (ImageFormat::Ico, "ICO"),
    (ImageFormat::Tiff, "TIFF"),
    (ImageFormat::Tga, "TGA"),
];

/// A file this library can't read: Python raises UnidentifiedImageError for it.
pub const UNKNOWN: &str = "cannot identify image file";

fn format_of(data: &[u8], ext: &str) -> Res<(ImageFormat, &'static str)> {
    let found = image::guess_format(data).ok().or_else(|| {
        // TGA has no signature: only its name says so.
        ext.eq_ignore_ascii_case("tga").then_some(ImageFormat::Tga)
    });
    NAMES.iter().copied().find(|(f, _)| Some(*f) == found).ok_or_else(|| UNKNOWN.to_string())
}

fn reader(data: &[u8], format: ImageFormat) -> ImageReader<Cursor<&[u8]>> {
    let mut reader = ImageReader::with_format(Cursor::new(data), format);
    // The caller checks the size (Image.MAX_IMAGE_PIXELS); byte_count caps it here.
    reader.no_limits();
    reader
}

fn mode_for(color: image::ColorType) -> Mode {
    match (color.has_color(), color.has_alpha()) {
        (false, false) => Mode::L,
        (false, true) => Mode::La,
        (true, false) => Mode::Rgb,
        (true, true) => Mode::Rgba,
    }
}

/// `{format, mode, size, orientation}` from the header alone.
pub fn describe(data: &[u8], ext: &str) -> Res<Value> {
    let (format, name) = format_of(data, ext)?;
    let mut decoder = reader(data, format).into_decoder().map_err(|_| UNKNOWN.to_string())?;
    let (w, h) = decoder.dimensions();
    let orientation = decoder.orientation().map(|o| o.to_exif()).unwrap_or(1);
    let moving = match format {
        ImageFormat::Gif => true,
        ImageFormat::WebP => webp::WebPDecoder::new(Cursor::new(data)).is_ok_and(|d| d.has_animation()),
        _ => false,
    };
    Ok(json!({
        "format": name,
        "mode": mode_for(decoder.color_type()).name(),
        "size": [w, h],
        "orientation": orientation,
        "moving": moving,
    }))
}

fn from_dynamic(img: DynamicImage) -> Res<Img> {
    let mode = mode_for(img.color());
    let (w, h) = (img.width() as usize, img.height() as usize);
    byte_count(mode, w, h)?;
    let data = match mode {
        Mode::L => img.into_luma8().into_raw(),
        Mode::La => img.into_luma_alpha8().into_raw(),
        Mode::Rgb => img.into_rgb8().into_raw(),
        _ => img.into_rgba8().into_raw(),
    };
    Img::from_bytes(mode, w, h, data)
}

fn broken(e: image::ImageError) -> String {
    match e {
        image::ImageError::IoError(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => "image file is truncated".into(),
        other => format!("broken picture: {other}"),
    }
}

fn frames<'a>(data: &'a [u8], format: ImageFormat) -> Res<image::Frames<'a>> {
    let data = Cursor::new(data);
    Ok(match format {
        ImageFormat::Gif => gif::GifDecoder::new(data).map_err(broken)?.into_frames(),
        ImageFormat::WebP => webp::WebPDecoder::new(data).map_err(broken)?.into_frames(),
        _ => return Err("this file holds one picture".into()),
    })
}

/// How many pictures an animation holds, and each one's milliseconds.
pub fn count(data: &[u8], ext: &str) -> Res<Vec<u32>> {
    let (format, _) = format_of(data, ext)?;
    frames(data, format)?
        .map(|f| {
            let (n, d) = f.map_err(broken)?.delay().numer_denom_ms();
            Ok(n / d.max(1))
        })
        .collect()
}

/// The pixels; `frame` past 0 only for an animation.
pub fn read(data: &[u8], ext: &str, frame: usize) -> Res<Img> {
    let (format, _) = format_of(data, ext)?;
    if frame > 0 {
        let found = frames(data, format)?.nth(frame).ok_or("no more images in this file")?.map_err(broken)?;
        return from_dynamic(DynamicImage::ImageRgba8(found.into_buffer()));
    }
    from_dynamic(reader(data, format).decode().map_err(broken)?)
}

fn color_of(img: &Img) -> ExtendedColorType {
    match img.mode {
        Mode::One | Mode::L => ExtendedColorType::L8,
        Mode::La => ExtendedColorType::La8,
        Mode::Rgb | Mode::Hsv => ExtendedColorType::Rgb8,
        Mode::Rgba => ExtendedColorType::Rgba8,
    }
}

fn write_png(img: &Img, small: bool) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    let level = if small { png::CompressionType::Best } else { png::CompressionType::Default };
    png::PngEncoder::new_with_quality(&mut out, level, png::FilterType::Adaptive)
        .write_image(&img.data, img.w as u32, img.h as u32, color_of(img))
        .map_err(|e| e.to_string())?;
    Ok(out)
}

fn dynamic(img: &Img) -> Res<DynamicImage> {
    let (w, h, data) = (img.w as u32, img.h as u32, img.data.clone());
    let made = match img.mode {
        Mode::One | Mode::L => image::GrayImage::from_raw(w, h, data).map(DynamicImage::ImageLuma8),
        Mode::La => image::GrayAlphaImage::from_raw(w, h, data).map(DynamicImage::ImageLumaA8),
        Mode::Rgb | Mode::Hsv => image::RgbImage::from_raw(w, h, data).map(DynamicImage::ImageRgb8),
        Mode::Rgba => image::RgbaImage::from_raw(w, h, data).map(DynamicImage::ImageRgba8),
    };
    made.ok_or_else(|| "the picture's size and bytes differ".into())
}

/// A Windows icon: every picture in it as PNG (Vista and later read those).
fn write_ico(pics: &[&Img]) -> Res<Vec<u8>> {
    let mut head = vec![0, 0, 1, 0];
    head.extend((pics.len() as u16).to_le_bytes());
    let mut body = Vec::new();
    for pic in pics {
        if pic.w > 256 || pic.h > 256 {
            return Err("an icon's pictures are at most 256 x 256".into());
        }
        let png = write_png(&pic.convert(Mode::Rgba), true)?;
        // 0 stands for 256.
        head.extend([pic.w as u8, pic.h as u8, 0, 0, 0, 0, 32, 0]);
        head.extend((png.len() as u32).to_le_bytes());
        head.extend(((6 + 16 * pics.len() + body.len()) as u32).to_le_bytes());
        body.extend(png);
    }
    head.extend(body);
    Ok(head)
}

/// A macOS icon from one square picture, in every size Finder asks for.
fn write_icns(img: &Img) -> Res<Vec<u8>> {
    const SIZES: [(&[u8; 4], usize); 8] = [
        (b"ic07", 128),
        (b"ic08", 256),
        (b"ic09", 512),
        (b"ic10", 1024),
        (b"ic11", 32),
        (b"ic12", 64),
        (b"ic13", 256),
        (b"ic14", 512),
    ];
    let img = img.convert(Mode::Rgba);
    let mut body = Vec::new();
    for (kind, side) in SIZES {
        let part = [0.0, 0.0, img.w as f64, img.h as f64];
        let png = write_png(&crate::shape::resize(&img, side, side, crate::shape::Filter::Lanczos, part)?, true)?;
        body.extend(kind);
        body.extend((png.len() as u32 + 8).to_be_bytes());
        body.extend(png);
    }
    let mut out = b"icns".to_vec();
    out.extend((body.len() as u32 + 8).to_be_bytes());
    out.extend(body);
    Ok(out)
}

/// `pics`: the picture, then an animation's or icon's other pictures.
/// Options: `quality`, `full_color` (JPEG), `optimize`, `durations` (ms per picture), `loop`.
pub fn write(pics: &[&Img], format: &str, options: &Value) -> Res<Vec<u8>> {
    let img = *pics.first().ok_or("nothing to save")?;
    if img.w == 0 || img.h == 0 {
        return Err("cannot write empty image".into());
    }
    let refuse = || format!("cannot write mode {} as {format}", img.mode.name());
    if img.mode == Mode::Hsv {
        return Err(refuse());
    }
    let mut out = Vec::new();
    let failed = |e: image::ImageError| e.to_string();
    match format {
        "PNG" => return write_png(img, options["optimize"].as_bool().unwrap_or(false)),
        "ICO" => return write_ico(pics),
        "ICNS" => return write_icns(img),
        "JPEG" => {
            if img.mode.has_alpha() {
                return Err(refuse());
            }
            use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
            let quality = options["quality"].as_i64().unwrap_or(75).clamp(1, 100) as u8;
            let side = |n: usize| u16::try_from(n).map_err(|_| "a JPEG is at most 65535 pixels a side".to_string());
            let mut encoder = Encoder::new(&mut out, quality);
            // Half the color detail, as Pillow and cameras do: about half the size.
            let full = options["full_color"].as_bool().unwrap_or(false);
            encoder.set_sampling_factor(if full { SamplingFactor::F_1_1 } else { SamplingFactor::F_2_2 });
            encoder.set_optimized_huffman_tables(options["optimize"].as_bool().unwrap_or(false));
            let color = if img.bands() == 1 { ColorType::Luma } else { ColorType::Rgb };
            encoder.encode(&img.data, side(img.w)?, side(img.h)?, color).map_err(|e| e.to_string())?;
        }
        // ponytail: always lossless (the only WebP this encoder writes), so `quality` makes no
        // smaller file; add a lossy encoder if a caller needs small WebP photos.
        "WEBP" => {
            let img = img.convert(if img.mode.has_alpha() { Mode::Rgba } else { Mode::Rgb });
            webp::WebPEncoder::new_lossless(&mut out)
                .write_image(&img.data, img.w as u32, img.h as u32, color_of(&img))
                .map_err(failed)?;
        }
        "GIF" => {
            let mut encoder = gif::GifEncoder::new(&mut out);
            if options["loop"].is_i64() {
                encoder.set_repeat(gif::Repeat::Infinite).map_err(failed)?;
            }
            for (i, pic) in pics.iter().enumerate() {
                let ms = options["durations"][i].as_u64().unwrap_or(100) as u32;
                let pic = pic.convert(Mode::Rgba);
                let buffer = image::RgbaImage::from_raw(pic.w as u32, pic.h as u32, pic.data).ok_or("bad picture size")?;
                let frame = image::Frame::from_parts(buffer, 0, 0, image::Delay::from_numer_denom_ms(ms, 1));
                encoder.encode_frame(frame).map_err(failed)?;
            }
        }
        "BMP" | "TIFF" | "TGA" => {
            let kind = NAMES.iter().find(|(_, n)| *n == format).map(|(f, _)| *f).ok_or_else(refuse)?;
            let mut buffer = Cursor::new(Vec::new());
            dynamic(img)?.write_to(&mut buffer, kind).map_err(failed)?;
            out = buffer.into_inner();
        }
        other => return Err(format!("unknown file extension or format: {other}")),
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(mode: Mode) -> Img {
        let n = mode.bands();
        let data = (0..12 * 8 * n).map(|i| if mode.has_alpha() && i % n == n - 1 { 255 } else { (i * 7 % 251) as u8 }).collect();
        Img::from_bytes(mode, 12, 8, data).unwrap()
    }

    #[test]
    fn what_is_written_reads_back_the_same() {
        for (format, mode) in [("PNG", Mode::Rgba), ("PNG", Mode::L), ("PNG", Mode::La), ("WEBP", Mode::Rgba), ("BMP", Mode::Rgb), ("TIFF", Mode::Rgba)] {
            let img = picture(mode);
            let file = write(&[&img], format, &json!({})).unwrap();
            let about = describe(&file, "").unwrap();
            assert_eq!((about["format"].as_str(), &about["size"]), (Some(format), &json!([12, 8])));
            assert_eq!(read(&file, "", 0).unwrap(), img, "{format} {mode:?}");
        }
        let img = picture(Mode::Rgba);
        let tga = write(&[&img], "TGA", &json!({})).unwrap();
        assert_eq!(read(&tga, "tga", 0).unwrap(), img);
    }

    #[test]
    fn a_jpeg_has_no_alpha_and_junk_is_no_picture() {
        assert!(write(&[&picture(Mode::Rgba)], "JPEG", &json!({})).unwrap_err().contains("RGBA"));
        let file = write(&[&picture(Mode::Rgb)], "JPEG", &json!({"quality": 90})).unwrap();
        assert_eq!(describe(&file, "").unwrap()["mode"], "RGB");
        assert_eq!(describe(b"hello there", "png").unwrap_err(), UNKNOWN);
        assert!(read(&file[..file.len() / 3], "", 0).is_err());
    }

    #[test]
    fn an_animation_keeps_its_pictures_and_times() {
        let (a, b) = (Img::filled(Mode::Rgb, 4, 4, &[255, 0, 0]).unwrap(), Img::filled(Mode::Rgb, 4, 4, &[0, 0, 255]).unwrap());
        let file = write(&[&a, &b], "GIF", &json!({"durations": [80, 200], "loop": 0})).unwrap();
        assert_eq!(count(&file, "").unwrap(), [80, 200]);
        assert_eq!(read(&file, "", 1).unwrap().data[..4], [0, 0, 255, 255]);
        assert!(read(&file, "", 2).is_err());
    }

    #[test]
    fn icons_hold_every_size() {
        let (small, big) = (Img::filled(Mode::Rgba, 16, 16, &[1, 2, 3, 255]).unwrap(), Img::filled(Mode::Rgba, 256, 256, &[1, 2, 3, 255]).unwrap());
        let ico = write(&[&small, &big], "ICO", &json!({})).unwrap();
        assert_eq!(read(&ico, "", 0).unwrap().w, 256);
        let icns = write(&[&big], "ICNS", &json!({})).unwrap();
        assert_eq!(&icns[..4], b"icns");
        assert_eq!(u32::from_be_bytes(icns[4..8].try_into().unwrap()) as usize, icns.len());
    }
}
