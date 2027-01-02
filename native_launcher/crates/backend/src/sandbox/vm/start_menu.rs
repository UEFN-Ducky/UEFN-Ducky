//! Ducky's Linux machines never show in the Start menu or in Windows Terminal. Whoever registers
//! a distro (`podman machine init`, `wsl --import`, `--import-in-place`), WSL 3 makes a Start menu
//! link and a Terminal entry for it at the end of the registration, and keeps their paths in the
//! distro's registry key. A click on one lands in a root shell of Ducky's machine, so both go.
//! WSL makes them once: not again at a start or `--set-default`, and `--unregister` doesn't mind
//! that they are gone. The registry values stay as WSL wrote them.
//!
//! WSLg also makes `Start Menu\Programs\<distro>` for the links of a distro's window programs, and
//! leaves it when the distro is unregistered. It makes it again each time its window link connects
//! to a started distro, so a living machine's folder comes back until Ducky's next start: it is
//! empty, and Windows doesn't show empty folders.
#![allow(clippy::disallowed_methods)] // small files, on a blocking thread or the watch's own

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

/// Ducky's own distros start with this: never the person's Ubuntu, docker-desktop or
/// `podman-machine-default`.
const OURS: &str = "podman-uefn-ducky-";
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// A link has 2 KB, a Terminal entry less than 1.
const MOST_BYTES: u64 = 64 * 1024;

/// One distro WSL has registered (`HKCU\...\Lxss\{id}`).
#[derive(Clone, Debug, Default)]
pub struct Registered {
    /// With its braces, as in the key.
    pub id: String,
    pub name: String,
    pub base: Option<PathBuf>,
    pub shortcut: Option<PathBuf>,
    pub terminal: Option<PathBuf>,
}

/// Every WSL distro of this user. None: the list could not be read to its end.
#[cfg(windows)]
pub fn registered() -> Option<Vec<Registered>> {
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_SZ};
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Lxss");
    let mut lxss: HKEY = std::ptr::null_mut();
    // SAFETY: `key` ends in NUL and `lxss` takes the one handle, closed below.
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_READ, &mut lxss) } != 0 {
        return None;
    }
    let text = |sub: &[u16], value: &str| -> Option<String> {
        let value = wide(value);
        let (mut buf, mut bytes) = (vec![0u16; 1024], 2048u32);
        // SAFETY: `sub` and `value` end in NUL; `buf` holds `bytes` bytes.
        let status = unsafe { RegGetValueW(lxss, sub.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut bytes) };
        (status == 0).then(|| String::from_utf16_lossy(&buf[..(bytes as usize / 2).min(buf.len())]).trim_end_matches('\0').to_string())
    };
    let mut all = Vec::new();
    let mut whole = false;
    for index in 0.. {
        let (mut id, mut len) = ([0u16; 256], 256u32);
        // SAFETY: `id` holds `len` characters; the other outputs are not asked for.
        let status = unsafe { RegEnumKeyExW(lxss, index, id.as_mut_ptr(), &mut len, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
        match status {
            0 => {}
            234 => continue, // ERROR_MORE_DATA: not a distro id
            _ => {
                whole = status == 259; // ERROR_NO_MORE_ITEMS
                break;
            }
        }
        let sub: Vec<u16> = id[..len as usize].iter().copied().chain([0]).collect();
        let path = |value: &str| text(&sub, value).map(PathBuf::from);
        all.push(Registered {
            id: String::from_utf16_lossy(&id[..len as usize]),
            name: text(&sub, "DistributionName").unwrap_or_default(),
            base: path("BasePath"),
            shortcut: path("ShortcutPath"),
            terminal: path("TerminalProfilePath"),
        });
    }
    // SAFETY: the handle opened above, closed once.
    unsafe { RegCloseKey(lxss) };
    whole.then_some(all)
}

#[cfg(not(windows))]
pub fn registered() -> Option<Vec<Registered>> {
    None
}

/// The two files of the distro `name` go, when it is Ducky's. Nothing there is fine.
pub fn hide(name: &str) {
    if name.starts_with(OURS) {
        registered().unwrap_or_default().iter().filter(|distro| distro.name.eq_ignore_ascii_case(name)).for_each(hide_one);
    }
}

/// While this lives, [`hide`] runs once a second, and once more when it is dropped: a
/// `machine init` registers its distro early and then works for minutes. The machine's empty
/// folder goes at the end.
#[must_use]
pub struct Watch(#[allow(dead_code)] mpsc::Sender<()>); // its drop ends the thread

pub fn watch(name: &str) -> Watch {
    let (alive, ended) = mpsc::channel();
    let name = name.to_string();
    if cfg!(windows) {
        std::thread::spawn(move || loop {
            let on = matches!(ended.recv_timeout(LOOK_EVERY), Err(mpsc::RecvTimeoutError::Timeout));
            hide(&name);
            if !on {
                if let Some(programs) = programs() {
                    remove_folder(&programs.join(&name));
                }
                return;
            }
        });
    }
    Watch(alive)
}

/// Once when Ducky starts, on its own thread: what an earlier Ducky left of this Ducky's machines,
/// and the entries of machines that are gone. Another Ducky's living machine is left to it. Reads
/// files and the registry only: starts neither WSL nor a machine.
pub fn tidy_soon() {
    if cfg!(windows) {
        std::thread::spawn(|| {
            let named = |data: PathBuf| std::fs::read_to_string(data.join("machine-name")).ok();
            // The shared machine, the chats' own ones and the cluster's.
            let machines = super::engine::kept_machines().into_iter().map(|machine| super::engine::windows_data(&super::engine::Paths::of(&machine)));
            let own: Vec<String> = machines.chain([super::cluster::data_dir()]).filter_map(named).map(|name| format!("podman-{}", name.trim())).collect();
            for distro in registered().unwrap_or_default() {
                if own.iter().any(|own| is_of(&distro.name, own)) {
                    hide_one(&distro);
                }
            }
            let under = |var: &str, rest: &str| std::env::var_os(var).map(|at| Path::new(&at).join(rest));
            let folders = [under("APPDATA", r"Microsoft\Windows\Start Menu"), under("LOCALAPPDATA", r"Microsoft\Windows Terminal\Fragments\Microsoft.WSL")];
            clear_dead(folders.into_iter().flatten(), registered);
            if let Some(programs) = programs() {
                clear_folders(&programs, &own, registered);
            }
        });
    }
}

/// Where the Start menu's folders are. A test copy has an `APPDATA` of its own.
fn programs() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|at| Path::new(&at).join(r"Microsoft\Windows\Start Menu\Programs"))
}

/// Whether `distro` is the machine `own` or one made from it (`-copy`, `-old`, `-fresh`).
fn is_of(distro: &str, own: &str) -> bool {
    distro.starts_with(OURS) && own.len() > OURS.len() && distro.strip_prefix(own).is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

fn hide_one(distro: &Registered) {
    if !distro.name.starts_with(OURS) {
        return;
    }
    for file in [&distro.shortcut, &distro.terminal].into_iter().flatten() {
        if points_at(file).is_some_and(|id| id.eq_ignore_ascii_case(&distro.id)) {
            remove(file);
        }
    }
}

/// Ducky's entries in `folders` whose distro is no longer registered go.
fn clear_dead(folders: impl Iterator<Item = PathBuf>, registered: impl FnOnce() -> Option<Vec<Registered>>) {
    let entries = folders.flat_map(|folder| std::fs::read_dir(folder).into_iter().flatten().flatten());
    let found: Vec<(PathBuf, String)> = entries.filter_map(|entry| points_at(&entry.path()).map(|id| (entry.path(), id))).collect();
    if found.is_empty() {
        return;
    }
    // Read after the files: WSL writes the key first, so a machine made right now is in it.
    let Some(alive) = registered() else { return };
    for (file, id) in found {
        if !alive.iter().any(|distro| distro.id.eq_ignore_ascii_case(&id)) {
            remove(&file);
        }
    }
}

/// The empty folders in `programs` of machines that are gone go, and those of this Ducky's `own`.
fn clear_folders(programs: &Path, own: &[String], registered: impl FnOnce() -> Option<Vec<Registered>>) {
    let entries = std::fs::read_dir(programs).into_iter().flatten().flatten();
    let found: Vec<String> = entries.filter_map(|entry| entry.file_name().into_string().ok()).filter(|name| name.starts_with(OURS)).collect();
    if found.is_empty() {
        return;
    }
    // Read after the folders, as in `clear_dead`.
    let Some(alive) = registered() else { return };
    for name in found {
        if own.iter().any(|own| is_of(&name, own)) || !alive.iter().any(|distro| distro.name.eq_ignore_ascii_case(&name)) {
            remove_folder(&programs.join(name));
        }
    }
}

/// The folder of one of Ducky's machines goes when it is empty. One with something in it stays,
/// and so does a link to somewhere else.
fn remove_folder(folder: &Path) {
    let ours = folder.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with(OURS));
    if !ours || !std::fs::symlink_metadata(folder).is_ok_and(|about| about.is_dir()) {
        return;
    }
    match std::fs::remove_dir(folder) {
        Err(error) if !matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty) => {
            tracing::warn!(target: "sandbox_vm", %error, folder = %folder.display(), "the empty Start menu folder of Ducky's Linux machine stays")
        }
        _ => {}
    }
}

fn remove(file: &Path) {
    match std::fs::remove_file(file) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => tracing::warn!(target: "sandbox_vm", %error, file = %file.display(), "an entry of Ducky's Linux machine stays"),
        _ => {}
    }
}

/// The distro id (`{...}`) in `file` when it is one of the two kinds WSL makes and is named after
/// one of Ducky's machines. None for everything else: such a file is never touched.
fn points_at(file: &Path) -> Option<String> {
    let folder = |up: usize| file.ancestors().nth(up)?.file_name()?.to_str();
    let kind = file.extension()?.to_str()?;
    let link = kind.eq_ignore_ascii_case("lnk") && folder(1)? == "Start Menu" && file.file_name()?.to_str()?.starts_with(OURS);
    let entry = kind.eq_ignore_ascii_case("json") && folder(1)? == "Microsoft.WSL" && folder(2)? == "Fragments";
    if !(link || entry) || std::fs::metadata(file).ok()?.len() > MOST_BYTES {
        return None;
    }
    let bytes = std::fs::read(file).ok()?;
    if link {
        // The link's arguments are UTF-16, at an odd or an even place: without its zeros it reads as text.
        let text: Vec<u8> = bytes.into_iter().filter(|byte| *byte != 0).collect();
        return id_in(&String::from_utf8_lossy(&text));
    }
    let said: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let named: Vec<&serde_json::Value> = said["profiles"].as_array()?.iter().filter(|profile| profile["name"].is_string()).collect();
    match named[..] {
        [one] if one["name"].as_str()?.starts_with(OURS) => id_in(one["commandline"].as_str()?),
        _ => None,
    }
}

/// The id behind `--distribution-id` in a command line.
fn id_in(line: &str) -> Option<String> {
    let rest = line.split_once("--distribution-id")?.1.trim_start();
    let id = &rest[..=rest.find('}')?];
    (id.len() == 38 && id.starts_with('{')).then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: &str = "{e78bf5e4-62ad-45b5-b8c8-c5c7158ac88f}";
    const OTHER: &str = "{a4b2eeb9-924f-4fc9-a593-02a4f71050bf}";

    /// A Start menu and a Terminal folder of the test's own.
    struct Pc(PathBuf);
    impl Drop for Pc {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    impl Pc {
        fn new() -> Pc {
            let pc = Pc(std::env::temp_dir().join(format!("ducky-start-menu-{}", crate::api::uuid4())));
            pc.folders().iter().for_each(|folder| std::fs::create_dir_all(folder).unwrap());
            pc
        }
        fn folders(&self) -> [PathBuf; 2] {
            [self.0.join("Start Menu"), self.0.join("Fragments").join("Microsoft.WSL")]
        }
        /// As WSL 3.0.5 writes it: binary, the arguments in UTF-16.
        fn link(&self, name: &str, id: &str) -> PathBuf {
            let file = self.folders()[0].join(format!("{name}.lnk"));
            let args: Vec<u8> = format!(r"..\Program Files\WSL\wsl.exe?--distribution-id {id} --cd ~").encode_utf16().flat_map(u16::to_le_bytes).collect();
            std::fs::write(&file, [&b"L\0\0\0\x01\x14\x02\0\xc0\xee\x0eC:\\wsl.exe\0"[..], &args, b"\xa0\x99"].concat()).unwrap();
            file
        }
        fn entry(&self, name: &str, id: &str) -> PathBuf {
            let file = self.folders()[1].join(format!("{}.json", crate::api::uuid4()));
            let profile = serde_json::json!({"name": name, "commandline": format!(r"C:\WINDOWS\system32\wsl.exe --distribution-id {id}")});
            std::fs::write(&file, serde_json::json!({"profiles": [{"hidden": true, "updates": "{1}"}, profile]}).to_string()).unwrap();
            file
        }
    }

    fn distro(name: &str, id: &str, shortcut: &Path, terminal: &Path) -> Registered {
        Registered { id: id.into(), name: name.into(), base: None, shortcut: Some(shortcut.into()), terminal: Some(terminal.into()) }
    }

    #[test]
    fn a_machines_own_link_and_terminal_entry_go() {
        let pc = Pc::new();
        // A moved disk keeps the link WSL made for the copy.
        for link_name in ["podman-uefn-ducky-1a2b3c4d", "podman-uefn-ducky-1a2b3c4d-copy"] {
            let (link, entry) = (pc.link(link_name, OWN), pc.entry(link_name, OWN));
            let machine = distro("podman-uefn-ducky-1a2b3c4d", OWN, &link, &entry);
            hide_one(&machine);
            assert!(!link.exists() && !entry.exists());
            hide_one(&machine); // nothing there: no error
        }
        hide_one(&Registered { id: OWN.into(), name: "podman-uefn-ducky-1a2b3c4d".into(), ..Registered::default() });
    }

    #[test]
    fn what_is_not_that_machines_stays() {
        let pc = Pc::new();
        for name in ["Ubuntu", "docker-desktop", "podman-machine-default"] {
            let (link, entry) = (pc.link(name, OWN), pc.entry(name, OWN));
            hide_one(&distro(name, OWN, &link, &entry));
            // Not even when a machine of Ducky's names the file as its own.
            hide_one(&distro("podman-uefn-ducky-1a2b3c4d", OWN, &link, &entry));
            assert!(link.exists() && entry.exists(), "{name}");
        }
        // The name fits, the id is another's.
        let (link, entry) = (pc.link("podman-uefn-ducky-1a2b3c4d", OTHER), pc.entry("podman-uefn-ducky-1a2b3c4d", OTHER));
        hide_one(&distro("podman-uefn-ducky-1a2b3c4d", OWN, &link, &entry));
        assert!(link.exists() && entry.exists());
        // Outside the two folders nothing goes, whatever the registry says.
        let kept = pc.0.join("podman-uefn-ducky-1a2b3c4d.lnk");
        std::fs::copy(&link, &kept).unwrap();
        hide_one(&distro("podman-uefn-ducky-1a2b3c4d", OTHER, &kept, &kept));
        assert!(kept.exists());
    }

    #[test]
    fn entries_of_machines_that_are_gone_go() {
        let pc = Pc::new();
        let dead = [pc.link("podman-uefn-ducky-15d854e7", OWN), pc.entry("podman-uefn-ducky-15d854e7", OWN)];
        // Another Ducky's living machine hides its own; the person's distro is nobody's business.
        let alive = [pc.link("podman-uefn-ducky-76cfd2c9", OTHER), pc.entry("podman-uefn-ducky-76cfd2c9", &OTHER.to_uppercase()), pc.link("Ubuntu", OWN), pc.entry("Ubuntu", OWN)];
        let broken = pc.folders()[1].join("broken.json");
        std::fs::write(&broken, "podman-uefn-ducky-1 {").unwrap();
        // A list that could not be read proves nothing gone.
        clear_dead(pc.folders().into_iter(), || None);
        assert!(dead.iter().all(|file| file.exists()));
        clear_dead(pc.folders().into_iter(), || Some(vec![Registered { id: OTHER.into(), ..Registered::default() }]));
        assert!(!dead.iter().any(|file| file.exists()));
        assert!(alive.iter().all(|file| file.exists()) && broken.exists());
        clear_dead([pc.0.join("not there")].into_iter(), || panic!("nothing found, nothing asked"));
    }

    #[test]
    fn only_empty_folders_of_dead_and_own_machines_go() {
        let pc = Pc::new();
        let programs = pc.folders()[0].join("Programs");
        let folder = |name: &str| {
            let at = programs.join(name);
            std::fs::create_dir_all(&at).unwrap();
            at
        };
        let go = ["podman-uefn-ducky-15d854e7", "podman-uefn-ducky-15d854e7-k8s", "podman-uefn-ducky-1a2b3c4d", "podman-uefn-ducky-1a2b3c4d-copy"].map(folder);
        let stay = ["podman-uefn-ducky-76cfd2c9", "podman-uefn-ducky-0f0f0f0f", "Ubuntu", "docker-desktop", "podman-machine-default", "podman-dk8s1213b"].map(folder);
        let link = stay[1].join("xterm.lnk");
        std::fs::write(&link, "L").unwrap();
        let own = ["podman-uefn-ducky-1a2b3c4d".to_string()];
        let named = |name: &str| Registered { name: name.into(), ..Registered::default() };
        // A list that could not be read proves nothing gone.
        clear_folders(&programs, &own, || None);
        assert!(go.iter().chain(&stay).all(|folder| folder.exists()));
        // Another Ducky's living machine keeps its folder, this Ducky's living one doesn't.
        clear_folders(&programs, &own, || Some(vec![named("Podman-uefn-ducky-76cfd2c9"), named("podman-uefn-ducky-1a2b3c4d")]));
        assert!(!go.iter().any(|folder| folder.exists()));
        assert!(stay.iter().all(|folder| folder.exists()) && link.exists());
        // The end of a watch: nothing there is fine, something inside stays.
        [&go[2], &stay[1], &stay[2]].into_iter().for_each(|folder| remove_folder(folder));
        assert!(link.exists() && stay[2].exists());
        clear_folders(&pc.0.join("not there"), &own, || panic!("nothing found, nothing asked"));
    }

    /// A junction needs no rights, unlike a symbolic link.
    #[cfg(windows)]
    #[test]
    fn a_folder_that_leads_elsewhere_stays() {
        let pc = Pc::new();
        let (target, programs) = (pc.0.join("elsewhere"), pc.folders()[0].join("Programs"));
        [&target, &programs].into_iter().for_each(|folder| std::fs::create_dir_all(folder).unwrap());
        let link = programs.join("podman-uefn-ducky-15d854e7");
        let made = std::process::Command::new("cmd").args(["/d", "/c", "mklink", "/J"]).args([&link, &target]).output().unwrap();
        assert!(made.status.success(), "{made:?}");
        clear_folders(&programs, &[], || Some(Vec::new()));
        assert!(std::fs::symlink_metadata(&link).is_ok() && target.exists());
    }

    #[test]
    fn this_duckys_machines_are_told_from_anothers() {
        let own = "podman-uefn-ducky-1a2b3c4d";
        for (name, is) in [(own, true), ("podman-uefn-ducky-1a2b3c4d-copy", true), ("podman-uefn-ducky-1a2b3c4d-k8s", true), ("podman-uefn-ducky-1a2b3c4de", false), ("podman-uefn-ducky-76cfd2c9", false), ("Ubuntu", false)] {
            assert_eq!(is_of(name, own), is, "{name}");
        }
        // A machine-name file that is empty claims nothing.
        assert!(!is_of("podman-uefn-ducky-76cfd2c9", "podman-") && !is_of("podman-uefn-ducky-76cfd2c9", OURS));
    }

    /// Whoever registers a machine hides it: a new place that doesn't shows up here.
    #[test]
    fn every_registration_hides_its_machine() {
        let flat = |source: &str| source.split("\nmod tests {").next().unwrap().split_whitespace().collect::<Vec<_>>().join(" ");
        let (engine, cluster) = (flat(include_str!("windows.rs")), flat(super::super::cluster::SOURCE));
        assert!(engine.contains(r#"let hiding = (!made).then(|| super::start_menu::watch(&format!("podman-{}", podman.name))); let up = if made"#));
        assert!(engine.contains("drop(hiding);"));
        assert!(cluster.contains(r#"let hiding = super::super::start_menu::watch(&format!("podman-{}", self.name())); let init = windows::init_run(self.podman(windows_init_args("#));
        let (place, disk) = (flat(include_str!("../place.rs")), flat(include_str!("../vm_disk.rs")));
        assert_eq!(place.matches(r#""--import"#).count(), 1);
        assert_eq!(place.matches("start_menu::hide(&copy_name)").count(), 1);
        // Both of its verbs go through `wsl_command`.
        assert!(disk.contains(r#"if let [verb, name, ..] = args { if verb.starts_with("--import") { super::vm::start_menu::hide(name);"#));
        assert!(include_str!("../mod.rs").contains("vm::start_menu::tidy_soon();"));
    }
}
