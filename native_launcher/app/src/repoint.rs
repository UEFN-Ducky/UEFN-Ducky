//! Repoint: shortcuts start `<install root>/Ducky-Launcher.exe` directly, so the launcher
//! does what the `UEFN-Ducky.exe` stub did before showing a window:
//! - root mode: hop to the current version's own launcher (`versions/current.json`), or,
//!   when that pointer is missing or broken, run the root's own install here;
//! - always this launcher's window (the old `native_launcher` setting is not read).
//!
//! A launch started as a launcher's child (NATIVE_CHILD) never hops, and a hopped launch
//! (HOP) never hops again: no chain is longer than one hop. Argv passes through unchanged.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde_json::Value;

#[cfg(windows)]
pub const LAUNCHER_EXE: &str = "Ducky-Launcher.exe";
#[cfg(windows)]
pub const STUB_EXE: &str = "UEFN-Ducky.exe";
/// Linux and macOS have no `.exe`: the app's own program sits beside `Ducky-Launcher`.
#[cfg(not(windows))]
pub const LAUNCHER_EXE: &str = "Ducky-Launcher";
#[cfg(target_os = "macos")]
pub const STUB_EXE: &str = "UEFN-Ducky";
#[cfg(not(any(windows, target_os = "macos")))]
pub const STUB_EXE: &str = "uefn-ducky";
/// Set by `native_switch.run_native`: Python decided and handles any fallback itself.
pub const NATIVE_CHILD_ENV: &str = "UEFN_DUCKY_NATIVE_CHILD";
/// Set on every hop: the next launcher runs here, never hops again.
pub const HOP_ENV: &str = "UEFN_DUCKY_LAUNCHER_HOP";
/// `app_versions.LAUNCHER_ENV`: the EXE that was started before any hop.
pub const LAUNCHER_ENV: &str = "UEFN_DUCKY_LAUNCHER_EXE";
/// `PanelSettings.native_launcher`'s default in `frontend/settings.py`.
pub const DEFAULT_NATIVE_LAUNCHER: &str = "auto";
/// `app_versions.VERSIONS_DIR_NAME` / `CURRENT_FILE`.
pub const VERSIONS_DIR: &str = "versions";
pub const CURRENT_FILE: &str = "current.json";
/// `app_versions.STABLE_DIR_NAME` / `NEXT_DIR_NAME` / `PREVIOUS_DIR_NAME`: the folder a
/// downloaded version runs from, the update waiting to move in, and the rollback.
pub const STABLE_DIR: &str = "app";
pub const SLOT_DIRS: [&str; 3] = [STABLE_DIR, "app.next", "app.previous"];

/// What a launch started from `exe` does first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Root {
    /// A version folder, the current one, a dev build or already hopped: start Ducky here.
    RunHere,
    /// The install root and the pointer names another version: that version's launcher.
    Exec(PathBuf),
}

/// What `current.json` points at: the launcher EXE and the version it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pointer {
    pub exe: PathBuf,
    pub version: String,
}

/// The launcher in `current.json` at `file`, `dir` resolved against `base` (or absolute),
/// when that EXE exists. `app_versions.write_current` writes `versions/app-<v>` (relative
/// to `%LOCALAPPDATA%/UEFN-Ducky`) or the installed EXE's absolute folder.
pub fn pointer_launcher(file: &Path, base: &Path) -> Option<Pointer> {
    let text = std::fs::read_to_string(file).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    let dir = v.get("dir")?.as_str()?.trim();
    if dir.is_empty() {
        return None;
    }
    // `join` keeps an absolute `dir` as it is.
    let exe = window_exe(&base.join(dir));
    let version = v.get("version").and_then(Value::as_str).unwrap_or("").trim().to_string();
    (exe.is_file() && looks_like_exe(&exe)).then_some(Pointer { exe, version })
}

/// The window EXE of the install in `dir`: `UEFN-Ducky.exe` once the Python app moved into
/// `host/` (every Ducky process then has one image name, one Task Manager app), else the
/// older layout's `Ducky-Launcher.exe`.
pub fn window_exe(dir: &Path) -> PathBuf {
    if dir.join(backend::HOST_DIR).join(STUB_EXE).is_file() {
        dir.join(STUB_EXE)
    } else {
        dir.join(LAUNCHER_EXE)
    }
}

/// A zero-filled or cut-short EXE makes Windows say "This app can't run on your PC": never
/// hop to one, the root runs its own install instead.
fn looks_like_exe(p: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 2];
    std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"MZ"
}

/// `%LOCALAPPDATA%/UEFN-Ducky/versions/current.json` first (what Python writes), then
/// `<root>/versions/current.json` (a portable/drill layout, `dir` relative to the root).
pub fn current_launcher(app_data: &Path, root: &Path) -> Option<Pointer> {
    pointer_launcher(&app_data.join(VERSIONS_DIR).join(CURRENT_FILE), app_data)
        .or_else(|| pointer_launcher(&root.join(VERSIONS_DIR).join(CURRENT_FILE), root))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// `…/versions/app-<v>/Ducky-Launcher.exe` or `…/versions/app/…`: a version's own launcher.
fn in_version_folder(exe: &Path) -> bool {
    exe.parent().is_some_and(is_version_dir)
}

fn is_version_dir(dir: &Path) -> bool {
    let named = |p: &Path, f: &dyn Fn(&str) -> bool| p.file_name().and_then(|n| n.to_str()).is_some_and(f);
    named(dir, &|n| n.starts_with("app-") || SLOT_DIRS.iter().any(|s| n.eq_ignore_ascii_case(s)))
        && dir.parent().is_some_and(|v| named(v, &|n| n.eq_ignore_ascii_case(VERSIONS_DIR)))
}

/// The version of the whole install `exe` starts from: what Setup put there. An update puts
/// its own starter and backend in the root (`update_versions::refresh_install`), never `host\`
/// and the rest, so by this launcher's own version a 1.2.544 install passed for 1.2.553 and
/// ran the two mixed (Dec 23 2026: no sandbox terminals, the old plugin host). Its own version
/// where Setup never was (portable, a build).
#[cfg(windows)]
pub fn root_version(exe: &Path) -> String {
    exe.parent().and_then(backend::api::app_info::setup_version).unwrap_or_else(|| crate::APP_VERSION.to_string())
}

/// The root can run `version` itself: it is the root's own version and the root holds a
/// complete install (`.ready`, as `app_versions.is_ready`, or at least its stub).
fn root_runs(root: &Path, root_version: &str, version: &str) -> bool {
    !version.is_empty()
        && version == root_version
        && (root.join(".ready").is_file() || root.join(STUB_EXE).is_file())
}

/// `version` is older than `than` (dotted numbers); false when either does not parse.
fn older(version: &str, than: &str) -> bool {
    let key = |v: &str| v.trim().split('.').map(|p| p.parse::<u32>().ok()).collect::<Option<Vec<_>>>();
    matches!((key(version), key(than)), (Some(a), Some(b)) if a < b)
}

/// The newest whole version for a root that is none itself: its programs are newer than what
/// Setup put there (see [`root_version`]), so running it here would mix the two. A pointer that
/// is broken or names the install (the old plugin host wrote one) must not lead there. None
/// when the root is whole, or no ready and good version is as new as Setup's.
fn whole_version(app_data: &Path, root_version: &str) -> Option<PathBuf> {
    if !older(root_version, crate::APP_VERSION) {
        return None;
    }
    let versions = backend::api::update::versions::Versions::of(app_data);
    let ready = versions.ready_versions().into_iter();
    ready
        .filter(|(version, _)| !older(version, root_version) && !versions.is_bad(version))
        .map(|(_, folder)| window_exe(&folder))
        .find(|exe| looks_like_exe(exe))
}

/// Root mode: an installed root launcher (the stub beside it, not a version folder), not
/// hopped. A dev build with no stub beside it always runs here. `root_version`: see
/// [`root_version`].
pub fn root_decision(exe: &Path, hopped: bool, app_data: &Path, root_version: &str) -> Root {
    let Some(root) = exe.parent() else {
        return Root::RunHere;
    };
    if hopped || in_version_folder(exe) || !root.join(STUB_EXE).is_file() {
        return Root::RunHere;
    }
    let here = || whole_version(app_data, root_version).map_or(Root::RunHere, Root::Exec);
    match current_launcher(app_data, root) {
        // The pointer names this very launcher (no update yet): it is the current one.
        Some(p) if same_file(&p.exe, exe) => here(),
        // Same version as the root (Setup installed it, then a start pinned its folder):
        // the hop would only cost 120–490 ms.
        Some(p) if root_runs(root, root_version, &p.version) => here(),
        // An older version than the root: Setup installed a newer one since that folder was
        // pinned. Like Python's hand_off, never start an older version; this root's backend
        // repoints current.json at itself (1.2.473 Setup kept starting 1.2.472).
        Some(p) if older(&p.version, root_version) => here(),
        // A newer version (an in-place update): its own launcher.
        Some(p) => Root::Exec(p.exe),
        // No usable pointer: the root holds a complete install (its stub is there).
        None => here(),
    }
}

/// The old `native_launcher` setting: never read, always the default.
// ponytail: kept only because lib.rs still passes it to `before_start`, which never calls
// it; drop both once lib.rs stops passing the two closures.
pub fn native_setting(_app_data: &Path) -> String {
    DEFAULT_NATIVE_LAUNCHER.to_string()
}

/// A started-directly launch that ended with one of these rolls back or shows the error dialog.
pub fn is_fallback_code(code: u8) -> bool {
    (20..=24).contains(&code)
}

/// One process start: the EXE, argv in order, extra env.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spawn {
    pub exe: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(String, String)>,
}

impl Spawn {
    /// To another version's launcher: it runs there, never hops again.
    pub fn hop(exe: PathBuf, args: &[OsString]) -> Spawn {
        Spawn { exe, args: args.to_vec(), env: vec![(HOP_ENV.into(), "1".into())] }
    }

    /// Start it and let it run on its own (this launcher exits right after).
    pub fn start(&self) -> std::io::Result<()> {
        self.command().spawn().map(drop)
    }

    /// The process [`Self::start`] starts.
    pub fn command(&self) -> std::process::Command {
        let mut cmd = std::process::Command::new(&self.exe);
        cmd.args(&self.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // Nobody waits on this child (this launcher exits and `run_native` stops at our exit
        // 0), so it is a direct start that must fall back on its own.
        cmd.env_remove(NATIVE_CHILD_ENV);
        // The EXE that was started, as Python's hand_off_env passes it: without it the
        // version's backend took its own folder for the start, called itself portable (no
        // updates) and pinned the Run key inside versions/.
        if std::env::var_os(LAUNCHER_ENV).is_none() {
            if let Ok(me) = std::env::current_exe() {
                cmd.env(LAUNCHER_ENV, me);
            }
        }
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        if let Some(dir) = self.exe.parent() {
            // Never inside a version folder: Windows then refuses to rename it, and
            // `app_versions.promote` swaps `versions/app` on an update.
            let outside = if is_version_dir(dir) { dir.parent().and_then(Path::parent) } else { None };
            cmd.current_dir(outside.unwrap_or(dir));
        }
        cmd
    }
}

/// The stub beside this launcher (the same version folder).
pub fn sibling_stub(exe: &Path) -> PathBuf {
    exe.parent().map(|d| d.join(STUB_EXE)).unwrap_or_else(|| PathBuf::from(STUB_EXE))
}

/// Before anything else: the process to start instead of running Ducky here, if any.
/// `native_child` = started as a launcher's child, which already decided.
/// Always this launcher's window (up in ~0.1 s, the Python window in 1-2 s): `_setting` and
/// `_crash_loop_active` are never called, so no settings or crash-loop file is read here.
#[allow(clippy::too_many_arguments)] // mirrors the Python launcher's call
pub fn before_start(
    exe: &Path,
    args: &[OsString],
    hopped: bool,
    native_child: bool,
    app_data: &Path,
    root_version: &str,
    _setting: impl FnOnce() -> String,
    _crash_loop_active: impl FnOnce() -> bool,
) -> Option<Spawn> {
    // First: started by another launcher that already decided; never hop again.
    if native_child {
        return None;
    }
    match root_decision(exe, hopped, app_data, root_version) {
        Root::RunHere => renamed(exe).map(|target| Spawn::hop(target, args)),
        Root::Exec(target) => Some(Spawn::hop(target, args)),
    }
}

/// `Ducky-Launcher.exe` in a folder whose window is `UEFN-Ducky.exe` now (old shortcuts, the
/// Run key, an older root's hop): that EXE, so the window keeps the one image name. It is
/// never named Ducky-Launcher.exe, so this hops at most once.
fn renamed(exe: &Path) -> Option<PathBuf> {
    let named_launcher = exe.file_name().is_some_and(|n| n.eq_ignore_ascii_case(LAUNCHER_EXE));
    let window = window_exe(exe.parent()?);
    (named_launcher && window.as_path() != exe && looks_like_exe(&window)).then_some(window)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ducky-repoint-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"MZ").unwrap();
    }

    /// The test root's version: older than every pointer below, unless on purpose.
    const OWN: &str = "1.2.1";

    #[test]
    fn an_older_pointer_runs_the_newer_root() {
        // 1.2.473 Setup over a copy that had updated itself to 1.2.472: start 1.2.473.
        let l = Layout::new("older");
        l.pointer(r#"{"version":"1.2.472","dir":"versions/app-1.2.472"}"#);
        assert_eq!(root_decision(&l.exe, false, &l.app_data, "1.2.473"), Root::RunHere);
        assert_eq!(root_decision(&l.exe, false, &l.app_data, "1.2.471"), Root::Exec(l.version.clone()));
        assert!(older("1.2.9", "1.2.10") && !older("1.2.10", "1.2.9") && !older("1.2.472", "1.2.472"));
        assert!(!older("", "1.2.473") && !older("1.2.x", "1.2.473"));
        l.drop_all();
    }

    #[test]
    fn same_version_runs_at_the_root_other_versions_hop_once() {
        let l = Layout::new("samever");
        // Setup's version pinned in its versions folder: same as the root, no hop.
        l.pointer(&serde_json::json!({"version": OWN, "dir": "versions/app-1.2.472"}).to_string());
        assert_eq!(l.decide(false), Root::RunHere);
        assert!(l.start(&args(), false, false, "on").is_none());
        // An in-place update (or a rollback) to another version: one hop to its launcher.
        l.pointer(r#"{"version":"1.2.472","dir":"versions/app-1.2.472"}"#);
        assert_eq!(l.start(&args(), false, false, "on"), Some(Spawn::hop(l.version.clone(), &args())));
        // No version in the pointer: it can't be the same, so hop as before.
        l.pointer(r#"{"dir":"versions/app-1.2.472"}"#);
        assert_eq!(l.decide(false), Root::Exec(l.version.clone()));
        l.drop_all();
    }

    #[test]
    fn a_root_whose_starter_was_updated_still_hops_to_the_whole_version() {
        // Setup put 1.2.470 there; the update to 1.2.472 replaced only the root's programs.
        let l = Layout::new("refreshed");
        l.pointer(r#"{"version":"1.2.472","dir":"versions/app-1.2.472"}"#);
        assert_eq!(root_decision(&l.exe, false, &l.app_data, "1.2.470"), Root::Exec(l.version.clone()));
        // A build Setup never installed is its own version, and the start asks for the root's.
        #[cfg(windows)]
        assert_eq!(root_version(&l.exe), crate::APP_VERSION);
        let lib = include_str!("lib.rs");
        assert_eq!(lib.matches("&repoint::root_version(&exe),").count(), 1);
        l.drop_all();
    }

    /// The programs of one Ducky folder that have to be of one version.
    #[cfg(windows)]
    const PROGRAMS: [&str; 5] = [STUB_EXE, LAUNCHER_EXE, "Ducky-Backend.exe", "host/UEFN-Ducky.exe", backend::sandbox::walls::CONSOLE_HELPER];

    /// `version` complete in `dir`, as a download leaves it. Each program names its version, in
    /// a length of its own: the refresh takes the same size and time for the same file.
    #[cfg(windows)]
    fn whole(dir: &Path, version: &str) {
        let _ = std::fs::remove_dir_all(dir);
        let width: usize = version.rsplit('.').next().unwrap().parse().unwrap();
        for name in PROGRAMS {
            touch(&dir.join(name));
            std::fs::write(dir.join(name), format!("MZ{version:>width$}")).unwrap();
        }
        std::fs::write(dir.join(".ready"), serde_json::json!({"version": version}).to_string()).unwrap();
    }

    /// The versions the programs in `dir` are of: one, or it is a mix.
    #[cfg(windows)]
    fn versions_in(dir: &Path) -> Vec<String> {
        let read = PROGRAMS.iter().filter_map(|name| std::fs::read_to_string(dir.join(name)).ok());
        let mut found: Vec<String> = read.map(|text| text.trim_start_matches("MZ").trim().to_string()).collect();
        found.sort();
        found.dedup();
        found
    }

    /// What a start from a shortcut runs on a PC where Setup put `setup` in the install folder.
    #[cfg(windows)]
    fn started(l: &Layout, setup: &str) -> Vec<String> {
        let exe = l.root.join(STUB_EXE);
        let hop = before_start(&exe, &args(), false, false, &l.app_data, setup, String::new, || false);
        versions_in(hop.map_or(exe, |spawn| spawn.exe).parent().unwrap())
    }

    /// Setup's 1.2.544, the update to 1.2.554, its first start, its refresh of the install
    /// folder, and the starts after it; the second time on a PC 1.2.553 already left mixed
    /// (Dec 23 2026: the parts were tested, never one after the other).
    #[cfg(windows)]
    #[test]
    fn every_start_after_an_update_runs_one_whole_version() {
        use backend::api::update::{switch::switch_target, versions::{refresh_folder, Versions}};
        const SETUP: &str = "1.2.544";
        const NEW: &str = "1.2.554";
        for (name, mixed_before) in [("order", false), ("order-mixed", true)] {
            let l = Layout::new(name);
            let versions = Versions::of(&l.app_data);
            whole(&l.root, SETUP);
            // A Setup from before Dec 16 had no helper for sandbox terminals.
            std::fs::remove_file(l.root.join(backend::sandbox::walls::CONSOLE_HELPER)).unwrap();
            versions.write_current(SETUP, SETUP, &l.root);
            assert_eq!(started(&l, SETUP), [SETUP], "{name}: no update yet");
            // The old plugin host in a mixed install points at its own folder.
            let by_the_old_host = serde_json::json!({"version": SETUP, "dir": l.root.join("host"), "installed": SETUP}).to_string();
            if mixed_before {
                whole(&versions.next(), "1.2.553");
                refresh_folder(&versions.next(), &l.root, &|_| true);
                l.pointer(&by_the_old_host);
                assert_eq!(versions_in(&l.root), [SETUP, "1.2.553"], "{name}");
            }

            // The update takes the app.next slot; the switch starts it and points at it.
            whole(&versions.next(), NEW);
            let updated = switch_target(&versions, NEW).unwrap();
            versions.write_current(NEW, "", &l.root);
            let hop = before_start(&updated, &args(), false, false, &l.app_data, NEW, String::new, || false);
            assert_eq!(hop, None, "{name}: the first start runs in its own folder");
            assert_eq!(versions_in(updated.parent().unwrap()), [NEW], "{name}: first start");
            versions.clear_starts(NEW);
            assert!(refresh_folder(&versions.next(), &l.root, &|_| true).contains(&STUB_EXE), "{name}");
            assert_eq!(versions_in(&l.root), [SETUP, NEW], "{name}: the install folder is a mix now");

            for start in ["second", "third", "fourth"] {
                assert_eq!(started(&l, SETUP), [NEW], "{name}: {start} start");
                versions.write_current(NEW, "", &l.root);
                assert!(refresh_folder(&versions.next(), &l.root, &|_| true).is_empty(), "{name}: {start} start");
            }
            // A pointer that is broken, or names the install again, never leads to the mix.
            for pointer in ["{not json", by_the_old_host.as_str()] {
                l.pointer(pointer);
                assert_eq!(started(&l, SETUP), [NEW], "{name}: {pointer}");
            }
            l.drop_all();
        }
    }

    /// A mixed install whose update was rolled back starts the whole version before it, never
    /// the bad one; with none left the install folder is all there is.
    #[cfg(windows)]
    #[test]
    fn a_mixed_install_goes_to_the_newest_good_version() {
        use backend::api::update::versions::{Versions, STABLE_DIR_NAME};
        let l = Layout::new("mixed-bad");
        let versions = Versions::of(&l.app_data);
        whole(&l.root, "1.2.544");
        whole(&versions.next(), "1.2.554");
        whole(&versions.previous(), "1.2.553");
        whole(&l.app_data.join(VERSIONS_DIR).join(STABLE_DIR_NAME), "1.2.540"); // older than Setup's
        assert_eq!(started(&l, "1.2.544"), ["1.2.554"]);
        for _ in 0..3 {
            versions.record_start("1.2.554");
        }
        assert!(versions.is_bad("1.2.554"));
        assert_eq!(started(&l, "1.2.544"), ["1.2.553"]);
        std::fs::remove_dir_all(versions.previous()).unwrap();
        assert_eq!(started(&l, "1.2.544"), ["1.2.544"]);
        l.drop_all();
    }

    #[cfg(windows)]
    #[test]
    fn an_install_set_up_with_this_version_starts_without_a_hop() {
        let l = Layout::new("fresh");
        let versions = backend::api::update::versions::Versions::of(&l.app_data);
        whole(&l.root, crate::APP_VERSION);
        // An older version Ducky once downloaded stays where it is.
        whole(&versions.stable(), "1.2.540");
        let no_hop = || before_start(&l.root.join(STUB_EXE), &args(), false, false, &l.app_data, crate::APP_VERSION, String::new, || false).is_none();
        assert!(no_hop(), "no pointer yet");
        for version in [crate::APP_VERSION, "1.2.540"] {
            versions.write_current(version, crate::APP_VERSION, &l.root);
            assert!(no_hop(), "{version}");
        }
        l.drop_all();
    }

    /// An install root (stub + launcher) and an app data folder holding one version.
    struct Layout {
        root: PathBuf,
        exe: PathBuf,
        app_data: PathBuf,
        version: PathBuf,
    }

    impl Layout {
        fn new(name: &str) -> Layout {
            let base = scratch(name);
            let root = base.join("Programs/UEFN Ducky");
            let exe = root.join(LAUNCHER_EXE);
            touch(&exe);
            touch(&root.join(STUB_EXE));
            let app_data = base.join("UEFN-Ducky");
            let version = app_data.join("versions/app-1.2.472").join(LAUNCHER_EXE);
            touch(&version);
            Layout { root, exe, app_data, version }
        }

        fn pointer(&self, text: &str) {
            std::fs::write(self.app_data.join("versions/current.json"), text).unwrap();
        }

        fn decide(&self, hopped: bool) -> Root {
            root_decision(&self.exe, hopped, &self.app_data, OWN)
        }

        fn start(&self, args: &[OsString], hopped: bool, native_child: bool, mode: &str) -> Option<Spawn> {
            let mode = mode.to_string();
            before_start(&self.exe, args, hopped, native_child, &self.app_data, OWN, move || mode, || false)
        }

        fn drop_all(self) {
            let _ = std::fs::remove_dir_all(self.root.parent().unwrap().parent().unwrap());
        }
    }

    fn args() -> Vec<OsString> {
        ["uefn-ducky://a", "--background", "C:/a b.verse"].map(OsString::from).to_vec()
    }

    #[test]
    fn the_new_layout_starts_the_window_named_uefn_ducky() {
        let l = Layout::new("renamed");
        let ver = l.version.parent().unwrap().to_path_buf();
        let (window, host) = (ver.join(STUB_EXE), ver.join(backend::HOST_DIR).join(STUB_EXE));
        touch(&window);
        l.pointer(r#"{"version":"1.2.472","dir":"versions/app-1.2.472"}"#);
        // The older layout (no host/): Ducky-Launcher.exe is the window.
        assert_eq!(window_exe(&ver), l.version);
        assert_eq!(l.decide(false), Root::Exec(l.version.clone()));
        // The Python app in host/: the root hops straight to UEFN-Ducky.exe.
        touch(&host);
        assert_eq!(window_exe(&ver), window);
        assert_eq!(l.decide(false), Root::Exec(window.clone()));
        // An old shortcut (or an older root's hop) naming that version's Ducky-Launcher.exe.
        let hop = before_start(&l.version, &args(), true, false, &l.app_data, OWN, String::new, || false);
        assert_eq!(hop, Some(Spawn::hop(window.clone(), &args())));
        // UEFN-Ducky.exe itself runs here, and a launcher started by another never hops.
        assert!(before_start(&window, &args(), true, false, &l.app_data, OWN, String::new, || false).is_none());
        assert!(before_start(&l.version, &args(), true, true, &l.app_data, OWN, String::new, || false).is_none());
        l.drop_all();
    }

    #[test]
    fn a_broken_version_launcher_is_never_started() {
        let l = Layout::new("zeros");
        l.pointer(r#"{"version":"1.2.472","dir":"versions/app-1.2.472"}"#);
        std::fs::write(&l.version, [0u8; 64]).unwrap();
        assert_eq!(l.decide(false), Root::RunHere);
        l.drop_all();
    }

    #[test]
    fn localappdata_pointer_relative_and_absolute() {
        let l = Layout::new("pointer");
        l.pointer(r#"{"version":"1.2.472","dir":"versions/app-1.2.472","installed":"1.2.470","written":1.5}"#);
        assert_eq!(l.decide(false), Root::Exec(l.version.clone()));
        let other = l.app_data.join("elsewhere");
        touch(&other.join(LAUNCHER_EXE));
        l.pointer(&serde_json::json!({"version": "1.2.473", "dir": other.to_string_lossy()}).to_string());
        assert_eq!(l.decide(false), Root::Exec(other.join(LAUNCHER_EXE)));
        l.drop_all();
    }

    #[test]
    fn pointer_at_the_install_root_runs_here() {
        // `write_current` with no ready version: the installed EXE's own folder.
        let l = Layout::new("self");
        l.pointer(&serde_json::json!({"version": "1.2.470", "dir": l.root.to_string_lossy()}).to_string());
        assert_eq!(l.decide(false), Root::RunHere);
        assert!(l.start(&args(), false, false, "on").is_none());
        l.drop_all();
    }

    #[test]
    fn root_layout_pointer_is_the_second_place() {
        let l = Layout::new("rootlayout");
        let v = l.root.join("versions/app-1.2.472").join(LAUNCHER_EXE);
        touch(&v);
        std::fs::write(l.root.join("versions/current.json"), r#"{"dir":"versions/app-1.2.472"}"#).unwrap();
        assert_eq!(l.decide(false), Root::Exec(v));
        // LOCALAPPDATA wins when both are there.
        l.pointer(r#"{"dir":"versions/app-1.2.472"}"#);
        assert_eq!(l.decide(false), Root::Exec(l.version.clone()));
        l.drop_all();
    }

    #[test]
    fn every_root_failure_runs_the_root_here() {
        for (name, text) in [
            ("missing", None),
            ("broken", Some("{not json")),
            ("no_dir", Some(r#"{"version":"1.2.472"}"#)),
            ("missing_folder", Some(r#"{"version":"1.2.9","dir":"versions/app-1.2.9"}"#)),
        ] {
            let l = Layout::new(name);
            if let Some(t) = text {
                l.pointer(t);
            }
            // No Python window: the root's own install starts here.
            assert!(l.start(&args(), false, false, "on").is_none(), "{name}");
            assert_eq!(l.decide(false), Root::RunHere, "{name}");
            assert!(l.start(&args(), false, true, "on").is_none(), "{name}");
            assert!(l.start(&args(), true, false, "on").is_none(), "{name}");
            l.drop_all();
        }
        // A saved off is ignored at the root too: the pointer's launcher, one hop.
        let l = Layout::new("off");
        l.pointer(r#"{"dir":"versions/app-1.2.472"}"#);
        assert_eq!(l.start(&args(), false, false, "off"), Some(Spawn::hop(l.version.clone(), &args())));
        l.drop_all();
    }

    #[test]
    fn native_child_never_hops_and_reads_nothing() {
        let l = Layout::new("child");
        l.pointer(r#"{"dir":"versions/app-1.2.472"}"#);
        let never = || -> String { panic!("setting read under run_native") };
        assert!(before_start(&l.exe, &args(), false, true, &l.app_data, OWN, never, || panic!()).is_none());
        l.drop_all();
    }

    #[test]
    fn hop_guard_stops_a_second_hop() {
        let l = Layout::new("guard");
        l.pointer(r#"{"dir":"versions/app-1.2.472"}"#);
        let s = l.start(&args(), false, false, "on").unwrap();
        assert_eq!(s, Spawn::hop(l.version.clone(), &args()));
        assert!(s.env.contains(&(HOP_ENV.to_string(), "1".to_string())));
        // The hopped launcher (HOP=1) runs where it is, even at a root with a pointer.
        assert_eq!(l.decide(true), Root::RunHere);
        assert!(l.start(&args(), true, false, "on").is_none());
        l.drop_all();
    }

    #[test]
    fn the_stable_folder_is_a_version_folder_and_never_a_working_folder() {
        let l = Layout::new("stable");
        let stable = l.app_data.join(VERSIONS_DIR).join(STABLE_DIR).join(LAUNCHER_EXE);
        touch(&stable);
        touch(&stable.with_file_name(STUB_EXE));
        assert_eq!(root_decision(&stable, false, &l.app_data, OWN), Root::RunHere);
        l.pointer(r#"{"version":"1.2.472","dir":"versions/app"}"#);
        assert_eq!(l.decide(false), Root::Exec(stable.clone()));
        let cmd = Spawn::hop(stable.clone(), &args()).command();
        assert_eq!(cmd.get_current_dir(), Some(l.app_data.as_path()));
        let other = Spawn::hop(l.exe.clone(), &args()).command();
        assert_eq!(other.get_current_dir(), Some(l.root.as_path()));
        l.drop_all();
    }

    #[test]
    fn version_folders_and_dev_builds_run_here() {
        let l = Layout::new("version");
        l.pointer(r#"{"dir":"versions/app-1.2.9"}"#);
        touch(&l.version.with_file_name(STUB_EXE));
        assert_eq!(root_decision(&l.version, false, &l.app_data, OWN), Root::RunHere);
        // A cargo build with no stub beside it never hops into the installed app.
        let dev = l.app_data.join("target/release").join(LAUNCHER_EXE);
        touch(&dev);
        assert_eq!(root_decision(&dev, false, &l.app_data, OWN), Root::RunHere);
        l.drop_all();
    }

    #[test]
    fn a_leftover_setting_file_saying_python_still_starts_natively() {
        let l = Layout::new("leftover");
        l.pointer(&serde_json::json!({"version": OWN, "dir": "versions/app-1.2.472"}).to_string());
        let file = l.app_data.join("launcher/native_launcher.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, r#"{"native_launcher":"python"}"#).unwrap();
        std::fs::write(l.app_data.join("panel_settings.json"), r#"{"native_launcher":"off"}"#).unwrap();
        let never = || -> String { panic!("setting read on a direct launch") };
        let no_hold = || -> bool { panic!("crash-loop file read on a direct launch") };
        assert!(before_start(&l.exe, &args(), false, false, &l.app_data, OWN, never, no_hold).is_none());
        assert_eq!(native_setting(&l.app_data), DEFAULT_NATIVE_LAUNCHER);
        l.drop_all();
    }

    #[test]
    fn version_launcher_runs_here_whatever_the_setting() {
        let l = Layout::new("hold");
        let v = |mode: &'static str, hold: bool| {
            before_start(&l.version, &args(), true, false, &l.app_data, OWN, move || mode.into(), move || hold)
        };
        for mode in ["off", "auto", "on", "garbage"] {
            assert!(v(mode, false).is_none(), "{mode}");
            assert!(v(mode, true).is_none(), "{mode} during a hold");
        }
        l.drop_all();
    }

    #[test]
    fn fallback_codes_and_spawns_keep_argv() {
        for c in 20..=24 {
            assert!(is_fallback_code(c));
        }
        for c in [0, 3, 19, 25] {
            assert!(!is_fallback_code(c));
        }
        let args: Vec<OsString> =
            ["--background", "C:/a b.verse", "uefn-ducky://x?y=1", "--after-update", "42"].map(OsString::from).to_vec();
        let h = Spawn::hop(PathBuf::from("C:/v/Ducky-Launcher.exe"), &args);
        assert_eq!(h.args, args);
        assert_eq!(h.env, [(HOP_ENV.to_string(), "1".to_string())]);
        assert_eq!(sibling_stub(Path::new("C:/v/Ducky-Launcher.exe")), Path::new("C:/v").join(STUB_EXE));
    }
}
