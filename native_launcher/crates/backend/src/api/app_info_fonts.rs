//! Google fonts picked in Appearance, downloaded once and served from this PC
//! (`frontend/ui_web/font_cache.py`).
//!
//! The app never loads anything from the internet at runtime: the first time a font is
//! picked, its stylesheet and font files are fetched from Google Fonts into App Data, and the
//! panel loads them from the local page server (`/__fonts/<slug>/…`, [`font_file`]) after that.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::Api;
use crate::store::pyjson::pystr;

const CSS_HOST: &str = "https://fonts.googleapis.com/css2";
const FONT_HOST: &str = "https://fonts.gstatic.com/";
/// Google serves woff2 only to browsers it recognises.
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
const MAX_CSS_BYTES: usize = 256 * 1024;
const MAX_FONT_BYTES: usize = 2 * 1024 * 1024;
const MAX_FILES: usize = 120;

static FAMILY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9 ]{0,63}$").unwrap());
static SLUG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,63}$").unwrap());
static FILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:font\.css|\d{1,3}\.woff2)$").unwrap());
static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"url\((https://fonts\.gstatic\.com/[^)\s'"]+)\)"#).unwrap());
static NOT_SLUG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z0-9]+").unwrap());
/// One download at a time: two windows picking the same font fetch it once.
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn fonts_dir() -> PathBuf {
    crate::app_data_dir().join("fonts")
}

pub fn font_slug(family: &str) -> String {
    NOT_SLUG.replace_all(&family.trim().to_lowercase(), "-").trim_matches('-').to_string()
}

/// One URL's body, refused past `limit` bytes.
async fn get(client: &reqwest::Client, url: &str, limit: usize) -> Result<Vec<u8>, String> {
    let mut reply = client.get(url).header("User-Agent", BROWSER_UA).header("Accept", "text/css,*/*;q=0.1").send().await.map_err(|e| e.to_string())?;
    if !reply.status().is_success() {
        let status = reply.status();
        return Err(format!("HTTP Error {}: {}", status.as_u16(), status.canonical_reason().unwrap_or("")));
    }
    let mut data = Vec::new();
    while let Some(chunk) = reply.chunk().await.map_err(|e| e.to_string())? {
        data.extend_from_slice(&chunk);
        if data.len() > limit {
            return Err("font download too big".into());
        }
    }
    Ok(data)
}

/// `cache_google_font`: download `family` once; `{ok, href, cached}` or `{ok: false, error}`.
pub async fn cache_google_font(family: &str) -> Value {
    let name = family.trim().trim_matches(|ch| ch == '\'' || ch == '"');
    if !FAMILY.is_match(name) {
        return json!({"ok": false, "error": "not a font family name"});
    }
    let slug = font_slug(name);
    let folder = fonts_dir().join(&slug);
    let href = format!("/__fonts/{slug}/font.css");
    let _one = LOCK.lock().await;
    if folder.join("font.css").is_file() {
        return json!({"ok": true, "href": href, "cached": true});
    }
    let part = folder.with_file_name(format!("{slug}.part"));
    match download(name, &slug, &folder, &part).await {
        Ok(None) => json!({"ok": true, "href": href, "cached": false}),
        Ok(Some(missing)) => json!({"ok": false, "error": missing}),
        Err(failed) => {
            let _ = tokio::fs::remove_dir_all(&part).await;
            json!({"ok": false, "error": format!("couldn't download {name}: {failed}")})
        }
    }
}

/// The stylesheet and its files into `part`, then moved to `folder`; `Some(why)` when
/// Google has no such font.
async fn download(name: &str, slug: &str, folder: &Path, part: &Path) -> Result<Option<String>, String> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().map_err(|e| e.to_string())?;
    let query = format!("family={}&display=swap", form(&format!("{name}:wght@400;500;600;700")));
    let mut css = String::from_utf8_lossy(&get(&client, &format!("{CSS_HOST}?{query}"), MAX_CSS_BYTES).await?).into_owned();
    let mut urls: Vec<String> = Vec::new();
    for found in URL.captures_iter(&css) {
        if !urls.contains(&found[1].to_string()) {
            urls.push(found[1].to_string());
        }
    }
    if urls.is_empty() || urls.len() > MAX_FILES {
        return Ok(Some(format!("Google Fonts has no font named '{name}'")));
    }
    tokio::fs::create_dir_all(part).await.map_err(|e| e.to_string())?;
    for (i, url) in urls.iter().enumerate() {
        if !url.starts_with(FONT_HOST) {
            continue;
        }
        tokio::fs::write(part.join(format!("{i}.woff2")), get(&client, url, MAX_FONT_BYTES).await?).await.map_err(|e| e.to_string())?;
        css = css.replace(&format!("url({url})"), &format!("url(/__fonts/{slug}/{i}.woff2)"));
    }
    tokio::fs::write(part.join("font.css"), css).await.map_err(|e| e.to_string())?;
    if folder.exists() {
        let _ = tokio::fs::remove_dir_all(folder).await;
    }
    tokio::fs::rename(part, folder).await.map_err(|e| e.to_string())?;
    Ok(None)
}

/// `urllib.parse.urlencode`'s quoting of one value (`quote_plus`).
fn form(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => out.push(byte as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `font_file`: a cached font file for the page server, never outside the fonts folder.
pub fn font_file(slug: &str, name: &str) -> Option<PathBuf> {
    if !SLUG.is_match(slug) || !FILE.is_match(name) {
        return None;
    }
    let root = fonts_dir().canonicalize().ok()?;
    let path = root.join(slug).join(name).canonicalize().ok()?;
    (path.starts_with(&root) && path.is_file()).then_some(path)
}

/// Panel method `cache_font(family)`.
pub async fn cache_font(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let family = args.get("family").filter(|v| !v.is_null()).map(pystr).unwrap_or_default();
    Ok(cache_google_font(&family).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_slugs_and_files_are_checked_as_python_checks_them() {
        assert_eq!(font_slug("  Open Sans "), "open-sans");
        assert!(FAMILY.is_match("Open Sans") && !FAMILY.is_match("../x") && !FAMILY.is_match(" Inter"));
        assert!(FILE.is_match("font.css") && FILE.is_match("12.woff2") && !FILE.is_match("1234.woff2"));
        assert_eq!(form("Open Sans:wght@400;500"), "Open+Sans%3Awght%40400%3B500");
        assert_eq!(font_file("../etc", "font.css"), None);
    }
}
