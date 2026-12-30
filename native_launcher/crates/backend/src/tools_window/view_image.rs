//! `view_image` (`workspace_code.view_image` + `model_picture`): a picture the person sent,
//! a capture Ducky saved, or an image in a project, handed to the model.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use base64::Engine;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::images::{thumb_size, MAX_BYTES, MODEL_SIDE};
use crate::skills::discovery::resolved;
use crate::store::pyjson::repr;
use crate::tools::core::{arg_bool, arg_str, error, text, tool_json, Access};

const TOOL: &str = "view_image";
const SUFFIXES: [&str; 6] = [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"];
const AS_IS: [&str; 4] = [".png", ".jpg", ".jpeg", ".webp"];
const MAX_FILE: u64 = 20 * 1024 * 1024;
/// `model_picture.MAX_SIDE`: what full_size=true may send.
pub const MAX_SIDE: u32 = 1920;
/// A picture this light that also fits [`MODEL_SIDE`] is kept as it is.
const LIGHT: usize = 200 * 1024;

fn be16(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?)))
}

fn le16(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?)))
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// A picture's size from its header (png, jpeg, gif, webp, bmp), as PIL's `Image.open` reads
/// it; None when the bytes are none of those.
pub fn header_size(b: &[u8]) -> Option<(u32, u32)> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") && b.get(12..16)? == b"IHDR" {
        let w = u32::from_be_bytes(b.get(16..20)?.try_into().ok()?);
        return Some((w, u32::from_be_bytes(b.get(20..24)?.try_into().ok()?)));
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return Some((le16(b, 6)?, le16(b, 8)?));
    }
    if b.starts_with(b"BM") {
        return Some(((le32(b, 18)? as i32).unsigned_abs(), (le32(b, 22)? as i32).unsigned_abs()));
    }
    if b.starts_with(b"RIFF") && b.get(8..12)? == b"WEBP" {
        return match b.get(12..16)? {
            b"VP8 " => Some((le16(b, 26)? & 0x3fff, le16(b, 28)? & 0x3fff)),
            b"VP8L" => {
                let bits = le32(b, 21)?;
                Some((1 + (bits & 0x3fff), 1 + ((bits >> 14) & 0x3fff)))
            }
            b"VP8X" => Some((1 + (le32(b, 24)? & 0xff_ffff), 1 + (le32(b, 27)? & 0xff_ffff))),
            _ => None,
        };
    }
    if b.starts_with(&[0xff, 0xd8]) {
        let mut at = 2;
        while at + 4 <= b.len() {
            if b[at] != 0xff {
                return None;
            }
            let marker = b[at + 1];
            if marker == 0xff {
                at += 1;
                continue;
            }
            if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
                return Some((be16(b, at + 7)?, be16(b, at + 5)?));
            }
            at += 2 + be16(b, at + 2)? as usize;
        }
    }
    None
}

fn suffix(path: &str) -> String {
    let lower = path.to_lowercase();
    SUFFIXES.iter().find(|s| lower.ends_with(**s)).map(|s| s.to_string()).unwrap_or_default()
}

fn mime(suffix: &str) -> &'static str {
    match suffix {
        ".jpg" | ".jpeg" => "image/jpeg",
        ".webp" => "image/webp",
        _ => "image/png",
    }
}

/// `model_picture`: (bytes, mime) — the file itself when it already fits, else scaled to
/// `side` as PNG (falling back to JPEG quality 85 if the PNG still exceeds `MAX_BYTES`).
pub fn model_picture(raw: &[u8], suffix: &str, name: &str, side: u32) -> Result<(Vec<u8>, &'static str), String> {
    let side = side.clamp(1, MAX_SIDE);
    let Some((w, h)) = header_size(raw) else { return Err(format!("Not a picture Ducky can open: {name}")) };
    if AS_IS.contains(&suffix) && raw.len() <= MAX_BYTES && w.max(h) <= side {
        return Ok((raw.to_vec(), mime(suffix)));
    }
    let mut img = image::load_from_memory(raw).map_err(|_| format!("Not a picture Ducky can open: {name}"))?;
    let (tw, th) = thumb_size(img.width(), img.height(), side);
    if tw < img.width() || th < img.height() {
        img = img.resize_exact(tw, th, FilterType::Lanczos3);
    }
    let encoded = if img.color().has_alpha() {
        DynamicImage::ImageRgba8(img.to_rgba8())
    } else {
        DynamicImage::ImageRgb8(img.to_rgb8())
    };
    let mut png_bytes = Vec::new();
    encoded
        .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
        .map_err(|_| format!("Not a picture Ducky can open: {name}"))?;
    if png_bytes.len() <= MAX_BYTES {
        return Ok((png_bytes, "image/png"));
    }
    let mut jpg_bytes = Vec::new();
    let rgb = DynamicImage::ImageRgb8(img.to_rgb8());
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg_bytes, 85);
    enc.encode_image(&rgb).map_err(|_| format!("Not a picture Ducky can open: {name}"))?;
    Ok((jpg_bytes, "image/jpeg"))
}

/// UEFN's `Saved/DuckyPreviews`: the asset pictures Ducky's preview plugin renders there
/// (`preview_asset`, `capture_asset_image`). None without a local app data folder.
fn uefn_previews_dir() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(local).join("UnrealEditorFortnite").join("Saved").join("DuckyPreviews"))
}

/// A picture Ducky made in its own data folder `data` (tool captures and their subfolders,
/// plugin renders, this chat's sandbox) or in UEFN's `previews` folder. Pictures only, never
/// the keys and databases beside them; chat files stay with `Access::chat_file`, another
/// chat's sandbox stays out. A relative path is the open project's, never one of these:
/// resolved against the app's own folder (inside `data`) it would hide the project's file.
fn own_picture(raw: &str, data: &Path, previews: Option<&Path>, conv_id: &str) -> Option<PathBuf> {
    if !Path::new(raw).is_absolute() {
        return None;
    }
    let full = resolved(Path::new(raw));
    if suffix(&full.to_string_lossy()).is_empty() {
        return None;
    }
    if previews.is_some_and(|dir| crate::files::paths::rel_from_root(&full, dir).is_some_and(|rel| rel != ".")) {
        return Some(full);
    }
    let rel = crate::files::paths::rel_from_root(&full, data)?;
    let mut parts = rel.split('/');
    match parts.next()?.to_lowercase().as_str() {
        "chats" => None,
        "sandboxes" if conv_id.is_empty() || parts.next() != Some(conv_id) => None,
        _ => Some(full),
    }
}

/// `raw` is a picture Ducky made in its own data folder, which `view_image` opens where it is.
pub fn is_own_picture(raw: &str, conv_id: &str) -> bool {
    own_picture(raw, &crate::app_data_dir(), uefn_previews_dir().as_deref(), conv_id).is_some()
}

/// `_image_path`: the picture's full path, or why it can't be read.
async fn image_path(raw: &str, who: &Value) -> Result<PathBuf, String> {
    if raw.is_empty() {
        return Err("path is required".into());
    }
    let quoted = repr(&json!(raw));
    if suffix(raw).is_empty() {
        return Err(format!("Not a picture ({}): {quoted}", SUFFIXES.join(", ")));
    }
    let access = Access::of(who).await?;
    let full = match access.chat_file(raw)? {
        Some(p) => p,
        None => match own_picture(raw, &crate::app_data_dir(), uefn_previews_dir().as_deref(), &access.conv_id) {
            Some(p) => p,
            None => access.resolve(raw)?,
        },
    };
    let size = tokio::fs::metadata(&full).await.ok().filter(|m| m.is_file()).map(|m| m.len());
    match size {
        None => Err(format!("No such picture: {quoted}")),
        Some(n) if n > MAX_FILE => Err(format!("Picture is over {} MB: {quoted}", MAX_FILE / (1024 * 1024))),
        Some(_) => Ok(full),
    }
}

/// The copy of a picture a chat keeps: a JPEG no bigger than what the model saw, turned the
/// way its EXIF says, on white where it is see-through. None when `raw` is light already,
/// is no picture (a sealed file) or would not get smaller.
pub fn small_jpeg(raw: &[u8]) -> Option<Vec<u8>> {
    let (w, h) = header_size(raw)?;
    // A JPEG that fits is never encoded again: each round would only blur it.
    if w.max(h) <= MODEL_SIDE && (raw.len() <= LIGHT || raw.starts_with(&[0xff, 0xd8])) {
        return None;
    }
    let mut decoder = ImageReader::new(Cursor::new(raw)).with_guessed_format().ok()?.into_decoder().ok()?;
    let turn = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).ok()?;
    let (tw, th) = thumb_size(img.width(), img.height(), MODEL_SIDE);
    if (tw, th) != (img.width(), img.height()) {
        img = img.resize_exact(tw, th, FilterType::Triangle);
    }
    img.apply_orientation(turn);
    let rgb = if img.color().has_alpha() {
        let seen = img.to_rgba8();
        image::RgbImage::from_fn(seen.width(), seen.height(), |x, y| {
            let [r, g, b, a] = seen.get_pixel(x, y).0.map(u32::from);
            image::Rgb([r, g, b].map(|c| ((c * a + 255 * (255 - a)) / 255) as u8))
        })
    } else {
        img.to_rgb8()
    };
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(&rgb).ok()?;
    (out.len() < raw.len()).then_some(out)
}

/// Keep a viewed picture in `dir`, small and once: the name carries its content's hash, so
/// looking at the same picture again writes nothing. The file's name.
#[allow(clippy::disallowed_methods)] // inside spawn_blocking
fn keep_viewed(dir: &Path, stem: &str, suffix: &str, raw: &[u8]) -> Option<String> {
    let safe: String = stem.chars().map(|c| if c.is_ascii_alphanumeric() || "_-".contains(c) { c } else { '_' }).take(40).collect();
    let hash: String = Sha256::digest(raw).iter().take(6).map(|byte| format!("{byte:02x}")).collect();
    let base = format!("viewed_{safe}_{hash}");
    if let Some(kept) = [".jpg", suffix].iter().map(|end| format!("{base}{end}")).find(|name| dir.join(name).is_file()) {
        return Some(kept);
    }
    let small = small_jpeg(raw);
    let name = format!("{base}{}", if small.is_some() { ".jpg" } else { suffix });
    std::fs::write(dir.join(&name), small.as_deref().unwrap_or(raw)).ok()?;
    Some(name)
}

/// `_picture_url`: a chat's own attachment as it is; any other png/jpg/webp as a small copy
/// kept in the calling chat; nothing without a chat.
fn picture_url(full: &str, raw: &[u8], conv_id: &str) -> String {
    let chat = regex::RegexBuilder::new(r"[\\/]conversations[\\/]([^\\/]+)[\\/]attachments[\\/]([^\\/]+\.(?:png|jpe?g|webp))$").case_insensitive(true).build();
    if let Some(hit) = chat.ok().and_then(|re| re.captures(full)) {
        return crate::sandbox::attachment_url(&hit[1], &hit[2]);
    }
    if !AS_IS.contains(&suffix(full).as_str()) || conv_id.is_empty() {
        return String::new();
    }
    let stem = Path::new(full).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let kept = crate::files::media::chat_attachments_dir(conv_id, true).and_then(|dir| keep_viewed(&dir, &stem, &suffix(full), raw));
    kept.map(|name| crate::sandbox::attachment_url(conv_id, &name)).unwrap_or_default()
}

pub async fn view_image(args: Value, who: Value) -> Value {
    let raw = arg_str(&args, "path").trim().to_string();
    let full = match image_path(&raw, &who).await {
        Ok(p) => p,
        Err(e) => return error(TOOL, &e),
    };
    let side = if arg_bool(&args, "full_size") { MAX_SIDE } else { MODEL_SIDE };
    let conv = who.get("conv_id").and_then(Value::as_str).unwrap_or_default().to_string();
    #[allow(clippy::disallowed_methods)] // inside spawn_blocking
    let work = move || -> Result<(Value, Vec<u8>, &'static str), String> {
        let bytes = std::fs::read(&full).map_err(|_| format!("No such picture: {}", repr(&json!(raw))))?;
        let shown = full.to_string_lossy().replace('\\', "/");
        let name = full.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut out = json!({"path": shown, "bytes": bytes.len()});
        let url = picture_url(&full.to_string_lossy(), &bytes, &conv);
        if !url.is_empty() {
            out["media_url"] = json!(url);
        }
        let (data, mime) = model_picture(&bytes, &suffix(&name), &name, side)?;
        Ok((out, data, mime))
    };
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok((out, data, mime))) => {
            let body = text(tool_json(&out, arg_bool(&args, "pretty")));
            let picture = json!({"type": "image", "data": base64::engine::general_purpose::STANDARD.encode(data), "mimeType": mime});
            json!({"content": [body["content"][0], picture], "isError": false})
        }
        Ok(Err(e)) => error(TOOL, &e),
        Err(_) => error(TOOL, "the picture work stopped"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::capture::{png, Picture};

    fn picture(w: u32, h: u32) -> Vec<u8> {
        png(&Picture { width: w, height: h, rgb: vec![90; (w * h * 3) as usize] })
    }

    #[test]
    fn ducky_s_own_pictures_in_app_data_are_read_and_nothing_else() {
        let data = std::env::temp_dir().join("ducky-view-image-test");
        let at = |rel: &str| data.join(rel).to_string_lossy().into_owned();
        assert!(own_picture(&at("tool_captures/shot.png"), &data, None, "c1").is_some());
        assert!(own_picture(&at("tool_captures/uefn/sub/shot.png"), &data, None, "c1").is_some());
        assert!(own_picture(&at("sandboxes/c1/work/out.jpg"), &data, None, "c1").is_some());
        // Not a picture: the keys and databases in app data stay out.
        assert!(own_picture(&at("tool_captures/notes.json"), &data, None, "c1").is_none());
        assert!(own_picture(&at("settings.db"), &data, None, "c1").is_none());
        // Another chat's attachment or sandbox stays out.
        assert!(own_picture(&at("chats/projects/p/conversations/c2/attachments/a.png"), &data, None, "c1").is_none());
        assert!(own_picture(&at("sandboxes/c2/work/out.png"), &data, None, "c1").is_none());
        assert!(own_picture(&at("sandboxes/c1/work/out.png"), &data, None, "").is_none());
        // Outside app data.
        assert!(own_picture(&std::env::temp_dir().join("elsewhere.png").to_string_lossy(), &data, None, "c1").is_none());
    }

    #[test]
    fn a_relative_path_is_the_project_s_even_when_the_app_runs_inside_app_data() {
        // The installed app runs from <app data>/versions/app-<v>, so the process folder is
        // inside app data: `.ducky/handover/x.png` used to be taken as Ducky's own picture
        // there and answered "No such picture" while the project held it (Dec 23).
        let here = std::env::current_dir().unwrap();
        assert!(own_picture(".ducky/handover/look_street.png", &here, None, "c1").is_none());
        assert!(own_picture("shots/look.png", &here, None, "c1").is_none());
        assert!(own_picture(&here.join("shots/look.png").to_string_lossy(), &here, None, "c1").is_some());
    }

    #[test]
    fn uefn_previews_ducky_rendered_are_read_and_nothing_else_in_uefn_s_saved() {
        let saved = std::env::temp_dir().join("ducky-view-image-uefn").join("Saved");
        let previews = saved.join("DuckyPreviews");
        let data = std::env::temp_dir().join("ducky-view-image-test");
        let shot = previews.join("capture_1febde550d7949ab8bb9a4708ff12031.png");
        assert!(own_picture(&shot.to_string_lossy(), &data, Some(&previews), "c1").is_some());
        // Pictures only, and only in that folder: UEFN's logs and other pictures stay out.
        assert!(own_picture(&previews.join("index.json").to_string_lossy(), &data, Some(&previews), "c1").is_none());
        assert!(own_picture(&saved.join("Screenshots/shot.png").to_string_lossy(), &data, Some(&previews), "c1").is_none());
        assert!(own_picture(&shot.to_string_lossy(), &data, None, "c1").is_none());
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // the test lays the files out
    fn a_viewed_picture_is_kept_small_and_once() {
        let dir = std::env::temp_dir().join(format!("ducky-viewed-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Noise, as a screenshot's detail: a flat picture is tiny as a PNG.
        let noise = image::RgbaImage::from_fn(2000, 1000, |x, y| {
            let n = x.wrapping_mul(2_654_435_761).wrapping_add(y.wrapping_mul(40_503)) >> 7;
            image::Rgba([n as u8, (n >> 8) as u8, (n >> 16) as u8, if x < 1000 { 0 } else { 255 }])
        });
        let mut big = Vec::new();
        DynamicImage::ImageRgba8(noise).write_to(&mut Cursor::new(&mut big), ImageFormat::Png).unwrap();
        let name = keep_viewed(&dir, "my sheet", ".png", &big).unwrap();
        assert!(name.starts_with("viewed_my_sheet_") && name.ends_with(".jpg"), "{name}");
        let kept = std::fs::read(dir.join(&name)).unwrap();
        assert_eq!(header_size(&kept), Some((1280, 640)));
        assert!(kept.len() < big.len());
        // See-through is white, not black.
        let shown = image::load_from_memory(&kept).unwrap().to_rgb8();
        assert!(shown.get_pixel(100, 300).0.iter().all(|c| *c > 240));
        // The same picture again is the same file, and a kept copy is not encoded again.
        assert_eq!(keep_viewed(&dir, "my sheet", ".png", &big).as_deref(), Some(name.as_str()));
        assert_eq!(small_jpeg(&kept), None);
        // A light one stays as it is, and what is no picture is never touched.
        let small = picture(40, 20);
        let light = keep_viewed(&dir, "icon", ".png", &small).unwrap();
        assert!(light.ends_with(".png") && std::fs::read(dir.join(&light)).unwrap() == small);
        assert_eq!(small_jpeg(b"UDF1 sealed"), None);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn headers_give_the_size() {
        assert_eq!(header_size(&picture(7, 3)), Some((7, 3)));
        assert_eq!(header_size(b"GIF89a\x10\x00\x20\x00"), Some((16, 32)));
        let mut bmp = vec![0u8; 26];
        bmp[..2].copy_from_slice(b"BM");
        bmp[18..22].copy_from_slice(&5i32.to_le_bytes());
        bmp[22..26].copy_from_slice(&(-9i32).to_le_bytes());
        assert_eq!(header_size(&bmp), Some((5, 9)));
        let jpeg = [0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0, 0, 0xff, 0xc0, 0x00, 0x11, 8, 0x01, 0x2c, 0x02, 0x58];
        assert_eq!(header_size(&jpeg), Some((600, 300)));
        assert_eq!(header_size(b"not a picture"), None);
    }

    #[test]
    fn a_small_picture_goes_as_is_and_a_big_one_is_scaled() {
        let small = picture(40, 20);
        assert_eq!(model_picture(&small, ".png", "a.png", MODEL_SIDE).unwrap(), (small.clone(), "image/png"));
        let (big, mime) = model_picture(&picture(2000, 1000), ".png", "b.png", MODEL_SIDE).unwrap();
        assert_eq!((header_size(&big), mime), (Some((1280, 640)), "image/png"));
        let (full, _) = model_picture(&picture(2000, 1000), ".png", "b.png", 5000).unwrap();
        assert_eq!(header_size(&full), Some((1920, 960)));
        assert_eq!(model_picture(b"junk", ".png", "c.png", MODEL_SIDE).unwrap_err(), "Not a picture Ducky can open: c.png");
    }

    #[test]
    fn scales_rgba_png_jpeg_and_converts_bmp() {
        // RGBA screenshot PNG > MODEL_SIDE (previously failed read_own_png).
        let rgba = image::RgbaImage::from_pixel(2000, 1000, image::Rgba([40, 80, 120, 200]));
        let mut rgba_png = Vec::new();
        DynamicImage::ImageRgba8(rgba).write_to(&mut Cursor::new(&mut rgba_png), ImageFormat::Png).unwrap();
        let (scaled_rgba, mime) = model_picture(&rgba_png, ".png", "shot.png", MODEL_SIDE).unwrap();
        assert_eq!((header_size(&scaled_rgba), mime), (Some((1280, 640)), "image/png"));

        // Large JPEG > MODEL_SIDE scales to PNG.
        let rgb = image::RgbImage::from_pixel(1600, 800, image::Rgb([100, 140, 180]));
        let mut jpg = Vec::new();
        DynamicImage::ImageRgb8(rgb.clone()).write_to(&mut Cursor::new(&mut jpg), ImageFormat::Jpeg).unwrap();
        let (scaled_jpg, mime) = model_picture(&jpg, ".jpg", "photo.jpg", MODEL_SIDE).unwrap();
        assert_eq!((header_size(&scaled_jpg), mime), (Some((1280, 640)), "image/png"));

        // BMP converts to PNG even when small.
        let small_bmp_img = image::RgbImage::from_pixel(40, 20, image::Rgb([10, 20, 30]));
        let mut bmp = Vec::new();
        DynamicImage::ImageRgb8(small_bmp_img).write_to(&mut Cursor::new(&mut bmp), ImageFormat::Bmp).unwrap();
        let (out_bmp, mime) = model_picture(&bmp, ".bmp", "icon.bmp", MODEL_SIDE).unwrap();
        assert_eq!((header_size(&out_bmp), mime), (Some((40, 20)), "image/png"));
    }
}
