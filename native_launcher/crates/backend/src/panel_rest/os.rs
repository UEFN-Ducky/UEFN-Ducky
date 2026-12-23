//! The panel's calls into the OS (`panel_api_window.py`, `panel_api_settings.py`,
//! `panel_api_project.py`, `open_files.py`, `win_clipboard.py`, `sound_import.py`): a link
//! in the browser, a path in the file manager, text on the clipboard, a sound copied in,
//! the files and links a launch handed over, and the tabs a crashed page gets back.
//!
//! Under the tests (`DUCKY_TESTS_ISOLATED_APPDATA`) nothing reaches the OS: each program
//! that would run is recorded instead ([`opened`]), the clipboard included.
//!
//! ponytail: a remote browser session never reaches this backend (`router::caller_ok`),
//! so `open_external_url` always opens on this PC (Python pushes `open_url` to a remote
//! session instead). The tab report feeds both the crash reload's list and the windows' tab
//! registry (`port_window::tabs`), as Python's `report_open_tabs` did.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::OsRng;
use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::port_window::pick;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

pub const SOUND_TYPES: [&str; 5] = [".mp3", ".wav", ".ogg", ".m4a", ".webm"];

#[derive(Default)]
struct Kept {
    opened: Vec<Vec<String>>,
    paths: Vec<String>,
    links: Vec<String>,
    last_tabs: HashMap<String, Vec<String>>,
    restore_tabs: HashMap<String, Vec<String>>,
}

static KEPT: LazyLock<Mutex<Kept>> = LazyLock::new(Default::default);

fn kept() -> MutexGuard<'static, Kept> {
    KEPT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn arg(args: &Fields, key: &str) -> String {
    args.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn testing() -> bool {
    std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some()
}

/// Start `argv` without waiting (some openers return only when the window closes), or
/// record it under the tests. `stdin`: text piped in (the clipboard).
#[allow(clippy::disallowed_methods)] // a short spawn; it waits only for a stdin-fed helper (the clipboard)
pub(crate) fn launch(argv: Vec<String>, stdin: Option<Vec<u8>>) -> bool {
    if testing() {
        kept().opened.push(argv);
        return true;
    }
    let Some((program, rest)) = argv.split_first() else { return false };
    let mut command = Command::new(program);
    command.args(rest).stdout(Stdio::null()).stderr(Stdio::null());
    command.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    #[cfg(windows)] // clip.exe is a console program: without this every Copy flashed a window
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000); // CREATE_NO_WINDOW
    let Ok(mut child) = command.spawn() else { return false };
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let wrote = pipe.write_all(&bytes).is_ok();
        drop(pipe);
        return wrote && child.wait().is_ok_and(|status| status.success());
    }
    true
}

fn browser_argv(url: &str) -> Vec<String> {
    let mut argv: Vec<String> = if cfg!(windows) {
        vec!["rundll32".into(), "url.dll,FileProtocolHandler".into()]
    } else if cfg!(target_os = "macos") {
        vec!["open".into()]
    } else {
        vec!["xdg-open".into()]
    };
    argv.push(url.into());
    argv
}

/// An https link in the person's default browser (settings help links).
pub async fn open_external_url(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let url = arg(&args, "url").trim().to_string();
    if url.starts_with("https://") {
        launch(browser_argv(&url), None);
    }
    Ok(Value::Null)
}

/// `Path(path).expanduser()`.
fn expand_user(raw: &str) -> PathBuf {
    let home = || std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    match raw.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => match home() {
            Some(home) => home.join(rest.trim_start_matches(['/', '\\'])),
            None => PathBuf::from(raw),
        },
        _ => PathBuf::from(raw),
    }
}

/// The program that shows `path`: a file selected in its folder, a folder opened. None
/// when neither it nor its parent is there.
pub fn explorer_argv(raw: &str) -> Option<Vec<String>> {
    let mut target = expand_user(raw);
    if !target.exists() {
        target = target.parent().map(Path::to_path_buf).unwrap_or_default();
    }
    if target.as_os_str().is_empty() || !target.exists() {
        return None;
    }
    let shown = target.to_string_lossy().into_owned();
    let file = target.is_file();
    Some(if cfg!(windows) {
        if file {
            vec!["explorer".into(), "/select,".into(), shown]
        } else {
            vec!["explorer".into(), shown]
        }
    } else if cfg!(target_os = "macos") {
        if file {
            vec!["open".into(), "-R".into(), shown]
        } else {
            vec!["open".into(), shown]
        }
    } else {
        let folder = if file { target.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or(shown) } else { shown };
        vec!["xdg-open".into(), folder]
    })
}

pub async fn open_path_in_explorer(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let path = arg(&args, "path");
    if let Some(argv) = tokio::task::spawn_blocking(move || explorer_argv(&path)).await.ok().flatten() {
        launch(argv, None);
    }
    Ok(Value::Null)
}

/// Text on the clipboard: Windows' `clip` (UTF-16 with its BOM, so any text survives),
/// `wl-copy` or `xclip` on Linux, `pbcopy` on macOS. False when no tool took it.
/// ponytail: a program, not the Win32 clipboard API (windows-sys has no
/// `Win32_System_DataExchange` here); `clip` leaves the clipboard as the API would.
pub fn set_clipboard_text(said: &str) -> bool {
    if cfg!(windows) {
        let wide: Vec<u8> = [0xFF, 0xFE].into_iter().chain(said.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        return launch(vec!["clip".into()], Some(wide));
    }
    if cfg!(target_os = "macos") {
        return launch(vec!["pbcopy".into()], Some(said.as_bytes().to_vec()));
    }
    let set = |name: &str| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    let argv: Vec<String> = if set("WAYLAND_DISPLAY") {
        ["wl-copy", "--type", "text/plain;charset=utf-8"].map(String::from).to_vec()
    } else if set("DISPLAY") {
        ["xclip", "-selection", "clipboard", "-t", "UTF8_STRING", "-i"].map(String::from).to_vec()
    } else {
        return false;
    };
    launch(argv, Some(said.as_bytes().to_vec()))
}

pub async fn copy_text(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let said = args.get("text").map(pystr).unwrap_or_default();
    Ok(tokio::task::spawn_blocking(move || set_clipboard_text(&said)).await.unwrap_or(false).into())
}

/// `copy_into_sounds`: the picked audio file copied into `sounds` under a safe name.
/// The pick itself is the window's dialog.
pub fn copy_into_sounds(picked: &str, sounds: &Path) -> Value {
    if picked.is_empty() {
        return json!({"ok": false, "error": "cancelled"});
    }
    let source = PathBuf::from(picked);
    if !source.is_file() {
        return json!({"ok": false, "error": "File not found"});
    }
    let ext = source.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default();
    if !SOUND_TYPES.contains(&ext.as_str()) {
        return json!({"ok": false, "error": format!("Unsupported audio type: {}", if ext.is_empty() { "(none)" } else { &ext })});
    }
    let stem = source.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let safe: String = stem.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(48).collect();
    let safe = if safe.is_empty() { "sound".to_string() } else { safe };
    let mut tag = [0u8; 4];
    OsRng.fill_bytes(&mut tag);
    let name = format!("{safe}_{}{ext}", tag.iter().map(|b| format!("{b:02x}")).collect::<String>());
    #[allow(clippy::disallowed_methods)] // callers run this on a blocking thread
    let copied = std::fs::create_dir_all(sounds).and_then(|_| std::fs::copy(&source, sounds.join(&name)));
    match copied {
        Ok(_) => json!({"ok": true, "filename": name}),
        Err(error) => json!({"ok": false, "error": error.to_string()}),
    }
}

/// Settings > Sounds: the audio file picked in the window's dialog, copied into `sounds/`.
/// `picked`: the parity test's own pick, "" for a cancelled dialog.
pub async fn import_sound_file(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let picked = match args.get("picked") {
        Some(given) if truthy(given) => pystr(given),
        Some(_) => String::new(),
        None => match pick::dialog(json!([pick::OPEN, "", false, "", ["Audio (*.mp3;*.wav;*.ogg;*.m4a;*.webm)", pick::ALL_FILES]])).await {
            Some(paths) => paths.into_iter().next().unwrap_or_default(),
            None => return Ok(json!({"ok": false, "error": "Could not open file dialog"})),
        },
    };
    let sounds = crate::app_data_dir().join("sounds");
    tokio::task::spawn_blocking(move || copy_into_sounds(&picked, &sounds)).await.map_err(|e| e.to_string())
}

fn enqueue(list: &mut Vec<String>, given: &[String]) {
    for raw in given {
        let item = raw.trim();
        if !item.is_empty() && !list.iter().any(|kept| kept == item) {
            list.push(item.to_string());
        }
    }
}

/// Paths from Open with / the command line / a second launch, until the page asks.
pub fn enqueue_open_paths(paths: &[String]) {
    crate::files::paths::allow_outside(paths);
    enqueue(&mut kept().paths, paths);
}

/// `uefn-ducky://` links from a browser launch, until the page asks.
pub fn enqueue_deep_links(links: &[String]) {
    enqueue(&mut kept().links, links);
}

pub async fn consume_pending_open_files(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(std::mem::take(&mut kept().paths).into())
}

pub async fn consume_pending_deep_links(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    Ok(std::mem::take(&mut kept().links).into())
}

fn window_id(args: &Fields) -> String {
    Some(arg(args, "window_id")).filter(|w| !w.is_empty()).unwrap_or_else(|| "main".into())
}

pub async fn report_open_tabs(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let tabs: Vec<String> = args.get("tab_ids").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter(|t| !t.is_empty()).map(String::from).collect();
    let window = window_id(&args);
    // The window's 10 s heartbeat keeps its tabs its own: without it a claim went stale after
    // 30 s and the same chat or file opened a second tab in another window.
    crate::port_window::tabs::report(&window, &tabs);
    kept().last_tabs.insert(window, tabs);
    Ok(Value::Null)
}

/// The launcher, over its pipe, just before it reloads a page that crashed or ran out of
/// memory: that page's next `get_restore_tabs` gets the tabs it had open.
pub async fn window_crash_reload(_api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    mark_crash_reload();
    Ok(Value::Null)
}

/// Tabs to reopen after a crash reload (once); `[]` on a normal load.
pub async fn get_restore_tabs(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(kept().restore_tabs.remove(&window_id(&args)).unwrap_or_default().into())
}

/// The window's page crashed and is reloading: its next `get_restore_tabs` gets its tabs.
pub fn mark_crash_reload() {
    let mut kept = kept();
    let last = kept.last_tabs.clone();
    kept.restore_tabs.extend(last);
}

/// What ran (or would have) under the tests, oldest first; taking it clears it.
pub fn opened() -> Vec<Vec<String>> {
    std::mem::take(&mut kept().opened)
}

/// Parity probe (`POST /__rs/os/{what}`).
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    let strings = |key: &str| -> Vec<String> { body[key].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect() };
    match what {
        "opened" => json!(opened()),
        "copy" => json!(set_clipboard_text(&pystr(&body["text"]))),
        "enqueue" => {
            enqueue_open_paths(&strings("paths"));
            enqueue_deep_links(&strings("links"));
            Value::Null
        }
        "crash_reload" => {
            mark_crash_reload();
            Value::Null
        }
        "import_sound_file" => import_sound_file(Arc::clone(api), body.as_object().cloned().unwrap_or_default()).await.unwrap_or(Value::Null),
        "copy_into_sounds" => {
            let (picked, sounds) = (pystr(&body["picked"]), PathBuf::from(pystr(&body["sounds"])));
            tokio::task::spawn_blocking(move || copy_into_sounds(&picked, &sounds)).await.unwrap_or(Value::Null)
        }
        "reset" => {
            *kept() = Kept::default();
            Value::Null
        }
        _ => json!({"ok": false, "error": format!("unknown probe {what}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::port_window::tabs;

    fn api() -> Arc<Api> {
        Api::new(Arc::new(crate::store::http::Repos::new(std::env::temp_dir().join("ducky-os-tabs"))), HashMap::new())
    }

    fn args(value: Value) -> Fields {
        value.as_object().cloned().unwrap_or_default()
    }

    #[tokio::test]
    async fn after_a_crash_reload_the_window_gets_its_tabs_back_once() {
        let api = api();
        let open = json!({"window_id": "crash-reload-win", "tab_ids": ["chat:a", "file:Content/b.verse", ""]});
        report_open_tabs(Arc::clone(&api), args(open)).await.unwrap();
        let restore = || get_restore_tabs(Arc::clone(&api), args(json!({"window_id": "crash-reload-win"})));
        assert_eq!(restore().await.unwrap(), json!([]), "a normal load reopens nothing");
        // Through the method table, as the launcher's pipe calls it.
        let methods = crate::api::methods();
        let reload = methods.get("window_crash_reload").expect("the launcher's method");
        assert!(reload.reach == crate::api::Reach::Window, "only the launcher's own pipe reaches it");
        (reload.run)(Arc::clone(&api), Fields::new()).await.unwrap();
        assert_eq!(restore().await.unwrap(), json!(["chat:a", "file:Content/b.verse"]));
        assert_eq!(restore().await.unwrap(), json!([]), "once");
    }

    #[tokio::test]
    async fn a_chat_open_in_a_focus_window_stays_its_own_after_30_s() {
        let api = api();
        let (tab, focus) = ("chat:os-tabs-owner", "focus-os-tabs-owner");
        tabs::claim(tab, focus);
        // 31 s later, with only the window's own heartbeat report in between.
        tabs::backdate(focus, 31.0);
        assert_eq!(tabs::find_owner(tab, "main"), "", "a claim alone goes stale");
        tabs::claim(tab, focus);
        tabs::backdate(focus, 31.0);
        report_open_tabs(Arc::clone(&api), args(json!({"window_id": focus, "tab_ids": [tab]}))).await.unwrap();
        assert_eq!(tabs::find_owner(tab, "main"), focus, "the main window raises the focus window, never a second tab");
        tabs::drop_window(focus);
    }
}
