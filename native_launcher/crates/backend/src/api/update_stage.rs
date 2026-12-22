//! Get a new version ready in the background, downloading only the files that changed
//! (`frontend/app_stage.py`: `feed_update`, `signed_record`, `signature_ok`, `read_manifest`,
//! `stage`, `prune`).
//!
//! The Store's update feed names a pack (the whole app folder as one zip) and a signed
//! manifest (each file's hash and byte range in the pack). A file this PC already has with
//! the same hash is copied from a version on disk. Every other file is read from the pack
//! with an HTTP range request, inflated and checked. The new folder only becomes a version
//! (`versions/app.next` with `.ready`) once every file, the manifest's signature and the
//! EXEs' Authenticode signature check out.
#![allow(clippy::disallowed_methods)] // the disk work runs in `spawn_blocking` (`disk`)

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::fetch::{fetch, fetch_range, Plan};
use super::sign::verify;
use super::switch::failure_message;
use super::versions::{discard, folder_version, in_use, is_ready, parse_version, Versions, APP_EXE, NEXT_DIR_NAME, PARTIAL_SUFFIX, PREVIOUS_DIR_NAME, READY_MARKER, STABLE_DIR_NAME};
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

/// Inside app.next.partial: the version that download is for (another one starts over).
const PARTIAL_FOR: &str = ".for";
pub const APP_UPDATE_SLUG: &str = "uefn-ducky-app";
const MANIFEST_ENTRY: &str = "manifest.json";
pub const SIGNER: &str = "Mindful Path Company";
/// Ranges closer than this are read as one request; one request reads at most MAX_SPAN.
const MERGE_GAP: u64 = 256 * 1024;
const MAX_SPAN: u64 = 32 * 1024 * 1024;

/// Staging stopped; the text says why in plain words.
pub type StageError = String;

pub fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url).ok().and_then(|url| url.host_str().map(|host| host.trim_matches(['[', ']']).to_lowercase())).is_some_and(|host| ["127.0.0.1", "localhost", "::1"].contains(&host.as_str()))
}

/// `feed_update`: the feed's update pack when it is for a version newer than `current`.
pub fn feed_update(payload: &Value, current: &str) -> Option<Map<String, Value>> {
    let update = payload.get("update")?.as_object()?;
    let text = |key: &str| update.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
    let (remote, mine) = (parse_version(&text("version"))?, parse_version(current)?);
    (remote > mine && ["packUrl", "manifestUrl", "manifestSha256"].iter().all(|key| !text(key).is_empty())).then(|| update.clone())
}

fn text(update: &Map<String, Value>, key: &str) -> String {
    update.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// Python's `int()` of a JSON value: whole numbers and number strings, else None.
fn whole(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number.as_u64().or_else(|| number.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)),
        Value::String(text) => text.trim().parse().ok(),
        Value::Bool(flag) => Some(u64::from(*flag)),
        _ => None,
    }
}

/// `signed_record`: the record the Store signed (the version-signature format, update_sign).
pub fn signed_record(update: &Map<String, Value>) -> Map<String, Value> {
    let issued = whole(update.get("issuedAt")).unwrap_or(0);
    let record = json!({
        "slug": APP_UPDATE_SLUG,
        "version": text(update, "version"),
        "sha256": text(update, "manifestSha256").to_lowercase(),
        "visibility": "public",
        "team_id": "",
        "compiled": false,
        "issued_at": issued,
    });
    record.as_object().cloned().unwrap_or_default()
}

/// `signature_ok`: the Store's signature over the manifest checks out with `key`. A
/// loopback feed (a local rehearsal) may be unsigned; nothing else may.
pub fn signature_ok(update: &Map<String, Value>, base_url: &str, key: &str) -> bool {
    let signature = text(update, "signature");
    match signature.trim() {
        "" => is_loopback(base_url),
        signature => verify(&signed_record(update), signature, key),
    }
}

/// One file of the update, from the signed manifest.
#[derive(Clone, Debug)]
pub struct Entry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub offset: u64,
    pub csize: u64,
    pub method: u64,
}

/// `safe_relative`: a path inside the app folder.
pub fn safe_relative(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.contains(':') && !path.contains('\\') && !path.split('/').any(|part| part == "..")
}

/// `read_manifest`: the files of `version`'s update, from the manifest zip.
pub fn read_manifest(raw: &[u8], version: &str) -> Result<Vec<Entry>, StageError> {
    let unreadable = |error: String| format!("the update's file list is unreadable ({error})");
    let mut bundle = zip::ZipArchive::new(std::io::Cursor::new(raw)).map_err(|error| unreadable(error.to_string()))?;
    let mut body = Vec::new();
    bundle.by_name(MANIFEST_ENTRY).map_err(|error| unreadable(error.to_string()))?.read_to_end(&mut body).map_err(|error| unreadable(error.to_string()))?;
    let manifest: Value = serde_json::from_slice(&body).map_err(|error| unreadable(error.to_string()))?;
    let files = manifest.get("files").and_then(Value::as_array).filter(|files| !files.is_empty());
    let (Some(files), true) = (files, manifest.get("version").filter(|v| truthy(v)).map(pystr).unwrap_or_default() == version) else {
        return Err("the update's file list is for another version".into());
    };
    let mut entries = Vec::new();
    for file in files {
        let path = file.get("path").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        if !file.is_object() || !safe_relative(&path) {
            return Err("the update's file list names a file outside the app folder".into());
        }
        let field = |key: &str| whole(file.get(key)).ok_or_else(|| unreadable(format!("{path} has no {key}")));
        let sha256 = file.get("sha256").and_then(Value::as_str).map(str::to_string).ok_or_else(|| unreadable(format!("{path} has no sha256")))?;
        entries.push(Entry { size: field("size")?, offset: field("offset")?, csize: field("csize")?, method: whole(file.get("method")).unwrap_or(0), sha256, path });
    }
    if !entries.iter().any(|entry| entry.path == APP_EXE) {
        return Err(format!("the update has no {APP_EXE}"));
    }
    Ok(entries)
}

fn sha256_hex(body: &[u8]) -> String {
    format!("{:x}", Sha256::digest(body))
}

fn sha256_file(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let (mut digest, mut buf) = (Sha256::new(), vec![0u8; 1024 * 1024]);
    loop {
        match file.read(&mut buf)? {
            0 => return Ok(format!("{:x}", digest.finalize())),
            read => digest.update(&buf[..read]),
        }
    }
}

fn same_file(path: &Path, entry: &Entry) -> bool {
    path.metadata().is_ok_and(|meta| meta.is_file() && meta.len() == entry.size) && sha256_file(path).is_ok_and(|sha| sha == entry.sha256)
}

/// `_fsync`: a written file's bytes on disk. A restart right after an update kept the
/// files' names but not their bytes (EXEs of zeros: "This app can't run on your PC").
fn fsync(path: &Path) -> std::io::Result<()> {
    fs::OpenOptions::new().read(true).write(true).open(path)?.sync_all()
}

fn write(dest: &Path, body: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_file_name(format!("{}.part", dest.file_name().unwrap_or_default().to_string_lossy()));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(body)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, dest)
}

/// `_place_local`: copy (hard-link between downloaded versions) a file this PC already has.
fn place_local(entry: &Entry, dest: &Path, sources: &[PathBuf], root: &Path) -> bool {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    for folder in sources {
        let src = folder.join(&entry.path);
        if !same_file(&src, entry) {
            continue;
        }
        if let Some(parent) = dest.parent() {
            let _ = fs::create_dir_all(parent);
        }
        // Downloaded versions are never written in place, so they can share files. The
        // installed folder can be (Setup rewrites it), so it is copied.
        if folder.starts_with(&root) && fs::hard_link(&src, dest).is_ok() {
            return true;
        }
        if fs::copy(&src, dest).is_ok() && fsync(dest).is_ok() {
            return true;
        }
    }
    false
}

/// `local_sources`: app folders on this PC to copy unchanged files from, `first` (the
/// running one, then the installed one) before the ready versions.
fn local_sources(versions: &Versions, first: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen: Vec<PathBuf> = Vec::new();
    for folder in first.iter().cloned().chain(versions.ready_versions().into_iter().map(|(_, folder)| folder)) {
        let Ok(resolved) = folder.canonicalize() else { continue };
        if !seen.contains(&resolved) && resolved.join(APP_EXE).is_file() {
            seen.push(resolved);
        }
    }
    seen
}

fn inflate(entry: &Entry, raw: &[u8]) -> Result<Vec<u8>, StageError> {
    let body = match entry.method {
        0 => raw.to_vec(),
        8 => {
            let mut body = Vec::new();
            flate2::read::DeflateDecoder::new(raw).read_to_end(&mut body).map_err(|_| format!("{} did not match its hash", entry.path))?;
            body
        }
        method => return Err(format!("{}: unknown packing {method}", entry.path)),
    };
    if body.len() as u64 != entry.size || sha256_hex(&body) != entry.sha256 {
        return Err(format!("{} did not match its hash", entry.path));
    }
    Ok(body)
}

/// `spans`: pack entries grouped into few range requests (close neighbours read together).
pub fn spans(mut entries: Vec<Entry>) -> Vec<Vec<Entry>> {
    entries.sort_by_key(|entry| entry.offset);
    let mut groups: Vec<Vec<Entry>> = Vec::new();
    for entry in entries {
        if let Some(last) = groups.last_mut() {
            let first_start = last[0].offset;
            let last_end = last[last.len() - 1].offset + last[last.len() - 1].csize;
            if entry.offset.saturating_sub(last_end) <= MERGE_GAP && entry.offset + entry.csize - first_start <= MAX_SPAN {
                last.push(entry);
                continue;
            }
        }
        groups.push(vec![entry]);
    }
    groups
}

/// The signer subject's CN is exactly the publisher: `CN=Evil, O=Mindful Path Company` fails.
fn signer_is_publisher(subject: &str) -> bool {
    subject
        .split(',')
        .map(str::trim)
        .find_map(|part| part.strip_prefix("CN=").or_else(|| part.strip_prefix("cn=")))
        .is_some_and(|cn| cn.trim_matches('"').eq_ignore_ascii_case(SIGNER))
}

/// `authenticode_ok`: the EXE carries a valid signature from the publisher (PowerShell's
/// `Get-AuthenticodeSignature`, as Python asks it). Anywhere but Windows: true.
pub(super) async fn authenticode_ok(exe: &Path) -> bool {
    if !cfg!(windows) {
        return true;
    }
    let script = format!(
        "$s = Get-AuthenticodeSignature -LiteralPath '{}'; if ($s.Status -eq 'Valid') {{ $s.SignerCertificate.Subject }} else {{ 'INVALID ' + $s.Status }}",
        exe.to_string_lossy().replace('\'', "''")
    );
    let mut command = tokio::process::Command::new("powershell");
    command.args(["-NoProfile", "-NonInteractive", "-Command", &script]).stdin(std::process::Stdio::null()).kill_on_drop(true);
    // Started from PowerShell 7, Ducky has 7's module list, and with that one Windows PowerShell
    // has no `Get-AuthenticodeSignature`: every update would read as unsigned.
    command.env_remove("PSModulePath");
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let Ok(Ok(out)) = tokio::time::timeout(std::time::Duration::from_secs(60), command.output()).await else { return false };
    let out = String::from_utf8_lossy(&out.stdout);
    let subject = out.trim();
    !subject.starts_with("INVALID") && signer_is_publisher(subject)
}

async fn disk<T: Send + 'static>(work: impl FnOnce() -> Result<T, StageError> + Send + 'static) -> Result<T, StageError> {
    tokio::task::spawn_blocking(work).await.map_err(|error| error.to_string())?
}

fn joined(base_url: &str, path: &str) -> String {
    match path.starts_with("http://") || path.starts_with("https://") {
        true => path.to_string(),
        false => format!("{}/{}", base_url.trim_end_matches('/'), path.trim_start_matches('/')),
    }
}

/// One staging run.
pub struct Job<'a> {
    pub api: Option<&'a Api>,
    pub versions: &'a Versions,
    pub base_url: &'a str,
    /// The key the Store's signature is checked with (`sign::pinned_key`).
    pub key: &'a str,
    /// App folders to copy unchanged files from before the ready versions: the running
    /// one, then the installed one.
    pub sources: Vec<PathBuf>,
    pub plan: Plan<'a>,
    /// Packed bytes done of the total to download.
    pub progress: Option<&'a (dyn Fn(u64, u64) + Sync)>,
}

/// `stage`: make `versions/app.next` ready from the feed's `update`; the folder it is in.
pub async fn stage(job: &Job<'_>, update: &Map<String, Value>) -> Result<PathBuf, StageError> {
    let version = text(update, "version");
    let versions = job.versions.clone();
    let have = {
        let (versions, version) = (versions.clone(), version.clone());
        disk(move || Ok(Some(versions.version_dir(&version)).filter(|have| is_ready(have) && folder_version(have) == version))).await?
    };
    if let Some(have) = have {
        return Ok(have);
    }
    if !signature_ok(update, job.base_url, job.key) {
        return Err("the update's signature did not check out".into());
    }
    let raw = fetch(job.api, &joined(job.base_url, &text(update, "manifestUrl")), &job.plan).await.map_err(|fail| failure_message(&fail))?;
    if sha256_hex(&raw) != text(update, "manifestSha256").to_lowercase() {
        return Err("the update's file list did not match its signature".into());
    }
    let files = read_manifest(&raw, &version)?;
    let pack_url = joined(job.base_url, &text(update, "packUrl"));

    let final_dir = versions.next();
    let partial = versions.root.join(format!("{NEXT_DIR_NAME}{PARTIAL_SUFFIX}"));
    let todo = {
        let (versions, version, files, partial, first) = (versions.clone(), version.clone(), files.clone(), partial.clone(), job.sources.clone());
        disk(move || {
            if partial.exists() && fs::read_to_string(partial.join(PARTIAL_FOR)).map_or(true, |owner| owner != version) {
                discard(&partial);
            }
            fs::create_dir_all(&partial).and_then(|_| fs::write(partial.join(PARTIAL_FOR), &version)).map_err(|error| format!("the update could not be saved ({error})"))?;
            let sources = local_sources(&versions, &first);
            Ok(files.into_iter().filter(|entry| {
                let dest = partial.join(&entry.path);
                !same_file(&dest, entry) && !place_local(entry, &dest, &sources, &versions.root)
            }).collect::<Vec<_>>())
        })
        .await?
    };

    let total: u64 = todo.iter().map(|entry| entry.csize).sum();
    let mut done = 0;
    if let Some(progress) = job.progress {
        progress(done, total);
    }
    let mut whole_pack: Option<std::sync::Arc<Vec<u8>>> = None;
    for group in spans(todo) {
        let start = group[0].offset;
        let end = group[group.len() - 1].offset + group[group.len() - 1].csize;
        let ranged = match whole_pack {
            None => fetch_range(job.api, &pack_url, start, end, &job.plan).await.map_err(|fail| failure_message(&fail))?,
            Some(_) => None,
        };
        // The server answered without ranges: read the pack once and take files from it.
        let (data, base) = match ranged {
            Some(data) => (std::sync::Arc::new(data), start),
            None => {
                if whole_pack.is_none() {
                    whole_pack = Some(std::sync::Arc::new(fetch(job.api, &pack_url, &job.plan).await.map_err(|fail| failure_message(&fail))?));
                }
                (whole_pack.clone().unwrap_or_default(), 0)
            }
        };
        let partial = partial.clone();
        disk(move || {
            for entry in &group {
                let at = (entry.offset - base) as usize;
                let raw = data.get(at..at + entry.csize as usize).ok_or_else(|| format!("{} did not match its hash", entry.path))?;
                write(&partial.join(&entry.path), &inflate(entry, raw)?).map_err(|error| format!("{} could not be saved ({error})", entry.path))?;
            }
            Ok(())
        })
        .await?;
        done += end - start;
        if let Some(progress) = job.progress {
            progress(done.min(total), total);
        }
    }

    let wanted: std::collections::HashSet<String> = files.iter().map(|entry| entry.path.clone()).collect();
    let exes = {
        let (partial, wanted) = (partial.clone(), wanted.clone());
        disk(move || {
            let mut found = Vec::new();
            walk(&partial, &mut found);
            for leftover in found {
                let rel = leftover.strip_prefix(&partial).unwrap_or(&leftover).to_string_lossy().replace('\\', "/");
                if !wanted.contains(&rel) && rel != READY_MARKER && rel != PARTIAL_FOR {
                    let _ = fs::remove_file(&leftover);
                }
            }
            let mut exes: Vec<PathBuf> = fs::read_dir(&partial).map(|dir| dir.flatten().map(|e| e.path()).filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe"))).collect()).unwrap_or_default();
            exes.sort();
            Ok(exes)
        })
        .await?
    };
    if !is_loopback(job.base_url) {
        for exe in exes {
            if !authenticode_ok(&exe).await {
                return Err(format!("{} is not signed by {SIGNER}", exe.file_name().unwrap_or_default().to_string_lossy()));
            }
        }
    }
    let marker = json!({"version": version, "files": wanted.len(), "downloaded": total, "at": crate::store::now()}).to_string();
    let beside = versions.root.join(format!("{STABLE_DIR_NAME}-{version}"));
    disk(move || {
        write(&partial.join(READY_MARKER), marker.as_bytes()).map_err(|error| format!("the update could not be saved ({error})"))?;
        let _ = fs::remove_file(partial.join(PARTIAL_FOR));
        // app.next runs this very version after a switch until the next full start: the new
        // one goes beside it. Dec 4 2026: 1.2.535 ran from app.next and refused 1.2.536 at
        // every try ("still starting"), downloading it again each time.
        let dest = if in_use(&final_dir) { beside } else { final_dir };
        if dest.exists() {
            // An update downloaded before this one and never switched to.
            if in_use(&dest) {
                return Err("the update before this one is still starting".into());
            }
            discard(&dest);
            if dest.exists() {
                return Err("the update before this one could not be removed".into());
            }
        }
        fs::rename(&partial, &dest).map_err(|error| format!("the update could not be moved in ({error})"))?;
        Ok(dest)
    })
    .await
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => walk(&path, out),
            Ok(kind) if kind.is_file() => out.push(path),
            _ => {}
        }
    }
}

/// `prune`: keep app, app.next while it is the running version or newer (the window may serve
/// its files until the next start), its download,
/// and app.previous while it is older (the rollback); drop everything else under versions\
/// (`app-<v>` folders of 1.2.529 and older, a swap's leftovers). A folder a Ducky program
/// still runs from is left for later. Blocking.
pub fn prune(versions: &Versions, running: &str) -> Vec<String> {
    let mine = parse_version(running).unwrap_or((0, 0, 0));
    let key = |version: &str| parse_version(version).unwrap_or((0, 0, 0));
    let mut removed = Vec::new();
    let Ok(entries) = fs::read_dir(&versions.root) else { return removed };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        if !path.is_dir() || !name.starts_with(STABLE_DIR_NAME) || name == STABLE_DIR_NAME {
            continue;
        }
        let keep = if name == NEXT_DIR_NAME {
            let version = folder_version(&path);
            key(&version) >= mine && !versions.is_bad(&version)
        } else if name == format!("{NEXT_DIR_NAME}{PARTIAL_SUFFIX}") {
            fs::read_to_string(path.join(PARTIAL_FOR)).is_ok_and(|owner| key(owner.trim()) > mine)
        } else if name.starts_with(&format!("{STABLE_DIR_NAME}-")) && !name.ends_with(PARTIAL_SUFFIX) {
            // 1.2.529 and older downloaded here: a newer one is still the update to move in.
            let version = folder_version(&path);
            key(&version) > mine && is_ready(&path) && !versions.is_bad(&version)
        } else if name == PREVIOUS_DIR_NAME {
            let version = key(&folder_version(&path));
            (0, 0, 0) < version && version < mine
        } else if name.starts_with(&format!("{STABLE_DIR_NAME}.new-")) {
            // another process may be swapping right now
            path.metadata().and_then(|meta| meta.modified()).map_or(true, |at| at.elapsed().map_or(true, |age| age.as_secs() < 600))
        } else {
            false
        };
        if keep || in_use(&path) {
            continue;
        }
        discard(&path);
        if !path.exists() {
            removed.push(name);
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::super::fetch::tests::{quick, range_of, reply, serve};
    use super::super::versions::tests::{ready, temp};
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn deflated(body: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(body).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn only_the_publisher_s_exact_cn_passes() {
        assert!(signer_is_publisher("CN=Mindful Path Company, O=Mindful Path Company, L=Austin, S=Texas, C=US"));
        assert!(signer_is_publisher("O=Mindful Path Company, CN=\"Mindful Path Company\""));
        assert!(!signer_is_publisher("CN=Evil, O=Mindful Path Company"));
        assert!(!signer_is_publisher("CN=Mindful Path Company Ltd Evil, O=X"));
        assert!(!signer_is_publisher("INVALID NotSigned"));
        assert!(!signer_is_publisher(""));
    }

    /// A pack of `files` and the manifest zip that names them.
    fn pack(version: &str, files: &[(&str, &[u8])]) -> (Vec<u8>, Vec<u8>) {
        let (mut pack, mut listed) = (b"PK-pack-head".to_vec(), Vec::new());
        for (index, (path, body)) in files.iter().enumerate() {
            let (method, packed) = if index % 2 == 0 { (8, deflated(body)) } else { (0, body.to_vec()) };
            listed.push(json!({"path": path, "size": body.len(), "sha256": sha256_hex(body), "offset": pack.len(), "csize": packed.len(), "method": method}));
            pack.extend_from_slice(&packed);
        }
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer.start_file(MANIFEST_ENTRY, zip::write::SimpleFileOptions::default()).unwrap();
        writer.write_all(json!({"version": version, "files": listed}).to_string().as_bytes()).unwrap();
        (pack, writer.finish().unwrap().into_inner())
    }

    async fn server(pack: Vec<u8>, manifest: Vec<u8>, ranges: bool) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        serve(move |head| {
            let body: &[u8] = if head.starts_with("GET /manifest") { &manifest } else { &pack };
            match range_of(head).filter(|_| ranges && head.starts_with("GET /pack")) {
                Some((from, to)) => {
                    let to = to.unwrap_or(body.len() as u64 - 1);
                    let part = &body[from as usize..=to as usize];
                    reply("206 Partial Content", &[("Content-Range", format!("bytes {from}-{to}/{}", body.len())), ("Content-Length", part.len().to_string())], part)
                }
                None => reply("200 OK", &[("Content-Length", body.len().to_string())], body),
            }
        })
        .await
    }

    fn update(version: &str, manifest: &[u8]) -> Map<String, Value> {
        json!({"version": version, "packUrl": "/pack.zip", "manifestUrl": "manifest.zip", "manifestSha256": sha256_hex(manifest).to_uppercase(), "issuedAt": 7})
            .as_object()
            .cloned()
            .unwrap()
    }

    #[test]
    fn the_feed_signature_and_file_list_are_checked() {
        let feed = json!({"update": {"version": "2.0.0", "packUrl": "p", "manifestUrl": "m", "manifestSha256": "s"}});
        assert!(feed_update(&feed, "1.9.9").is_some() && feed_update(&feed, "2.0.0").is_none());
        assert!(feed_update(&json!({"update": {"version": "2.0.0", "packUrl": "p"}}), "1.0.0").is_none());

        let key = SigningKey::from_bytes(&[3; 32]);
        let public = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, key.verifying_key().to_bytes());
        let mut signed = update("2.0.0", b"m");
        let signature = key.sign(&canonical(&signed));
        signed.insert("signature".into(), json!(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, signature.to_bytes())));
        assert!(signature_ok(&signed, "https://store.example", &public));
        signed.insert("version".into(), json!("2.0.1"));
        assert!(!signature_ok(&signed, "https://store.example", &public));
        let unsigned = update("2.0.0", b"m");
        assert!(signature_ok(&unsigned, "http://127.0.0.1:9", &public) && !signature_ok(&unsigned, "https://store.example", &public));

        assert!(safe_relative("a/b.dll") && !safe_relative("../x") && !safe_relative("/x") && !safe_relative("C:x") && !safe_relative("a\\b"));
        let (_, manifest) = pack("2.0.0", &[("lib.dll", b"x")]);
        assert_eq!(read_manifest(&manifest, "2.0.0").unwrap_err(), "the update has no UEFN-Ducky.exe");
        assert_eq!(read_manifest(&manifest, "2.0.1").unwrap_err(), "the update's file list is for another version");
        let (_, outside) = pack("2.0.0", &[("../UEFN-Ducky.exe", b"x")]);
        assert!(read_manifest(&outside, "2.0.0").unwrap_err().contains("outside the app folder"));
    }

    fn canonical(update: &Map<String, Value>) -> Vec<u8> {
        super::super::sign::canonical_message(&signed_record(update))
    }

    #[test]
    fn close_entries_are_read_in_one_request() {
        let entry = |offset, csize| Entry { path: String::new(), size: 0, sha256: String::new(), offset, csize, method: 0 };
        let groups = spans(vec![entry(MAX_SPAN, 10), entry(0, 10), entry(10 + MERGE_GAP, 5), entry(10 + MERGE_GAP + 5 + MERGE_GAP + 1, 1)]);
        let starts: Vec<Vec<u64>> = groups.iter().map(|group| group.iter().map(|e| e.offset).collect()).collect();
        assert_eq!(starts, [vec![0, 10 + MERGE_GAP], vec![10 + 2 * MERGE_GAP + 6], vec![MAX_SPAN]]);
    }

    #[tokio::test]
    async fn an_update_downloads_only_changed_files_and_becomes_app_next() {
        let versions = temp("stage");
        let installed = versions.root.parent().unwrap().join("Programs");
        fs::create_dir_all(installed.join("lib")).unwrap();
        fs::write(installed.join(APP_EXE), b"old exe").unwrap();
        fs::write(installed.join("lib").join("same.dll"), b"unchanged library").unwrap();
        let (pack_bytes, manifest) = pack("2.0.0", &[(APP_EXE, b"new exe".as_slice()), ("lib/same.dll", b"unchanged library"), ("lib/new.dll", b"a new library")]);
        let (base, seen) = server(pack_bytes.clone(), manifest.clone(), true).await;
        let steps = std::sync::Mutex::new(Vec::new());
        let progress = |done: u64, total: u64| steps.lock().unwrap().push((done, total));
        let job = Job { api: None, versions: &versions, base_url: &base, key: "", sources: vec![installed.clone()], plan: quick(), progress: Some(&progress) };
        fs::create_dir_all(versions.root.join("app.next.partial")).unwrap();
        fs::write(versions.root.join("app.next.partial").join("stale.txt"), b"old download").unwrap(); // for no version: dropped

        let folder = stage(&job, &update("2.0.0", &manifest)).await.unwrap();
        assert_eq!(folder, versions.next());
        assert_eq!(fs::read(folder.join(APP_EXE)).unwrap(), b"new exe");
        assert_eq!(fs::read(folder.join("lib/same.dll")).unwrap(), b"unchanged library");
        assert_eq!(fs::read(folder.join("lib/new.dll")).unwrap(), b"a new library");
        assert!(!folder.join("stale.txt").exists() && !folder.join(PARTIAL_FOR).exists() && is_ready(&folder));
        assert_eq!(folder_version(&folder), "2.0.0");
        let pack_reads: Vec<String> = seen.lock().unwrap().iter().filter(|head| head.starts_with("GET /pack")).cloned().collect();
        assert_eq!(pack_reads.len(), 1, "both changed files in one range");
        let total = steps.lock().unwrap().last().unwrap().1;
        assert!(total > 0 && total < pack_bytes.len() as u64, "the unchanged file was copied, not downloaded");
        assert_eq!(stage(&job, &update("2.0.0", &manifest)).await.unwrap(), folder, "a ready version is not staged twice");

        // A server that ignores ranges: the pack is read once and files taken from it.
        discard(&versions.next());
        let (base, seen) = server(pack_bytes, manifest.clone(), false).await;
        let job = Job { base_url: &base, progress: None, ..job };
        assert!(is_ready(&stage(&job, &update("2.0.0", &manifest)).await.unwrap()));
        assert_eq!(seen.lock().unwrap().iter().filter(|head| head.starts_with("GET /pack")).count(), 2);

        // A manifest that does not match its signed hash stops before any download.
        let mut wrong = update("2.0.0", &manifest);
        wrong.insert("manifestSha256".into(), json!("00"));
        discard(&versions.next());
        assert_eq!(stage(&job, &wrong).await.unwrap_err(), "the update's file list did not match its signature");
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_update_goes_beside_the_app_next_this_version_runs_from() {
        let versions = temp("stage-running");
        ready(&versions.next(), "1.0.0");
        // A program running from app.next, as the version a switch started does.
        let backend = versions.next().join("Ducky-Backend.exe");
        fs::copy(r"C:\Windows\System32\PING.EXE", &backend).unwrap();
        let mut running = std::process::Command::new(&backend).args(["-n", "60", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let (pack_bytes, manifest) = pack("2.0.0", &[(APP_EXE, b"new exe".as_slice())]);
        let (base, _) = server(pack_bytes, manifest.clone(), true).await;
        let job = Job { api: None, versions: &versions, base_url: &base, key: "", sources: vec![], plan: quick(), progress: None };

        let folder = stage(&job, &update("2.0.0", &manifest)).await;
        let _ = running.kill();
        let _ = running.wait();
        let folder = folder.unwrap();
        assert_eq!(folder, versions.root.join("app-2.0.0"));
        assert_eq!(versions.version_dir("2.0.0"), folder, "the switch finds it there");
        assert_eq!(folder_version(&versions.next()), "1.0.0", "the running folder is left alone");
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[tokio::test]
    async fn a_file_that_does_not_match_its_hash_never_becomes_a_version() {
        let versions = temp("badhash");
        let (mut pack_bytes, manifest) = pack("2.0.0", &[(APP_EXE, b"new exe".as_slice()), ("b.dll", b"bbbb")]);
        let last = pack_bytes.len() - 1;
        pack_bytes[last] ^= 0xff; // b.dll is stored as-is: one byte flipped
        let (base, _) = server(pack_bytes, manifest.clone(), true).await;
        let job = Job { api: None, versions: &versions, base_url: &base, key: "", sources: vec![], plan: quick(), progress: None };
        assert_eq!(stage(&job, &update("2.0.0", &manifest)).await.unwrap_err(), "b.dll did not match its hash");
        assert!(!versions.next().exists());
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn prune_keeps_the_running_update_and_rollback_only() {
        let versions = temp("prune");
        ready(&versions.stable(), "2.0.0");
        ready(&versions.next(), "1.5.0"); // older than running: dropped
        ready(&versions.previous(), "1.9.0"); // the rollback: kept
        ready(&versions.root.join("app-3.0.0"), "3.0.0"); // a newer old-style download: kept
        ready(&versions.root.join("app-1.0.0"), "1.0.0");
        fs::create_dir_all(versions.root.join("app.next.partial")).unwrap();
        fs::write(versions.root.join("app.next.partial").join(PARTIAL_FOR), "2.1.0").unwrap(); // newer: kept
        fs::create_dir_all(versions.root.join("app.new-123")).unwrap(); // just made: kept
        fs::create_dir_all(versions.root.join("other")).unwrap(); // not an app folder
        let mut removed = prune(&versions, "2.0.0");
        removed.sort();
        assert_eq!(removed, ["app-1.0.0", "app.next"]);
        assert!(versions.previous().exists() && versions.stable().exists() && versions.root.join("app.next.partial").exists() && versions.root.join("other").exists());
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn prune_keeps_the_running_versions_own_folder() {
        let versions = temp("prune-running");
        ready(&versions.stable(), "1.0.0");
        ready(&versions.next(), "2.0.0"); // the version running now: its window may serve these files
        assert!(prune(&versions, "2.0.0").is_empty());
        assert!(versions.next().exists());
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }
}
