//! Linux and macOS update themselves (`frontend/updater.py`: `apply_linux_update`,
//! `install_appimage`, `verify_minisign`, `start_watchdog`, `install_package_update`,
//! `package_install_command`, `hand_off_to_package_manager`, `relaunch_after_exit`;
//! `frontend/updater_macos.py`: `apply_mac_update`, `install_mac_app`).
//!
//! An AppImage or `UEFN Ducky.app` is downloaded, checked (sha256, then the release's
//! minisign signature or the app's code signature) and swapped in, the old one kept beside
//! it. A watchdog starts the new one and puts the old one back when its page has not
//! started within [`HEALTHY_WITHIN_S`] ([`confirm_swap`] writes the ok mark it waits for).
//! deb / rpm go through pkexec and the distro's installer, Flatpak through flatpak.
#![allow(clippy::disallowed_methods)] // the disk and process work runs in `spawn_blocking`

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};

use super::setup::{download, installer_url_allowed, mismatch, result, sha256_of, stage, stop_agents, Installer};
use crate::api::site::app_version;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

/// The release lane's minisign public key (key id CB88729E70843096); its secret half is the
/// MINISIGN_SECRET_KEY CI secret. Every AppImage, deb and rpm update carries a matching .minisig.
pub const MINISIGN_PUBLIC_KEY: &str = "RWSWMIRwnnKIy4h1XdDWMtouy9laP5uw5K1gGe3HVNh5DFIWT7woHBvM";
/// A swapped-in version whose page has not started by then is rolled back.
pub const HEALTHY_WITHIN_S: u64 = 60;
/// What a deb / rpm copy without pkexec runs instead (the site's one-line installer).
pub const INSTALL_SH: &str = "curl -fsSL https://uefnducky.org/linux/install.sh | sh";
const DEV: &str = "Dev builds cannot self-update — only production installs update from the Store.";
/// Leftovers of the AppImage process that would break the watchdog or the next AppImage.
const RUNTIME_ENV: [&str; 7] = ["APPDIR", "APPIMAGE", "ARGV0", "OWD", "PYTHONHOME", "PYTHONPATH", "_MEIPASS2"];
const PACKAGE_TIMEOUT: Duration = Duration::from_secs(1800);
/// The executable inside `UEFN Ducky.app/Contents/MacOS`.
const MAC_EXE: &str = "UEFN-Ducky";
const SWAP_FILE: &str = "appimage_swap.json";

/// Runs detached from the old AppImage: starts the new one, waits for its ready mark, and
/// puts the old file back (then starts it) when the new one exits or never gets ready.
const WATCHDOG_SH: &str = r#"
app=$1 prev=$2 ok=$3 failed=$4 timeout=$5 old=$6 new=$7 pid=$8
"$app" --after-update "$pid" &
child=$!
i=0
while [ "$i" -lt "$timeout" ]; do
  [ -e "$ok" ] && exit 0
  kill -0 "$child" 2>/dev/null || break
  sleep 1
  i=$((i+1))
done
[ -e "$ok" ] && exit 0
kill "$child" 2>/dev/null
mv -f "$prev" "$app" || exit 1
printf '{"from": "%s", "to": "%s", "at": %s}' "$new" "$old" "$(date +%s)" > "$failed"
exec "$app"
"#;

/// The same for UEFN Ducky.app: the app is a folder, so it starts the executable inside it
/// and a rollback removes the new folder before moving `<app>.prev` back.
const MAC_WATCHDOG_SH: &str = r#"
app=$1 prev=$2 ok=$3 failed=$4 timeout=$5 old=$6 new=$7 pid=$8 exe=$9
"$app/Contents/MacOS/$exe" --after-update "$pid" &
child=$!
i=0
while [ "$i" -lt "$timeout" ]; do
  [ -e "$ok" ] && exit 0
  kill -0 "$child" 2>/dev/null || break
  sleep 1
  i=$((i+1))
done
[ -e "$ok" ] && exit 0
kill "$child" 2>/dev/null
[ -d "$prev" ] || exit 1
rm -rf "$app" && mv "$prev" "$app" || exit 1
printf '{"from": "%s", "to": "%s", "at": %s}' "$new" "$old" "$(date +%s)" > "$failed"
exec "$app/Contents/MacOS/$exe"
"#;

/// Waits for this process to end, then starts the installed launcher, which waits for this
/// one's window too: its single-instance check would otherwise hand the start back to it.
const RELAUNCH_SH: &str = r#"while kill -0 "$1" 2>/dev/null; do sleep 0.2; done; exec "$2" --after-update "$1""#;

fn said(value: &Value, key: &str) -> String {
    value.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `versions/` of this app's data folder, where the swap's state and marks live.
fn versions_dir(api: Option<&Api>) -> PathBuf {
    api.map(|api| api.repos.data_dir().join("versions")).unwrap_or_else(|| crate::app_data_dir().join("versions"))
}

/// `app_versions.appimage_swap_paths`: (state, ok mark, failure report).
fn swap_paths(versions: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let state = versions.join(SWAP_FILE);
    (state.clone(), state.with_extension("ok"), state.with_extension("failed"))
}

/// `app_versions.begin_appimage_swap`.
fn begin_swap(versions: &Path, version: &str, app: &Path, previous: &Path) {
    let (state, ok, failed) = swap_paths(versions);
    let _ = (std::fs::remove_file(ok), std::fs::remove_file(failed), std::fs::create_dir_all(versions));
    let record = json!({"version": version, "from": app_version(), "app": app.to_string_lossy(), "previous": previous.to_string_lossy(), "at": crate::store::now()});
    let _ = std::fs::write(state, record.to_string());
}

/// `app_versions.confirm_appimage_swap`: the page of this `version` started, so the watchdog
/// that started it keeps it. Until this writes the mark, every update is undone after
/// [`HEALTHY_WITHIN_S`]. False when the last swap was to another version, or there was none.
pub fn confirm_swap(versions: &Path, version: &str) -> bool {
    let (state, ok, _) = swap_paths(versions);
    let swapped = std::fs::read_to_string(state).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok());
    swapped.is_some_and(|swap| swap["version"] == version) && std::fs::write(ok, crate::store::now().to_string()).is_ok()
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// The download into `dest`: None when it is there whole, else why not.
async fn fetch_to(api: Option<&Api>, url: &str, dest: &Path, page: &str) -> Option<String> {
    let body = match download(api, url, page).await {
        Ok(body) => body,
        Err(error) => return Some(error),
    };
    let dest = dest.to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::write(dest, body)).await.map_err(std::io::Error::other).and_then(|saved| saved).err().map(|error| error.to_string())
}

/// `_verify_sha256`.
fn sha_error(path: &Path, expected: &str) -> Option<String> {
    match sha256_of(path) {
        Ok(actual) => mismatch(expected, &actual),
        Err(error) => Some(error.to_string()),
    }
}

/// `verify_minisign`: a minisign signature (prehashed `ED` or legacy `Ed`) and its trusted
/// comment checked against `public_key`. Returns an error or None.
pub fn verify_minisign(path: &Path, signature: &str, public_key: &str) -> Option<String> {
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    const BAD: &str = "The update's signature doesn't match — refusing to install it.";
    let b64 = |text: &str| base64::engine::general_purpose::STANDARD.decode(text.trim()).ok();
    let lines: Vec<&str> = signature.lines().filter(|line| !line.trim().is_empty()).collect();
    let key = public_key.lines().rfind(|line| !line.trim().is_empty()).and_then(b64);
    let (Some(key), Some(sig), Some(trusted), Some(global)) = (key, lines.get(1).and_then(|line| b64(line)), lines.get(2), lines.get(3).and_then(|line| b64(line))) else {
        return Some(BAD.into());
    };
    let Some(comment) = trusted.strip_prefix("trusted comment: ") else { return Some(BAD.into()) };
    if key.len() != 42 || sig.len() != 74 || global.len() != 64 || sig[2..10] != key[2..10] {
        return Some(BAD.into());
    }
    let message = match &sig[..2] {
        b"ED" => {
            use blake2::Digest;
            let mut digest = blake2::Blake2b512::new();
            match std::fs::File::open(path).and_then(|mut file| std::io::copy(&mut file, &mut digest)) {
                Ok(_) => digest.finalize().to_vec(),
                Err(_) => return Some(BAD.into()),
            }
        }
        b"Ed" => match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(_) => return Some(BAD.into()),
        },
        _ => return Some(BAD.into()),
    };
    let Ok(public) = <[u8; 32]>::try_from(&key[10..]).map_err(|_| ()).and_then(|bytes| VerifyingKey::from_bytes(&bytes).map_err(|_| ())) else {
        return Some(BAD.into());
    };
    let signed = [&sig[10..], comment.as_bytes()].concat();
    let ok = Signature::from_slice(&sig[10..]).is_ok_and(|s| public.verify(&message, &s).is_ok()) && Signature::from_slice(&global).is_ok_and(|s| public.verify(&signed, &s).is_ok());
    (!ok).then(|| BAD.into())
}

/// `key`'s signature over `file`: the downloaded `.minisig` text, or none at all.
fn signature_error(file: &Path, signature: Option<&str>, key: &str) -> Option<String> {
    match signature.filter(|text| !text.is_empty()) {
        Some(text) => verify_minisign(file, text, key),
        None => Some("The update has no signature — refusing to install it.".into()),
    }
}

/// Make `new` runnable and rename it over `app`, a hard link (or copy) of `app` kept as `previous`.
fn swap_file(app: &Path, new: &Path, previous: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(new, std::fs::Permissions::from_mode(0o755))?;
    }
    // A hard link keeps $APPIMAGE in place the whole time; the rename is atomic.
    let _ = std::fs::remove_file(previous);
    if std::fs::hard_link(app, previous).is_err() {
        std::fs::copy(app, previous)?;
    }
    std::fs::rename(new, app)
}

/// `install_appimage`: check `new` (signed by `key`) and swap it in for `app`; the old file
/// stays as `<app>.previous`. On any error `new` is deleted and `app` is untouched.
fn install_appimage(app: &Path, new: &Path, sha256: &str, signature: Option<&str>, key: &str, version: &str, versions: &Path) -> Option<String> {
    let mut error = sha_error(new, sha256).or_else(|| signature_error(new, signature, key));
    if error.is_none() {
        use std::io::Read;
        let mut magic = [0u8; 4];
        let read = std::fs::File::open(new).and_then(|mut file| file.read_exact(&mut magic));
        if read.is_err() || &magic != b"\x7fELF" {
            error = Some("The download isn't an AppImage.".into());
        }
    }
    if error.is_some() {
        let _ = std::fs::remove_file(new);
        return error;
    }
    let previous = with_suffix(app, ".previous");
    if let Err(error) = swap_file(app, new, &previous) {
        let _ = std::fs::remove_file(new);
        return Some(format!("Couldn't replace the AppImage: {error}"));
    }
    begin_swap(versions, version, app, &previous);
    None
}

/// A command's exit code and output (`_mac_run`, `_run_package_command`); tests give their own.
pub type Run<'a> = &'a (dyn Fn(&[String]) -> (i32, String) + Sync);

fn run_real(cmd: &[String]) -> (i32, String) {
    match std::process::Command::new(&cmd[0]).args(&cmd[1..]).stdin(std::process::Stdio::null()).output() {
        Ok(done) => (done.status.code().unwrap_or(1), format!("{}{}", String::from_utf8_lossy(&done.stdout), String::from_utf8_lossy(&done.stderr))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (127, String::new()),
        Err(error) => (1, error.to_string()),
    }
}

fn args(words: &[&str], path: &Path) -> Vec<String> {
    words.iter().map(|word| word.to_string()).chain([path.to_string_lossy().to_string()]).collect()
}

/// `mac_signature_kind`: `developer-id` when `app` is Developer ID signed, else `adhoc`.
fn mac_signature_kind(app: &Path, run: Run) -> &'static str {
    match run(&args(&["codesign", "-dv", "--verbose=2"], app)).1.contains("Authority=Developer ID Application") {
        true => "developer-id",
        false => "adhoc",
    }
}

/// `verify_mac_app`: `codesign --verify --strict` passes for ad-hoc and Developer ID alike;
/// a Developer ID app only takes an update Gatekeeper accepts too.
fn verify_mac_app(new: &Path, current_kind: &str, run: Run) -> Option<String> {
    if run(&args(&["codesign", "--verify", "--strict"], new)).0 != 0 {
        return Some("The update's code signature doesn't verify — refusing to install it.".into());
    }
    if current_kind == "developer-id" && run(&args(&["spctl", "-a", "-t", "exec", "-vv"], new)).0 != 0 {
        return Some("macOS Gatekeeper rejected the update — refusing to install it.".into());
    }
    None
}

/// `install_mac_app`: check `archive`, unpack it next to `app`, verify the signature and
/// swap; the old app stays as `<app>.prev`. On any error `app` is untouched.
fn install_mac_app(app: &Path, archive: &Path, sha256: &str, version: &str, versions: &Path, run: Run) -> Option<String> {
    let name = app.file_name().unwrap_or_default().to_string_lossy().to_string();
    let staged = app.with_file_name(format!(".{name}.new"));
    let _ = std::fs::remove_dir_all(&staged);
    let previous = with_suffix(app, ".prev");
    let outcome = unpack_and_swap_mac(app, archive, sha256, &staged.join(&name), &previous, run);
    let _ = (std::fs::remove_file(archive), std::fs::remove_dir_all(&staged));
    if outcome.is_none() {
        eprintln!("update {} → {version}: verified, swapped", app_version());
        begin_swap(versions, version, app, &previous);
    }
    outcome
}

/// `install_mac_app`'s checks and swap; `new` is where the archive's app unpacks to.
fn unpack_and_swap_mac(app: &Path, archive: &Path, sha256: &str, new: &Path, previous: &Path, run: Run) -> Option<String> {
    if let Some(error) = sha_error(archive, sha256) {
        return Some(error);
    }
    let staged = new.parent().unwrap_or(new);
    if run(&["ditto", "-x", "-k"].map(str::to_string).into_iter().chain([archive, staged].map(|p| p.to_string_lossy().to_string())).collect::<Vec<_>>()).0 != 0 {
        return Some("The update couldn't be unpacked.".into());
    }
    if !new.join("Contents").join("Info.plist").is_file() {
        return Some("The download isn't a UEFN Ducky app.".into());
    }
    if let Some(error) = verify_mac_app(new, mac_signature_kind(app, run), run) {
        return Some(error);
    }
    let _ = std::fs::remove_dir_all(previous);
    // A running .app can be renamed; it keeps running.
    if let Err(error) = std::fs::rename(app, previous).and_then(|()| std::fs::rename(new, app)) {
        if previous.is_dir() && !app.exists() {
            let _ = std::fs::rename(previous, app);
        }
        return Some(format!("Couldn't replace the app: {error}"));
    }
    None
}

/// `mac_app_bundle`: the `.app` the running executable lives in (`X.app/Contents/MacOS/<exe>`).
fn mac_app_bundle(exe: &Path) -> Option<PathBuf> {
    let folder = exe.parent()?;
    let app = folder.parent()?.parent()?;
    (folder.file_name()? == "MacOS" && app.extension()? == "app").then(|| app.to_path_buf())
}

/// This user may write in `dir` (`os.access(dir, W_OK)`).
fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".ducky-write-{}", std::process::id()));
    std::fs::write(&probe, b"").is_ok() && std::fs::remove_file(&probe).is_ok()
}

/// The person's own environment for what this backend starts: none of the AppImage's or
/// the frozen bundle's leftovers.
fn clean_env(command: &mut std::process::Command) {
    for name in RUNTIME_ENV {
        command.env_remove(name);
    }
    command.env_remove("LD_LIBRARY_PATH").env_remove("LD_LIBRARY_PATH_ORIG");
    if let Some(original) = std::env::var_os("LD_LIBRARY_PATH_ORIG").filter(|v| !v.is_empty()) {
        command.env("LD_LIBRARY_PATH", original);
    }
}

/// `start_watchdog`'s arguments for `sh -c <script>`.
fn watchdog_args(app: &Path, previous: &Path, versions: &Path, version: &str, pid: u32, extra: Option<&str>) -> Vec<String> {
    let (_, ok, failed) = swap_paths(versions);
    let paths = [app, previous, ok.as_path(), failed.as_path()].map(|path| path.to_string_lossy().to_string());
    let mut out = vec!["ducky-update-watch".to_string()];
    out.extend(paths);
    out.extend([HEALTHY_WITHIN_S.to_string(), app_version().to_string(), version.to_string(), pid.to_string()]);
    out.extend(extra.map(str::to_string));
    out
}

/// Start `sh -c script args…` on its own, outliving this process.
fn start_detached(script: &str, args: &[String]) -> std::io::Result<()> {
    let mut command = std::process::Command::new("/bin/sh");
    command.arg("-c").arg(script).args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    clean_env(&mut command);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    command.spawn().map(drop)
}

/// `apply_update` on Linux and macOS, from `linux_update_status`'s answer (`kind="app"`
/// on a Mac). `page` is the download page an error points at.
pub async fn apply(api: Option<&Api>, status: &Value, page: &str, installer: Arc<dyn Installer>, mac: bool) -> Value {
    if said(status, "channel") == "dev" {
        return result(false, Some(DEV.into()), "check");
    }
    if status["update_available"] != true {
        let error = said(status, "error");
        return result(false, Some(if error.is_empty() { "No update available.".into() } else { error }), "check");
    }
    let asset = &status["asset"];
    let (url, sha256, version) = (said(asset, "url"), said(asset, "sha256"), said(status, "remote_version"));
    if mac {
        return apply_mac(api, &url, &sha256, &version, &said(status, "download_url"), page, installer).await;
    }
    match said(status, "install_kind").as_str() {
        kind @ ("deb" | "rpm") => install_package(api, kind, asset, page, installer).await,
        "flatpak" => {
            let id = std::env::var("FLATPAK_ID").unwrap_or_default();
            if id.is_empty() {
                return result(false, Some("Can't tell this Flatpak's app id ($FLATPAK_ID).".into()), "check");
            }
            // Inside the sandbox flatpak itself lives on the host; the new version is used from the next start.
            let cmd = ["flatpak-spawn", "--host", "flatpak", "update", "-y", "--noninteractive", id.as_str()].map(str::to_string);
            run_manager(&cmd, "Flatpak").await
        }
        "aur" => result(false, Some("Update with your AUR helper, e.g. yay -Syu uefn-ducky.".into()), "check"),
        "appimage" => apply_appimage(api, &url, &sha256, &said(asset, "sig_url"), &version, page, installer).await,
        _ => result(false, Some(format!("This copy can't update itself — get the new version from {}.", said(status, "download_url"))), "check"),
    }
}

/// `apply_mac_update`: 'Restart' on UEFN Ducky.app. An app in a folder this user can't
/// write (/Applications owned by an admin) gets the DMG instead (`action: manual`).
async fn apply_mac(api: Option<&Api>, url: &str, sha256: &str, version: &str, download_url: &str, page: &str, installer: Arc<dyn Installer>) -> Value {
    if url.is_empty() {
        return result(false, Some("The update feed has no app for this Mac.".into()), "check");
    }
    if sha256.is_empty() {
        return result(false, Some("Update feed is missing the app's sha256 — refusing to install.".into()), "check");
    }
    if !installer_url_allowed(url) {
        return result(false, Some(format!("Refusing non-HTTPS update URL: {url}")), "check");
    }
    let app = std::env::current_exe().ok().and_then(|exe| mac_app_bundle(&exe)).filter(|app| writable(app) && app.parent().is_some_and(writable));
    let Some(app) = app else {
        let shown = if download_url.is_empty() { url } else { download_url };
        let mut manual = result(false, Some(format!("This copy can't replace itself here — open the new DMG from {shown} and drag UEFN Ducky to Applications.")), "check");
        manual["action"] = "manual".into();
        return manual;
    };
    stop_agents();
    let archive = app.with_file_name(format!(".{}.zip", app.file_name().unwrap_or_default().to_string_lossy()));
    if let Some(error) = fetch_to(api, url, &archive, page).await {
        let _ = std::fs::remove_file(&archive);
        return result(false, Some(error), "download");
    }
    stage("verify");
    let versions = versions_dir(api);
    let installed = {
        let (app, versions, sha256, version) = (app.clone(), versions.clone(), sha256.to_string(), version.to_string());
        tokio::task::spawn_blocking(move || install_mac_app(&app, &archive, &sha256, &version, &versions, &run_real)).await.unwrap_or_else(|error| Some(error.to_string()))
    };
    if let Some(error) = installed {
        return result(false, Some(error), "verify");
    }
    stage("restarting");
    let previous = with_suffix(&app, ".prev");
    if let Err(error) = start_detached(MAC_WATCHDOG_SH, &watchdog_args(&app, &previous, &versions, version, std::process::id(), Some(MAC_EXE))) {
        let _ = std::fs::remove_dir_all(&app).and_then(|()| std::fs::rename(&previous, &app));
        return result(false, Some(format!("Couldn't start the new version: {error}")), "launch");
    }
    installer.exit_soon();
    result(true, None, "restarting")
}

/// 'Restart' on an AppImage: download, verify, swap, restart, roll back if it doesn't start.
async fn apply_appimage(api: Option<&Api>, url: &str, sha256: &str, sig_url: &str, version: &str, page: &str, installer: Arc<dyn Installer>) -> Value {
    if url.is_empty() {
        return result(false, Some("The update feed has no AppImage for this computer.".into()), "check");
    }
    if sha256.is_empty() {
        return result(false, Some("Update feed is missing the AppImage's sha256 — refusing to install.".into()), "check");
    }
    if !installer_url_allowed(url) {
        return result(false, Some(format!("Refusing non-HTTPS update URL: {url}")), "check");
    }
    let app = PathBuf::from(std::env::var_os("APPIMAGE").unwrap_or_default());
    if !app.is_file() {
        return result(false, Some("Can't find the running AppImage ($APPIMAGE).".into()), "check");
    }
    stop_agents();
    // ponytail: full download every time; add the .zsync delta when AppImages get big.
    let new = with_suffix(&app, ".new");
    let sig_file = with_suffix(&new, ".minisig");
    let mut error = fetch_to(api, url, &new, page).await;
    if error.is_none() && !sig_url.is_empty() {
        error = fetch_to(api, sig_url, &sig_file, page).await;
    }
    if let Some(error) = error {
        let _ = (std::fs::remove_file(&new), std::fs::remove_file(&sig_file));
        return result(false, Some(error), "download");
    }
    stage("verify");
    let signature = (!sig_url.is_empty()).then(|| {
        let text = std::fs::read(&sig_file).map(|raw| String::from_utf8_lossy(&raw).to_string()).unwrap_or_default();
        let _ = std::fs::remove_file(&sig_file);
        text
    });
    let versions = versions_dir(api);
    let installed = {
        let (app, new, versions, sha256, version) = (app.clone(), new.clone(), versions.clone(), sha256.to_string(), version.to_string());
        tokio::task::spawn_blocking(move || install_appimage(&app, &new, &sha256, signature.as_deref(), MINISIGN_PUBLIC_KEY, &version, &versions)).await.unwrap_or_else(|error| Some(error.to_string()))
    };
    if let Some(error) = installed {
        return result(false, Some(error), "verify");
    }
    stage("restarting");
    let previous = with_suffix(&app, ".previous");
    if let Err(error) = start_detached(WATCHDOG_SH, &watchdog_args(&app, &previous, &versions, version, std::process::id(), None)) {
        let _ = std::fs::rename(&previous, &app);
        return result(false, Some(format!("Couldn't start the new version: {error}")), "launch");
    }
    installer.exit_soon();
    result(true, None, "restarting")
}

/// A program on PATH (`shutil.which`).
fn on_path(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()))
}

/// `package_install_command`: pkexec + the distro's own installer; polkit shows the
/// desktop's password window. Never pkcon (it asks on a terminal nobody sees). The file's
/// sha256 and minisign signature were checked first, hence no repo signature check.
pub fn package_install_command(path: &Path, kind: &str, which: &dyn Fn(&str) -> bool) -> Vec<String> {
    let file = path.to_string_lossy().to_string();
    let words: Vec<&str> = match kind {
        "deb" => vec!["pkexec", "env", "DEBIAN_FRONTEND=noninteractive", "apt-get", "install", "-y"],
        _ if which("dnf") || !which("zypper") => vec!["pkexec", "dnf", "install", "-y", "--nogpgcheck"],
        _ => vec!["pkexec", "zypper", "--non-interactive", "install", "--allow-unsigned-rpm"],
    };
    words.into_iter().map(str::to_string).chain([file]).collect()
}

/// `_run_package_command`: no stdin (nothing may wait on a terminal the person can't see),
/// the person's own library path.
async fn run_package_command(cmd: &[String]) -> (i32, String) {
    let mut command = std::process::Command::new(&cmd[0]);
    command.args(&cmd[1..]).stdin(std::process::Stdio::null());
    clean_env(&mut command);
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    match tokio::time::timeout(PACKAGE_TIMEOUT, command.output()).await {
        Ok(Ok(done)) => (done.status.code().unwrap_or(1), format!("{}{}", String::from_utf8_lossy(&done.stdout), String::from_utf8_lossy(&done.stderr))),
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => (127, String::new()),
        Ok(Err(error)) => (1, error.to_string()),
        Err(_) => (1, format!("{cmd:?} timed out after {} seconds", PACKAGE_TIMEOUT.as_secs())),
    }
}

/// `_run_manager`'s answer for an exit `code` and `output` of `manager`.
fn manager_result(code: i32, output: &str, manager: &str) -> Value {
    if code == 127 && output.trim().is_empty() {
        let fix = if manager == "pkexec" { format!("run {INSTALL_SH} in a terminal") } else { "update UEFN Ducky from your software updater".into() };
        return result(false, Some(format!("{manager} isn't available — {fix}.")), "installing");
    }
    // pkexec: 126 = the password window was closed, 127 = not authorized.
    if manager == "pkexec" && (code == 126 || code == 127) {
        return result(false, Some(format!("The update needs your password and it wasn't given. Press Update again and enter it, or run {INSTALL_SH} in a terminal.")), "installing");
    }
    if code != 0 {
        let tail = output.trim().lines().last().map(str::to_string).unwrap_or_else(|| format!("exit code {code}"));
        return result(false, Some(format!("The update didn't install: {tail}")), "installing");
    }
    result(true, None, "installed")
}

async fn run_manager(cmd: &[String], manager: &str) -> Value {
    stage("installing");
    let (code, output) = run_package_command(cmd).await;
    manager_result(code, &output, manager)
}

/// `install_package_update`: deb / rpm. Download the feed's package, check it as an
/// AppImage update is checked, have pkexec install that file, then restart into it.
/// Never `pkcon update`: the site's installer adds no apt / dnf repo to update from.
async fn install_package(api: Option<&Api>, kind: &str, asset: &Value, page: &str, installer: Arc<dyn Installer>) -> Value {
    let (url, sha256) = (said(asset, "url"), said(asset, "sha256"));
    if url.is_empty() || sha256.is_empty() {
        return result(false, Some(format!("The update feed has no .{kind} for this computer — run {INSTALL_SH} in a terminal.")), "check");
    }
    if !installer_url_allowed(&url) {
        return result(false, Some(format!("Refusing non-HTTPS update URL: {url}")), "check");
    }
    let folder = std::env::temp_dir().join(format!("uefn-ducky-update-{}-{}", std::process::id(), crate::store::now() as u64));
    let out = install_from(api, kind, asset, &url, &sha256, &folder, page).await;
    let _ = std::fs::remove_dir_all(&folder);
    if out["ok"] != true {
        return out;
    }
    stage("restarting");
    // The installed launcher: the deb / rpm put a /usr/bin link to /opt/uefn-ducky.
    let launcher = match Path::new("/usr/bin/uefn-ducky").exists() {
        true => "/usr/bin/uefn-ducky".to_string(),
        false => std::env::var("UEFN_DUCKY_LAUNCHER_EXE").ok().filter(|exe| !exe.trim().is_empty()).unwrap_or_else(|| std::env::current_exe().unwrap_or_default().to_string_lossy().to_string()),
    };
    if let Err(error) = start_detached(RELAUNCH_SH, &["ducky-relaunch".to_string(), std::process::id().to_string(), launcher]) {
        return result(false, Some(format!("Installed. Restart UEFN Ducky to use it ({error}).")), "launch");
    }
    installer.exit_soon();
    result(true, None, "restarting")
}

async fn install_from(api: Option<&Api>, kind: &str, asset: &Value, url: &str, sha256: &str, folder: &Path, page: &str) -> Value {
    if let Err(error) = std::fs::create_dir_all(folder) {
        return result(false, Some(error.to_string()), "download");
    }
    #[cfg(unix)]
    {
        // packagekitd and apt's _apt user both read the file.
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755));
    }
    let package = folder.join(format!("uefn-ducky.{kind}"));
    let sig_file = with_suffix(&package, ".minisig");
    let sig_url = said(asset, "sig_url");
    let mut error = fetch_to(api, url, &package, page).await;
    if error.is_none() && !sig_url.is_empty() {
        error = fetch_to(api, &sig_url, &sig_file, page).await;
    }
    if let Some(error) = error {
        return result(false, Some(error), "download");
    }
    stage("verify");
    let signature = std::fs::read(&sig_file).map(|raw| String::from_utf8_lossy(&raw).to_string()).ok();
    if let Some(error) = sha_error(&package, sha256).or_else(|| signature_error(&package, signature.as_deref(), MINISIGN_PUBLIC_KEY)) {
        return result(false, Some(error), "verify");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&package, std::fs::Permissions::from_mode(0o644));
    }
    run_manager(&package_install_command(&package, kind, &on_path), "pkexec").await
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use sha2::{Digest, Sha256};

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-unix-update-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// (public key file text, `.minisig` text) for `file`, as `minisign -S` writes them.
    fn sign(file: &Path, prehashed: bool) -> (String, String) {
        use blake2::Digest as _;
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let id = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let public = [b"Ed".as_slice(), &id, key.verifying_key().as_bytes()].concat();
        let body = std::fs::read(file).unwrap();
        let message = if prehashed { blake2::Blake2b512::digest(&body).to_vec() } else { body };
        let sig = [if prehashed { b"ED".as_slice() } else { b"Ed" }, &id, &key.sign(&message).to_bytes()].concat();
        let comment = "timestamp:1 file:x";
        let global = key.sign(&[&sig[10..], comment.as_bytes()].concat()).to_bytes();
        (format!("untrusted comment: minisign public key\n{}\n", b64(&public)), format!("untrusted comment: sig\n{}\ntrusted comment: {comment}\n{}\n", b64(&sig), b64(&global)))
    }

    #[test]
    fn a_minisign_signature_is_checked_with_its_trusted_comment() {
        let dir = temp("minisign");
        let file = dir.join("app.AppImage");
        std::fs::write(&file, b"\x7fELF the new one").unwrap();
        for prehashed in [true, false] {
            let (public, signature) = sign(&file, prehashed);
            assert_eq!(verify_minisign(&file, &signature, &public), None);
            let bad = Some("The update's signature doesn't match — refusing to install it.".to_string());
            assert_eq!(verify_minisign(&file, &signature.replace("timestamp:1", "timestamp:2"), &public), bad, "the trusted comment is signed too");
            assert_eq!(verify_minisign(&file, "junk", &public), bad);
            assert_eq!(verify_minisign(&file, &signature, MINISIGN_PUBLIC_KEY), bad, "another key id");
        }
        let (public, signature) = sign(&file, true);
        std::fs::write(&file, b"\x7fELF tampered").unwrap();
        assert!(verify_minisign(&file, &signature, &public).is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_appimage_is_checked_before_it_is_swapped_and_the_old_one_kept() {
        let dir = temp("appimage");
        let (app, new, versions) = (dir.join("Ducky.AppImage"), dir.join("Ducky.AppImage.new"), dir.join("versions"));
        std::fs::write(&app, b"\x7fELF old").unwrap();
        let fresh = |body: &[u8]| {
            std::fs::write(&new, body).unwrap();
            format!("{:x}", Sha256::digest(body))
        };
        let sha = fresh(b"\x7fELF new");
        let (key, signature) = sign(&new, true);
        let install = |sha: &str, signature: Option<&str>, key: &str| install_appimage(&app, &new, sha, signature, key, "9.0.0", &versions);
        assert!(install("00", Some(&signature), &key).unwrap().starts_with("SHA256 mismatch: expected 00, got "));
        assert!(!new.exists() && std::fs::read(&app).unwrap() == b"\x7fELF old", "a bad download is deleted, the app untouched");
        fresh(b"\x7fELF new");
        assert_eq!(install(&sha, None, &key).unwrap(), "The update has no signature — refusing to install it.");
        fresh(b"\x7fELF new");
        assert!(install(&sha, Some(&signature), MINISIGN_PUBLIC_KEY).unwrap().starts_with("The update's signature"), "another key");
        let not_elf = fresh(b"MZ not an AppImage");
        let (_, signed) = sign(&new, true);
        assert_eq!(install(&not_elf, Some(&signed), &key).unwrap(), "The download isn't an AppImage.");
        assert!(std::fs::read(&app).unwrap() == b"\x7fELF old" && !versions.join(SWAP_FILE).exists());
        fresh(b"\x7fELF new");
        assert_eq!(install(&sha, Some(&signature), &key), None);
        assert!(std::fs::read(&app).unwrap() == b"\x7fELF new" && std::fs::read(dir.join("Ducky.AppImage.previous")).unwrap() == b"\x7fELF old" && !new.exists());
        let record: Value = serde_json::from_str(&std::fs::read_to_string(versions.join(SWAP_FILE)).unwrap()).unwrap();
        assert_eq!(record["version"], "9.0.0");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_mac_update_is_unpacked_verified_and_swapped_with_the_old_app_kept() {
        let dir = temp("mac");
        let (app, archive, versions) = (dir.join("UEFN Ducky.app"), dir.join(".UEFN Ducky.app.zip"), dir.join("versions"));
        std::fs::create_dir_all(app.join("Contents")).unwrap();
        std::fs::write(app.join("Contents").join("Info.plist"), b"old").unwrap();
        let sha = |body: &[u8]| {
            std::fs::write(&archive, body).unwrap();
            format!("{:x}", Sha256::digest(body))
        };
        let ran = std::sync::Mutex::new(Vec::<String>::new());
        // ditto "unpacks" a new app; codesign verifies unless told not to.
        let run = |reject: &'static str| {
            let ran = &ran;
            move |cmd: &[String]| -> (i32, String) {
                ran.lock().unwrap().push(cmd[..2].join(" "));
                if cmd[0] == "ditto" {
                    let plist = Path::new(&cmd[4]).join("UEFN Ducky.app").join("Contents");
                    std::fs::create_dir_all(&plist).unwrap();
                    std::fs::write(plist.join("Info.plist"), b"new").unwrap();
                }
                (i32::from(cmd[..2].join(" ") == reject), String::new())
            }
        };
        let good = sha(b"zip");
        assert!(install_mac_app(&app, &archive, "00", "9.0.0", &versions, &run("")).unwrap().starts_with("SHA256 mismatch"));
        assert!(!archive.exists() && std::fs::read(app.join("Contents/Info.plist")).unwrap() == b"old");
        sha(b"zip");
        let refused = install_mac_app(&app, &archive, &good, "9.0.0", &versions, &run("codesign --verify"));
        assert_eq!(refused.unwrap(), "The update's code signature doesn't verify — refusing to install it.");
        sha(b"zip");
        assert_eq!(install_mac_app(&app, &archive, &good, "9.0.0", &versions, &run("")), None);
        assert!(std::fs::read(app.join("Contents/Info.plist")).unwrap() == b"new" && std::fs::read(dir.join("UEFN Ducky.app.prev/Contents/Info.plist")).unwrap() == b"old");
        let record: Value = serde_json::from_str(&std::fs::read_to_string(versions.join(SWAP_FILE)).unwrap()).unwrap();
        assert_eq!((&record["version"], &record["from"]), (&json!("9.0.0"), &json!(app_version())));
        assert!(!dir.join(".UEFN Ducky.app.new").exists() && !archive.exists());
        assert!(ran.lock().unwrap().iter().all(|cmd| cmd != "spctl -a"), "an ad-hoc app is never asked of Gatekeeper");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_watchdog_gets_the_swap_marks_and_the_new_version_waits_for_this_one() {
        let versions = Path::new("/data/versions");
        let args = watchdog_args(Path::new("/a/UEFN Ducky.app"), Path::new("/a/UEFN Ducky.app.prev"), versions, "9.0.0", 42, Some(MAC_EXE));
        let (_, ok, failed) = swap_paths(versions);
        assert_eq!(args[..5], ["ducky-update-watch".to_string(), "/a/UEFN Ducky.app".into(), "/a/UEFN Ducky.app.prev".into(), ok.to_string_lossy().into(), failed.to_string_lossy().into()]);
        assert_eq!(args[5..], ["60".to_string(), app_version().into(), "9.0.0".into(), "42".into(), MAC_EXE.into()]);
        assert_eq!(mac_app_bundle(Path::new("/A/UEFN Ducky.app/Contents/MacOS/Ducky-Backend")), Some(PathBuf::from("/A/UEFN Ducky.app")));
        assert_eq!(mac_app_bundle(Path::new("/usr/bin/Ducky-Backend")), None);
    }

    #[test]
    fn only_the_swapped_in_versions_own_page_confirms_the_swap() {
        let versions = temp("confirm").join("versions");
        let (_, ok, _) = swap_paths(&versions);
        assert!(!confirm_swap(&versions, "9.0.0"), "no swap was made");
        begin_swap(&versions, "9.0.0", Path::new("/a/Ducky.AppImage"), Path::new("/a/Ducky.AppImage.previous"));
        assert!(!confirm_swap(&versions, app_version()) && !ok.exists(), "the old version's page says nothing about the new one");
        assert!(confirm_swap(&versions, "9.0.0") && ok.exists());
        begin_swap(&versions, "9.0.1", Path::new("/a/Ducky.AppImage"), Path::new("/a/Ducky.AppImage.previous"));
        assert!(!ok.exists(), "the next swap waits for its own page");
        let _ = std::fs::remove_dir_all(versions.parent().unwrap());
    }

    #[test]
    fn deb_and_rpm_install_through_pkexec_and_say_why_not() {
        let file = Path::new("/tmp/u/uefn-ducky.deb");
        assert_eq!(package_install_command(file, "deb", &|_| true), ["pkexec", "env", "DEBIAN_FRONTEND=noninteractive", "apt-get", "install", "-y", "/tmp/u/uefn-ducky.deb"]);
        assert_eq!(package_install_command(file, "rpm", &|name| name == "zypper")[1], "zypper");
        assert_eq!(package_install_command(file, "rpm", &|_| false)[1], "dnf");
        assert_eq!(manager_result(127, "", "pkexec")["error"], format!("pkexec isn't available — run {INSTALL_SH} in a terminal."));
        assert_eq!(manager_result(127, "", "Flatpak")["error"], "Flatpak isn't available — update UEFN Ducky from your software updater.");
        assert!(manager_result(126, "x", "pkexec")["error"].as_str().unwrap().starts_with("The update needs your password"));
        assert_eq!(manager_result(1, "a\nE: broken\n", "pkexec")["error"], "The update didn't install: E: broken");
        assert_eq!(manager_result(0, "", "pkexec"), json!({"ok": true, "error": null, "stage": "installed"}));
    }

    #[tokio::test]
    async fn each_install_kind_says_what_it_does_before_anything_downloads() {
        struct Never;
        impl Installer for Never {
            fn launch(&self, _: &Path, _: &[String], _: bool) -> (i32, bool) {
                unreachable!()
            }
            fn exit_soon(&self) {
                unreachable!()
            }
        }
        let ask = |status: Value, mac: bool| async move { apply(None, &status, "https://x/download", Arc::new(Never), mac).await["error"].clone() };
        let ready = |kind: &str, asset: Value| json!({"channel": "installed", "update_available": true, "install_kind": kind, "asset": asset, "remote_version": "9.0.0", "download_url": "https://x/download"});
        assert_eq!(ask(json!({"channel": "dev"}), false).await, DEV);
        assert_eq!(ask(json!({"update_available": false}), true).await, "No update available.");
        assert_eq!(ask(json!({"update_available": false, "error": "Offline"}), false).await, "Offline");
        assert_eq!(ask(ready("aur", Value::Null), false).await, "Update with your AUR helper, e.g. yay -Syu uefn-ducky.");
        assert_eq!(ask(ready("source", Value::Null), false).await, "This copy can't update itself — get the new version from https://x/download.");
        assert_eq!(ask(ready("appimage", json!({"url": "https://x/a"})), false).await, "Update feed is missing the AppImage's sha256 — refusing to install.");
        assert_eq!(ask(ready("deb", json!({"url": "https://x/a"})), false).await, format!("The update feed has no .deb for this computer — run {INSTALL_SH} in a terminal."));
        assert_eq!(ask(ready("rpm", json!({"url": "http://x/a", "sha256": "ab"})), false).await, "Refusing non-HTTPS update URL: http://x/a");
        assert_eq!(ask(ready("app", Value::Null), true).await, "The update feed has no app for this Mac.");
        assert_eq!(ask(ready("app", json!({"url": "https://x/a"})), true).await, "Update feed is missing the app's sha256 — refusing to install.");
        // A test binary is in no .app: the DMG is offered.
        let manual = apply(None, &ready("app", json!({"url": "https://x/a.zip", "sha256": "ab"})), "p", Arc::new(Never), true).await;
        assert_eq!((&manual["action"], &manual["error"]), (&json!("manual"), &json!("This copy can't replace itself here — open the new DMG from https://x/download and drag UEFN Ducky to Applications.")));
    }
}
