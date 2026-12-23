//! Start with Windows and the `uefn-ducky://` link (`frontend/autostart.py`,
//! `open_files.register_windows_url_protocol`). The Run value names
//! `UEFN-Ducky.exe --background`; when that start hands over to the launcher, the launcher
//! starts hidden: no window, no splash, the backend runs and the tray shows.
//!
//! Only the installed Ducky writes what the system keeps for every copy on the PC. Every
//! write goes through [`apply_sign_in`] or [`register_link`], which take an [`Installed`],
//! and only [`Installed::find`] makes one: never for a sandbox, a test copy, a portable copy
//! or a source run (Dec 2026: a test copy pointed the owner's sign-in start at a sandbox
//! folder that was later deleted). The launcher only reads ([`RunKey`]).
//!
//! Linux: `~/.config/autostart/uefn-ducky.desktop` and, with no package's menu entry, the
//! `uefn-ducky://` handler in `~/.local/share/applications`. macOS:
//! `~/Library/LaunchAgents/online.uefnducky.Ducky.plist`.

use std::path::{Path, PathBuf};

/// `autostart.BACKGROUND_FLAG`.
pub const BACKGROUND_FLAG: &str = "--background";
/// `autostart.START_HIDDEN_ENV`: the backend learns it started in the background.
pub const START_HIDDEN_ENV: &str = "UEFN_DUCKY_START_HIDDEN";
/// `autostart.RUN_KEY` (under HKCU) and `autostart.VALUE_NAME`.
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const VALUE_NAME: &str = "UEFN Ducky";
/// `open_files.register_windows_url_protocol`'s key (under HKCU).
pub const URL_KEY: &str = r"Software\Classes\uefn-ducky";
/// The install's starter EXE, the one every saved path names.
pub const APP_EXE: &str = "UEFN-Ducky.exe";
/// `frozen_process.LAUNCHER_EXE`: what the link starts when it is a whole program.
pub const LAUNCHER_EXE: &str = "Ducky-Launcher.exe";
/// `autostart.MAC_LABEL`.
pub const MAC_LABEL: &str = "online.uefnducky.Ducky";
/// What a Linux package puts on PATH (`packaging/linux/uefn-ducky.desktop`).
pub const LINUX_COMMAND: &str = "uefn-ducky";
/// `open_files.SCHEME_MIME`.
pub const SCHEME_MIME: &str = "x-scheme-handler/uefn-ducky";
/// `open_files.PACKAGED_DESKTOP_FILES`: a package's own menu entry already names the link.
pub const PACKAGED_DESKTOP_FILES: [&str; 2] = ["/usr/share/applications/uefn-ducky.desktop", "/usr/local/share/applications/uefn-ducky.desktop"];

/// What this start shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartPlan {
    pub background: bool,
    pub show_window: bool,
    pub show_splash: bool,
    pub start_backend: bool,
    pub show_tray: bool,
    /// The arguments with `--background` taken out (what the backend gets).
    pub argv: Vec<String>,
    /// Extra environment for the backend.
    pub backend_env: Vec<(String, String)>,
}

/// Remove `--background` from `argv` (past argv[0]); true when it was there.
/// Same as `autostart.take_background_flag`.
pub fn take_background_flag(argv: &mut Vec<String>) -> bool {
    let found = argv.iter().skip(1).any(|a| a == BACKGROUND_FLAG);
    if found {
        let first = argv.first().cloned();
        let rest: Vec<String> = argv.iter().skip(1).filter(|a| *a != BACKGROUND_FLAG).cloned().collect();
        argv.clear();
        argv.extend(first);
        argv.extend(rest);
    }
    found
}

/// The decision: `--background` (or the hidden-start env already set by the Python
/// front) means hidden to tray; anything else is a normal start.
pub fn plan(argv: &[String], hidden_env: Option<&str>) -> StartPlan {
    let mut args = argv.to_vec();
    let background = take_background_flag(&mut args) || hidden_env == Some("1");
    StartPlan {
        background,
        show_window: !background,
        show_splash: !background,
        start_backend: true,
        show_tray: true,
        argv: args,
        backend_env: if background {
            vec![(START_HIDDEN_ENV.to_string(), "1".to_string())]
        } else {
            Vec::new()
        },
    }
}

/// The Run key, read only (the launcher's view).
pub trait RunKey {
    /// The value's data, None when it isn't there.
    fn read(&self, name: &str) -> Option<String>;
}

/// Whether Start with Windows is on (the Run value is there and asks for `--background`).
/// For status only; it changes nothing.
pub fn enabled(reg: &dyn RunKey) -> bool {
    reg.read(VALUE_NAME).is_some_and(|cmd| cmd.contains(BACKGROUND_FLAG))
}

/// The real HKCU Run key, read through `reg query`.
#[cfg(windows)]
pub struct WindowsRunKey;

#[cfg(windows)]
impl RunKey for WindowsRunKey {
    fn read(&self, name: &str) -> Option<String> {
        // `reg query` keeps the launcher's read off the registry bindings; it reads it only
        // for status, never on the window's path.
        // CREATE_NO_WINDOW: reg.exe is a console program and the launcher has no console.
        let out = std::os::windows::process::CommandExt::creation_flags(&mut std::process::Command::new("reg"), 0x0800_0000)
            .args(["query", &format!(r"HKCU\{RUN_KEY}"), "/v", name])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_reg_query(&String::from_utf8_lossy(&out.stdout), name)
    }
}

/// The data of `name` in `reg query` output (`    UEFN Ducky    REG_SZ    "C:\..." --background`).
pub fn parse_reg_query(text: &str, name: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix(name)?;
        let rest = rest.trim_start();
        let (kind, data) = rest.split_once(char::is_whitespace)?;
        kind.starts_with("REG_").then(|| data.trim().to_string())
    })
}

/// HKCU, read and written (the backend's view). Values are text (REG_SZ); the name `""`
/// is the key's default value.
pub trait Hkcu {
    fn get(&self, key: &str, name: &str) -> Option<String>;
    /// Creates the key when it isn't there. True when written.
    fn set(&self, key: &str, name: &str, data: &str) -> bool;
    /// True when the value is gone afterwards (also when it never was there).
    fn remove(&self, key: &str, name: &str) -> bool;
}

/// No registry (Linux, macOS): nothing is there and nothing can be written.
pub struct NoRegistry;

impl Hkcu for NoRegistry {
    fn get(&self, _key: &str, _name: &str) -> Option<String> {
        None
    }
    fn set(&self, _key: &str, _name: &str, _data: &str) -> bool {
        false
    }
    fn remove(&self, _key: &str, _name: &str) -> bool {
        false
    }
}

/// The real HKCU.
#[cfg(windows)]
pub struct WindowsHkcu;

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(windows)]
impl Hkcu for WindowsHkcu {
    fn get(&self, key: &str, name: &str) -> Option<String> {
        use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};

        let (key, name) = (wide(key), wide(name));
        let mut bytes = 0u32;
        // SAFETY: both names end in NUL; a null buffer asks for the size only.
        let sized = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), std::ptr::null_mut(), &mut bytes) };
        if sized != 0 {
            return None;
        }
        let mut text = vec![0u16; (bytes as usize).div_ceil(2).max(1)];
        let mut size = (text.len() * 2) as u32;
        // SAFETY: `text` holds `size` bytes.
        let read = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), text.as_mut_ptr().cast(), &mut size) };
        if read != 0 {
            return None;
        }
        text.truncate(size as usize / 2);
        Some(String::from_utf16_lossy(&text).trim_end_matches('\0').to_string())
    }

    fn set(&self, key: &str, name: &str, data: &str) -> bool {
        use windows_sys::Win32::System::Registry::{RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ};

        let (key, name, data) = (wide(key), wide(name), wide(data));
        let mut opened: HKEY = std::ptr::null_mut();
        // SAFETY: `key` ends in NUL and `opened` takes the one handle, closed below.
        let created = unsafe { RegCreateKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, std::ptr::null(), REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, std::ptr::null(), &mut opened, std::ptr::null_mut()) };
        if created != 0 {
            return false;
        }
        // SAFETY: `name` ends in NUL; `data` is the text with its NUL, `data.len() * 2` bytes.
        let written = unsafe { RegSetValueExW(opened, name.as_ptr(), 0, REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32) };
        // SAFETY: the handle opened above, closed once.
        unsafe { RegCloseKey(opened) };
        written == 0
    }

    fn remove(&self, key: &str, name: &str) -> bool {
        use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
        use windows_sys::Win32::System::Registry::{RegDeleteKeyValueW, HKEY_CURRENT_USER};

        let (key, name) = (wide(key), wide(name));
        // SAFETY: both names end in NUL.
        let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) };
        status == 0 || status == ERROR_FILE_NOT_FOUND
    }
}

/// This system's registry: HKCU on Windows, [`NoRegistry`] elsewhere.
pub fn system_registry() -> &'static dyn Hkcu {
    #[cfg(windows)]
    {
        &WindowsHkcu
    }
    #[cfg(not(windows))]
    {
        &NoRegistry
    }
}

/// What [`Installed::find`] decides from: this copy's facts, gathered by the caller.
#[derive(Clone, Debug, Default)]
pub struct Host<'a> {
    /// `windows`, `linux` or `macos` (`std::env::consts::OS`).
    pub os: &'a str,
    /// `DUCKY_SANDBOX`: any value that isn't blank is a test copy.
    pub sandbox: Option<&'a str>,
    /// Windows: Setup's install folder, given only when this copy belongs to it
    /// (`install::info`'s `install_location`, which already leaves out a copy on another
    /// profile folder, a portable copy and a version folder of no install).
    pub install_location: Option<&'a Path>,
    /// Linux and macOS: `install::info`'s `install_kind`.
    pub install_kind: Option<&'a str>,
    /// Linux: `$APPIMAGE`.
    pub appimage: Option<&'a Path>,
    /// This program (macOS: somewhere inside the `.app` bundle).
    pub exe: Option<&'a Path>,
}

/// What the entries start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// The install's `UEFN-Ducky.exe`.
    Windows(PathBuf),
    /// What `Exec=` starts: the AppImage, or `uefn-ducky` from a package (`packaged`).
    Linux { exec: String, packaged: bool },
    /// The `.app` bundle.
    Mac(PathBuf),
}

/// Proof that this copy is the installed Ducky. Its field is private: only
/// [`Installed::find`] makes one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed(Target);

impl Installed {
    /// The installed Ducky's target, or None for any other copy (`autostart.managed_exe`).
    pub fn find(host: &Host) -> Option<Installed> {
        if host.sandbox.is_some_and(|set| !set.trim().is_empty()) {
            return None;
        }
        let target = match host.os {
            "windows" => {
                let stub = host.install_location?.join(APP_EXE);
                if !stub.is_file() {
                    return None;
                }
                Target::Windows(stub)
            }
            "linux" => match host.install_kind? {
                "appimage" => Target::Linux { exec: host.appimage.filter(|image| image.is_file())?.to_string_lossy().into_owned(), packaged: false },
                "deb" | "rpm" | "aur" => Target::Linux { exec: LINUX_COMMAND.to_string(), packaged: true },
                // flatpak: its own sandbox keeps ~/.config apart; source: a checkout.
                _ => return None,
            },
            "macos" if host.install_kind == Some("app") => Target::Mac(bundle_of(host.exe?)?),
            _ => return None,
        };
        Some(Installed(target))
    }

    pub fn target(&self) -> &Target {
        &self.0
    }
}

/// The `.app` bundle `exe` runs from (`*.app/Contents/...`).
fn bundle_of(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .skip(1)
        .find(|folder| folder.extension().is_some_and(|ext| ext == "app") && exe.strip_prefix(folder).is_ok_and(|inside| inside.starts_with("Contents")))
        .map(Path::to_path_buf)
}

/// `autostart.command_for`.
pub fn command_for(exe: &Path) -> String {
    format!("\"{}\" {BACKGROUND_FLAG}", exe.display())
}

/// `autostart.start_exe`: `Ducky-Launcher.exe` next to `stub` when it is a whole Windows
/// program, else `stub`. Only the link starts it; the Run value stays on the stub, which
/// repairs a broken launcher before anyone clicks.
pub fn start_exe(stub: &Path) -> PathBuf {
    let launcher = stub.with_file_name(LAUNCHER_EXE);
    if whole_program(&launcher) {
        launcher
    } else {
        stub.to_path_buf()
    }
}

/// `install_health.starts_with_mz`.
fn whole_program(path: &Path) -> bool {
    use std::io::Read;

    let mut head = [0u8; 2];
    std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut head)).is_ok() && head == *b"MZ"
}

/// Where the per-user entries live on Linux and macOS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Places {
    pub home: PathBuf,
    /// `$XDG_CONFIG_HOME`.
    pub config_home: Option<PathBuf>,
    /// `$XDG_DATA_HOME`.
    pub data_home: Option<PathBuf>,
}

impl Places {
    /// From `HOME`, `XDG_CONFIG_HOME` and `XDG_DATA_HOME` (blank ones count as unset).
    pub fn from_env() -> Option<Places> {
        let dir = |name: &str| std::env::var_os(name).filter(|set| !set.is_empty()).map(PathBuf::from);
        Some(Places { home: dir("HOME")?, config_home: dir("XDG_CONFIG_HOME"), data_home: dir("XDG_DATA_HOME") })
    }

    /// `autostart.linux_entry_path`.
    pub fn linux_autostart(&self) -> PathBuf {
        self.config_home.clone().unwrap_or_else(|| self.home.join(".config")).join("autostart").join("uefn-ducky.desktop")
    }

    /// `register_linux_url_handler`'s menu entry.
    pub fn linux_menu_entry(&self) -> PathBuf {
        self.data_home.clone().unwrap_or_else(|| self.home.join(".local").join("share")).join("applications").join("uefn-ducky.desktop")
    }

    /// `autostart.mac_agent_path`.
    pub fn mac_agent(&self) -> PathBuf {
        self.home.join("Library").join("LaunchAgents").join(format!("{MAC_LABEL}.plist"))
    }
}

/// `open_files.desktop_exec_quote`: one `Exec=` argument, quoted as the Desktop Entry spec reads it.
pub fn desktop_exec_quote(arg: &str) -> String {
    const SPECIAL: &str = " \t\n\"'\\><~|&;$*?#()`";
    if !arg.is_empty() && !arg.chars().any(|c| SPECIAL.contains(c)) {
        return arg.to_string();
    }
    let mut escaped = String::with_capacity(arg.len() + 2);
    for c in arg.chars() {
        if "\"`$\\".contains(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    format!("\"{escaped}\"")
}

/// `autostart.linux_entry_text`.
pub fn linux_autostart_text(exec: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=UEFN Ducky\nExec={} {BACKGROUND_FLAG}\nIcon=uefn-ducky\nTerminal=false\nX-GNOME-Autostart-enabled=true\n",
        desktop_exec_quote(exec)
    )
}

/// `open_files.DESKTOP_ENTRY`.
pub fn linux_menu_text(exec: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=UEFN Ducky\nGenericName=AI assistant for UEFN\nComment=AI agents, Verse and tools for Unreal Editor for Fortnite\nExec={} %U\nIcon=uefn-ducky\nTerminal=false\nStartupNotify=true\nStartupWMClass=uefn-ducky\nCategories=Development;\nMimeType=x-scheme-handler/uefn-ducky;\n",
        desktop_exec_quote(exec)
    )
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// `autostart.mac_agent_bytes`. The bundle is started through `open`, so the agent never
/// has to know the name of the program inside it.
pub fn mac_agent_plist(bundle: &Path) -> String {
    let bundle = xml_escape(&bundle.to_string_lossy());
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>Label</key>\n\t<string>{MAC_LABEL}</string>\n\t<key>ProcessType</key>\n\t<string>Interactive</string>\n\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>/usr/bin/open</string>\n\t\t<string>-a</string>\n\t\t<string>{bundle}</string>\n\t\t<string>--args</string>\n\t\t<string>{BACKGROUND_FLAG}</string>\n\t</array>\n\t<key>RunAtLoad</key>\n\t<true/>\n</dict>\n</plist>\n"
    )
}

/// `contents` written to `path` when it differs, or `path` removed (None). True when the
/// file now matches.
fn put_file(path: &Path, contents: Option<&[u8]>) -> bool {
    match contents {
        None => match std::fs::remove_file(path) {
            Ok(()) => true,
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        },
        Some(data) => std::fs::read(path).is_ok_and(|now| now == data) || (path.parent().is_some_and(|dir| std::fs::create_dir_all(dir).is_ok()) && std::fs::write(path, data).is_ok()),
    }
}

/// `autostart.apply` on Windows: the Run value names the stub with `--background`, or is gone.
fn apply_run(reg: &dyn Hkcu, stub: &Path, on: bool) -> bool {
    let now = reg.get(RUN_KEY, VALUE_NAME);
    if on {
        let command = command_for(stub);
        now.as_deref() == Some(command.as_str()) || reg.set(RUN_KEY, VALUE_NAME, &command)
    } else {
        now.is_none() || reg.remove(RUN_KEY, VALUE_NAME)
    }
}

/// The `uefn-ducky://` values `register_windows_url_protocol` writes: (key, name, data).
pub fn url_protocol_values(stub: &Path) -> [(String, &'static str, String); 4] {
    let command = format!("\"{}\" \"%1\"", start_exe(stub).display());
    [
        (URL_KEY.to_string(), "", "URL:UEFN Ducky".to_string()),
        (URL_KEY.to_string(), "URL Protocol", String::new()),
        (format!(r"{URL_KEY}\DefaultIcon"), "", stub.display().to_string()),
        (format!(r"{URL_KEY}\shell\open\command"), "", command),
    ]
}

/// Each value written only when it differs; true when all of them now match. Only ever
/// sets: nothing another program wrote is removed.
fn write_values(reg: &dyn Hkcu, values: &[(String, &'static str, String)]) -> bool {
    values.iter().fold(true, |all, (key, name, data)| (reg.get(key, name).as_deref() == Some(data.as_str()) || reg.set(key, name, data)) && all)
}

fn register_url_protocol(reg: &dyn Hkcu, stub: &Path) -> bool {
    write_values(reg, &url_protocol_values(stub))
}

/// `register_windows_open_with`'s values, VS Code's `Applications\Code.exe` pattern: Ducky
/// is offered under Open with for every file type and never made the default for one (no
/// `.ext` key, no `UserChoice`). The key keeps `UEFN-Ducky.exe`'s name; only the command
/// may start the launcher.
pub fn open_with_values(stub: &Path) -> [(String, &'static str, String); 5] {
    // A Windows path's last part on every OS: `Path::file_name` splits on `/` only off Windows.
    let text = stub.to_string_lossy();
    let exe_name = text.rsplit(['\\', '/']).next().filter(|name| !name.is_empty()).map_or_else(|| APP_EXE.to_string(), str::to_string);
    let app_key = format!(r"Software\Classes\Applications\{exe_name}");
    let command = format!("\"{}\" \"%1\"", start_exe(stub).display());
    [
        (app_key.clone(), "FriendlyAppName", "UEFN Ducky".to_string()),
        (format!(r"{app_key}\DefaultIcon"), "", stub.display().to_string()),
        // `.*` = offered for every extension.
        (format!(r"{app_key}\SupportedTypes"), ".*", String::new()),
        (format!(r"{app_key}\shell\open\command"), "", command),
        // The classic Open with list of the `*` file class.
        (format!(r"Software\Classes\*\OpenWithList\{exe_name}"), "", String::new()),
    ]
}

/// Ducky under Open with (`register_windows_open_with`). Blocking. True when it is in place.
/// The Context-menu "Open with UEFN Ducky" verb stays Setup's (`UEFN-Ducky.iss`).
pub fn register_open_with(installed: &Installed, reg: &dyn Hkcu) -> bool {
    match installed.target() {
        Target::Windows(stub) => write_values(reg, &open_with_values(stub)),
        // The old app registered nothing here: Linux file managers read the menu entry
        // (`register_link`), macOS the bundle's Info.plist.
        Target::Linux { .. } | Target::Mac(_) => true,
    }
}

/// `xdg-mime default uefn-ducky.desktop x-scheme-handler/uefn-ducky`, not waited on
/// (`register_linux_url_handler` gave it 10 s and went on either way).
fn set_default_handler() {
    let mut mime = std::process::Command::new("xdg-mime");
    mime.args(["default", "uefn-ducky.desktop", SCHEME_MIME]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    if std::env::var_os("APPIMAGE").is_some() {
        // `_clean_env`: the AppImage's own libraries would break xdg-mime's programs.
        for name in ["LD_LIBRARY_PATH", "PYTHONHOME", "PYTHONPATH", "GDK_PIXBUF_MODULE_FILE"] {
            mime.env_remove(name);
        }
    }
    if let Ok(mut child) = mime.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

/// Start at sign-in on or off (`autostart.apply`). Blocking. True when the system now matches.
pub fn apply_sign_in(installed: &Installed, on: bool, reg: &dyn Hkcu, places: Option<&Places>) -> bool {
    match installed.target() {
        Target::Windows(stub) => apply_run(reg, stub, on),
        Target::Linux { exec, .. } => places.is_some_and(|at| put_file(&at.linux_autostart(), on.then(|| linux_autostart_text(exec).into_bytes()).as_deref())),
        Target::Mac(bundle) => places.is_some_and(|at| put_file(&at.mac_agent(), on.then(|| mac_agent_plist(bundle).into_bytes()).as_deref())),
    }
}

/// The `uefn-ducky://` link names this install (`register_windows_url_protocol`,
/// `register_linux_url_handler`). Blocking. True when it is in place.
pub fn register_link(installed: &Installed, reg: &dyn Hkcu, places: Option<&Places>) -> bool {
    link(installed, reg, places, set_default_handler)
}

/// [`register_link`] with the Linux default-handler step given (tests leave the PC's own alone).
fn link(installed: &Installed, reg: &dyn Hkcu, places: Option<&Places>, set_default: fn()) -> bool {
    match installed.target() {
        Target::Windows(stub) => register_url_protocol(reg, stub),
        Target::Linux { .. } if PACKAGED_DESKTOP_FILES.iter().any(|file| Path::new(file).is_file()) => true,
        Target::Linux { exec, .. } => {
            let placed = places.is_some_and(|at| put_file(&at.linux_menu_entry(), Some(linux_menu_text(exec).as_bytes())));
            if placed {
                set_default();
            }
            placed
        }
        // The bundle's Info.plist declares its URL schemes; Launch Services reads them.
        Target::Mac(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, HashMap};

    /// A Run key that records every read.
    #[derive(Default)]
    struct MockRegistry {
        values: HashMap<String, String>,
        reads: RefCell<Vec<String>>,
    }

    impl RunKey for MockRegistry {
        fn read(&self, name: &str) -> Option<String> {
            self.reads.borrow_mut().push(name.into());
            self.values.get(name).cloned()
        }
    }

    /// HKCU in memory; every write and removal is logged.
    #[derive(Default)]
    struct FakeHkcu {
        values: RefCell<BTreeMap<(String, String), String>>,
        log: RefCell<Vec<String>>,
    }

    impl FakeHkcu {
        fn value(&self, key: &str, name: &str) -> Option<String> {
            self.values.borrow().get(&(key.to_string(), name.to_string())).cloned()
        }
        fn put(&self, key: &str, name: &str, data: &str) {
            self.values.borrow_mut().insert((key.into(), name.into()), data.into());
        }
    }

    impl Hkcu for FakeHkcu {
        fn get(&self, key: &str, name: &str) -> Option<String> {
            self.value(key, name)
        }
        fn set(&self, key: &str, name: &str, data: &str) -> bool {
            self.log.borrow_mut().push(format!("set {key} {name}"));
            self.put(key, name, data);
            true
        }
        fn remove(&self, key: &str, name: &str) -> bool {
            self.log.borrow_mut().push(format!("remove {key} {name}"));
            self.values.borrow_mut().remove(&(key.to_string(), name.to_string()));
            true
        }
    }

    /// A fresh folder for one test, removed when it goes out of scope.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let root = std::env::temp_dir().join(format!("ducky-autostart-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            Scratch(root)
        }
        fn file(&self, rel: &str, data: &[u8]) -> PathBuf {
            // Part by part: the registry holds the OS's own separators.
            let path = rel.split('/').fold(self.0.clone(), |path, part| path.join(part));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, data).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    fn on_windows(sandbox: Option<&str>, location: Option<&Path>) -> Option<Installed> {
        Installed::find(&Host { os: "windows", sandbox, install_location: location, ..Host::default() })
    }

    /// The install in `Programs\UEFN Ducky` under `scratch`.
    fn windows_install(scratch: &Scratch) -> (PathBuf, Installed) {
        let stub = scratch.file("Programs/UEFN Ducky/UEFN-Ducky.exe", b"MZ");
        let folder = stub.parent().unwrap().to_path_buf();
        let installed = on_windows(None, Some(folder.as_path())).unwrap();
        (stub, installed)
    }

    #[test]
    fn background_starts_hidden_to_tray() {
        let p = plan(&args(&["Ducky-Launcher.exe", "--background", "C:/a.verse"]), None);
        assert!(p.background && !p.show_window && !p.show_splash && p.start_backend && p.show_tray);
        assert_eq!(p.argv, args(&["Ducky-Launcher.exe", "C:/a.verse"]));
        assert_eq!(p.backend_env, vec![(START_HIDDEN_ENV.to_string(), "1".to_string())]);
    }

    #[test]
    fn normal_start_shows_window() {
        let p = plan(&args(&["Ducky-Launcher.exe", "C:/a.verse"]), None);
        assert!(!p.background && p.show_window && p.show_splash && p.start_backend && p.show_tray);
        assert!(p.backend_env.is_empty());
        // argv[0] named --background is not the flag.
        assert!(!plan(&args(&["--background"]), None).background);
    }

    #[test]
    fn hidden_env_from_python_front_counts() {
        assert!(plan(&args(&["x"]), Some("1")).background);
        assert!(!plan(&args(&["x"]), Some("0")).background);
    }

    #[test]
    fn take_flag_matches_python() {
        let mut a = args(&["UEFN-Ducky.exe", "--background", "C:/a.verse", "--background"]);
        assert!(take_background_flag(&mut a));
        assert_eq!(a, args(&["UEFN-Ducky.exe", "C:/a.verse"]));
        assert!(!take_background_flag(&mut a));
    }

    #[test]
    fn the_launcher_only_reads_the_run_key() {
        let mut reg = MockRegistry::default();
        reg.values.insert(VALUE_NAME.into(), r#""C:\Apps\UEFN-Ducky.exe" --background"#.into());
        let p = plan(&args(&["Ducky-Launcher.exe", "--background"]), None);
        assert!(p.background);
        assert!(enabled(&reg));
        assert!(!enabled(&MockRegistry::default()));
        assert_eq!(reg.reads.borrow().as_slice(), [VALUE_NAME.to_string()]);
    }

    #[test]
    fn parses_reg_query_output() {
        let out = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Run\r\n    UEFN Ducky    REG_SZ    \"C:\\Apps\\UEFN-Ducky.exe\" --background\r\n\r\n";
        assert_eq!(parse_reg_query(out, VALUE_NAME).as_deref(), Some(r#""C:\Apps\UEFN-Ducky.exe" --background"#));
        assert_eq!(parse_reg_query(out, "Other"), None);
    }

    #[test]
    fn on_writes_the_background_command() {
        let scratch = Scratch::new("on");
        let (stub, installed) = windows_install(&scratch);
        let reg = FakeHkcu::default();
        assert!(apply_sign_in(&installed, true, &reg, None));
        assert_eq!(reg.value(RUN_KEY, VALUE_NAME), Some(format!("\"{}\" --background", stub.display())));
        // Already right: nothing is written again.
        assert!(apply_sign_in(&installed, true, &reg, None));
        assert_eq!(reg.log.borrow().len(), 1);
    }

    #[test]
    fn off_removes_it_and_is_quiet_when_already_gone() {
        let scratch = Scratch::new("off");
        let (_stub, installed) = windows_install(&scratch);
        let reg = FakeHkcu::default();
        assert!(apply_sign_in(&installed, true, &reg, None));
        assert!(apply_sign_in(&installed, false, &reg, None));
        assert_eq!(reg.value(RUN_KEY, VALUE_NAME), None);
        let writes = reg.log.borrow().len();
        assert!(apply_sign_in(&installed, false, &reg, None));
        assert_eq!(reg.log.borrow().len(), writes, "removed a value that was already gone");
    }

    #[test]
    fn a_moved_or_launcher_entry_heals_to_the_stub() {
        let scratch = Scratch::new("heal");
        let (stub, installed) = windows_install(&scratch);
        let launcher = scratch.file("Programs/UEFN Ducky/Ducky-Launcher.exe", b"MZ");
        let reg = FakeHkcu::default();
        for old in [r#""C:\old\UEFN-Ducky.exe" --background"#.to_string(), command_for(&launcher)] {
            reg.put(RUN_KEY, VALUE_NAME, &old);
            assert!(apply_sign_in(&installed, true, &reg, None));
            assert_eq!(reg.value(RUN_KEY, VALUE_NAME), Some(command_for(&stub)));
        }
    }

    #[test]
    fn a_test_copy_never_gets_to_write() {
        let scratch = Scratch::new("copy");
        let stub = scratch.file("Programs/UEFN Ducky/UEFN-Ducky.exe", b"MZ");
        let folder = stub.parent().unwrap().to_path_buf();
        assert!(on_windows(None, Some(folder.as_path())).is_some());
        assert_eq!(on_windows(Some("C:/box"), Some(folder.as_path())), None, "DUCKY_SANDBOX");
        assert!(on_windows(Some("  "), Some(folder.as_path())).is_some(), "a blank DUCKY_SANDBOX is unset");
        // `install::info` names no folder for a copy outside the install.
        assert_eq!(on_windows(None, None), None);
        // An install folder whose starter EXE is gone.
        let gone = scratch.0.join("gone");
        assert_eq!(on_windows(None, Some(gone.as_path())), None);
        assert_eq!(Installed::find(&Host { os: "linux", install_kind: Some("source"), ..Host::default() }), None);
        assert_eq!(Installed::find(&Host { os: "linux", install_kind: Some("flatpak"), ..Host::default() }), None);
        assert_eq!(Installed::find(&Host { os: "macos", install_kind: Some("source"), exe: Some(Path::new("/src/target/Ducky-Backend")), ..Host::default() }), None);
        assert_eq!(Installed::find(&Host { os: "freebsd", ..Host::default() }), None);
    }

    #[test]
    fn the_link_names_the_launcher_only_when_it_is_whole() {
        let scratch = Scratch::new("link");
        let (stub, installed) = windows_install(&scratch);
        let reg = FakeHkcu::default();
        assert!(register_link(&installed, &reg, None));
        assert_eq!(reg.value(URL_KEY, ""), Some("URL:UEFN Ducky".into()));
        assert_eq!(reg.value(URL_KEY, "URL Protocol"), Some(String::new()));
        assert_eq!(reg.value(&format!(r"{URL_KEY}\DefaultIcon"), ""), Some(stub.display().to_string()));
        let command = format!(r"{URL_KEY}\shell\open\command");
        assert_eq!(reg.value(&command, ""), Some(format!("\"{}\" \"%1\"", stub.display())));
        // Nothing changed: nothing written.
        assert!(register_link(&installed, &reg, None));
        assert_eq!(reg.log.borrow().len(), 4);
        // A zero-filled launcher is no program; a whole one is what the link starts.
        let launcher = scratch.file("Programs/UEFN Ducky/Ducky-Launcher.exe", &[0u8; 64]);
        assert_eq!(start_exe(&stub), stub);
        std::fs::write(&launcher, b"MZ").unwrap();
        assert!(register_link(&installed, &reg, None));
        assert_eq!(reg.value(&command, ""), Some(format!("\"{}\" \"%1\"", launcher.display())));
        // The sign-in start stays on the stub.
        assert!(apply_sign_in(&installed, true, &reg, None));
        assert_eq!(reg.value(RUN_KEY, VALUE_NAME), Some(command_for(&stub)));
    }

    #[test]
    fn linux_toggle_writes_and_removes_the_xdg_entry() {
        let scratch = Scratch::new("linux");
        let image = scratch.file("Apps/UEFN Ducky.AppImage", b"\x7fELF");
        let installed = Installed::find(&Host { os: "linux", install_kind: Some("appimage"), appimage: Some(image.as_path()), ..Host::default() }).unwrap();
        let places = Places { home: scratch.0.join("home"), config_home: None, data_home: None };
        let entry = scratch.0.join("home/.config/autostart/uefn-ducky.desktop");
        assert_eq!(places.linux_autostart(), entry);
        assert!(apply_sign_in(&installed, true, &NoRegistry, Some(&places)));
        let text = std::fs::read_to_string(&entry).unwrap();
        assert!(text.contains(&format!("Exec={} --background\n", desktop_exec_quote(&image.to_string_lossy()))), "{text}");
        assert!(text.contains("X-GNOME-Autostart-enabled=true\n"));
        assert!(apply_sign_in(&installed, false, &NoRegistry, Some(&places)));
        assert!(!entry.exists());
        assert!(apply_sign_in(&installed, false, &NoRegistry, Some(&places)), "already off");
        // No home: nothing to write into.
        assert!(!apply_sign_in(&installed, true, &NoRegistry, None));
    }

    #[test]
    fn linux_package_and_xdg_homes() {
        let scratch = Scratch::new("linux-pkg");
        let installed = Installed::find(&Host { os: "linux", install_kind: Some("deb"), ..Host::default() }).unwrap();
        assert_eq!(installed.target(), &Target::Linux { exec: LINUX_COMMAND.into(), packaged: true });
        let places = Places { home: scratch.0.join("home"), config_home: Some(scratch.0.join("cfg")), data_home: Some(scratch.0.join("data")) };
        assert!(apply_sign_in(&installed, true, &NoRegistry, Some(&places)));
        let text = std::fs::read_to_string(scratch.0.join("cfg/autostart/uefn-ducky.desktop")).unwrap();
        assert!(text.contains("Exec=uefn-ducky --background\n"), "{text}");
        assert_eq!(places.linux_menu_entry(), scratch.0.join("data/applications/uefn-ducky.desktop"));
        // A missing AppImage is no install.
        let gone = scratch.0.join("gone.AppImage");
        assert_eq!(Installed::find(&Host { os: "linux", install_kind: Some("appimage"), appimage: Some(gone.as_path()), ..Host::default() }), None);
    }

    #[test]
    fn linux_link_writes_the_menu_entry() {
        let scratch = Scratch::new("linux-link");
        let image = scratch.file("Apps/Ducky.AppImage", b"\x7fELF");
        let installed = Installed::find(&Host { os: "linux", install_kind: Some("appimage"), appimage: Some(image.as_path()), ..Host::default() }).unwrap();
        let places = Places { home: scratch.0.join("home"), config_home: None, data_home: None };
        if PACKAGED_DESKTOP_FILES.iter().any(|file| Path::new(file).is_file()) {
            return; // this machine has the package's entry, which wins
        }
        assert!(link(&installed, &NoRegistry, Some(&places), || {}));
        let text = std::fs::read_to_string(scratch.0.join("home/.local/share/applications/uefn-ducky.desktop")).unwrap();
        assert!(text.contains(&format!("Exec={} %U\n", desktop_exec_quote(&image.to_string_lossy()))) && text.contains("MimeType=x-scheme-handler/uefn-ducky;\n"), "{text}");
    }

    #[test]
    fn mac_agent_starts_the_bundle_hidden() {
        let exe = Path::new("/Applications/UEFN Ducky.app/Contents/MacOS/Ducky-Backend");
        let installed = Installed::find(&Host { os: "macos", install_kind: Some("app"), exe: Some(exe), ..Host::default() }).unwrap();
        assert_eq!(installed.target(), &Target::Mac(PathBuf::from("/Applications/UEFN Ducky.app")));
        let plist = mac_agent_plist(Path::new("/Applications/A&B.app"));
        assert!(plist.contains("<string>online.uefnducky.Ducky</string>") && plist.contains("<string>/Applications/A&amp;B.app</string>"));
        assert!(plist.contains("<string>--background</string>") && plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert_eq!(bundle_of(Path::new("/Users/me/src/target/Ducky-Backend")), None);
        let scratch = Scratch::new("mac");
        let places = Places { home: scratch.0.clone(), config_home: None, data_home: None };
        assert!(apply_sign_in(&installed, true, &NoRegistry, Some(&places)));
        assert!(places.mac_agent().is_file() && places.mac_agent().ends_with("Library/LaunchAgents/online.uefnducky.Ducky.plist"));
        assert!(apply_sign_in(&installed, false, &NoRegistry, Some(&places)) && !places.mac_agent().exists());
    }

    #[test]
    fn exec_quoting_matches_python() {
        assert_eq!(desktop_exec_quote("/opt/ducky"), "/opt/ducky");
        assert_eq!(desktop_exec_quote("/home/a b/Ducky.AppImage"), "\"/home/a b/Ducky.AppImage\"");
        assert_eq!(desktop_exec_quote("/x/$y\"z"), "\"/x/\\$y\\\"z\"");
        assert_eq!(desktop_exec_quote(""), "\"\"");
    }

    #[test]
    fn open_with_offers_ducky_under_the_old_names() {
        let scratch = Scratch::new("open-with");
        let (stub, installed) = windows_install(&scratch);
        let reg = FakeHkcu::default();
        // Another program's entry in the same list, and its own default for .verse.
        let other = r"Software\Classes\*\OpenWithList\Code.exe";
        reg.put(other, "", "");
        reg.put(r"Software\Classes\.verse", "", "VSCode.verse");
        assert!(register_open_with(&installed, &reg));
        let app = r"Software\Classes\Applications\UEFN-Ducky.exe";
        assert_eq!(reg.value(app, "FriendlyAppName"), Some("UEFN Ducky".into()));
        assert_eq!(reg.value(&format!(r"{app}\DefaultIcon"), ""), Some(stub.display().to_string()));
        assert_eq!(reg.value(&format!(r"{app}\SupportedTypes"), ".*"), Some(String::new()));
        assert_eq!(reg.value(&format!(r"{app}\shell\open\command"), ""), Some(format!("\"{}\" \"%1\"", stub.display())));
        assert_eq!(reg.value(r"Software\Classes\*\OpenWithList\UEFN-Ducky.exe", ""), Some(String::new()));
        // Only offered: the other program's entries are untouched, nothing was removed.
        assert_eq!(reg.value(other, ""), Some(String::new()));
        assert_eq!(reg.value(r"Software\Classes\.verse", ""), Some("VSCode.verse".into()));
        assert!(reg.log.borrow().iter().all(|entry| entry.starts_with("set ")));
        assert_eq!(reg.log.borrow().len(), 5);
        // A second start writes nothing.
        assert!(register_open_with(&installed, &reg));
        assert_eq!(reg.log.borrow().len(), 5);
        // A whole launcher next to the stub is what the command starts; the key keeps the stub's name.
        let launcher = scratch.file("Programs/UEFN Ducky/Ducky-Launcher.exe", b"MZ");
        assert!(register_open_with(&installed, &reg));
        assert_eq!(reg.value(&format!(r"{app}\shell\open\command"), ""), Some(format!("\"{}\" \"%1\"", launcher.display())));
        assert_eq!(reg.log.borrow().len(), 6);
    }

    #[test]
    fn open_with_writes_nothing_off_windows() {
        let reg = FakeHkcu::default();
        let deb = Installed::find(&Host { os: "linux", install_kind: Some("deb"), ..Host::default() }).unwrap();
        let mac = Installed::find(&Host { os: "macos", install_kind: Some("app"), exe: Some(Path::new("/Applications/UEFN Ducky.app/Contents/MacOS/Ducky-Backend")), ..Host::default() }).unwrap();
        assert!(register_open_with(&deb, &reg) && register_open_with(&mac, &reg));
        assert!(reg.log.borrow().is_empty());
    }

    #[test]
    fn the_null_registry_takes_nothing() {
        assert!(NoRegistry.get(RUN_KEY, VALUE_NAME).is_none() && !NoRegistry.set(RUN_KEY, VALUE_NAME, "x") && !NoRegistry.remove(RUN_KEY, VALUE_NAME));
    }
}
