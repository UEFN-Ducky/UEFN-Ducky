//! Document steps (`automations/pdfops.py`): the text of a PDF, and the pictures in it.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::files::{file_ref, name_of, path_of, with_url};
use super::Fields;

const MAX_PAGES: usize = 2000;
const MAX_IMAGES: usize = 200;

pub const TYPES: [&str; 2] = ["pdf.text", "pdf.images"];

#[allow(clippy::disallowed_methods)] // the run's blocking thread
fn reader(inputs: &Fields) -> Result<(lopdf::Document, PathBuf), String> {
    let path = path_of(inputs.get("pdf").unwrap_or(&Value::Null));
    if path.is_empty() {
        return Err("Nothing in PDF: wire a PDF in or pick one in the details.".into());
    }
    if !Path::new(&path).is_file() {
        return Err(format!("PDF {} isn't on this PC any more.", name_of(&path)));
    }
    let mut doc = lopdf::Document::load(&path).map_err(|e| e.to_string())?;
    if doc.is_encrypted() && doc.decrypt("").is_err() {
        return Err(format!("{} is password protected.", name_of(&path)));
    }
    Ok((doc, PathBuf::from(path)))
}

/// `_pages`: "1-3, 5" → [0, 1, 2, 4]; blank = every page.
pub fn pages(raw: &Value, count: usize) -> Result<Vec<usize>, String> {
    let text = super::py_text(raw).trim().to_string();
    if text.is_empty() || !super::super::expr::truthy(raw) {
        return Ok((0..count.min(MAX_PAGES)).collect());
    }
    let bad = || format!("Pages should look like 1-3, 5 (not {text}).");
    let int = |s: &str, default: i64| -> Result<i64, String> { if s.is_empty() { Ok(default) } else { s.parse::<i64>().map_err(|_| bad()) } };
    let mut out: Vec<usize> = Vec::new();
    for part in text.replace(' ', "").split(',').filter(|p| !p.is_empty()) {
        let (first, last) = match part.split_once('-') {
            Some((a, b)) => (int(a, 1)?, int(b, count as i64)?),
            None => {
                let n = int(part, 0).and_then(|n| if part.is_empty() { Err(bad()) } else { Ok(n) })?;
                (n, n)
            }
        };
        for page in first.max(1)..=last.min(count as i64) {
            let index = (page - 1) as usize;
            if !out.contains(&index) {
                out.push(index);
            }
        }
    }
    if out.is_empty() {
        return Err(format!("None of those pages exist; it has {count}."));
    }
    out.truncate(MAX_PAGES);
    Ok(out)
}

fn pick<'a>(inputs: &'a Fields, cfg: &'a Fields) -> &'a Value {
    inputs.get("pages").filter(|v| super::super::expr::truthy(v)).or(cfg.get("pages")).unwrap_or(&Value::Null)
}

fn text(cfg: &Fields, inputs: &Fields) -> Result<Fields, String> {
    let (doc, source) = reader(inputs)?;
    let numbers: Vec<u32> = doc.get_pages().keys().copied().collect();
    let chosen = pages(pick(inputs, cfg), numbers.len())?;
    let parts: Vec<String> = chosen.iter().map(|i| doc.extract_text(&[numbers[*i]]).unwrap_or_default().trim().to_string()).collect();
    let joined = parts.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join("\n\n");
    let chars = joined.chars().count();
    Ok([
        ("ok".to_string(), json!(true)),
        ("outputs".to_string(), json!({"text": joined, "page_texts": parts})),
        ("result".to_string(), json!({"file": name_of(&source.to_string_lossy()), "pages": chosen.len(), "characters": chars})),
    ]
    .into_iter()
    .collect())
}

/// One picture as PNG when it decodes (JPEG, 8-bit RGB / gray), else its raw bytes.
fn picture(img: &lopdf::xobject::PdfImage) -> (Option<image::DynamicImage>, Vec<u8>) {
    let filters = img.filters.clone().unwrap_or_default();
    let raw = img.content.to_vec();
    if filters.iter().any(|f| f == "DCTDecode") {
        return (image::load_from_memory(&raw).ok(), raw);
    }
    let (w, h) = (img.width as u32, img.height as u32);
    let pixels = if filters.iter().any(|f| f == "FlateDecode") {
        use std::io::Read;
        let mut out = Vec::new();
        if flate2::read::ZlibDecoder::new(raw.as_slice()).read_to_end(&mut out).is_err() {
            return (None, raw);
        }
        out
    } else if filters.is_empty() {
        raw.clone()
    } else {
        return (None, raw);
    };
    let space = img.color_space.clone().unwrap_or_default();
    let decoded = match (space.as_str(), img.bits_per_component) {
        ("DeviceRGB", Some(8)) => image::RgbImage::from_raw(w, h, pixels).map(image::DynamicImage::ImageRgb8),
        ("DeviceGray", Some(8)) => image::GrayImage::from_raw(w, h, pixels).map(image::DynamicImage::ImageLuma8),
        _ => None,
    };
    (decoded, raw)
}

#[allow(clippy::disallowed_methods)]
fn images(cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Result<Fields, String> {
    let (doc, source) = reader(inputs)?;
    let ids: Vec<lopdf::ObjectId> = doc.get_pages().values().copied().collect();
    let chosen = pages(pick(inputs, cfg), ids.len())?;
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let mut found: Vec<Value> = Vec::new();
    for page in chosen {
        for (n, img) in doc.get_page_images(ids[page]).unwrap_or_default().iter().enumerate() {
            if found.len() >= MAX_IMAGES {
                break;
            }
            let name = format!("Im{}", img.id.0);
            let target = match picture(img) {
                (Some(decoded), _) => {
                    let target = folder.join(format!("page{}-{}-{name}.png", page + 1, n + 1));
                    decoded.save_with_format(&target, image::ImageFormat::Png).map_err(|e| e.to_string())?;
                    target
                }
                (None, raw) => {
                    let target = folder.join(format!("page{}-{}-{name}.bin", page + 1, n + 1));
                    std::fs::write(&target, raw).map_err(|e| e.to_string())?;
                    target
                }
            };
            found.push(with_url(data_dir, &file_ref(&target.to_string_lossy(), "image")));
        }
    }
    let count = found.len();
    Ok([
        ("ok".to_string(), json!(true)),
        ("outputs".to_string(), json!({"images": found, "count": count})),
        ("result".to_string(), json!({"file": name_of(&source.to_string_lossy()), "images": count})),
    ]
    .into_iter()
    .collect())
}

/// One document step, or None when `ntype` isn't one.
pub fn run(ntype: &str, cfg: &Fields, inputs: &Fields, folder: &Path, data_dir: &Path) -> Option<Result<Fields, String>> {
    Some(match ntype {
        "pdf.text" => text(cfg, inputs),
        "pdf.images" => images(cfg, inputs, folder, data_dir),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_lists_like_python() {
        assert_eq!(pages(&json!("1-3, 5"), 10), Ok(vec![0, 1, 2, 4]));
        assert_eq!(pages(&json!(""), 3), Ok(vec![0, 1, 2]));
        assert_eq!(pages(&json!("-2"), 5), Ok(vec![0, 1]));
        assert_eq!(pages(&json!("4-"), 5), Ok(vec![3, 4]));
        assert_eq!(pages(&json!("9"), 3), Err("None of those pages exist; it has 3.".into()));
        assert_eq!(pages(&json!("a"), 3), Err("Pages should look like 1-3, 5 (not a).".into()));
    }
}
