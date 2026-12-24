//! An extension from the Chrome Web Store: found by its link, fetched from Google, and proven. An
//! extension may read every page, so nothing gets in that the store itself didn't sign for exactly
//! this id. Free of WebView2 and of the panes: files and bytes only, on a thread of its own.
//!
//! A child of `browser_pane.rs`; [`super::extensions`] keeps what this opens.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use backend::api::browser_store;
use base64::Engine;
use p256::ecdsa::signature::hazmat::PrehashVerifier;
use p256::ecdsa::{Signature, VerifyingKey};
use p256::pkcs8::DecodePublicKey;
use p256::PublicKey;
use regex::{Captures, Regex};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The SHA-256 of the key the store signs every extension with (`kPublisherKeyHash` in Chromium's
/// `crx_verifier.cc`).
const STORE_KEY: [u8; 32] = [
    0x61, 0xf7, 0xf2, 0xa6, 0xbf, 0xcf, 0x74, 0xcd, 0x0b, 0xc1, 0xfe, 0x24, 0x97, 0xcc, 0x9b, 0x04, 0x25, 0x4c, 0x65, 0x8f, 0x79, 0xf2,
    0x14, 0x53, 0x92, 0x86, 0x7e, 0xa8, 0x36, 0x63, 0x67, 0xcf,
];
const STORE: &str = "https://clients2.google.com/service/update2/crx";
const MB: usize = 1024 * 1024;
/// The largest file that is fetched, and the largest answer about updates.
const MAX_FILE: usize = 150 * MB;
const MAX_ANSWER: usize = 4 * MB;
/// The most an extension may be, unpacked.
const MAX_FILES: usize = 20_000;
const MAX_UNPACKED: u64 = 500 * MB as u64;
/// The largest manifest or list of words that is read.
const MAX_JSON: u64 = 10 * MB as u64;
const MANIFEST: &str = "manifest.json";

const DAMAGED: &str = "The extension's file is damaged. Try again.";
const NOT_SIGNED: &str = "The Chrome Web Store didn't sign this file, so it wasn't added.";
const ANOTHER: &str = "This file belongs to another extension, so it wasn't added.";
const OLD: &str = "This extension was made for older browsers (manifest version 2) and doesn't run any more.";
const NOT_OFFERED: &str = "The Chrome Web Store doesn't offer this extension.";
const BAD_NAME: &str = "The extension has a file with a name that isn't allowed, so it wasn't added.";
const TOO_BIG: &str = "The extension is too big.";

/// A proven extension, still packed.
pub(super) struct Package {
    pub(super) id: String,
    pub(super) version: String,
    /// In the person's words: `__MSG_…__` is looked up.
    pub(super) name: String,
    pub(super) description: String,
    /// `manifest.json` as it will be written: with the maker's `key`, so the id stays the store's.
    pub(super) manifest: Value,
    /// The zip inside the file.
    pub(super) zip: Vec<u8>,
}

/// An extension's id: 32 letters a to p.
pub(super) fn is_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// The id in a Chrome Web Store link (old and new address), or a bare id: 32 letters a to p.
pub(super) fn id_of(link: &str) -> Option<String> {
    let link = link.trim();
    if is_id(link) {
        return Some(link.to_string());
    }
    let link = link.split(['?', '#']).next()?;
    let rest = link.split_once("://").map_or(Some(link), |(scheme, rest)| {
        matches!(scheme.to_ascii_lowercase().as_str(), "https" | "http").then_some(rest)
    })?;
    let (host, path) = rest.split_once('/')?;
    let path = match host.to_ascii_lowercase().as_str() {
        "chromewebstore.google.com" => path.strip_prefix("detail/")?,
        "chrome.google.com" => path.strip_prefix("webstore/detail/")?,
        _ => return None,
    };
    path.split('/').rfind(|part| is_id(part)).map(String::from)
}

/// The store's address for `asks` (`x=…`), each escaped already.
fn store_link(response: &str, engine: &str, asks: &str) -> String {
    let engine: String = engine.chars().filter(|c| c.is_ascii_digit() || *c == '.').collect();
    format!("{STORE}?response={response}&prodversion={engine}&acceptformat=crx3{asks}")
}

/// The extension's file from Google. `engine`: the browser's version ("143.0.3650.80"), which the
/// store asks to give one that fits.
pub(super) fn fetch(id: &str, engine: &str) -> Result<Vec<u8>, String> {
    if !is_id(id) {
        return Err(NOT_OFFERED.into());
    }
    let link = store_link("redirect", engine, &format!("&x=id%3D{id}%26installsource%3Dondemand%26uc"));
    match browser_store::get(&link, MAX_FILE)? {
        (200, file) if !file.is_empty() => Ok(file),
        (200 | 204 | 404, _) => Err(NOT_OFFERED.into()),
        (status, _) => Err(format!("The Chrome Web Store didn't give the extension (error {status}). Try again later.")),
    }
}

/// Which of `have` (id, version) the store has a newer version of: (id, that version).
pub(super) fn newer(have: &[(String, String)], engine: &str) -> Result<Vec<(String, String)>, String> {
    let mut found = Vec::new();
    // So many that the address stays short enough for the store.
    for some in have.chunks(20) {
        let known = some.iter().filter(|(id, version)| is_id(id) && numbers(version).is_some());
        let asks: String = known.map(|(id, version)| format!("&x=id%3D{id}%26v%3D{version}%26uc")).collect();
        if asks.is_empty() {
            continue;
        }
        let (status, answer) = browser_store::get(&store_link("updatecheck", engine, &asks), MAX_ANSWER)?;
        if status != 200 {
            return Err(format!("The Chrome Web Store didn't say what is new (error {status})."));
        }
        found.extend(newer_in(&String::from_utf8_lossy(&answer), some));
    }
    Ok(found)
}

/// [`newer`] in the store's answer.
fn newer_in(xml: &str, have: &[(String, String)]) -> Vec<(String, String)> {
    let find = |pattern: &str| Regex::new(pattern).expect("a fixed pattern");
    // Not `<app …/>`, which has nothing in it: the next one's version would be taken for its own.
    let app = find(r#"(?s)<app\s[^>]*?\bappid=["']([a-p]{32})["'](?:[^>]*[^/>])?>(.*?)</app>"#);
    let check = find(r"<updatecheck\s([^>]*)>");
    let ok = find(r#"(?:^|\s)status=["']ok["']"#);
    let version = find(r#"(?:^|\s)version=["']([0-9.]+)["']"#);
    let offered = |body: &str| {
        let says = check.captures(body)?.get(1)?.as_str().to_string();
        ok.is_match(&says).then(|| version.captures(&says).map(|c| c[1].to_string()))?
    };
    app.captures_iter(xml)
        .filter_map(|c| {
            let (id, new) = (c[1].to_string(), offered(&c[2])?);
            let (_, old) = have.iter().find(|(known, _)| *known == id)?;
            (numbers(&new)? > numbers(old)?).then_some((id, new))
        })
        .collect()
}

/// A version's numbers, to compare: 1.10 is above 1.9, and 1.0 is 1. None: it is no version.
fn numbers(version: &str) -> Option<Vec<u32>> {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let mut all: Vec<u32> = version.split('.').map(|part| part.parse().ok().filter(|_| digits(part))).collect::<Option<_>>()?;
    if all.len() > 4 {
        return None;
    }
    while all.last() == Some(&0) {
        all.pop();
    }
    Some(all)
}

// --- The proof ---------------------------------------------------------------------------------

/// The package in `file`, when the store signed it for `id`. Err: a sentence for the person.
pub(super) fn open(file: &[u8], id: &str) -> Result<Package, String> {
    open_signed(file, id, &STORE_KEY)
}

/// `store`: the SHA-256 of the key that must have signed it.
fn open_signed(file: &[u8], id: &str, store: &[u8; 32]) -> Result<Package, String> {
    let (key, zip) = proven(file, id, store)?;
    let mut files = zip::ZipArchive::new(Cursor::new(zip)).map_err(|_| DAMAGED)?;
    let mut manifest = read_json(&mut files, MANIFEST).filter(Value::is_object).ok_or(DAMAGED)?;
    if manifest["manifest_version"] != json!(3) {
        return Err(OLD.into());
    }
    // It becomes a folder's name.
    let version = manifest["version"].as_str().filter(|v| numbers(v).is_some()).ok_or(DAMAGED)?.to_string();
    let words = manifest["default_locale"]
        .as_str()
        .filter(|l| l.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)))
        .and_then(|locale| read_json(&mut files, &format!("_locales/{locale}/messages.json")))
        .unwrap_or_default();
    let said = |field: &str, most: usize| plain(&in_words(manifest[field].as_str().unwrap_or_default(), &words), most);
    let (name, description) = (said("name", 100), said("description", 300));
    manifest["key"] = json!(base64::engine::general_purpose::STANDARD.encode(key));
    let name = if name.is_empty() { id.to_string() } else { name };
    Ok(Package { id: id.to_string(), version, name, description, manifest, zip: zip.to_vec() })
}

/// The maker's key and the zip in `file`, when `store` signed them for `id`.
///
/// The file: `Cr24`, the number 3, the header's length, the header, the zip. The header (a protobuf
/// message, `crx3.proto`) has the proofs, each a key and its signature, and the signed data with
/// the id. A signature covers that data and the zip.
fn proven<'a>(file: &'a [u8], id: &str, store: &[u8; 32]) -> Result<(&'a [u8], &'a [u8]), String> {
    let number = |at: usize| file.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    if !file.starts_with(b"Cr24") || number(4) != Some(3) {
        return Err(DAMAGED.into());
    }
    let length = number(8).and_then(|n| usize::try_from(n).ok()).ok_or(DAMAGED)?;
    let (header, zip) = file[12..].split_at_checked(length).ok_or(DAMAGED)?;
    let header = fields(header).ok_or(DAMAGED)?;
    let signed = last(&header, 10_000).ok_or(DAMAGED)?;
    let id_bytes = last(&fields(signed).ok_or(DAMAGED)?, 1).filter(|b| b.len() == 16).ok_or(DAMAGED)?;

    let mut digest = Sha256::new();
    digest.update(b"CRX3 SignedData\0");
    digest.update(u32::try_from(signed.len()).map_err(|_| DAMAGED)?.to_le_bytes());
    digest.update(signed);
    digest.update(zip);
    let digest = digest.finalize();

    let (mut by_store, mut maker) = (false, None);
    for (kind, proof) in header.iter().filter(|(kind, _)| matches!(kind, 2 | 3)) {
        let proof = fields(proof).ok_or(DAMAGED)?;
        let (key, signature) = (last(&proof, 1).ok_or(DAMAGED)?, last(&proof, 2).ok_or(DAMAGED)?);
        let print = Sha256::digest(key);
        if print[..16] == *id_bytes {
            maker = Some(key);
        }
        by_store |= *kind == 3 && print[..] == store[..] && is_signed(key, signature, &digest);
    }
    if !by_store {
        return Err(NOT_SIGNED.into());
    }
    if letters(id_bytes) != id {
        return Err(ANOTHER.into());
    }
    // The store's signature covers the id, and the id is this key's: its own proof adds nothing.
    Ok((maker.ok_or(DAMAGED)?, zip))
}

/// ECDSA on P-256, of a SHA-256 digest.
fn is_signed(key: &[u8], signature: &[u8], digest: &[u8]) -> bool {
    let (Ok(key), Ok(signature)) = (PublicKey::from_public_key_der(key), Signature::from_der(signature)) else { return false };
    VerifyingKey::from(key).verify_prehash(digest, &signature).is_ok()
}

/// An id's 16 bytes as the store writes it: a letter, a to p, for each half byte.
fn letters(id: &[u8]) -> String {
    id.iter().flat_map(|b| [b >> 4, b & 15]).map(|half| char::from(b'a' + half)).collect()
}

/// The fields of a protobuf message that hold bytes, by number. None: it is cut or no such message.
fn fields(mut message: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let mut out = Vec::new();
    while !message.is_empty() {
        let tag = varint(&mut message)?;
        let length = match tag & 7 {
            0 => {
                varint(&mut message)?;
                continue;
            }
            1 => 8,
            2 => usize::try_from(varint(&mut message)?).ok()?,
            5 => 4,
            _ => return None,
        };
        let (value, rest) = message.split_at_checked(length)?;
        message = rest;
        if tag & 7 == 2 {
            out.push((tag >> 3, value));
        }
    }
    Some(out)
}

/// A protobuf number at the start of `bytes`, which moves behind it.
fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (byte, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// A field given twice counts as its last one, as everywhere in protobuf.
fn last<'a>(fields: &[(u64, &'a [u8])], number: u64) -> Option<&'a [u8]> {
    fields.iter().rev().find(|(n, _)| *n == number).map(|(_, value)| *value)
}

// --- The manifest and its words ------------------------------------------------------------------

type Zip<'a> = zip::ZipArchive<Cursor<&'a [u8]>>;

fn read_json(files: &mut Zip, name: &str) -> Option<Value> {
    let mut text = Vec::new();
    let file = files.by_name(name).ok()?;
    file.take(MAX_JSON + 1).read_to_end(&mut text).ok()?;
    if text.len() as u64 > MAX_JSON {
        return None;
    }
    let text = String::from_utf8(text).ok()?;
    serde_json::from_str(&without_comments(text.trim_start_matches('\u{feff}'))).ok()
}

/// Chrome allows `//` and `/* */` in these files, JSON doesn't.
fn without_comments(text: &str) -> String {
    let parts = Regex::new(r#"(?s)"(?:\\.|[^"\\])*"|//[^\n]*|/\*.*?\*/"#).expect("a fixed pattern");
    parts.replace_all(text, |c: &Captures| if c[0].starts_with('"') { c[0].to_string() } else { " ".into() }).into_owned()
}

/// `text` with each `__MSG_name__` looked up in `words` (a `messages.json`), whatever the case of the
/// name. One that isn't there stays as it is.
fn in_words(text: &str, words: &Value) -> String {
    let named = Regex::new(r"__MSG_([A-Za-z0-9_@]+?)__").expect("a fixed pattern");
    let word = |name: &str| {
        let (_, word) = words.as_object()?.iter().find(|(key, _)| key.eq_ignore_ascii_case(name))?;
        word["message"].as_str().map(String::from)
    };
    named.replace_all(text, |c: &Captures| word(&c[1]).unwrap_or_else(|| c[0].to_string())).into_owned()
}

/// One line of at most `most` letters: it stands in the box that asks the person, where a maker's
/// line breaks or turned writing could look like Ducky's own words.
fn plain(text: &str, most: usize) -> String {
    let turns = |c: char| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let seen: String = text.chars().filter(|c| !turns(*c)).map(|c| if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') { ' ' } else { c }).collect();
    seen.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(most).collect()
}

// --- Its files -------------------------------------------------------------------------------------

/// Write the package's files into `folder`, which is new. Nothing outside it, no `_metadata`.
pub(super) fn unpack(package: &Package, folder: &Path) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("The extension's files could not be saved: {e}");
    if let Some(parent) = folder.parent() {
        std::fs::create_dir_all(parent).map_err(failed)?;
    }
    // Fails when it is there already: only what was made here is removed again.
    std::fs::create_dir(folder).map_err(failed)?;
    let written = write_files(package, folder, MAX_FILES, MAX_UNPACKED);
    if written.is_err() {
        let _ = std::fs::remove_dir_all(folder);
    }
    written
}

fn write_files(package: &Package, folder: &Path, most: usize, mut room: u64) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("The extension's files could not be saved: {e}");
    let mut files = zip::ZipArchive::new(Cursor::new(package.zip.as_slice())).map_err(|_| DAMAGED)?;
    if files.len() > most {
        return Err(TOO_BIG.into());
    }
    for i in 0..files.len() {
        let file = files.by_index(i).map_err(|_| DAMAGED)?;
        let name = file.name().map_err(|_| DAMAGED)?.into_owned();
        let path = path_in(&name).filter(|_| !file.is_symlink()).ok_or(BAD_NAME)?;
        let first = name.split('/').next().unwrap_or_default();
        // The browser keeps its own index in `_metadata`; the manifest is written last, with the key.
        if first.eq_ignore_ascii_case("_metadata") || name.eq_ignore_ascii_case(MANIFEST) {
            continue;
        }
        let path = folder.join(path);
        if file.is_dir() {
            std::fs::create_dir_all(&path).map_err(failed)?;
            continue;
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(failed)?;
        }
        // Counted as it is read: the size a zip names may be a lie.
        let mut bytes = Vec::new();
        file.take(room + 1).read_to_end(&mut bytes).map_err(|_| DAMAGED)?;
        room = room.checked_sub(bytes.len() as u64).ok_or(TOO_BIG)?;
        std::fs::write(&path, bytes).map_err(failed)?;
    }
    let manifest = serde_json::to_vec_pretty(&package.manifest).map_err(|e| e.to_string())?;
    std::fs::write(folder.join(MANIFEST), manifest).map_err(failed)
}

/// A zip's name as a path inside the folder it is unpacked to. None: it leads out of it, or Windows
/// would make another name of it.
fn path_in(name: &str) -> Option<PathBuf> {
    let name = name.strip_suffix('/').unwrap_or(name);
    name.split('/').all(is_file_name).then(|| name.split('/').collect())
}

fn is_file_name(part: &str) -> bool {
    let odd = |c: char| c.is_control() || matches!(c, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*');
    // "nul.txt" is the device too.
    let stem = part.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let numbered = |device: &str| stem.strip_prefix(device).is_some_and(|n| n.chars().count() == 1 && n.contains(|c: char| c.is_ascii_digit() || "¹²³".contains(c)));
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") || numbered("COM") || numbered("LPT");
    // Also "", "." and "..".
    !part.is_empty() && !part.ends_with(['.', ' ']) && !part.contains(odd) && !device
}

// --- What it may do ---------------------------------------------------------------------------------

const ALL_SITES: &str = "Read and change all your data on all websites";
const FILES: &str = "Read files you open in the browser";
/// Permissions that reach every site by themselves.
const REACH_ALL: &[&str] = &["debugger", "pageCapture", "proxy"];
/// In Chrome's words where it has some, the weightiest first.
const RIGHTS: &[(&str, &str)] = &[
    ("nativeMessaging", "Talk to programs on this PC"),
    ("debugger", "Control pages as developer tools do"),
    ("proxy", "Change how the browser reaches the internet"),
    ("desktopCapture", "Capture what is on your screen"),
    ("tabCapture", "Capture what is on your pages"),
    ("history", "Read and change your browsing history"),
    ("tabs", "Read your browsing history"),
    ("webNavigation", "Read your browsing history"),
    ("declarativeNetRequestFeedback", "Read your browsing history"),
    ("sessions", "Read your browsing history"),
    ("topSites", "Read a list of the websites you visit most"),
    ("clipboardRead", "Read what you copy and paste"),
    ("clipboardWrite", "Change what you copy and paste"),
    ("downloads", "Manage your downloads"),
    ("bookmarks", "Read and change your bookmarks"),
    ("geolocation", "Know where you are"),
    ("identity.email", "Know your email address"),
    ("management", "Manage your extensions"),
    ("privacy", "Change your privacy settings"),
    ("browsingData", "Clear your browsing data"),
    ("userScripts", "Run scripts you add to it on pages"),
    ("contentSettings", "Change what websites may use, such as cookies and the camera"),
    ("declarativeNetRequest", "Block content on pages"),
    ("declarativeNetRequestWithHostAccess", "Block content on pages"),
    ("favicon", "Read the icons of the websites you visit"),
    ("tabGroups", "View and manage your tab groups"),
    ("notifications", "Show notifications"),
];
/// Those Chrome doesn't mention: they reach nothing of the person's, or only on the sites named anyway.
const QUIET: &[&str] = &[
    "activeTab", "alarms", "contextMenus", "cookies", "declarativeContent", "fontSettings", "gcm", "identity", "idle", "offscreen", "power",
    "scripting", "search", "sidePanel", "storage", "system.cpu", "system.display", "system.memory", "tts", "unlimitedStorage", "webRequest",
    "webRequestAuthProvider", "webRequestBlocking",
];

/// What the manifest lets it do, in plain words, the weightiest first.
pub(super) fn rights(manifest: &Value) -> Vec<String> {
    let texts = |list: &Value| -> Vec<String> { list.as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect() };
    let (mut pages, asked): (Vec<String>, Vec<String>) = texts(&manifest["permissions"]).into_iter().partition(|p| p == "<all_urls>" || p.contains("://"));
    pages.extend(texts(&manifest["host_permissions"]));
    pages.extend(manifest["content_scripts"].as_array().into_iter().flatten().flat_map(|part| texts(&part["matches"])));

    let has = |name: &str| asked.iter().any(|p| p == name);
    let (mut all, mut sites, mut other) = (REACH_ALL.iter().any(|p| has(p)) || manifest["devtools_page"].is_string(), Vec::new(), Vec::new());
    for page in &pages {
        match site_in(page) {
            Some(site) if site == "*" => all = true,
            Some(site) => push_new(&mut sites, site),
            None if page.starts_with("file:") => push_new(&mut other, FILES.into()),
            None => push_new(&mut other, page.clone()),
        }
    }
    let mut out = Vec::new();
    if all {
        out.push(ALL_SITES.to_string());
    } else if !sites.is_empty() {
        out.push(format!("Read and change your data on {}", in_a_row(&sites)));
    }
    for (name, words) in RIGHTS {
        if has(name) {
            push_new(&mut out, words.to_string());
        }
    }
    let known = |p: &str| QUIET.contains(&p) || RIGHTS.iter().chain([&("pageCapture", "")]).any(|(name, _)| *name == p);
    for name in asked.iter().filter(|p| !known(p)).chain(&other) {
        push_new(&mut out, plain(name, 100));
    }
    out
}

/// The site a match pattern names (`https://*.example.com/*`), "*" for every one. None: no website's.
fn site_in(pattern: &str) -> Option<String> {
    if pattern == "<all_urls>" {
        return Some("*".into());
    }
    let (scheme, rest) = pattern.split_once("://")?;
    if !matches!(scheme, "*" | "http" | "https" | "ws" | "wss") {
        return None;
    }
    let host = rest.split('/').next()?.split(':').next()?.to_ascii_lowercase();
    let site = host.strip_prefix("*.").unwrap_or(&host);
    // `*://*.com/*` is as good as every site.
    let whole_ending = site != host && !site.contains('.') && site != "localhost";
    (!site.is_empty()).then(|| if whole_ending { "*".into() } else { site.to_string() })
}

fn push_new(list: &mut Vec<String>, text: String) {
    if !list.contains(&text) {
        list.push(text);
    }
}

/// "a", "a and b", "a, b and c", "a, b, c and 4 more sites".
fn in_a_row(sites: &[String]) -> String {
    match sites {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., end] if sites.len() <= 3 => format!("{} and {end}", first.join(", ")),
        _ => {
            let more = sites.len() - 3;
            format!("{} and {more} more {}", sites[..3].join(", "), if more == 1 { "site" } else { "sites" })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::SigningKey;
    use p256::pkcs8::EncodePublicKey;
    use p256::SecretKey;
    use zip::write::SimpleFileOptions;

    use super::*;

    const ID: &str = "ddkjiahejlhfcafbddmgiahcphecmpfh";
    const MAKER: &[u8] = b"the maker's key";

    fn zipped(files: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, text) in files {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn number(mut n: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while n > 0x7f {
            out.push((n & 0x7f) as u8 | 0x80);
            n >>= 7;
        }
        out.push(n as u8);
        out
    }

    fn field(n: u64, value: &[u8]) -> Vec<u8> {
        [number((n << 3) | 2), number(value.len() as u64), value.to_vec()].concat()
    }

    fn store(seed: u8) -> (SigningKey, Vec<u8>) {
        let secret = SecretKey::from_slice(&[seed; 32]).unwrap();
        let public = secret.public_key().to_public_key_der().unwrap().as_bytes().to_vec();
        (SigningKey::from(secret), public)
    }

    /// The SHA-256 of the test store's key.
    fn pinned() -> [u8; 32] {
        Sha256::digest(store(7).1).into()
    }

    fn maker_id() -> String {
        letters(&Sha256::digest(MAKER)[..16])
    }

    /// An extension's file, signed by the test store number `seed`.
    fn crx(files: &[(&str, &str)], seed: u8) -> Vec<u8> {
        let zip = zipped(files);
        let signed = field(1, &Sha256::digest(MAKER)[..16]);
        let message = [b"CRX3 SignedData\0".as_slice(), &(signed.len() as u32).to_le_bytes(), &signed, &zip].concat();
        let (key, public) = store(seed);
        let signature: Signature = key.sign(&message);
        let proof = |key: &[u8], signature: &[u8]| [field(1, key), field(2, signature)].concat();
        let header = [field(2, &proof(MAKER, b"its own")), field(3, &proof(&public, signature.to_der().as_bytes())), field(10_000, &signed)].concat();
        [b"Cr24".as_slice(), &3u32.to_le_bytes(), &(header.len() as u32).to_le_bytes(), &header, &zip].concat()
    }

    const GOOD: &str = r#"{
        // Chrome allows this
        "manifest_version": 3, "version": "1.2.0", "name": "__MSG_extName__", "description": "See https://duck.example",
        "default_locale": "en"}"#;
    const WORDS: &str = r#"{"EXTNAME": {"message": "Duck\nBlocker"}}"#;

    fn why(file: &[u8], id: &str) -> String {
        open_signed(file, id, &pinned()).err().expect("refused")
    }

    #[test]
    fn a_file_the_store_signed_opens() {
        let file = crx(&[("manifest.json", GOOD), ("_locales/en/messages.json", WORDS)], 7);
        let package = open_signed(&file, &maker_id(), &pinned()).unwrap_or_else(|why| panic!("{why}"));
        assert_eq!((package.id, package.version.as_str()), (maker_id(), "1.2.0"));
        assert_eq!((package.name.as_str(), package.description.as_str()), ("Duck Blocker", "See https://duck.example"));
        assert_eq!(package.manifest["key"], json!(base64::engine::general_purpose::STANDARD.encode(MAKER)));
        assert!(file.ends_with(&package.zip) && package.zip.starts_with(b"PK"));
    }

    #[test]
    fn anything_else_is_refused() {
        let good = crx(&[("manifest.json", GOOD)], 7);
        let mut changed = good.clone();
        let middle = good.len() - 60;
        changed[middle] ^= 1;
        assert_eq!(why(&changed, &maker_id()), NOT_SIGNED);
        assert_eq!(why(&[good.as_slice(), b"more"].concat(), &maker_id()), NOT_SIGNED);
        assert_eq!(why(&good, ID), ANOTHER);
        assert_eq!(why(&crx(&[("manifest.json", GOOD)], 8), &maker_id()), NOT_SIGNED, "another publisher");
        assert_eq!(open(&good, &maker_id()).err().as_deref(), Some(NOT_SIGNED), "the real store didn't sign it");
        let old = GOOD.replace(r#""manifest_version": 3"#, r#""manifest_version": 2"#);
        assert_eq!(why(&crx(&[("manifest.json", &old)], 7), &maker_id()), OLD);
        let odd = GOOD.replace("1.2.0", "../1");
        assert_eq!(why(&crx(&[("manifest.json", &odd)], 7), &maker_id()), DAMAGED);
        assert_eq!(why(&crx(&[("other.json", GOOD)], 7), &maker_id()), DAMAGED);
    }

    #[test]
    fn a_cut_file_is_refused_wherever_it_is_cut() {
        let good = crx(&[("manifest.json", GOOD)], 7);
        for length in 0..good.len() {
            assert!(open_signed(&good[..length], &maker_id(), &pinned()).is_err(), "{length}");
        }
        let mut long = good.clone();
        long[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(why(&long, &maker_id()), DAMAGED);
        assert!(fields(&[0x12, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01]).is_none());
        assert!(fields(&[0xff; 12]).is_none());
        assert_eq!(fields(&[0x08, 0x05, 0x12, 0x01, 0x61]), Some(vec![(2, b"a".as_slice())]));
    }

    #[test]
    fn an_id_is_found_in_a_store_link() {
        for link in [
            ID.to_string(),
            format!("  {ID}\n"),
            format!("https://chromewebstore.google.com/detail/ublock-origin-lite/{ID}"),
            format!("https://chromewebstore.google.com/detail/ublock-origin-lite/{ID}?hl=de&utm_source=x#top"),
            format!("https://chromewebstore.google.com/detail/{ID}/reviews"),
            format!("chromewebstore.google.com/detail/x/{ID}"),
            format!("https://chrome.google.com/webstore/detail/ublock/{ID}/related"),
        ] {
            assert_eq!(id_of(&link).as_deref(), Some(ID), "{link}");
        }
        for link in [
            String::new(),
            ID.to_uppercase(),
            ID[1..].to_string(),
            format!("https://chromewebstore.google.com.evil.example/detail/x/{ID}"),
            format!("https://evil.example/detail/x/{ID}"),
            format!("https://chromewebstore.google.com/category/{ID}"),
            format!("https://chromewebstore.google.com/detail/x?id={ID}"),
            format!("file://chromewebstore.google.com/detail/x/{ID}"),
        ] {
            assert_eq!(id_of(&link), None, "{link}");
        }
    }

    #[test]
    fn versions_compare_by_their_numbers() {
        assert!(numbers("1.10") > numbers("1.9"));
        assert!(numbers("2") > numbers("1.99.99"));
        assert!(numbers("1.0.0.1") > numbers("1"));
        assert_eq!(numbers("1.0"), numbers("1"));
        for bad in ["", "1.", "a", "1.-2", "+1", "1.2.3.4.5", "99999999999", "1/2"] {
            assert_eq!(numbers(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_stores_answer_names_what_is_newer() {
        let [a, b, c, d] = ["a", "b", "c", "d"].map(|letter| letter.repeat(32));
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><gupdate xmlns="http://www.google.com/update2/response" protocol="2.0"><daystart elapsed_days="1"/>
<app appid="{a}" cohort="1::" status="ok"><updatecheck codebase="https://x/a.crx" fp="1.1" hash_sha256="0" protected="0" size="5" status="ok" version="1.10"/></app>
<app appid="{b}" status="error-unknownApplication"/>
<app appid="{c}" status="ok"><updatecheck status="ok" version="1.9.0"/></app>
<app appid="{b}" status="ok"><updatecheck status="noupdate"/></app>
<app appid="{d}" status="ok"><updatecheck status="ok" version="9"/></app></gupdate>"#
        );
        let have = [(a.clone(), "1.9".to_string()), (b, "1".into()), (c, "1.9".into())];
        assert_eq!(newer_in(&xml, &have), [(a, "1.10".to_string())], "not the same version, nor one nobody asked for");
        assert!(newer_in("<html>Sorry</html>", &have).is_empty());
    }

    #[test]
    fn the_store_is_asked_with_the_id_and_the_engine_only() {
        let link = store_link("redirect", "143.0.3650.80 beta&x=1", "&x=1");
        assert_eq!(link, "https://clients2.google.com/service/update2/crx?response=redirect&prodversion=143.0.3650.801&acceptformat=crx3&x=1");
        assert_eq!(fetch("no id", "1"), Err(NOT_OFFERED.to_string()));
        assert_eq!(newer(&[], "1"), Ok(Vec::new()));
    }

    fn package(files: &[(&str, &str)]) -> Package {
        let manifest = json!({"manifest_version": 3, "key": "a2V5"});
        Package { id: ID.into(), version: "1".into(), name: "x".into(), description: String::new(), manifest, zip: zipped(files) }
    }

    /// A folder of the test's own, gone when it ends.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Folder {
            let folder = std::env::temp_dir().join(format!("ducky-crx-unit-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&folder);
            Folder(folder)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn its_files_are_written_with_the_key_and_without_metadata() {
        let root = Folder::new("files");
        let to = root.0.join(ID).join("1");
        let files = package(&[("manifest.json", "{}"), ("js/a.js", "1"), ("_metadata/verified_contents.json", "{}"), ("_locales/en/messages.json", "{}")]);
        unpack(&files, &to).unwrap();
        let read = |name: &str| std::fs::read_to_string(to.join(name)).unwrap_or_default();
        assert_eq!((read("js/a.js").as_str(), read("_locales/en/messages.json").as_str()), ("1", "{}"));
        assert_eq!(serde_json::from_str::<Value>(&read("manifest.json")).unwrap(), files.manifest);
        assert!(!to.join("_metadata").exists());
        assert!(unpack(&files, &to).is_err(), "the folder is there already");
        assert_eq!(read("js/a.js"), "1", "and stays");
    }

    #[test]
    fn a_bad_name_writes_nothing() {
        for name in ["../a", "a/../../b", "/a", "C:/a", "a\\b", "a:b", "a//b", "./a", "nul", "js/CON.js", "com1.txt", "LPT9", "a.", "a ", "a?"] {
            assert_eq!(path_in(name), None, "{name}");
        }
        for name in ["a.js", "js/a b.js", "console.js", "com10.js", "_locales/en/messages.json", ".well-known/x", "js/"] {
            assert!(path_in(name).is_some(), "{name}");
        }
        let root = Folder::new("names");
        let to = root.0.join("in");
        assert_eq!(unpack(&package(&[("ok.js", "1"), ("../out.js", "1")]), &to), Err(BAD_NAME.to_string()));
        assert!(!to.exists() && !root.0.join("out.js").exists());
    }

    #[test]
    fn a_link_or_too_much_is_refused() {
        let root = Folder::new("limits");
        std::fs::create_dir_all(&root.0).unwrap();
        let files = package(&[("a", "12345"), ("b", "12345")]);
        assert_eq!(write_files(&files, &root.0, 1, 100), Err(TOO_BIG.to_string()));
        assert_eq!(write_files(&files, &root.0, 2, 9), Err(TOO_BIG.to_string()));
        assert_eq!(write_files(&files, &root.0, 2, 10), Ok(()));
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        zip.add_symlink("link", "C:/Windows", SimpleFileOptions::default()).unwrap();
        let link = Package { zip: zip.finish().unwrap().into_inner(), ..package(&[]) };
        assert_eq!(write_files(&link, &root.0, 9, 100), Err(BAD_NAME.to_string()));
    }

    #[test]
    fn a_blockers_rights_are_said() {
        let blocker = json!({
            "permissions": ["activeTab", "declarativeNetRequest", "scripting", "storage", "newThing"],
            "host_permissions": ["<all_urls>"],
            "content_scripts": [{"matches": ["https://example.com/*"]}],
        });
        assert_eq!(rights(&blocker), [ALL_SITES, "Block content on pages", "newThing"]);
    }

    #[test]
    fn a_password_managers_rights_are_said() {
        let manager = json!({
            "permissions": ["tabs", "webNavigation", "clipboardRead", "clipboardWrite", "nativeMessaging", "storage", "webRequest"],
            "host_permissions": ["https://*/*", "http://*/*"],
        });
        let said = [ALL_SITES, "Talk to programs on this PC", "Read your browsing history", "Read what you copy and paste", "Change what you copy and paste"];
        assert_eq!(rights(&manager), said);
    }

    #[test]
    fn sites_are_said_by_name() {
        let on = |sites: &[&str]| rights(&json!({"content_scripts": [{"matches": sites}]}));
        assert_eq!(on(&["*://*.example.com/*", "https://example.com/a*"]), ["Read and change your data on example.com"]);
        assert_eq!(on(&["*://a.com/*", "*://b.com/*"]), ["Read and change your data on a.com and b.com"]);
        assert_eq!(on(&["*://a.com/*", "*://b.com/*", "*://c.com/*"]), ["Read and change your data on a.com, b.com and c.com"]);
        let four = ["*://a.com/*", "*://b.com/*", "*://c.com/*", "http://localhost:80/*"];
        assert_eq!(on(&four), ["Read and change your data on a.com, b.com, c.com and 1 more site"]);
        let seven: Vec<String> = ('a'..='g').map(|c| format!("*://{c}.com/*")).collect();
        let seven: Vec<&str> = seven.iter().map(String::as_str).collect();
        assert_eq!(on(&seven), ["Read and change your data on a.com, b.com, c.com and 4 more sites"]);
        assert_eq!(on(&["*://*.com/*"]), [ALL_SITES]);
        assert_eq!(on(&["file:///*"]), [FILES]);
        assert_eq!(on(&["ftp://a.com/*"]), ["ftp://a.com/*"]);
        assert!(rights(&json!({"permissions": ["storage"]})).is_empty());
        assert_eq!(rights(&json!({"permissions": ["debugger"]})), [ALL_SITES, "Control pages as developer tools do"]);
    }
}
