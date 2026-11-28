//! One answer from a model for the workflow model steps (Ask a model, Ask about an image,
//! Extract data, Translate, Pick from a list): `backend/automations/llm_complete.py`.
//!
//! The model gateways (the providers' clients, a coding agent's one-shot answer) are Store
//! plugins, so the answer itself is the plugin host's `complete` op, as voice asks it
//! (`agent::providers::voice`). What is done here: the prompt check, and the pictures read,
//! scaled for the model and sent inline.

use std::path::Path;
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};

use super::graph::text;
use super::services;

/// `_MAX_IMAGE_BYTES`, `_MAX_IMAGE_SIDE`.
const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_IMAGE_SIDE: u32 = 2048;
const JPEG_QUALITY: u8 = 88;
/// A model sees these as they are; any other picture is sent as a JPEG.
const SENT_AS_IS: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];
/// `complete_prompt`'s wait for an answer.
const ANSWER_WAIT: Duration = Duration::from_secs(180);

/// `mimetypes.guess_type(name)[0] or "image/png"`, for the picture types.
fn mime_of(name: &str) -> &'static str {
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" | "jpe" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "ico" => "image/vnd.microsoft.icon",
        "svg" => "image/svg+xml",
        _ => "image/png",
    }
}

/// `image_attachment(path)`: a picture for a vision model, `{kind, name, mime,
/// data_base64}`; a big one or one a model can't read is scaled into 2048 px and sent as a
/// JPEG. Reads the file: call it off the async threads.
#[allow(clippy::disallowed_methods)] // the run's own blocking thread
pub fn image_attachment(path: &str) -> Result<Value, String> {
    let source = Path::new(path);
    let name = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !source.is_file() {
        return Err(format!("Image {name} isn't on this PC any more."));
    }
    let mut data = std::fs::read(source).map_err(|e| e.to_string())?;
    let mut mime = mime_of(&name);
    if data.len() > MAX_IMAGE_BYTES || !SENT_AS_IS.contains(&mime) {
        let img = image::ImageReader::open(source).map_err(|e| e.to_string())?.with_guessed_format().map_err(|e| e.to_string())?.decode().map_err(|e| e.to_string())?;
        // `thumbnail`: inside the box, never larger than it was.
        let img = if img.width() > MAX_IMAGE_SIDE || img.height() > MAX_IMAGE_SIDE { img.thumbnail(MAX_IMAGE_SIDE, MAX_IMAGE_SIDE) } else { img };
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY).encode_image(&image::DynamicImage::ImageRgb8(img.to_rgb8())).map_err(|e| e.to_string())?;
        (data, mime) = (out, "image/jpeg");
    }
    Ok(json!({"kind": "image", "name": name, "mime": mime, "data_base64": base64::engine::general_purpose::STANDARD.encode(data)}))
}

/// What the plugin host's `complete` op is sent: the node's model pick ("" = the app's
/// default; the host resolves it to a gateway as `_model_choice` does), the system prompt,
/// the prompt and the pictures. Err: why there is nothing to ask.
pub fn request(model: &str, system: &str, prompt: &str, images: &[String]) -> Result<Value, String> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err("prompt required".into());
    }
    let attachments = images.iter().map(|path| image_attachment(path)).collect::<Result<Vec<_>, _>>()?;
    Ok(json!({"model": model, "system": system, "prompt": prompt, "attachments": attachments, "usage_agent": "workflow"}))
}

/// `complete_prompt`: the model's text and the model that answered.
pub async fn complete(model: &str, system: &str, prompt: &str, images: &[String]) -> Result<(String, String), String> {
    let (model, system, prompt, images) = (model.to_string(), system.to_string(), prompt.to_string(), images.to_vec());
    let fields = tokio::task::spawn_blocking(move || request(&model, &system, &prompt, &images)).await.map_err(|e| e.to_string())??;
    let out = services::plugin_op("", "complete", fields, ANSWER_WAIT).await?;
    if out.get("ok") != Some(&Value::Bool(true)) {
        let why = text(out.get("error")).trim().to_string();
        return Err(if why.is_empty() { "The model didn't answer.".into() } else { why });
    }
    Ok((text(out.get("text")), text(out.get("model"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_is_needed_and_a_missing_picture_says_so() {
        assert_eq!(request("", "", "  ", &[]), Err("prompt required".into()));
        let asked = request("openai:gpt-6", "Be short", " hi ", &[]).unwrap();
        assert_eq!(asked, json!({"model": "openai:gpt-6", "system": "Be short", "prompt": "hi", "attachments": [], "usage_agent": "workflow"}));
        let gone = std::env::temp_dir().join("ducky-llm-test-gone.png");
        assert_eq!(request("", "", "hi", &[gone.display().to_string()]), Err("Image ducky-llm-test-gone.png isn't on this PC any more.".into()));
    }

    #[test]
    fn a_picture_a_model_cant_read_goes_as_a_jpeg_inside_2048() {
        let dir = std::env::temp_dir().join(format!("ducky-llm-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (small, odd) = (dir.join("small.png"), dir.join("wide.bmp"));
        image::RgbImage::new(8, 8).save(&small).unwrap();
        image::RgbImage::new(3000, 10).save(&odd).unwrap();
        let kept = image_attachment(&small.display().to_string()).unwrap();
        assert_eq!((kept["mime"].as_str(), kept["name"].as_str()), (Some("image/png"), Some("small.png")));
        assert_eq!(base64::engine::general_purpose::STANDARD.decode(kept["data_base64"].as_str().unwrap()).unwrap(), std::fs::read(&small).unwrap());
        let sent = image_attachment(&odd.display().to_string()).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD.decode(sent["data_base64"].as_str().unwrap()).unwrap();
        let back = image::load_from_memory(&bytes).unwrap();
        assert_eq!((sent["mime"].as_str(), back.width() <= 2048, back.height() >= 1), (Some("image/jpeg"), true, true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mimes_are_pythons() {
        assert_eq!([mime_of("a.PNG"), mime_of("a.jpg"), mime_of("a.bmp"), mime_of("noext")], ["image/png", "image/jpeg", "image/bmp", "image/png"]);
    }
}
