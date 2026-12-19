//! ffmpeg for `web_video` (`agent/video/ffmpeg_install.py`, `frames.py`, `audio.py` and the
//! cache / frame / sheet helpers of `web_video.py`): the pinned LGPL build bundled with the
//! app, else downloaded into app data and checked against its SHA-256 before anything is
//! extracted; frames and contact sheets cut with it; the cache downloads land in.
//!
//! Every disk step runs in `spawn_blocking`; ffmpeg runs through `tokio::process` with no
//! window and no stdin.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::net;
use crate::files::ignore::{IgnorePolicy, POLICY_UNAVAILABLE};

pub const FFMPEG_VERSION: &str = "n9.0.1-11-ge47273f4d9";
const FFMPEG_ZIP_ROOT: &str = "ffmpeg-n9.0.1-11-ge47273f4d9-win64-lgpl-shared-9.0";
const FFMPEG_URL: &str = "https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-08-31-13-27/ffmpeg-n9.0.1-11-ge47273f4d9-win64-lgpl-shared-9.0.zip";
const FFMPEG_SHA256: &str = "83a824f0729a69d143c9865125bb86988a11dd388325f0033711045522068aa0";
/// GitHub answers a release download with a redirect to its asset host.
const DOWNLOAD_HOSTS: [&str; 2] = ["github.com", "githubusercontent.com"];
const MARKER: &str = ".installed";
pub const MAX_MP3_BYTES: u64 = 24 * 1024 * 1024;
const FRAME_LONG_SIDE: u32 = 1280;
const SHEET_FRAMES: usize = 8;
const CACHE_KEEP: usize = 60;
const CACHE_AGE: Duration = Duration::from_secs(24 * 3600);
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static INSTALL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Disk work off the async workers; a panicked task reads as an error.
pub async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(|_| "the disk task stopped".to_string())
}

fn tools_root() -> PathBuf {
    crate::app_data_dir().join("tools").join("ffmpeg")
}

fn install_dir() -> PathBuf {
    tools_root().join(FFMPEG_VERSION)
}

/// `bundled_dir`: `<app>/tools/ffmpeg` (PyInstaller's `_internal` first) when both exes are
/// there. Under the parity tests `DUCKY_FFMPEG_DIR` is that copy, as Python's tests use it.
fn bundled_dir() -> Option<PathBuf> {
    let mut roots = Vec::new();
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() {
        roots.extend(std::env::var_os("DUCKY_FFMPEG_DIR").filter(|d| !d.is_empty()).map(PathBuf::from));
    }
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) {
        roots.push(crate::bundle_dir(&exe_dir).join("tools").join("ffmpeg"));
        roots.push(exe_dir.join("tools").join("ffmpeg"));
    }
    roots.into_iter().find(|d| d.join("ffmpeg.exe").is_file() && d.join("ffprobe.exe").is_file())
}

/// `binaries`: the bundled copy, else the app data install once its marker is written.
pub fn binaries() -> Option<(PathBuf, PathBuf)> {
    if let Some(dir) = bundled_dir() {
        return Some((dir.join("ffmpeg.exe"), dir.join("ffprobe.exe")));
    }
    let dir = install_dir();
    let (ffmpeg, ffprobe) = (dir.join("ffmpeg.exe"), dir.join("ffprobe.exe"));
    (dir.join(MARKER).is_file() && ffmpeg.is_file() && ffprobe.is_file()).then_some((ffmpeg, ffprobe))
}

/// `_wanted_member`: the two exes, their DLLs and the licence, by their name in the folder.
fn wanted_member(name: &str) -> Option<String> {
    if name == format!("{FFMPEG_ZIP_ROOT}/LICENSE.txt") {
        return Some("LICENSE.txt".into());
    }
    let leaf = name.strip_prefix(&format!("{FFMPEG_ZIP_ROOT}/bin/"))?;
    let low = leaf.to_lowercase();
    (!leaf.is_empty() && !leaf.contains('/') && (low == "ffmpeg.exe" || low == "ffprobe.exe" || low.ends_with(".dll"))).then(|| leaf.to_string())
}

/// `extract_members` into a staging folder, then the move into place (`_install_now`).
/// The archive was checked before this runs.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn install_from(archive: &[u8]) -> Result<(), String> {
    let root = tools_root();
    let staging = root.join(format!("{FFMPEG_VERSION}.tmp"));
    let failed = |e: std::io::Error| format!("ffmpeg install failed: {e}");
    let result = (|| {
        std::fs::create_dir_all(&root).map_err(failed)?;
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging).map_err(failed)?;
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive)).map_err(|_| "The ffmpeg download was corrupted.".to_string())?;
        let mut found = Vec::new();
        for i in 0..zip.len() {
            let mut member = zip.by_index(i).map_err(|_| "The ffmpeg download was corrupted.".to_string())?;
            let Some(leaf) = wanted_member(&member.name().map_err(|_| "The ffmpeg download was corrupted.".to_string())?) else { continue };
            let mut bytes = Vec::new();
            member.read_to_end(&mut bytes).map_err(|_| "The ffmpeg download was corrupted.".to_string())?;
            std::fs::write(staging.join(&leaf), bytes).map_err(failed)?;
            found.push(leaf.to_lowercase());
        }
        if !(found.iter().any(|f| f == "ffmpeg.exe") && found.iter().any(|f| f == "ffprobe.exe")) {
            return Err("The ffmpeg archive is missing ffmpeg.exe or ffprobe.exe.".to_string());
        }
        std::fs::write(staging.join(MARKER), FFMPEG_VERSION).map_err(failed)?;
        let final_dir = install_dir();
        let _ = std::fs::remove_dir_all(&final_dir);
        std::fs::rename(&staging, &final_dir).map_err(failed)
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// `ensure_installed`: (ffmpeg, ffprobe), downloading the pinned build first when needed.
/// ponytail: the archive (about 90 MB) is checked in memory, not streamed to a `.zip.part`.
pub async fn ensure_installed() -> Result<(PathBuf, PathBuf), String> {
    if let Some(found) = blocking(binaries).await? {
        return Ok(found);
    }
    let _one = INSTALL.lock().await;
    if let Some(found) = blocking(binaries).await? {
        return Ok(found);
    }
    let reply = net::request(FFMPEG_URL, &DOWNLOAD_HOSTS, "GET", None, &[("User-Agent", "UEFN-Ducky".to_string())], 400_000_000, 60.0)
        .await
        .map_err(|_| "ffmpeg download failed — check your internet connection.".to_string())?;
    match reply.status {
        200 => {}
        404 => return Err("The ffmpeg download is no longer available — update UEFN-Ducky.".into()),
        code => return Err(format!("ffmpeg download failed (HTTP {code}).")),
    }
    let body = reply.body;
    blocking(move || {
        if hex(&Sha256::digest(&body)) != FFMPEG_SHA256 {
            return Err("The ffmpeg download was corrupted (checksum mismatch).".to_string());
        }
        install_from(&body)
    })
    .await??;
    blocking(binaries).await?.ok_or_else(|| "ffmpeg install did not complete.".to_string())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub enum RunFail {
    /// The exe would not start: the text to show.
    Spawn(String),
    Timeout,
}

/// `frames._run`: ffmpeg or ffprobe, output captured, no window, no stdin.
pub async fn run(args: &[String], timeout_s: f64) -> Result<Output, RunFail> {
    let mut cmd = tokio::process::Command::new(&args[0]);
    cmd.args(&args[1..]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    #[cfg(not(windows))]
    let _ = CREATE_NO_WINDOW;
    match tokio::time::timeout(Duration::from_secs_f64(timeout_s), cmd.output()).await {
        Err(_) => Err(RunFail::Timeout),
        Ok(Ok(out)) => Ok(out),
        Ok(Err(_)) => Err(RunFail::Spawn(if blocking(bundled_dir).await.ok().flatten().is_some() {
            "Could not run the bundled ffmpeg — restart UEFN-Ducky, or reinstall it if this keeps happening.".into()
        } else {
            "Could not run ffmpeg — try Settings → Videos → Remove, then attach again.".into()
        })),
    }
}

/// The person's AI ignore list (`require_media_access` reads it); fails closed.
pub async fn policy() -> Result<IgnorePolicy, String> {
    let settings = crate::tools::core::REPOS.settings().await.map_err(|_| POLICY_UNAVAILABLE.to_string())?;
    let fields = settings.load_fields().await.map_err(|_| POLICY_UNAVAILABLE.to_string())?;
    IgnorePolicy::from_settings(&fields, Vec::new())
}

/// `round(x, digits)`: ties to even, as Python rounds.
pub fn py_round(x: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    (x * scale).round_ties_even() / scale
}

/// `frame_times`: n evenly spaced moments, each in the middle of its slice.
pub fn frame_times(duration_s: f64, n: i64) -> Vec<f64> {
    if n <= 0 {
        return Vec::new();
    }
    if duration_s <= 0.0 {
        return vec![0.0];
    }
    (0..n).map(|k| py_round(duration_s * (k as f64 + 0.5) / n as f64, 3)).collect()
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `probe_duration`: the first finite positive duration ffprobe prints, else 0.
pub async fn probe_duration(policy: &IgnorePolicy, ffprobe: &Path, video: &Path) -> Result<f64, String> {
    policy.require(video)?;
    let cannot = || format!("Cannot read video {}.", crate::store::pyjson::repr(&json!(file_name(video))));
    let args: Vec<String> = [&*ffprobe.to_string_lossy(), "-v", "error", "-show_entries", "format=duration:stream=duration", "-of", "default=nw=1:nk=1", &*video.to_string_lossy()].iter().map(|a| a.to_string()).collect();
    let out = match run(&args, 15.0).await {
        Ok(out) => out,
        Err(RunFail::Timeout) => return Err(cannot()),
        Err(RunFail::Spawn(error)) => return Err(error),
    };
    if !out.status.success() {
        return Err(cannot());
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().filter_map(|line| line.trim().parse::<f64>().ok()).find(|d| d.is_finite() && *d > 0.0).unwrap_or(0.0))
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn settle(tmp: PathBuf, path: PathBuf, ok: bool) -> bool {
    if ok && tmp.is_file() && std::fs::rename(&tmp, &path).is_ok() {
        return true;
    }
    let _ = std::fs::remove_file(&tmp);
    false
}

fn with_suffix(path: &Path, extra: &str) -> PathBuf {
    path.with_file_name(format!("{}{extra}", file_name(path)))
}

/// `cut_frame`: one JPEG `offset` s into `video`, its long side at most 1280 px.
pub async fn cut_frame(policy: &IgnorePolicy, ffmpeg: &Path, video: &Path, offset: f64, path: &Path) -> Result<bool, String> {
    policy.require(path)?;
    if path.is_file() {
        return Ok(true);
    }
    let scale = format!("scale='if(gt(iw,ih),min({FRAME_LONG_SIDE},iw),-2)':'if(gt(iw,ih),-2,min({FRAME_LONG_SIDE},ih))'");
    let tmp = with_suffix(path, ".part.jpg");
    let args: Vec<String> = vec![
        ffmpeg.to_string_lossy().into_owned(), "-nostdin".into(), "-v".into(), "error".into(), "-ss".into(), format!("{:.3}", offset.max(0.0)),
        "-i".into(), video.to_string_lossy().into_owned(), "-frames:v".into(), "1".into(), "-vf".into(), scale, "-q:v".into(), "3".into(), "-y".into(), tmp.to_string_lossy().into_owned(),
    ];
    let ok = run(&args, 60.0).await.is_ok_and(|out| out.status.success());
    let path = path.to_path_buf();
    blocking(move || settle(tmp, path, ok)).await
}

static SHEET_DIRS: AtomicU64 = AtomicU64::new(0);

/// `contact_sheet`: the frames left to right, top to bottom in one picture.
#[allow(clippy::disallowed_methods)] // the copies run in spawn_blocking
async fn contact_sheet(ffmpeg: &Path, frames: &[Value], dest: &Path, portrait: bool) -> Option<Value> {
    if frames.is_empty() {
        return None;
    }
    let cols = frames.len().min(4);
    let rows = frames.len().div_ceil(cols);
    let cell = if portrait { 240 } else { 320 };
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let work = std::env::temp_dir().join(format!("ducky-sheet-{}-{stamp}-{}", std::process::id(), SHEET_DIRS.fetch_add(1, Ordering::Relaxed)));
    let sources: Vec<PathBuf> = frames.iter().map(|f| PathBuf::from(crate::store::pyjson::pystr(&f["path"]))).collect();
    let staged = {
        let work = work.clone();
        blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&work)?;
            for (i, src) in sources.iter().enumerate() {
                std::fs::copy(src, work.join(format!("{:03}.jpg", i + 1)))?;
            }
            Ok(())
        })
        .await
    };
    let tmp = with_suffix(dest, ".part.jpg");
    let ok = if matches!(staged, Ok(Ok(()))) {
        let args: Vec<String> = vec![
            ffmpeg.to_string_lossy().into_owned(), "-nostdin".into(), "-v".into(), "error".into(), "-framerate".into(), "1".into(),
            "-i".into(), work.join("%03d.jpg").to_string_lossy().into_owned(), "-vf".into(), format!("scale={cell}:-2,tile={cols}x{rows}:padding=4"),
            "-frames:v".into(), "1".into(), "-q:v".into(), "3".into(), "-y".into(), tmp.to_string_lossy().into_owned(),
        ];
        run(&args, 60.0).await.is_ok_and(|out| out.status.success())
    } else {
        false
    };
    let target = dest.to_path_buf();
    let written = blocking(move || {
        let _ = std::fs::remove_dir_all(&work);
        settle(tmp, target, ok)
    })
    .await
    .unwrap_or(false);
    written.then(|| json!({"path": dest.to_string_lossy(), "cols": cols, "rows": rows, "times": frames.iter().map(|f| f["time"].clone()).collect::<Vec<_>>()}))
}

/// `contact_sheets`: one sheet per 8 frames (`dest` stem + `_1`, `_2`...).
pub async fn contact_sheets(ffmpeg: &Path, frames: &[Value], dest: &Path, portrait: bool) -> Vec<Value> {
    let stem = dest.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = dest.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut sheets = Vec::new();
    for (n, chunk) in frames.chunks(SHEET_FRAMES).enumerate() {
        let part = dest.with_file_name(format!("{stem}_{}{ext}", n + 1));
        sheets.extend(contact_sheet(ffmpeg, chunk, &part, portrait).await);
    }
    sheets
}

/// `extract_mp3`: the audio as a small mono mp3 for transcription.
#[allow(clippy::disallowed_methods)] // the cleanup runs in spawn_blocking
pub async fn extract_mp3(policy: &IgnorePolicy, ffmpeg: &Path, video: &Path, out: &Path, timeout_s: f64) -> Result<(), String> {
    policy.require(video)?;
    policy.require(out)?;
    let name = crate::store::pyjson::repr(&json!(file_name(video)));
    let args: Vec<String> = [&*ffmpeg.to_string_lossy(), "-nostdin", "-v", "error", "-i", &*video.to_string_lossy(), "-vn", "-ac", "1", "-ar", "16000", "-b:a", "48k", "-f", "mp3", "-y", &*out.to_string_lossy()]
        .iter()
        .map(|a| a.to_string())
        .collect();
    let target = out.to_path_buf();
    let drop_out = move || blocking(move || std::fs::remove_file(target));
    match run(&args, timeout_s).await {
        Err(RunFail::Spawn(error)) => Err(error),
        Err(RunFail::Timeout) => {
            let _ = drop_out().await;
            Err(format!("Extracting audio from {name} timed out."))
        }
        Ok(proc) if !proc.status.success() || !out.is_file() => {
            let _ = drop_out().await;
            let stderr = String::from_utf8_lossy(&proc.stderr).trim().to_string();
            Err(stderr.lines().last().map(str::to_string).unwrap_or_else(|| format!("Cannot extract audio from {name}.")))
        }
        Ok(_) => Ok(()),
    }
}

/// `cache_dir`: where streams and segments are kept between calls.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub fn cache_dir() -> PathBuf {
    let path = crate::app_data_dir().join("cache").join("web_video");
    let _ = std::fs::create_dir_all(&path);
    path
}

/// `_sweep_cache`: drop downloads older than a day, all but the newest 60, and `.part`s.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub fn sweep_cache(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    let mut files: Vec<(SystemTime, PathBuf)> = entries.flatten().filter_map(|e| {
        let meta = e.metadata().ok().filter(|m| m.is_file())?;
        Some((meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), e.path()))
    }).collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let now = SystemTime::now();
    for (i, (modified, path)) in files.into_iter().enumerate() {
        let old = now.duration_since(modified).is_ok_and(|age| age > CACHE_AGE);
        if i >= CACHE_KEEP || old || file_name(&path).ends_with(".part") {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// `chat_attachments_dir(conv_id, create=True)`; None for an id that is not a chat's.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub fn attachments_dir(conv_id: &str) -> Option<PathBuf> {
    let valid = (1..=80).contains(&conv_id.len()) && conv_id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if !valid {
        return None;
    }
    let dir = crate::app_data_dir().join("chats").join("projects").join(crate::store::plans::ONE_LIST_PROJECT).join("conversations").join(conv_id).join("attachments");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// `_with_media_urls`: each row's address on the page's attachment route.
pub async fn with_media_urls(conv_id: &str, rows: &mut [Value]) {
    let conv = conv_id.to_string();
    let paths: Vec<String> = rows.iter().map(|r| crate::store::pyjson::pystr(&r["path"])).collect();
    let urls = blocking(move || paths.iter().map(|p| crate::sandbox::attachment_url(&conv, p)).collect::<Vec<_>>()).await.unwrap_or_default();
    for (row, url) in rows.iter_mut().zip(urls) {
        row["media_url"] = json!(url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_times_sit_in_the_middle_of_each_slice() {
        assert_eq!(frame_times(10.0, 4), vec![1.25, 3.75, 6.25, 8.75]);
        assert_eq!(frame_times(0.0, 3), vec![0.0]);
        assert!(frame_times(5.0, 0).is_empty());
        assert_eq!(py_round(0.125, 2), 0.12);
    }

    #[test]
    fn only_the_exes_dlls_and_licence_are_extracted() {
        assert_eq!(wanted_member(&format!("{FFMPEG_ZIP_ROOT}/bin/ffmpeg.exe")).as_deref(), Some("ffmpeg.exe"));
        assert_eq!(wanted_member(&format!("{FFMPEG_ZIP_ROOT}/bin/avcodec-62.dll")).as_deref(), Some("avcodec-62.dll"));
        assert_eq!(wanted_member(&format!("{FFMPEG_ZIP_ROOT}/LICENSE.txt")).as_deref(), Some("LICENSE.txt"));
        assert_eq!(wanted_member(&format!("{FFMPEG_ZIP_ROOT}/bin/sub/x.dll")), None);
        assert_eq!(wanted_member(&format!("{FFMPEG_ZIP_ROOT}/doc/ffmpeg.html")), None);
    }

    #[test]
    fn chat_ids_are_checked_before_a_folder_is_made() {
        assert_eq!(attachments_dir("../x"), None);
        assert_eq!(attachments_dir(""), None);
    }
}
