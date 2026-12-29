//! Where Ducky keeps the VM's disk and the sandboxes: today's places, or one folder the person
//! chose. A move copies first, proves the copy and switches last, so a failure, a cancel or a
//! crash at any point leaves the old place in use and whole. Backups stay where they are.
//!
//! Layout of a chosen folder: `sandboxes` (every chat's sandbox), `vm/ext4.vhdx` (Windows) or
//! `lima` (Linux, Mac). The chosen folder is kept in [`Book::pointer`], a small file and not a
//! settings row: `paths::root` needs it before the store opens, and the CLI has no store.
//!
//! Everything here touches the disk or runs programs: call it from `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::panel::refusal;
use super::paths::{self, Mover};
use super::vm::engine::{self, Os};
use crate::api::Api;

type Fields = Map<String, Value>;

const CANCELLED: &str = "The move was cancelled. Everything is still in the old folder.";
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

// ── the check before a move ─────────────────────────────────────────────────

/// Bytes on disk per part. Backups are shown, never moved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Parts {
    pub vm: u64,
    pub sandboxes: u64,
    pub backups: u64,
}

impl Parts {
    /// What a move needs free: the parts that move, plus 10%.
    fn needed(&self) -> u64 {
        let moved = self.vm + self.sandboxes;
        moved + moved / 10
    }
    fn json(&self) -> Value {
        json!({"vm": self.vm, "sandboxes": self.sandboxes, "backups": self.backups})
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Fixed,
    Removable,
    Network,
    /// Only a Windows drive letter can be gone; elsewhere a folder is on whatever `df` names.
    #[cfg_attr(not(windows), allow(dead_code))]
    Missing,
}

/// The drive a folder is on.
#[derive(Clone, Debug)]
struct Drive {
    kind: Kind,
    /// Its file system's name, empty when unread.
    fs: String,
    free: u64,
}

/// Folders a move may not go into.
#[derive(Clone, Debug, Default)]
struct Kept {
    projects: Vec<PathBuf>,
    cloud: Vec<PathBuf>,
    system: Vec<PathBuf>,
    /// Ducky's own folders, the present sandboxes among them.
    ours: Vec<PathBuf>,
    /// Windows: the person's profile, which the walls close to every walled program.
    walled: Vec<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
struct Why {
    code: &'static str,
    error: String,
    fix: &'static str,
}

fn why(code: &'static str, error: impl Into<String>, fix: &'static str) -> Why {
    Why { code, error: error.into(), fix }
}

/// Whole GB, one decimal below 10 GB; `up` rounds a need up, free space is rounded down.
fn gb(bytes: u64, up: bool) -> String {
    let round = |x: f64| if up { x.ceil() } else { x.floor() };
    let size = bytes as f64 / GIB;
    if size < 10.0 {
        let tenths = round(size * 10.0) / 10.0;
        if tenths.fract() == 0.0 { format!("{tenths:.0}") } else { format!("{tenths:.1}") }
    } else {
        format!("{:.0}", round(size))
    }
}

/// `D:` for a folder on a Windows drive, else the folder itself.
fn drive_name(folder: &Path) -> String {
    match folder.components().next() {
        Some(Component::Prefix(prefix)) => prefix.as_os_str().to_string_lossy().to_uppercase(),
        _ => folder.to_string_lossy().into_owned(),
    }
}

fn synced(folder: &Path, cloud: &[PathBuf]) -> bool {
    let named = folder.components().any(|part| part.as_os_str().to_string_lossy().to_lowercase().starts_with("onedrive"));
    named || cloud.iter().any(|dir| paths::is_inside(folder, dir))
}

/// May the data move to `folder`? The first reason against it, each with its fix.
fn judge(folder: &Path, drive: &Drive, needed: u64, kept: &Kept, os: Os, machine: &str) -> Result<(), Why> {
    const PICK: &str = "Choose an empty folder on a drive inside this PC.";
    let name = drive_name(folder);
    if !folder.is_absolute() {
        return Err(why("invalid", "Choose a whole folder path, like D:\\Ducky.", PICK));
    }
    match drive.kind {
        Kind::Missing => return Err(why("not_found", format!("{name} is not connected."), PICK)),
        Kind::Network => return Err(why("invalid", format!("{name} is a network drive. A lost connection would damage the VM's disk."), PICK)),
        Kind::Removable => return Err(why("invalid", format!("{name} is a removable drive. Pulling it out would damage the VM's disk."), PICK)),
        Kind::Fixed => {}
    }
    let fs = drive.fs.to_lowercase();
    // The sandboxes folder is made private by its permissions, which these can't hold.
    if fs.contains("fat") || fs == "msdos" || (os == Os::Windows && !fs.is_empty() && !["ntfs", "refs"].contains(&fs.as_str())) {
        return Err(why("invalid", format!("{name} uses {}, which can't keep a folder private or hold big files.", drive.fs), "Choose a folder on an NTFS drive (Linux: ext4, btrfs or xfs; Mac: APFS)."));
    }
    let inside = |dirs: &[PathBuf]| dirs.iter().any(|dir| paths::is_inside(folder, dir));
    if synced(folder, &kept.cloud) {
        let by = if os == Os::MacOs { "iCloud or another cloud drive" } else { "OneDrive" };
        return Err(why("invalid", format!("This folder is synced by {by}, which would upload the VM's disk and lock its files."), PICK));
    }
    if inside(&kept.ours) {
        return Err(why("invalid", "This folder is inside Ducky's own data.", PICK));
    }
    if inside(&kept.projects) {
        return Err(why("invalid", "This folder is inside one of your projects.", PICK));
    }
    if folder.parent().is_none() || inside(&kept.system) {
        return Err(why("invalid", "This folder belongs to the system.", PICK));
    }
    if inside(&kept.walled) {
        return Err(why("invalid", "Sandboxed programs can't open anything in your user folder, so the sandboxes can't live there.", PICK));
    }
    match std::fs::read_dir(folder) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(why("invalid", "This folder isn't empty.", "Make a new folder in it and choose that one."));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(why("invalid", format!("{} can't be opened: {error}", folder.display()), PICK)),
    }
    // Lima refuses to start with a longer socket path (`macos::setup_lima`, 104 bytes).
    if os.lima() {
        let socket = super::vm::macos::longest_socket(&folder.join("lima"), machine);
        let over = (socket.as_os_str().len() + 1).saturating_sub(104);
        if over > 0 {
            return Err(why("invalid", format!("This folder's path is {over} characters too long for the VM's sockets."), "Choose a folder with a shorter path, like /data/ducky."));
        }
    }
    if drive.free < needed {
        return Err(why("no_space", format!("{name} has {} GB free; {} GB needed", gb(drive.free, false), gb(needed, true)), "Free some space there, or choose another drive."));
    }
    Ok(())
}

#[cfg(windows)]
fn drive_of(folder: &Path) -> Drive {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW};
    let free = super::image_archive::disk_free(folder);
    let letter = match folder.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            std::path::Prefix::Disk(letter) | std::path::Prefix::VerbatimDisk(letter) => letter as char,
            _ => return Drive { kind: Kind::Network, fs: String::new(), free },
        },
        _ => return Drive { kind: Kind::Missing, fs: String::new(), free: 0 },
    };
    // ponytail: the letter's own volume; a disk mounted into a folder is judged as its letter.
    let root: Vec<u16> = std::ffi::OsStr::new(&format!("{letter}:\\")).encode_wide().chain(Some(0)).collect();
    // SAFETY: `root` is NUL-terminated and outlives the call.
    let kind = match unsafe { GetDriveTypeW(root.as_ptr()) } {
        2 | 5 => Kind::Removable,
        3 | 6 => Kind::Fixed,
        4 => Kind::Network,
        _ => Kind::Missing,
    };
    let mut fs = [0u16; 64];
    // SAFETY: `fs` is given with its real length; every other output is optional.
    let read = unsafe { GetVolumeInformationW(root.as_ptr(), std::ptr::null_mut(), 0, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), fs.as_mut_ptr(), fs.len() as u32) };
    let len = fs.iter().position(|c| *c == 0).unwrap_or(0);
    Drive { kind: if read == 0 && kind == Kind::Fixed { Kind::Missing } else { kind }, fs: String::from_utf16_lossy(&fs[..len]), free }
}

/// A Mac's `df` names no file system type, so the system is asked itself; `diskutil` knows
/// whether the drive is one that can be pulled out.
#[cfg(target_os = "macos")]
fn drive_of(folder: &Path) -> Drive {
    use std::os::unix::ffi::OsStrExt;
    let near = folder.ancestors().find(|dir| dir.is_dir()).unwrap_or(Path::new("/"));
    let unread = Drive { kind: Kind::Fixed, fs: String::new(), free: u64::MAX };
    let Ok(path) = std::ffi::CString::new(near.as_os_str().as_bytes()) else { return unread };
    // SAFETY: a plain struct of numbers and characters, for which all zeros is valid.
    let mut found: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` ends in a zero and `found` is a whole struct; both outlive the call.
    if unsafe { libc::statfs(path.as_ptr(), &mut found) } != 0 {
        return unread;
    }
    let text = |name: &[libc::c_char]| String::from_utf8_lossy(&name.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect::<Vec<u8>>()).into_owned();
    let kind = if found.f_flags & libc::MNT_LOCAL as u32 == 0 {
        Kind::Network
    } else {
        let said = std::process::Command::new("/usr/sbin/diskutil").args(["info", "-plist", &text(&found.f_mntfromname)]).stdin(Stdio::null()).output();
        if said.is_ok_and(|out| mac_removable(&String::from_utf8_lossy(&out.stdout))) { Kind::Removable } else { Kind::Fixed }
    };
    Drive { kind, fs: text(&found.f_fstypename), free: found.f_bavail.saturating_mul(u64::from(found.f_bsize)) }
}

/// `diskutil info -plist`: is this a drive outside the Mac, or one whose disk comes out?
#[cfg(any(target_os = "macos", test))]
fn mac_removable(plist: &str) -> bool {
    let says = |key: &str| plist.split_once(&format!("<key>{key}</key>")).is_some_and(|(_, rest)| rest.trim_start().starts_with("<true/>"));
    says("RemovableMediaOrExternalDevice") || says("RemovableMedia") || says("Ejectable")
}

#[cfg(not(any(windows, target_os = "macos")))]
fn drive_of(folder: &Path) -> Drive {
    let near = folder.ancestors().find(|dir| dir.is_dir()).unwrap_or(Path::new("/"));
    let said = std::process::Command::new("df").arg("-PT").arg(near).stdin(Stdio::null()).output().map(|out| String::from_utf8_lossy(&out.stdout).into_owned()).unwrap_or_default();
    let removable = |device: &str| {
        let Ok(at) = std::fs::canonicalize(Path::new("/sys/class/block").join(device.trim_start_matches("/dev/"))) else { return false };
        at.ancestors().take(2).any(|dir| std::fs::read_to_string(dir.join("removable")).is_ok_and(|text| text.trim() == "1"))
    };
    df_drive(&said, removable)
}

/// `df -PT`'s second line: device, type, blocks, used, available.
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn df_drive(said: &str, removable: impl Fn(&str) -> bool) -> Drive {
    let cols: Vec<&str> = said.lines().nth(1).map(|line| line.split_whitespace().collect()).unwrap_or_default();
    let (device, fs) = (cols.first().copied().unwrap_or_default(), cols.get(1).copied().unwrap_or_default());
    let network = ["nfs", "nfs4", "cifs", "smb3", "smbfs", "9p", "afs", "ceph", "fuse.sshfs", "fuse.rclone"].contains(&fs);
    let kind = if network { Kind::Network } else if removable(device) { Kind::Removable } else { Kind::Fixed };
    let free = cols.get(4).and_then(|kb| kb.parse::<u64>().ok()).map_or(u64::MAX, |kb| kb * 1024);
    Drive { kind, fs: fs.to_string(), free }
}

fn kept_folders(projects: Vec<PathBuf>) -> Kept {
    let vars = |names: &[&str]| names.iter().filter_map(std::env::var_os).map(PathBuf::from).filter(|dir| dir.is_absolute()).collect::<Vec<_>>();
    let system = if cfg!(windows) {
        vars(&["SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "ProgramW6432", "ProgramData"])
    } else if cfg!(target_os = "macos") {
        // `/etc`, `/tmp` and `/var` are links into `/private`, and a chosen folder arrives resolved.
        ["/System", "/Library", "/Applications", "/private", "/usr", "/bin", "/sbin", "/dev", "/etc", "/tmp", "/var", "/cores"].map(PathBuf::from).to_vec()
    } else {
        ["/usr", "/etc", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/dev", "/proc", "/sys", "/run", "/tmp", "/var/tmp"].map(PathBuf::from).to_vec()
    };
    let mut cloud = vars(&["OneDrive", "OneDriveConsumer", "OneDriveCommercial"]);
    if cfg!(target_os = "macos") {
        // iCloud Drive, and where Dropbox, Google Drive and OneDrive keep theirs.
        cloud.extend(vars(&["HOME"]).iter().flat_map(|home| ["Library/Mobile Documents", "Library/CloudStorage"].map(|dir| home.join(dir))));
    }
    Kept {
        projects,
        cloud,
        system,
        ours: [Some(crate::app_data_dir()), paths::root().parent().map(Path::to_path_buf), folder()].into_iter().flatten().collect(),
        walled: if cfg!(windows) { vars(&["USERPROFILE"]) } else { Vec::new() },
    }
}

/// Bytes `path` takes on the disk: links counted, never followed; a sparse file takes its blocks.
fn used(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return 0 };
    if meta.is_dir() {
        return std::fs::read_dir(path).into_iter().flatten().flatten().map(|entry| used(&entry.path())).sum();
    }
    #[cfg(unix)]
    let bytes = std::os::unix::fs::MetadataExt::blocks(&meta) * 512;
    #[cfg(not(unix))]
    let bytes = meta.len();
    bytes
}

fn backups_root() -> PathBuf {
    crate::app_data_dir().join(crate::cli::BACKUPS_DIR)
}

/// The present sizes. Walks every sandbox, so it can take a while.
pub fn parts() -> Parts {
    let sandboxes = sources(&[paths::root(), paths::legacy_root()]).iter().map(|(src, _)| used(src)).sum();
    Parts { vm: Disk::this().map_or(0, |disk| used(&disk.source())), sandboxes, backups: used(&backups_root()) }
}

fn check(folder: &Path, projects: Vec<PathBuf>) -> (Parts, u64, Result<(), Why>) {
    let (parts, drive) = (parts(), drive_of(folder));
    let machine = engine::machine_for(Os::current(), &engine::Paths::this_ducky());
    let verdict = judge(folder, &drive, parts.needed(), &kept_folders(projects), Os::current(), &machine);
    (parts, drive.free, verdict)
}

// ── the chosen folder ───────────────────────────────────────────────────────

/// The three small files a move keeps in Ducky's data folder.
struct Book(PathBuf);

impl Book {
    fn this() -> Book {
        Book(crate::app_data_dir())
    }
    fn pointer(&self) -> PathBuf {
        self.0.join("sandbox-place.json")
    }
    fn journal(&self) -> PathBuf {
        self.0.join("sandbox-place-move.json")
    }

    fn read(file: &Path) -> Option<Value> {
        serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()
    }

    /// Whole or not at all: a crash while writing leaves the old file.
    fn write(file: &Path, value: &Value) -> Result<(), String> {
        let near = file.with_extension("tmp");
        let save = || -> std::io::Result<()> {
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut out = std::fs::File::create(&near)?;
            std::io::Write::write_all(&mut out, value.to_string().as_bytes())?;
            out.sync_all()?;
            drop(out);
            std::fs::rename(&near, file)
        };
        save().map_err(|error| format!("{} could not be saved: {error}", file.display()))
    }

    fn folder(&self) -> Option<PathBuf> {
        let saved = Self::read(&self.pointer())?;
        saved["sandbox_data_dir"].as_str().map(PathBuf::from).filter(|dir| dir.is_absolute())
    }

    fn note(&self, phase: &str, to: &Path) -> Result<(), String> {
        Self::write(&self.journal(), &json!({"phase": phase, "to": to.to_string_lossy()}))
    }

    /// The unfinished move: its phase and its folder.
    fn unfinished(&self) -> Option<(String, PathBuf)> {
        let journal = Self::read(&self.journal())?;
        Some((journal["phase"].as_str()?.to_string(), PathBuf::from(journal["to"].as_str()?)))
    }

    /// One move at a time, across every Ducky process: held while the file lives.
    fn lock(&self) -> Option<std::fs::File> {
        let _ = std::fs::create_dir_all(&self.0);
        // `read`: Windows locks no file opened for appending only.
        let file = std::fs::OpenOptions::new().create(true).append(true).read(true).open(self.0.join("sandbox-place.lock")).ok()?;
        file.try_lock().ok().map(|()| file)
    }
}

static CHOSEN: RwLock<Option<Option<PathBuf>>> = RwLock::new(None);

/// The folder the person chose; None = today's places. Read once per process; a move changes
/// it at its last step. After a crash the first read settles which side the disk is on.
pub fn folder() -> Option<PathBuf> {
    if let Some(known) = CHOSEN.read().unwrap_or_else(|poison| poison.into_inner()).as_ref() {
        return known.clone();
    }
    let mut chosen = CHOSEN.write().unwrap_or_else(|poison| poison.into_inner());
    if let Some(known) = chosen.as_ref() {
        return known.clone();
    }
    // Nothing in here may ask `paths::root`: it waits for this answer.
    let book = Book::this();
    if book.unfinished().is_some() {
        if let Some(held) = book.lock() {
            if let Some(disk) = Disk::this() {
                settle(&Real, &book, &disk);
            }
            drop(held);
            if !cfg!(test) {
                std::thread::spawn(|| clean_up(&Real, &Book::this(), Disk::this().as_ref()));
            }
        }
    }
    let now = book.folder();
    *chosen = Some(now.clone());
    now
}

/// Why the chosen folder can't be used now: its drive is not connected.
pub fn missing() -> Option<String> {
    missing_in(folder()?.as_path())
}

pub(super) fn missing_in(folder: &Path) -> Option<String> {
    (!folder.join("sandboxes").is_dir()).then(|| format!("{} is not connected. Ducky's sandboxes are in {}.", drive_name(folder), folder.display()))
}

// ── programs a move runs ────────────────────────────────────────────────────

struct Call {
    program: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    limit: Duration,
    /// Exit codes below this are a success (robocopy: 8).
    fine_below: i32,
}

fn call(program: impl Into<PathBuf>, args: &[&str], limit_s: u64) -> Call {
    Call { program: program.into(), args: args.iter().map(|arg| arg.to_string()).collect(), env: Vec::new(), limit: Duration::from_secs(limit_s), fine_below: 1 }
}

/// Runs the move's programs; the tests answer in its place.
trait Pc {
    fn run(&self, call: &Call, cancel: &AtomicBool) -> Result<String, String>;
}

struct Real;

impl Pc for Real {
    fn run(&self, call: &Call, cancel: &AtomicBool) -> Result<String, String> {
        fn drain(pipe: Option<impl std::io::Read + Send + 'static>) -> std::thread::JoinHandle<String> {
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                if let Some(mut pipe) = pipe {
                    let _ = pipe.read_to_end(&mut bytes);
                }
                String::from_utf8_lossy(&bytes).replace('\0', "")
            })
        }
        let name = call.program.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let mut command = std::process::Command::new(&call.program);
        engine::no_window(&mut command);
        command.args(&call.args).env("WSL_UTF8", "1").envs(call.env.iter().cloned()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| format!("{name}: {error}"))?;
        let (out, err) = (drain(child.stdout.take()), drain(child.stderr.take()));
        let began = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().map_err(|error| format!("{name}: {error}"))? {
                break status;
            }
            let cancelled = cancel.load(Ordering::SeqCst);
            if cancelled || began.elapsed() > call.limit {
                let _ = child.kill();
                let _ = child.wait();
                return Err(if cancelled { CANCELLED.into() } else { format!("{name} took longer than {} minutes", call.limit.as_secs() / 60) });
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
        if status.code().is_some_and(|code| (0..call.fine_below).contains(&code)) {
            return Ok(out);
        }
        let said = format!("{} {}", err.trim(), out.trim());
        Err(format!("{name} failed: {}", said.trim().chars().take(600).collect::<String>()))
    }
}

fn system32(program: &str) -> PathBuf {
    std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into()).join("System32").join(program)
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn quiet() -> AtomicBool {
    AtomicBool::new(false)
}

// ── the VM's disk ───────────────────────────────────────────────────────────

/// Six hours: a big disk onto a slow drive.
const COPY_S: u64 = 6 * 3600;
const LXSS: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Lxss";

/// Ducky's own VM. Windows: the WSL distro `podman-<machine>`, whose copy is registered beside
/// it and takes its name at the switch, so Podman finds the same machine. Linux and Mac: Lima's
/// home, which a link to the copy replaces at the switch, so every caller keeps its path.
#[derive(Clone, Debug)]
struct Disk {
    lima: bool,
    machine: String,
    /// Windows: the machine's private folder. Linux: `LIMA_HOME`.
    home: PathBuf,
    limactl: PathBuf,
    /// Windows: the chosen folder now, which holds the disk after an earlier move.
    chosen: Option<PathBuf>,
}

/// Lima's names of the sandboxes' own machines. They are in the same Lima home as the shared one
/// and go along with a move; on Windows each has its own disk in Ducky's data folder and stays.
fn own_names() -> Vec<String> {
    let own = engine::kept_machines().into_iter().filter(|machine| *machine != engine::Machine::Shared);
    own.map(|machine| engine::machine_for(Os::current(), &engine::Paths::of(&machine))).collect()
}

impl Disk {
    /// None when this Ducky has no VM yet. Never asks [`folder`]: that one asks here.
    fn this() -> Option<Disk> {
        let (os, at) = (Os::current(), engine::Paths::this_ducky());
        let home = if os.lima() { at.lima_home.clone() } else { engine::windows_data(&at) };
        let there = if os.lima() { home.is_dir() } else { super::vm::windows::machine_exists() };
        there.then(|| Disk { lima: os.lima(), machine: engine::machine_for(os, &at), limactl: engine::limactl(&at).program, home, chosen: Book::this().folder() })
    }

    fn distro(&self) -> String {
        format!("podman-{}", self.machine)
    }
    fn copy_name(&self) -> String {
        format!("{}-copy", self.distro())
    }
    fn old_name(&self) -> String {
        format!("{}-old", self.distro())
    }
    /// Linux: where the old home waits after the switch.
    fn old_home(&self) -> PathBuf {
        self.home.with_extension("before-move")
    }

    /// Linux and Mac: the short Lima home a copy starts from when its own folder is too long for
    /// Lima's sockets, as a snapshot's under Ducky's data always is.
    fn short_home(&self) -> PathBuf {
        self.home.with_extension("try")
    }

    /// Linux: the VMs of other Duckys in this home (they share it). A move would take them along
    /// and stop none of them first.
    fn others(&self) -> Vec<String> {
        if !self.lima {
            return Vec::new();
        }
        let names = std::fs::read_dir(self.source()).into_iter().flatten().flatten().filter_map(|entry| entry.file_name().into_string().ok());
        let own = own_names();
        let mut others: Vec<String> = names.filter(|name| *name != self.machine && !own.contains(name) && super::vm::uninstall::is_duckys_machine(name)).collect();
        others.sort();
        others
    }

    /// The folder a copy of the disk goes to, under the chosen folder.
    fn copy_dir(&self, to: &Path) -> PathBuf {
        to.join(if self.lima { "lima" } else { "vm" })
    }

    /// What holds the disk now: the `ext4.vhdx`, or Lima's home.
    fn source(&self) -> PathBuf {
        if self.lima {
            return std::fs::canonicalize(&self.home).unwrap_or_else(|_| self.home.clone());
        }
        let moved = self.chosen.as_ref().map(|dir| dir.join("vm").join("ext4.vhdx")).filter(|file| file.is_file());
        moved.or_else(|| find_file(&self.home, "ext4.vhdx", 8)).unwrap_or_else(|| self.home.clone())
    }

    fn wsl(&self, args: &[&str], limit_s: u64) -> Call {
        call(super::wsl::wsl_exe(), args, limit_s)
    }
    fn lima_in(&self, home: &Path, args: &[&str], limit_s: u64) -> Call {
        Call { env: vec![("LIMA_HOME".into(), text(home))], ..call(&self.limactl, args, limit_s) }
    }
}

fn find_file(dir: &Path, name: &str, depth: u8) -> Option<PathBuf> {
    let mut folders = Vec::new();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_file() && entry.file_name() == name {
            return Some(entry.path());
        }
        if kind.is_dir() && depth > 0 {
            folders.push(entry.path());
        }
    }
    folders.iter().find_map(|folder| find_file(folder, name, depth - 1))
}

/// A tree as it is now: files, bytes and a sum of the times they changed. Links are not followed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stamp {
    files: u64,
    bytes: u64,
    times: u64,
}

fn stamp(path: &Path) -> Stamp {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return Stamp::default() };
    // A Mac's `cp` leaves sockets out: a VM that ended badly leaves some in its folder.
    #[cfg(target_os = "macos")]
    if std::os::unix::fs::FileTypeExt::is_socket(&meta.file_type()) {
        return Stamp::default();
    }
    if meta.is_dir() {
        return std::fs::read_dir(path).into_iter().flatten().flatten().map(|entry| stamp(&entry.path())).fold(Stamp::default(), |sum, one| Stamp {
            files: sum.files + one.files,
            bytes: sum.bytes + one.bytes,
            times: sum.times.wrapping_add(one.times),
        });
    }
    let changed = meta.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |at| at.as_nanos() as u64);
    Stamp { files: 1, bytes: meta.len(), times: changed }
}

/// Copies one tree or file; links are copied as links, never followed.
fn copy_tree(pc: &dyn Pc, from: &Path, to: &Path, cancel: &AtomicBool) -> Result<(), String> {
    if from.is_file() {
        return std::fs::copy(from, to).map(drop).map_err(|error| format!("{}: {error}", from.display()));
    }
    let (src, dst) = (text(from), text(to));
    let call = if cfg!(windows) {
        // /SL and /SJ: symlinks and junctions stay what they are.
        let args = [src.as_str(), dst.as_str(), "/E", "/SL", "/SJ", "/COPY:DAT", "/DCOPY:DAT", "/R:1", "/W:1", "/MT:8", "/NFL", "/NDL", "/NJH", "/NJS", "/NP"];
        Call { fine_below: 8, ..call(system32("robocopy.exe"), &args, COPY_S) }
    } else {
        let (program, args) = cp_args(cfg!(target_os = "macos"), &src, &dst);
        call(program, &args, COPY_S)
    };
    pc.run(&call, cancel).map(drop)
}

/// `cp` for a tree. Only GNU's makes holes; a Mac's own `cp`, whatever stands first on PATH, has
/// no such word, and the VM's disks are copied by [`copy_lima`] there.
fn cp_args<'a>(mac: bool, src: &'a str, dst: &'a str) -> (&'static str, Vec<&'a str>) {
    if mac { ("/bin/cp", vec!["-a", "--", src, dst]) } else { ("cp", vec!["-a", "--sparse=always", "--", src, dst]) }
}

/// Lima's home on a Mac: as [`copy_tree`], but a disk keeps its holes. It is one raw file of the
/// VM's whole size, and a drive without the room for all of it would fill up.
fn copy_lima(from: &Path, to: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let failed = |path: &Path, error: std::io::Error| format!("{}: {error}", path.display());
    let meta = std::fs::symlink_metadata(from).map_err(|error| failed(from, error))?;
    if meta.is_symlink() {
        let target = std::fs::read_link(from).map_err(|error| failed(from, error))?;
        return link_dir(&target, to);
    }
    if meta.is_dir() {
        std::fs::create_dir_all(to).map_err(|error| failed(to, error))?;
        for entry in std::fs::read_dir(from).map_err(|error| failed(from, error))? {
            let entry = entry.map_err(|error| failed(from, error))?;
            copy_lima(&entry.path(), &to.join(entry.file_name()), cancel)?;
        }
    } else if meta.is_file() {
        copy_sparse(from, to, cancel)?;
    } else {
        return Ok(()); // a socket: made again at the start
    }
    // Lima's key is refused when others may read it.
    std::fs::set_permissions(to, meta.permissions()).map_err(|error| failed(to, error))
}

/// Copies one file and leaves out what is empty in it.
fn copy_sparse(from: &Path, to: &Path, cancel: &AtomicBool) -> Result<(), String> {
    use std::io::{Seek, SeekFrom};
    let failed = |path: &Path, error: std::io::Error| format!("{}: {error}", path.display());
    let mut source = std::fs::File::open(from).map_err(|error| failed(from, error))?;
    let mut copy = std::fs::File::create(to).map_err(|error| failed(to, error))?;
    let (mut part, mut size) = (vec![0u8; 1 << 20], 0u64);
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCELLED.into());
        }
        let read = source.read(&mut part).map_err(|error| failed(from, error))?;
        if read == 0 {
            // An empty end was only skipped so far.
            return copy.set_len(size).and_then(|()| copy.sync_all()).map_err(|error| failed(to, error));
        }
        if part[..read].iter().all(|byte| *byte == 0) {
            copy.seek(SeekFrom::Current(read as i64)).map_err(|error| failed(to, error))?;
        } else {
            copy.write_all(&part[..read]).map_err(|error| failed(to, error))?;
        }
        size += read as u64;
    }
}

/// The copy under `to`, registered beside the machine and started once. The machine is stopped
/// and stays stopped (the caller holds its start lock). A failure takes the copy away again.
fn copy_disk_in(pc: &dyn Pc, disk: &Disk, to: &Path, progress: &dyn Fn(&str), cancel: &AtomicBool) -> Result<(), String> {
    clear_short_home(pc, disk); // left by a crash
    let out = copy_and_prove(pc, disk, to, progress, cancel);
    clear_short_home(pc, disk);
    if out.is_err() {
        drop_copy(pc, disk, to);
    }
    out
}

/// Makes [`Disk::short_home`] for the copy in `dir`: Lima's small files, and links to the copy's
/// disks. Lima resolves a link at its home and passes over a VM's folder that is one, so only
/// the files in it can be links.
fn make_short_home(disk: &Disk, dir: &Path) -> Result<PathBuf, String> {
    let (from, home) = (dir.join(&disk.machine), disk.short_home());
    let at = home.join(&disk.machine);
    let failed = |path: &Path, error: std::io::Error| format!("{}: {error}", path.display());
    std::fs::create_dir_all(&at).map_err(|error| failed(&at, error))?;
    paths::make_private(&home)?;
    for entry in std::fs::read_dir(&from).map_err(|error| failed(&from, error))?.flatten() {
        let (file, name) = (entry.path(), entry.file_name());
        if file.is_dir() {
            continue; // its sockets: made again at the start
        }
        if super::vm::snapshot::LIMA_DISKS.iter().any(|disk| name == *disk) {
            link_dir(&file, &at.join(&name))?;
        } else {
            std::fs::copy(&file, at.join(&name)).map_err(|error| failed(&file, error))?;
        }
    }
    let config = home.join("_config");
    if config.symlink_metadata().is_err() && disk.home.join("_config").is_dir() {
        link_dir(&disk.home.join("_config"), &config)?;
    }
    Ok(home)
}

/// Takes this Ducky's part of [`Disk::short_home`] away, and the folder with the last one.
fn clear_short_home(pc: &dyn Pc, disk: &Disk) {
    let home = disk.short_home();
    if !disk.lima || !home.is_dir() {
        return;
    }
    if home.join(&disk.machine).is_dir() {
        let _ = pc.run(&disk.lima_in(&home, &["stop", "--force", &disk.machine], 180), &quiet());
        paths::remove_tree(&home.join(&disk.machine));
    }
    let mut left = std::fs::read_dir(&home).into_iter().flatten().flatten();
    if !left.any(|entry| entry.file_name().to_string_lossy().starts_with("ducky-")) {
        paths::remove_tree(&home);
    }
}

const HELD: &str = "ERROR_SHARING_VIOLATION";

/// Runs a WSL call on a disk file, again while Windows still holds the file: WSL lets go of a
/// stopped machine's disk after some seconds, and a virus scanner looks at a new file.
fn when_free(pc: &dyn Pc, call: &Call, limit_s: u64, cancel: &AtomicBool) -> Result<String, String> {
    let (limit, pause) = if cfg!(test) { (Duration::from_millis(300), Duration::from_millis(1)) } else { (Duration::from_secs(limit_s), Duration::from_secs(2)) };
    let began = Instant::now();
    loop {
        match pc.run(call, cancel) {
            Err(why) if why.contains(HELD) && began.elapsed() < limit => std::thread::sleep(pause),
            done => return done,
        }
    }
}

/// The stopped machine's disk, byte for byte. WSL 3 keeps the file open while any other distro
/// runs: its own export is refused then, reading beside it is not.
fn copy_held(from: &Path, to: &Path, cancel: &AtomicBool) -> Result<(), String> {
    let failed = |path: &Path, error: std::io::Error| format!("{}: {error}", path.display());
    let mut source = std::fs::File::open(from).map_err(|error| failed(from, error))?;
    let mut copy = std::fs::File::create(to).map_err(|error| failed(to, error))?;
    let mut part = vec![0u8; 8 << 20];
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCELLED.into());
        }
        match source.read(&mut part).map_err(|error| failed(from, error))? {
            0 => return copy.sync_all().map_err(|error| failed(to, error)),
            read => copy.write_all(&part[..read]).map_err(|error| failed(to, error))?,
        }
    }
}

/// Is the machine's own distro on? A list only: it boots nothing. WSL ends with an error when
/// none runs.
fn runs(pc: &dyn Pc, disk: &Disk) -> bool {
    let said = pc.run(&disk.wsl(&["--list", "--running", "--quiet"], 60), &quiet());
    said.is_ok_and(|said| super::wsl::distro_names(&said).iter().any(|name| name.eq_ignore_ascii_case(&disk.distro())))
}

fn copy_and_prove(pc: &dyn Pc, disk: &Disk, to: &Path, progress: &dyn Fn(&str), cancel: &AtomicBool) -> Result<(), String> {
    let (source, dir) = (disk.source(), disk.copy_dir(to));
    let started = || "The sandbox VM was started while its disk was copied. Try again.".to_string();
    progress("Copying the VM's disk");
    if disk.lima {
        let before = stamp(&source);
        if cfg!(target_os = "macos") { copy_lima(&source, &dir, cancel)? } else { copy_tree(pc, &source, &dir, cancel)? };
        let (now, copy) = (stamp(&source), stamp(&dir));
        if now != before {
            return Err(started());
        }
        if (copy.files, copy.bytes) != (before.files, before.bytes) {
            return Err(format!("The copy of the VM's disk is not complete ({} of {} files).", copy.files, before.files));
        }
        progress("Starting the VM once from the copy");
        let home = if super::vm::macos::socket_fits(&dir, &disk.machine) { dir } else { make_short_home(disk, &dir)? };
        pc.run(&disk.lima_in(&home, &["start", "--tty=false", &disk.machine], 900), cancel)?;
        pc.run(&disk.lima_in(&home, &["stop", &disk.machine], 180), &quiet())?;
        return Ok(());
    }
    let (distro, copy_name, file) = (disk.distro(), disk.copy_name(), dir.join("ext4.vhdx"));
    for wait_s in [20, 0, 0] {
        paths::make_private(&dir)?;
        // Another Ducky's look at the machine can boot it after its stop. Nobody needs it now: the
        // caller holds its start lock.
        if runs(pc, disk) {
            eprintln!("sandbox_vm: the VM ran before its disk was copied and was stopped once more");
            pc.run(&disk.wsl(&["--terminate", &distro], 120), &quiet())?;
        }
        let exported = when_free(pc, &disk.wsl(&["--export", &distro, &text(&file), "--vhd"], COPY_S), wait_s, cancel);
        // WSL holds the disk during the export: a change after this line is a start.
        let before = stamp(&source);
        let held = match exported {
            Err(why) if why.contains(HELD) => {
                copy_held(&source, &file, cancel)?;
                true
            }
            done => {
                done?;
                false
            }
        };
        let (had, got) = (before.bytes, stamp(&file).bytes);
        if got == 0 || got < had / 10 * 9 {
            return Err(format!("The copy of the VM's disk is too small ({} of {} GB).", gb(got, false), gb(had, false)));
        }
        progress("Starting the VM once from the copy");
        when_free(pc, &disk.wsl(&["--import-in-place", &copy_name, &text(&file)], 600), 90, cancel)?;
        super::vm::start_menu::hide(&copy_name);
        when_free(pc, &disk.wsl(&["-d", &copy_name, "-u", "root", "--exec", "/bin/true"], 300), 90, cancel)?;
        pc.run(&disk.wsl(&["--terminate", &copy_name], 120), &quiet())?;
        if stamp(&source) == before && !runs(pc, disk) {
            return Ok(());
        }
        // A held disk is still mounted: Linux writes its rest and unmounts it when the next distro
        // starts, which was this copy. Or the VM was started beside the copy. The next copy has it.
        eprintln!("sandbox_vm: the VM's disk was in use while it was copied (held: {held}): this copy is not taken");
        pc.run(&disk.wsl(&["--unregister", &copy_name], 300), &quiet())?;
        progress("Copying the VM's disk");
    }
    Err(started())
}

/// Takes the unused copy away: only the `-copy` distro and the copy's own folder.
fn drop_copy(pc: &dyn Pc, disk: &Disk, to: &Path) -> bool {
    let dir = disk.copy_dir(to);
    if disk.lima {
        if dir.is_dir() {
            let _ = pc.run(&disk.lima_in(&dir, &["stop", "--force", &disk.machine], 180), &quiet());
        }
    } else if distros(pc).is_ok_and(|all| all.iter().any(|(_, name)| *name == disk.copy_name())) {
        let _ = pc.run(&disk.wsl(&["--terminate", &disk.copy_name()], 120), &quiet());
        let _ = pc.run(&disk.wsl(&["--unregister", &disk.copy_name()], 300), &quiet());
    }
    paths::remove_tree(&dir).is_empty()
}

/// Every WSL distro this user registered: its registry key and name.
fn distros(pc: &dyn Pc) -> Result<Vec<(String, String)>, String> {
    let said = pc.run(&call(system32("reg.exe"), &["query", LXSS, "/s", "/v", "DistributionName"], 60), &quiet())?;
    Ok(distros_from(&said))
}

fn distros_from(said: &str) -> Vec<(String, String)> {
    let (mut key, mut out) = (String::new(), Vec::new());
    for line in said.lines().map(str::trim) {
        if line.starts_with("HKEY_") {
            key = line.to_string();
        } else if let Some((_, name)) = line.strip_prefix("DistributionName").and_then(|rest| rest.split_once("REG_SZ")) {
            out.push((key.clone(), name.trim().to_string()));
        }
    }
    out
}

fn rename_distro(pc: &dyn Pc, from: &str, to: &str) -> Result<(), String> {
    let all = distros(pc)?;
    let Some((key, _)) = all.iter().find(|(_, name)| name == from) else { return Err(format!("WSL has no distro {from}")) };
    if all.iter().any(|(_, name)| name == to) {
        return Err(format!("WSL already has a distro {to}"));
    }
    pc.run(&call(system32("reg.exe"), &["add", key, "/v", "DistributionName", "/t", "REG_SZ", "/d", to, "/f"], 60), &quiet()).map(drop)
}

/// The copy takes the machine's place; the old disk waits beside it. Every step looks first,
/// so a switch cut off in the middle is finished by a second call.
fn forward(pc: &dyn Pc, disk: &Disk, to: &Path) -> Result<(), String> {
    if disk.lima {
        let is_link = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_symlink());
        let target = disk.copy_dir(to);
        if is_link(&disk.home) && std::fs::read_link(&disk.home).is_ok_and(|now| now == target) {
            return Ok(());
        }
        if std::fs::symlink_metadata(&disk.home).is_ok() {
            std::fs::rename(&disk.home, disk.old_home()).map_err(|error| format!("{}: {error}", disk.home.display()))?;
        }
        return link_dir(&target, &disk.home);
    }
    let has = |all: &[(String, String)], name: &str| all.iter().any(|(_, known)| known == name);
    let all = distros(pc)?;
    if has(&all, &disk.copy_name()) {
        if has(&all, &disk.distro()) {
            rename_distro(pc, &disk.distro(), &disk.old_name())?;
        }
        rename_distro(pc, &disk.copy_name(), &disk.distro())?;
    }
    // WSL itself must see the new names before anything counts on them.
    let listed = pc.run(&disk.wsl(&["--list", "--quiet"], 60), &quiet())?;
    let sees = |name: &str| listed.lines().any(|line| line.trim().trim_matches('\u{feff}') == name);
    if sees(&disk.distro()) && sees(&disk.old_name()) { Ok(()) } else { Err("WSL did not take the VM's new disk.".into()) }
}

/// The old disk takes its place back; the copy is a copy again.
fn back(pc: &dyn Pc, disk: &Disk) -> Result<(), String> {
    if disk.lima {
        if disk.old_home().symlink_metadata().is_err() {
            return Ok(());
        }
        if std::fs::symlink_metadata(&disk.home).is_ok_and(|meta| meta.is_symlink()) {
            std::fs::remove_file(&disk.home).map_err(|error| error.to_string())?;
        }
        return std::fs::rename(disk.old_home(), &disk.home).map_err(|error| format!("{}: {error}", disk.home.display()));
    }
    let all = distros(pc)?;
    let has = |name: &str| all.iter().any(|(_, known)| known == name);
    if !has(&disk.old_name()) {
        return Ok(());
    }
    if has(&disk.distro()) {
        rename_distro(pc, &disk.distro(), &disk.copy_name())?;
    }
    rename_distro(pc, &disk.old_name(), &disk.distro())
}

/// After a crash in the middle of the switch: the saved folder decides which disk is used.
/// Quick (names only), since the first [`folder`] of a run waits for it.
fn settle(pc: &dyn Pc, book: &Book, disk: &Disk) {
    let Some((phase, to)) = book.unfinished() else { return };
    if phase != "switching" {
        return;
    }
    let out = if book.folder().as_deref() == Some(&to) {
        forward(pc, disk, &to).map(|()| drop(std::fs::remove_file(book.journal())))
    } else {
        back(pc, disk).and_then(|()| book.note("copying", &to))
    };
    if let Err(error) = out {
        tracing::warn!(%error, "the sandbox data's move could not be settled; the next start tries again");
    }
}

/// Takes away what a move that never finished left in its folder. The old place was in use all
/// along. A folder whose drive is away keeps its journal for the next start.
fn clean_up(pc: &dyn Pc, book: &Book, disk: Option<&Disk>) {
    let Some(_held) = book.lock() else { return }; // a move runs now
    let Some((phase, to)) = book.unfinished() else { return };
    if phase == "copying" && to.is_dir() && undo(pc, disk, &to, &sources(&[paths::root(), paths::legacy_root()])) {
        let _ = std::fs::remove_file(book.journal());
    }
}

/// Removes a move's copies from `to` and points the worktrees' repos back. True: nothing is left.
fn undo(pc: &dyn Pc, disk: Option<&Disk>, to: &Path, from: &[(PathBuf, OsString)]) -> bool {
    let disk_gone = disk.is_none_or(|disk| drop_copy(pc, disk, to));
    let copies = to.join("sandboxes");
    for (src, name) in from {
        if copies.join(name).join("worktrees.json").is_file() {
            repair_back(src);
        }
    }
    disk_gone && paths::remove_tree(&copies).is_empty()
}

/// Holds the machine's start lock (`engine::one_bring_up`), so nothing starts it meanwhile.
fn hold_stopped(machine: &str) -> Result<std::fs::File, String> {
    let dir = crate::app_data_dir().join("vm").join(format!("bring-up-{machine}"));
    let _ = std::fs::create_dir_all(&dir);
    let file = std::fs::OpenOptions::new().create(true).append(true).read(true).open(dir.join("start.lock")).map_err(|error| error.to_string())?;
    for _ in 0..50 {
        if file.try_lock().is_ok() {
            return Ok(file);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err("The sandbox VM is starting. Try again in a minute.".into())
}

/// Stops only Ducky's machine (Linux: its cluster's and the sandboxes' own too) and keeps it stopped.
fn stop_vm(pc: &dyn Pc, disk: &Disk) -> Result<std::fs::File, String> {
    if let Err(error) = engine::global().stop_for_person() {
        // A machine that was stopped already may answer its stop with an error.
        if engine::global().machine_state() != engine::MachineState::Stopped {
            return Err(error.to_string());
        }
    }
    let held = hold_stopped(&disk.machine)?;
    if disk.lima {
        // ponytail: an own machine isn't held down like the shared one; a job that starts it while
        // the copy is made is caught as "something was written".
        for (_, own) in super::vm::every_vm().into_iter().filter(|(machine, _)| *machine != engine::Machine::Shared) {
            if let Err(error) = own.engine().stop_for_person() {
                if own.engine().machine_state() != engine::MachineState::Stopped {
                    return Err(error.to_string());
                }
            }
        }
        let own = own_names();
        let ours: Vec<&str> = [disk.machine.as_str(), "ducky-k8s"].into_iter().chain(own.iter().map(String::as_str)).collect();
        let others = std::fs::read_dir(&disk.home).into_iter().flatten().flatten().filter(|entry| entry.path().is_dir()).map(|entry| entry.file_name().to_string_lossy().into_owned());
        if let Some(other) = others.into_iter().find(|name| !name.starts_with(['_', '.']) && !ours.contains(&name.as_str())) {
            return Err(format!("Another Ducky's VM ({other}) is in {}. Remove it first.", disk.home.display()));
        }
        if disk.home.join("ducky-k8s").is_dir() {
            let _ = pc.run(&disk.lima_in(&disk.home, &["stop", "ducky-k8s"], 180), &quiet());
        }
    }
    Ok(held)
}

/// Writes a fresh copy of the VM's disk into `to` and proves that it starts. The old one stays
/// and stays in use; on Windows the copy is registered as `podman-<machine>-copy`.
pub fn copy_disk(to: &Path, progress: &dyn Fn(&str)) -> Result<(), String> {
    let disk = Disk::this().ok_or("The sandbox VM is not set up yet, so there is no disk to copy.")?;
    let _held = stop_vm(&Real, &disk)?;
    copy_disk_in(&Real, &disk, to, progress, &quiet())
}

// ── the sandboxes ───────────────────────────────────────────────────────────

/// What moves out of the sandbox roots, first root first: every chat's sandbox and Ducky's own
/// small files there. Other folders (a release's worktrees) are not Ducky's to move.
fn sources(roots: &[PathBuf]) -> Vec<(PathBuf, OsString)> {
    let mut out: Vec<(PathBuf, OsString)> = Vec::new();
    for (at, root) in roots.iter().enumerate() {
        for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            let Ok(kind) = entry.file_type() else { continue };
            let own = kind.is_dir() && name.to_string_lossy().starts_with('.') && name != ".walls-probe";
            let moves = if kind.is_dir() { paths::is_chat_sandbox(&path) || (own && at == 0) } else { kind.is_file() && at == 0 };
            if moves && !out.iter().any(|(_, known)| *known == name) {
                out.push((path, name));
            }
        }
    }
    out.sort();
    out
}

/// Copies every sandbox and copies again what changed meanwhile, until nothing does.
fn copy_sandboxes(pc: &dyn Pc, roots: &[PathBuf], into: &Path, progress: &dyn Fn(&str), copied: &dyn Fn(u64), cancel: &AtomicBool) -> Result<BTreeMap<OsString, (PathBuf, Stamp)>, String> {
    let mut done: BTreeMap<OsString, (PathBuf, Stamp)> = BTreeMap::new();
    let clear = |copy: &Path| {
        let left = paths::remove_tree(copy);
        if left.is_empty() { Ok(()) } else { Err(format!("{} could not be written again.", copy.display())) }
    };
    for _ in 0..5 {
        let (now, mut changed) = (sources(roots), false);
        let gone: Vec<OsString> = done.keys().filter(|name| !now.iter().any(|(_, known)| known == *name)).cloned().collect();
        for name in gone {
            clear(&into.join(&name))?;
            done.remove(&name);
        }
        for (at, (src, name)) in now.iter().enumerate() {
            if cancel.load(Ordering::SeqCst) {
                return Err(CANCELLED.into());
            }
            let (before, copy) = (stamp(src), into.join(name));
            if done.get(name).is_some_and(|(_, seen)| *seen == before) {
                continue;
            }
            changed = true;
            progress(&format!("Copying the sandboxes ({} of {})", at + 1, now.len()));
            clear(&copy)?;
            copy_tree(pc, src, &copy, cancel)?;
            let got = stamp(&copy);
            if stamp(src) == before && (got.files, got.bytes) != (before.files, before.bytes) {
                return Err(format!("The copy of {} is not complete ({} of {} files).", src.display(), got.files, before.files));
            }
            if done.insert(name.clone(), (src.clone(), before)).is_none() {
                copied(used(src));
            }
        }
        if !changed {
            return Ok(done);
        }
    }
    Err("A program keeps writing in a sandbox. Stop the chats that are working, then try again.".into())
}

/// `path` under `old`, as it is under `new`; None when it lies elsewhere.
fn moved(path: &Path, old: &Path, new: &Path) -> Option<PathBuf> {
    let plain = path.to_string_lossy();
    let plain = Path::new(plain.strip_prefix(r"\\?\").or_else(|| plain.strip_prefix(r"\??\")).unwrap_or(&plain)).to_path_buf();
    let depth = old.components().count();
    let head: PathBuf = plain.components().take(depth).collect();
    (paths::fold_case(&head) == paths::fold_case(old)).then(|| plain.components().skip(depth).fold(new.to_path_buf(), |at, part| at.join(part)))
}

/// A link to a folder: a junction on Windows, which needs no admin rights.
fn link_dir(target: &Path, link: &Path) -> Result<(), String> {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link).map_err(|error| format!("{}: {error}", link.display()));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let (target, link) = (text(target), text(link));
        // cmd reads these inside quotes too, and a link's target is a sandbox's to choose.
        if [&target, &link].iter().any(|path| path.contains(['"', '%', '\r', '\n'])) {
            return Err(format!("{link}: this link can't be made again"));
        }
        let mut command = std::process::Command::new(system32("cmd.exe"));
        engine::no_window(&mut command).raw_arg(format!("/d /s /c \"mklink /J \"{link}\" \"{target}\"\"")).stdin(Stdio::null());
        let out = command.output().map_err(|error| format!("{link}: {error}"))?;
        if out.status.success() { Ok(()) } else { Err(format!("{link}: {}", String::from_utf8_lossy(&out.stderr).trim())) }
    }
}

/// Links in the copy that name their own old sandbox (a junction always holds a whole path)
/// name the copy instead: left alone they would write into the old folder and die with it.
fn retarget_links(at: &Path, old: &Path, new: &Path) -> Result<(), String> {
    for entry in std::fs::read_dir(at).into_iter().flatten().flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if meta.is_dir() {
            retarget_links(&path, old, new)?;
            continue;
        }
        if !meta.is_symlink() {
            continue;
        }
        let Some(target) = std::fs::read_link(&path).ok().filter(|target| target.is_absolute()).and_then(|target| moved(&target, old, new)) else { continue };
        let failed = |error: std::io::Error| format!("{}: {error}", path.display());
        #[cfg(unix)]
        {
            std::fs::remove_file(&path).map_err(failed)?;
            link_dir(&target, &path)?;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileTypeExt;
            if meta.file_type().is_symlink_file() {
                std::fs::remove_file(&path).map_err(failed)?;
                std::os::windows::fs::symlink_file(&target, &path).map_err(failed)?;
            } else {
                std::fs::remove_dir(&path).map_err(failed)?;
                link_dir(&target, &path)?;
            }
        }
    }
    Ok(())
}

/// The recorded worktrees of `sandbox` that check out: `(row, repo, tree)`. Only those: the
/// record is the sandbox's own file, and git runs unwalled here.
fn worktrees(sandbox: &Path) -> Vec<(usize, PathBuf, PathBuf)> {
    let real = super::gitops::checked_worktrees(sandbox);
    let rows = super::gitops::records(sandbox).into_iter().enumerate();
    rows.filter_map(|(at, row)| {
        let (repo, tree) = (PathBuf::from(row["repo"].as_str()?), PathBuf::from(row["path"].as_str()?));
        real.iter().any(|one| one.tree == paths::norm(&tree)).then_some((at, repo, tree))
    })
    .collect()
}

/// Points the repos of `old`'s worktrees at the copy and records the new paths in the copy.
fn repair_worktrees(old: &Path, new: &Path) -> Result<(), String> {
    let mut rows = super::gitops::records(new);
    let found = worktrees(old);
    for (at, repo, tree) in &found {
        let Some(now) = moved(tree, old, new) else { continue };
        paths::Real.repair(repo, &now).map_err(|error| format!("git couldn't repair the worktree {}: {error}", now.display()))?;
        if let Some(row) = rows.get_mut(*at) {
            row["path"] = json!(text(&now));
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    std::fs::write(new.join("worktrees.json"), serde_json::to_string_pretty(&rows).unwrap_or_default()).map_err(|error| error.to_string())
}

/// The repos of `sandbox`'s recorded worktrees point at it again. After a half-done repair the
/// repo names the copy, so the record can't check out: the repo must only be a trusted one.
fn repair_back(sandbox: &Path) {
    for row in super::gitops::records(sandbox) {
        let (Some(repo), Some(tree)) = (row["repo"].as_str().map(PathBuf::from), row["path"].as_str().map(PathBuf::from)) else { continue };
        if paths::is_inside(&tree, sandbox) && tree.is_dir() && super::gitops::trusted_repo(&repo) {
            if let Err(error) = paths::Real.repair(&repo, &tree) {
                tracing::warn!(%error, tree = %tree.display(), "a worktree could not be pointed back");
            }
        }
    }
}

// ── the move ────────────────────────────────────────────────────────────────

/// One move as the tab sees it. Closing the dialog changes nothing here.
struct Job {
    to: PathBuf,
    total: u64,
    cancel: AtomicBool,
    /// The switch began: too late to cancel.
    switching: AtomicBool,
    copied: AtomicU64,
    step: Mutex<String>,
    /// None while it runs.
    end: Mutex<Option<Result<(), String>>>,
}

impl Job {
    fn new(to: PathBuf, total: u64) -> Job {
        Job { to, total, cancel: quiet(), switching: quiet(), copied: AtomicU64::new(0), step: Mutex::new("Stopping the VM and its programs".into()), end: Mutex::new(None) }
    }
    fn say(&self, step: &str) {
        *self.step.lock().unwrap_or_else(|poison| poison.into_inner()) = step.to_string();
    }
    fn running(&self) -> bool {
        self.end.lock().unwrap_or_else(|poison| poison.into_inner()).is_none()
    }
    fn json(&self) -> Value {
        let end = self.end.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
        // The disk is one file that grows: read its size, it has no steps of its own.
        let disk = std::fs::metadata(self.to.join("vm").join("ext4.vhdx")).map_or(0, |meta| meta.len());
        json!({
            "to": text(&self.to),
            "step": *self.step.lock().unwrap_or_else(|poison| poison.into_inner()),
            "done_bytes": (self.copied.load(Ordering::SeqCst) + disk).min(self.total),
            "total_bytes": self.total,
            "can_cancel": end.is_none() && !self.switching.load(Ordering::SeqCst) && !self.cancel.load(Ordering::SeqCst),
            "state": match &end { None => "running", Some(Ok(())) => "done", Some(Err(error)) if error == CANCELLED => "cancelled", Some(Err(_)) => "failed" },
            "error": end.and_then(Result::err),
        })
    }
}

static JOB: Mutex<Option<Arc<Job>>> = Mutex::new(None);

fn job() -> Option<Arc<Job>> {
    JOB.lock().unwrap_or_else(|poison| poison.into_inner()).clone()
}

/// A move copies or switches right now.
pub fn moving() -> bool {
    job().is_some_and(|job| job.running())
}

/// Copy, prove, switch. `roots`: today's sandbox roots, the one in use first. On any failure
/// the copies go and the old place stays in use.
fn run_move(pc: &dyn Pc, book: &Book, disk: Option<&Disk>, roots: &[PathBuf], job: &Job) -> Result<(), String> {
    let to = job.to.as_path();
    book.note("copying", to)?;
    let out = copy_all(pc, book, disk, roots, job);
    // Once the new folder is saved the move has happened, whatever came after it.
    if out.is_err() && book.folder().as_deref() != Some(to) {
        job.say("Taking the copy away again");
        if disk.is_none_or(|disk| back(pc, disk).is_ok()) && undo(pc, disk, to, &sources(roots)) {
            let _ = std::fs::remove_file(book.journal());
        }
    }
    out
}

fn copy_all(pc: &dyn Pc, book: &Book, disk: Option<&Disk>, roots: &[PathBuf], job: &Job) -> Result<(), String> {
    let (to, say) = (job.to.as_path(), |step: &str| job.say(step));
    let into = to.join("sandboxes");
    std::fs::create_dir_all(to).map_err(|error| format!("{} could not be made: {error}", to.display()))?;
    paths::make_private(&into)?;
    let before = disk.map(|disk| copy_disk_in(pc, disk, to, &say, &job.cancel).map(|()| stamp(&disk.source()))).transpose()?;
    if disk.is_some_and(|disk| disk.lima) {
        job.copied.fetch_add(used(&to.join("lima")), Ordering::SeqCst);
    }
    let count = |bytes| {
        job.copied.fetch_add(bytes, Ordering::SeqCst);
    };
    let done = copy_sandboxes(pc, roots, &into, &say, &count, &job.cancel)?;
    say("Connecting worktrees and links");
    for (name, (src, _)) in &done {
        let copy = into.join(name);
        retarget_links(&copy, src, &copy)?;
        repair_worktrees(src, &copy)?;
    }
    if let (Some(disk), Some(old)) = (disk.filter(|disk| disk.lima), roots.first()) {
        remount(&to.join("lima"), old, &into, disk)?;
    }
    job.switching.store(true, Ordering::SeqCst);
    // A cancel that came before this line still counts.
    if job.cancel.load(Ordering::SeqCst) {
        return Err(CANCELLED.into());
    }
    let changed = done.values().any(|(src, seen)| stamp(src) != *seen) || disk.zip(before).is_some_and(|(disk, before)| stamp(&disk.source()) != before);
    if changed {
        return Err("Something was written in the old folder at the last moment. Try again.".into());
    }
    say("Switching to the new folder");
    let old = json!({
        "sandboxes": done.values().map(|(src, _)| text(src)).collect::<Vec<_>>(),
        "disk": disk.is_some(),
        "bytes": disk.map_or(0, |disk| used(&disk.source())) + done.values().map(|(src, _)| used(src)).sum::<u64>(),
    });
    book.note("switching", to)?;
    if let Some(disk) = disk {
        forward(pc, disk, to)?;
    }
    Book::write(&book.pointer(), &json!({"sandbox_data_dir": text(to), "old": old}))?;
    let _ = std::fs::remove_file(book.journal());
    Ok(())
}

/// The copied Lima machines mount the new sandboxes folder: the path stands in `lima.yaml`.
fn remount(lima: &Path, old: &Path, new: &Path, disk: &Disk) -> Result<(), String> {
    let quoted = |path: &Path| Value::String(text(path)).to_string();
    let own = own_names();
    let ours = std::iter::once(&disk.machine).chain(&own).flat_map(|name| [lima.join(name).join("lima.yaml"), lima.join(format!("{name}.yaml"))]);
    for file in ours.chain([lima.join("ducky-k8s").join("lima.yaml")]) {
        let Ok(yaml) = std::fs::read_to_string(&file) else { continue };
        // Lima keeps the template's text, so the path is quoted as `macos::render_as` wrote it.
        let now = yaml.replace(&quoted(old), &quoted(new));
        if now != yaml {
            std::fs::write(&file, now).map_err(|error| format!("{}: {error}", file.display()))?;
        }
    }
    Ok(())
}

/// Deletes what a finished move left behind, on the person's click only. What can't go stays listed.
fn delete_old(pc: &dyn Pc, book: &Book, disk: Option<&Disk>, roots: &[PathBuf]) -> Result<(), String> {
    let _held = book.lock().ok_or("A move is running.")?;
    let mut saved = Book::read(&book.pointer()).filter(|saved| saved["old"].is_object()).ok_or("There is no old copy.")?;
    let now = book.folder().ok_or("There is no old copy.")?;
    if let Some(missing) = missing_in(&now) {
        return Err(format!("{missing} The old copy stays."));
    }
    if saved["old"]["disk"] == true {
        let disk = disk.ok_or("The VM's new disk was not found, so the old copy stays.")?;
        drop_old_disk(pc, disk, &now)?;
        saved["old"]["disk"] = json!(false);
    }
    let mut left = Vec::new();
    for path in saved["old"]["sandboxes"].as_array().into_iter().flatten().filter_map(Value::as_str).map(PathBuf::from) {
        // Only a direct child of an old root, never anything in the folder in use.
        let ours = path.parent().is_some_and(|dir| roots.iter().any(|root| paths::norm(root) == paths::norm(dir))) && !paths::is_inside(&path, &now);
        if ours && !paths::remove_tree(&path).is_empty() {
            left.push(text(&path));
        }
    }
    if left.is_empty() {
        if let Some(saved) = saved.as_object_mut() {
            saved.remove("old");
        }
        return Book::write(&book.pointer(), &saved);
    }
    let error = format!("{} could not be deleted: a program still has files open in it. Close it and try again.", left.join(", "));
    saved["old"]["bytes"] = json!(left.iter().map(|path| used(Path::new(path))).sum::<u64>());
    saved["old"]["sandboxes"] = json!(left);
    Book::write(&book.pointer(), &saved)?;
    Err(error)
}

/// The old disk goes only while the new one stands in its place.
fn drop_old_disk(pc: &dyn Pc, disk: &Disk, now: &Path) -> Result<(), String> {
    const KEPT: &str = "The VM does not use its new disk, so the old copy stays.";
    if disk.lima {
        let in_use = std::fs::read_link(&disk.home).is_ok_and(|target| target == now.join("lima")) && now.join("lima").join(&disk.machine).is_dir();
        if !in_use {
            return Err(KEPT.into());
        }
        // After an earlier move the old home is a link itself: what it names goes too.
        let real = std::fs::canonicalize(disk.old_home()).ok().filter(|real| !paths::is_inside(real, now));
        let mut left = real.map(|real| paths::remove_tree(&real)).unwrap_or_default();
        left.extend(paths::remove_tree(&disk.old_home()));
        return if left.is_empty() { Ok(()) } else { Err(format!("{} could not be deleted.", disk.old_home().display())) };
    }
    let all = distros(pc)?;
    let has = |name: &str| all.iter().any(|(_, known)| known == name);
    if !has(&disk.distro()) || !now.join("vm").join("ext4.vhdx").is_file() {
        return Err(KEPT.into());
    }
    if !has(&disk.old_name()) {
        return Ok(());
    }
    pc.run(&disk.wsl(&["--unregister", &disk.old_name()], 300), &quiet()).map(drop)
}

// ── the tab ─────────────────────────────────────────────────────────────────

/// The roots an old copy can lie in: today's default ones, whatever is chosen now.
fn old_roots() -> Vec<PathBuf> {
    let saved = Book::read(&Book::this().pointer()).unwrap_or_default();
    let recorded = saved["old"]["sandboxes"].as_array().into_iter().flatten().filter_map(Value::as_str).filter_map(|path| Path::new(path).parent().map(Path::to_path_buf));
    // A second move's old root is the first move's folder: its name says it is one.
    let named = recorded.filter(|dir| dir.file_name().is_some_and(|name| name == "sandboxes"));
    named.chain([paths::legacy_root()]).collect()
}

fn running_programs() -> Vec<Arc<super::programs::Program>> {
    super::programs::all().into_iter().filter(|program| program.alive()).collect()
}

/// What a move stops, by name.
fn stops() -> Vec<String> {
    let mut out = Vec::new();
    if Disk::this().is_some() {
        let containers = engine::global().working_containers();
        out.push(match containers {
            0 => "The sandbox VM".to_string(),
            1 => "The sandbox VM with 1 container".to_string(),
            n => format!("The sandbox VM with {n} containers"),
        });
    }
    out.extend(running_programs().iter().filter_map(|program| program.row(None)["name"].as_str().map(String::from)));
    out
}

fn state() -> Value {
    let running = job().filter(|job| job.running());
    let saved = Book::read(&Book::this().pointer()).unwrap_or_default();
    let present = folder().unwrap_or_else(|| paths::root().parent().map(Path::to_path_buf).unwrap_or_default());
    // The dialog asks every second during a move: no walk over the sandboxes then.
    let sizes = if running.is_some() { Value::Null } else { parts().json() };
    json!({
        "ok": true,
        "folder": text(&present),
        "missing": missing(),
        "parts": sizes,
        "job": job().map(|job| job.json()),
        "old": saved["old"].is_object().then(|| json!({"bytes": saved["old"]["bytes"]})),
    })
}

fn checked(folder: &Path, projects: Vec<PathBuf>) -> Result<(Parts, u64), Value> {
    let busy = |error: &str, fix: &str| Err(refusal("busy", error.into(), Some(fix)));
    if moving() {
        return busy("A move is already running.", "Wait until it is done, or cancel it.");
    }
    if let Some(missing) = missing() {
        return Err(refusal("not_found", missing, Some("Connect the drive first.")));
    }
    if Book::read(&Book::this().pointer()).is_some_and(|saved| saved["old"].is_object()) {
        return busy("The old copy of the last move is still there.", "Delete the old copy first.");
    }
    if Disk::this().is_some_and(|disk| !disk.others().is_empty()) {
        return busy("Another Ducky on this PC keeps its Linux VM in the same folder, and a move would take it along.", "Remove the other Ducky's VM first (in its Sandbox tab), then move.");
    }
    let (parts, free, verdict) = check(folder, projects);
    verdict.map(|()| (parts, free)).map_err(|no| {
        let mut out = refusal(no.code, no.error, Some(no.fix));
        out["parts"] = parts.json();
        out
    })
}

fn start(folder: PathBuf, projects: Vec<PathBuf>) -> Value {
    // Two clicks at once start one move.
    static STARTING: Mutex<()> = Mutex::new(());
    let _one = STARTING.lock().unwrap_or_else(|poison| poison.into_inner());
    let (parts, _) = match checked(&folder, projects) {
        Ok(found) => found,
        Err(no) => return no,
    };
    let book = Book::this();
    clean_up(&Real, &book, Disk::this().as_ref());
    if let Some((_, left)) = book.unfinished() {
        return refusal("busy", format!("An unfinished copy is still in {}.", left.display()), Some("Connect that drive, or close the programs that use the folder, then try again."));
    }
    let Some(held) = book.lock() else { return refusal("busy", "Another Ducky is moving the data now.".into(), Some("Wait until it is done.")) };
    let new = Arc::new(Job::new(folder, parts.vm + parts.sandboxes));
    *JOB.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(Arc::clone(&new));
    let handle = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let _held = held;
        handle.block_on(async {
            for program in running_programs() {
                program.stop(Duration::from_secs(10)).await;
            }
        });
        let disk = Disk::this();
        let work = || -> Result<(), String> {
            let _stopped = disk.as_ref().map(|disk| stop_vm(&Real, disk)).transpose()?;
            run_move(&Real, &Book::this(), disk.as_ref(), &[paths::root(), paths::legacy_root()], &new)
        };
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|_| Err("The move stopped unexpectedly. The old folder is still in use.".into()));
        if out.is_ok() {
            *CHOSEN.write().unwrap_or_else(|poison| poison.into_inner()) = Some(Some(new.to.clone()));
        }
        *new.end.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(out);
    });
    state()
}

fn cancel() -> Value {
    match job().filter(|job| job.running()) {
        None => refusal("not_found", "No move is running.".into(), None),
        Some(job) if job.switching.load(Ordering::SeqCst) => refusal("busy", "The copy is done and Ducky is switching to it, which can't be cancelled.".into(), None),
        Some(job) => {
            job.cancel.store(true, Ordering::SeqCst);
            state()
        }
    }
}

/// `sandbox_place(action, folder)`: `state`, `check`, `move`, `cancel`, `delete_old`.
pub async fn tab(api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    let given = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let (action, asked) = (given("action"), given("folder"));
    let projects: Vec<PathBuf> = match action.as_str() {
        "check" | "move" => crate::bridge::deploy::known_roots(&api).await.into_iter().map(PathBuf::from).collect(),
        _ => Vec::new(),
    };
    let work = move || {
        let to = || paths::resolved(Path::new(&asked));
        match action.as_str() {
            "state" => state(),
            "check" | "move" if asked.is_empty() => refusal("invalid", "Choose a folder first.".into(), None),
            "check" => {
                let to = to();
                match checked(&to, projects) {
                    Ok((parts, free)) => json!({"ok": true, "folder": text(&to), "parts": parts.json(), "needed": parts.needed(), "free": free, "stops": stops()}),
                    Err(no) => no,
                }
            }
            "move" => start(to(), projects),
            "cancel" => cancel(),
            "delete_old" => match delete_old(&Real, &Book::this(), Disk::this().as_ref(), &old_roots()) {
                Ok(()) => state(),
                Err(error) => refusal("busy", error, None),
            },
            other => refusal("invalid", format!("unknown action '{other}'"), None),
        }
    };
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::gitops::tests::{record_rows, repo_with_worktree, run_git};
    use crate::sandbox::paths::tests::link_folder;

    struct Temp(PathBuf);

    impl Temp {
        fn new(tag: &str) -> Temp {
            let dir = std::env::temp_dir().join(format!("ducky-place-{tag}-{}", crate::api::uuid4()));
            std::fs::create_dir_all(&dir).unwrap();
            Temp(paths::resolved(&dir))
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            paths::remove_tree(&self.0);
        }
    }

    const MB: u64 = 1024 * 1024;

    fn good(free_gb: u64) -> Drive {
        Drive { kind: Kind::Fixed, fs: "NTFS".into(), free: free_gb * 1024 * MB }
    }

    fn ask(folder: &Path, drive: &Drive, needed_gb: u64, kept: &Kept) -> Result<(), Why> {
        judge(folder, drive, needed_gb * 1024 * MB, kept, Os::Windows, "m")
    }

    #[test]
    fn a_folder_with_files_is_refused() {
        let temp = Temp::new("files");
        let none = Kept::default();
        assert_eq!(ask(&temp.0, &good(100), 31, &none), Ok(()));
        assert_eq!(ask(&temp.0.join("new"), &good(100), 31, &none), Ok(()), "a folder still to be made");
        std::fs::write(temp.0.join("photo.jpg"), "x").unwrap();
        assert_eq!(ask(&temp.0, &good(100), 31, &none).unwrap_err().error, "This folder isn't empty.");
    }

    #[test]
    fn too_little_space_names_the_number() {
        let temp = Temp::new("space");
        let said = ask(&temp.0, &good(12), 31, &Kept::default()).unwrap_err();
        assert_eq!((said.code, said.error), ("no_space", format!("{} has 12 GB free; 31 GB needed", drive_name(&temp.0))));
        // Backups stay where they are, so they need no room.
        let parts = Parts { vm: 20_000, sandboxes: 10_000, backups: 99_999 };
        assert_eq!(parts.needed(), 33_000);
        assert_eq!((gb(1536 * MB, false), gb(1536 * MB, true), gb(30 * 1024 * MB + 1, true)), ("1.5".into(), "1.5".into(), "31".into()));
    }

    #[test]
    fn a_long_linux_path_is_refused() {
        let folder = |name: &str| if cfg!(windows) { PathBuf::from(format!(r"C:\{name}")) } else { PathBuf::from(format!("/{name}")) };
        let judged = |name: &str, os| judge(&folder(name), &Drive { fs: "ext4".into(), ..good(100) }, 0, &Kept::default(), os, "ducky-0123456789ab");
        assert_eq!(judged("no-such-ducky", Os::Linux), Ok(()));
        let long = "x".repeat(90);
        assert!(judged(&long, Os::Linux).unwrap_err().error.contains("too long for the VM's sockets"));
        let on_windows = judge(&folder(&long), &good(100), 0, &Kept::default(), Os::Windows, "m");
        assert_eq!(on_windows, Ok(()), "WSL has no socket there");
    }

    #[test]
    fn a_wrong_drive_or_place_is_refused() {
        let temp = Temp::new("place");
        let none = Kept::default();
        for (drive, said) in [
            (Drive { kind: Kind::Network, ..good(100) }, "network drive"),
            (Drive { kind: Kind::Removable, ..good(100) }, "removable drive"),
            (Drive { kind: Kind::Missing, ..good(100) }, "is not connected"),
            (Drive { fs: "exFAT".into(), ..good(100) }, "uses exFAT"),
            (Drive { fs: "FAT32".into(), ..good(100) }, "uses FAT32"),
        ] {
            let error = ask(&temp.0, &drive, 1, &none).unwrap_err().error;
            assert!(error.contains(said), "{error}");
        }
        let inside = temp.0.join("in");
        let there = || vec![temp.0.clone()];
        for (kept, said) in [
            (Kept { projects: there(), ..Kept::default() }, "one of your projects"),
            (Kept { cloud: there(), ..Kept::default() }, "OneDrive"),
            (Kept { system: there(), ..Kept::default() }, "belongs to the system"),
            (Kept { ours: there(), ..Kept::default() }, "Ducky's own data"),
            (Kept { walled: there(), ..Kept::default() }, "your user folder"),
        ] {
            let error = ask(&inside, &good(100), 1, &kept).unwrap_err().error;
            assert!(error.contains(said), "{error}");
        }
        assert!(ask(&temp.0.join("OneDrive - Work").join("d"), &good(100), 1, &none).unwrap_err().error.contains("OneDrive"));
        assert_eq!(ask(Path::new("Ducky"), &good(100), 1, &none).unwrap_err().code, "invalid");
    }

    #[test]
    fn a_macs_drives_and_folders_are_judged() {
        let info = |external: bool, ejectable: bool| format!("<dict>\n\t<key>Ejectable</key>\n\t<{ejectable}/>\n\t<key>Internal</key>\n\t<{}/>\n\t<key>RemovableMediaOrExternalDevice</key>\n\t<{external}/>\n</dict>", !external);
        assert!(!mac_removable(&info(false, false)) && !mac_removable(""));
        assert!(mac_removable(&info(true, false)) && mac_removable(&info(false, true)));
        // APFS is fine, and iCloud is named for what it is.
        let temp = Temp::new("mac");
        let near = if cfg!(windows) { PathBuf::from(r"C:\no-such-ducky") } else { PathBuf::from("/no-such-ducky") };
        let judged = |folder: &Path, fs: &str, kept: &Kept| judge(folder, &Drive { fs: fs.into(), ..good(100) }, 0, kept, Os::MacOs, "ducky-0123456789ab");
        assert_eq!(judged(&near, "apfs", &Kept::default()), Ok(()));
        assert!(judged(&near, "exfat", &Kept::default()).unwrap_err().fix.contains("APFS"));
        let cloud = Kept { cloud: vec![temp.0.clone()], ..Kept::default() };
        assert!(judged(&temp.0.join("in"), "apfs", &cloud).unwrap_err().error.contains("iCloud"));
    }

    /// The real drive of this Mac: a wrong field would refuse every folder.
    #[cfg(target_os = "macos")]
    #[test]
    fn this_macs_own_drive_is_read() {
        let drive = drive_of(Path::new("/Users/no-such-ducky/x"));
        // A Mac in a virtual machine may call its own disk an external one.
        assert!(drive.kind != Kind::Network && drive.fs == "apfs", "{drive:?}");
        assert!(drive.free > 0 && drive.free < u64::MAX);
        let kept = kept_folders(Vec::new());
        assert!(kept.system.contains(&PathBuf::from("/System")) && kept.cloud.iter().any(|dir| dir.ends_with("Library/Mobile Documents")));
    }

    #[test]
    fn each_system_gets_a_cp_it_knows() {
        assert_eq!(cp_args(false, "/a", "/b"), ("cp", vec!["-a", "--sparse=always", "--", "/a", "/b"]));
        assert_eq!(cp_args(true, "/a", "/b"), ("/bin/cp", vec!["-a", "--", "/a", "/b"]));
    }

    #[test]
    fn a_disk_keeps_its_bytes_and_its_holes() {
        let temp = Temp::new("holes");
        let (from, to) = (temp.0.join("lima"), temp.0.join("copy"));
        let vm = from.join("ducky-1");
        std::fs::create_dir_all(&vm).unwrap();
        // Written at its start and in its middle, 64 MB in all.
        let mut disk = std::fs::File::create(vm.join("disk")).unwrap();
        disk.write_all(b"boot").unwrap();
        std::io::Seek::seek(&mut disk, std::io::SeekFrom::Start(30 * MB + 3)).unwrap();
        disk.write_all(b"root").unwrap();
        disk.set_len(64 * MB + 7).unwrap();
        drop(disk);
        std::fs::write(vm.join("lima.yaml"), "vm").unwrap();
        copy_lima(&from, &to, &quiet()).unwrap();
        let copy = to.join("ducky-1").join("disk");
        assert!(std::fs::read(&copy).unwrap() == std::fs::read(vm.join("disk")).unwrap());
        assert_eq!((stamp(&to).files, stamp(&to).bytes), (stamp(&from).files, stamp(&from).bytes), "a move compares these");
        #[cfg(unix)]
        assert!(used(&copy) < 16 * MB, "{} bytes on the drive", used(&copy));

        let stop = quiet();
        stop.store(true, Ordering::SeqCst);
        assert_eq!(copy_lima(&from, &temp.0.join("half"), &stop), Err(CANCELLED.to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn limas_key_stays_private_and_its_sockets_stay_behind() {
        use std::os::unix::fs::PermissionsExt;
        // A short folder: a socket's path has a limit.
        let temp = Temp(PathBuf::from(format!("/tmp/dk-{}", &crate::api::uuid4()[..8])));
        let from = temp.0.join("lima");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("user"), "key").unwrap();
        std::fs::set_permissions(from.join("user"), std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink("user", from.join("link")).unwrap();
        let _left = std::os::unix::net::UnixListener::bind(from.join("ha.sock")).unwrap();
        let to = temp.0.join("copy");
        copy_lima(&from, &to, &quiet()).unwrap();
        assert_eq!(std::fs::metadata(to.join("user")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_link(to.join("link")).unwrap(), Path::new("user"));
        assert!(std::fs::symlink_metadata(to.join("ha.sock")).is_err());
    }

    #[test]
    fn df_names_the_drive() {
        let said = "Filesystem Type 1024-blocks Used Available Capacity Mounted on\n/dev/sdb1 exfat 100 1 99 1% /media/x\n";
        let drive = df_drive(said, |device| device == "/dev/sdb1");
        assert_eq!((drive.kind, drive.fs.as_str(), drive.free), (Kind::Removable, "exfat", 99 * 1024));
        assert_eq!(df_drive("h\nnas:/x nfs4 1 1 1 1% /n\n", |_| false).kind, Kind::Network);
    }

    /// WSL as a move sees it: names, their disks, and every call it got.
    struct Fake {
        names: Mutex<Vec<(String, PathBuf)>>,
        calls: Mutex<Vec<String>>,
        /// A call holding this text fails.
        fail: Option<&'static str>,
        /// The next calls holding this text find the disk still held, so often.
        held: Mutex<(&'static str, u32)>,
        /// So many starts of a distro write something late into this disk.
        late: Mutex<(u32, PathBuf)>,
        /// The machine's distro runs.
        on: AtomicBool,
        /// So many exports have it started beside them.
        back: Mutex<u32>,
    }

    impl Fake {
        fn new(disk: &Disk) -> Fake {
            let names = vec![("Ubuntu".to_string(), PathBuf::new()), (disk.distro(), disk.source())];
            Fake { names: Mutex::new(names), calls: Mutex::default(), fail: None, held: Mutex::default(), late: Mutex::default(), on: AtomicBool::default(), back: Mutex::default() }
        }
        fn names(&self) -> Vec<String> {
            self.names.lock().unwrap().iter().map(|(name, _)| name.clone()).collect()
        }
        fn disk_of(&self, name: &str) -> PathBuf {
            self.names.lock().unwrap().iter().find(|(known, _)| known == name).map(|(_, file)| file.clone()).unwrap()
        }
        fn calls(&self) -> String {
            self.calls.lock().unwrap().join("\n")
        }
    }

    impl Pc for Fake {
        fn run(&self, call: &Call, cancel: &AtomicBool) -> Result<String, String> {
            if cancel.load(Ordering::SeqCst) {
                return Err(CANCELLED.into());
            }
            let line = format!("{} {}", call.program.file_stem().unwrap().to_string_lossy(), call.args.join(" "));
            self.calls.lock().unwrap().push(line.clone());
            if self.fail.is_some_and(|part| line.contains(part)) {
                return Err("it failed".into());
            }
            {
                let mut held = self.held.lock().unwrap();
                if held.1 > 0 && line.contains(held.0) {
                    held.1 -= 1;
                    return Err("wsl failed: The process cannot access the file. Error code: Wsl/Service/ERROR_SHARING_VIOLATION".into());
                }
            }
            if line.contains("--exec") {
                let mut late = self.late.lock().unwrap();
                if late.0 > 0 {
                    late.0 -= 1;
                    let mut disk = std::fs::read(&late.1).unwrap();
                    disk.push(9);
                    std::fs::write(&late.1, disk).unwrap();
                }
            }
            let args: Vec<&str> = call.args.iter().map(String::as_str).collect();
            let mut names = self.names.lock().unwrap();
            match args.as_slice() {
                ["--export", name, file, "--vhd"] => {
                    let from = names.iter().find(|(known, _)| known == name).unwrap().1.clone();
                    std::fs::copy(from, file).unwrap();
                    let mut back = self.back.lock().unwrap();
                    if *back > 0 {
                        *back -= 1;
                        self.on.store(true, Ordering::SeqCst);
                    }
                }
                ["--import-in-place", name, file] => names.push((name.to_string(), PathBuf::from(file))),
                ["--unregister", name] => {
                    let at = names.iter().position(|(known, _)| known == name).unwrap();
                    let _ = std::fs::remove_file(names.remove(at).1);
                }
                ["--list", "--running", ..] => {
                    let on = self.on.load(Ordering::SeqCst);
                    return Ok(names.iter().filter(|(name, _)| on || !name.starts_with("podman-")).map(|(name, _)| format!("{name}\r\n")).collect());
                }
                ["--terminate", name] if name.starts_with("podman-") && !name.ends_with("-copy") => self.on.store(false, Ordering::SeqCst),
                ["--list", ..] => return Ok(names.iter().map(|(name, _)| format!("{name}\r\n")).collect()),
                ["query", ..] => return Ok(names.iter().enumerate().map(|(at, (name, _))| format!("\r\nHKEY_CURRENT_USER\\Lxss\\{{{at}}}\r\n    DistributionName    REG_SZ    {name}\r\n")).collect()),
                ["add", key, .., "/d", to, "/f"] => {
                    let at: usize = key.rsplit('{').next().unwrap().trim_end_matches('}').parse().unwrap();
                    names[at].0 = to.to_string();
                }
                _ if line.starts_with("robocopy") || line.starts_with("cp ") => {
                    drop(names);
                    return Real.run(call, cancel);
                }
                _ => {}
            }
            Ok(String::new())
        }
    }

    struct World {
        temp: Temp,
        book: Book,
        disk: Disk,
        root: PathBuf,
        to: PathBuf,
    }

    /// A Windows machine with a 1 MB disk and one sandbox.
    fn world(tag: &str) -> World {
        let temp = Temp::new(tag);
        let (home, root) = (temp.0.join("podman"), temp.0.join("old").join("sandboxes"));
        std::fs::create_dir_all(home.join("data").join("dist")).unwrap();
        std::fs::write(home.join("data").join("dist").join("ext4.vhdx"), vec![7u8; MB as usize]).unwrap();
        std::fs::create_dir_all(root.join("chat-1").join("work")).unwrap();
        // Every Windows root has one ([`super::super::wsl::mount_marker`]).
        std::fs::write(root.join(".ducky-mount-1a2b3c4d"), "").unwrap();
        std::fs::write(root.join("chat-1").join(".last_used"), "5").unwrap();
        std::fs::write(root.join("chat-1").join("work").join("a.txt"), "hello").unwrap();
        World {
            book: Book(temp.0.join("data")),
            disk: Disk { lima: false, machine: "uefn-ducky-1a2b".into(), home, limactl: "limactl".into(), chosen: None },
            to: temp.0.join("new"),
            root,
            temp,
        }
    }

    impl World {
        fn go(&self, pc: &dyn Pc, job: &Job) -> Result<(), String> {
            run_move(pc, &self.book, Some(&self.disk), std::slice::from_ref(&self.root), job)
        }
        fn job(&self) -> Job {
            Job::new(self.to.clone(), 0)
        }
        fn old_is_whole(&self) {
            assert_eq!(std::fs::read_to_string(self.root.join("chat-1").join("work").join("a.txt")).unwrap(), "hello");
            assert_eq!(std::fs::metadata(self.disk.source()).unwrap().len(), MB);
        }
    }

    #[test]
    fn a_move_proves_the_copy_then_switches_and_keeps_the_old_one() {
        let w = world("move");
        let pc = Fake::new(&w.disk);
        w.go(&pc, &w.job()).unwrap();
        assert_eq!(w.book.folder(), Some(w.to.clone()));
        assert_eq!(std::fs::read_to_string(w.to.join("sandboxes").join("chat-1").join("work").join("a.txt")).unwrap(), "hello");
        assert_eq!(pc.disk_of(&w.disk.distro()), w.to.join("vm").join("ext4.vhdx"), "Podman's machine name is the new disk");
        assert_eq!(pc.disk_of(&w.disk.old_name()), w.disk.source());
        w.old_is_whole();
        assert!(w.book.unfinished().is_none());
        let calls = pc.calls();
        assert!(calls.find("--exec /bin/true").unwrap() < calls.find("reg add").unwrap(), "{calls}");

        delete_old(&pc, &w.book, Some(&w.disk), std::slice::from_ref(&w.root)).unwrap();
        assert_eq!(pc.names(), ["Ubuntu".to_string(), w.disk.distro()]);
        assert!(!w.root.join("chat-1").exists() && w.to.join("vm").join("ext4.vhdx").is_file());
        assert!(!w.root.join(".ducky-mount-1a2b3c4d").exists(), "a file in the old root goes too");
        assert_eq!(w.book.folder(), Some(w.to.clone()));
        assert!(delete_old(&pc, &w.book, Some(&w.disk), std::slice::from_ref(&w.root)).is_err(), "nothing left to delete");
    }

    #[test]
    fn a_crash_between_steps_keeps_the_old_disk() {
        // Killed during the copy: a half file and a registered copy.
        let w = world("crash");
        let pc = Fake::new(&w.disk);
        w.book.note("copying", &w.to).unwrap();
        std::fs::create_dir_all(w.to.join("vm")).unwrap();
        let half = w.to.join("vm").join("ext4.vhdx");
        std::fs::write(&half, "half").unwrap();
        pc.names.lock().unwrap().push((w.disk.copy_name(), half.clone()));
        settle(&pc, &w.book, &w.disk);
        assert_eq!(w.book.folder(), None);
        assert!(undo(&pc, Some(&w.disk), &w.to, &[]));
        assert!(!half.exists());
        assert_eq!(pc.names(), ["Ubuntu".to_string(), w.disk.distro()]);
        w.old_is_whole();

        // Killed in the switch, after each rename and before the folder was saved.
        for renames in 0..=2 {
            let w = world("switch");
            let pc = Fake::new(&w.disk);
            copy_disk_in(&pc, &w.disk, &w.to, &|_| {}, &quiet()).unwrap();
            w.book.note("switching", &w.to).unwrap();
            if renames > 0 {
                rename_distro(&pc, &w.disk.distro(), &w.disk.old_name()).unwrap();
            }
            if renames > 1 {
                rename_distro(&pc, &w.disk.copy_name(), &w.disk.distro()).unwrap();
            }
            settle(&pc, &w.book, &w.disk);
            assert_eq!(pc.disk_of(&w.disk.distro()), w.disk.source(), "{renames} renames");
            assert_eq!(w.book.unfinished().unwrap().0, "copying", "the copy is still to be taken away");
            w.old_is_whole();
        }

        // Killed after the folder was saved: the move is finished forward.
        let w = world("saved");
        let pc = Fake::new(&w.disk);
        copy_disk_in(&pc, &w.disk, &w.to, &|_| {}, &quiet()).unwrap();
        forward(&pc, &w.disk, &w.to).unwrap();
        w.book.note("switching", &w.to).unwrap();
        Book::write(&w.book.pointer(), &json!({"sandbox_data_dir": text(&w.to)})).unwrap();
        settle(&pc, &w.book, &w.disk);
        assert_eq!(pc.disk_of(&w.disk.distro()), w.to.join("vm").join("ext4.vhdx"));
        assert!(w.book.unfinished().is_none());
    }

    #[test]
    fn a_failure_at_any_call_leaves_the_old_place_in_use() {
        for step in ["--export", "--import-in-place", "--exec", "robocopy", "cp -a", "reg add", "--list"] {
            if step == if cfg!(windows) { "cp -a" } else { "robocopy" } {
                continue;
            }
            let w = world("fail");
            let pc = Fake { fail: Some(step), ..Fake::new(&w.disk) };
            assert!(w.go(&pc, &w.job()).is_err(), "{step}");
            assert_eq!(w.book.folder(), None, "{step}");
            assert_eq!(pc.disk_of(&w.disk.distro()), w.disk.source(), "{step}");
            assert!(!w.to.join("sandboxes").exists(), "{step}");
            w.old_is_whole();
        }
    }

    /// A snapshot failed on it: the VM ran again while its disk was copied, and no Ducky had
    /// started it for work.
    #[test]
    fn a_vm_that_is_back_after_its_stop_is_ended_before_its_disk_is_copied() {
        for on in [true, false] {
            let w = world("back");
            let pc = Fake { on: AtomicBool::new(on), ..Fake::new(&w.disk) };
            copy_disk_in(&pc, &w.disk, &w.to, &|_| {}, &quiet()).unwrap();
            let calls = pc.calls();
            let ended = calls.lines().position(|line| line.ends_with(&format!("--terminate {}", w.disk.distro())));
            assert_eq!(ended.is_some(), on, "{calls}");
            assert!(ended < calls.lines().position(|line| line.contains("--export")), "{calls}");
            assert!(!calls.contains("--terminate Ubuntu"), "{calls}");
        }
    }

    /// The same, but started while the copy was on its way: that copy is never taken, even when
    /// the disk looks unchanged. It is copied again, and given up after the third.
    #[test]
    fn a_vm_that_starts_beside_the_copy_is_ended_and_copied_again() {
        for (back, late, copies) in [(1, 0, 2), (2, 0, 3), (0, 1, 2), (0, 2, 3), (3, 0, 3), (0, 3, 3)] {
            let w = world("beside");
            let pc = Fake { back: Mutex::new(back), late: Mutex::new((late, w.disk.source())), ..Fake::new(&w.disk) };
            let done = copy_disk_in(&pc, &w.disk, &w.to, &|_| {}, &quiet());
            let calls = pc.calls();
            assert_eq!(calls.matches("--export").count(), copies, "{calls}");
            if back + late == 3 {
                assert!(done.unwrap_err().contains("was started"), "{calls}");
                assert_eq!(pc.names(), ["Ubuntu".to_string(), w.disk.distro()]);
                assert!(!w.to.join("vm").exists());
                continue;
            }
            done.unwrap();
            let ended = calls.lines().filter(|line| line.ends_with(&format!("--terminate {}", w.disk.distro()))).count();
            assert_eq!(ended, back as usize, "{calls}");
            assert_eq!(std::fs::read(w.to.join("vm").join("ext4.vhdx")).unwrap(), std::fs::read(w.disk.source()).unwrap());
            assert_eq!(pc.names(), ["Ubuntu".to_string(), w.disk.distro(), w.disk.copy_name()], "one copy is registered");
        }
    }

    /// A snapshot right after the VM's stop failed on it (Windows Server 2025, WSL 3.0.5).
    #[test]
    fn a_disk_windows_still_holds_is_asked_for_again() {
        for step in ["--export", "--import-in-place", "--exec"] {
            let w = world("held");
            let pc = Fake { held: Mutex::new((step, 2)), ..Fake::new(&w.disk) };
            copy_disk_in(&pc, &w.disk, &w.to, &|_| {}, &quiet()).unwrap();
            assert_eq!(pc.calls().matches(step).count(), 3, "{step}");
            assert_eq!(std::fs::metadata(w.to.join("vm").join("ext4.vhdx")).unwrap().len(), MB, "{step}");
        }
        // Any other failure is not tried again.
        let w = world("other");
        let pc = Fake { fail: Some("--export"), ..Fake::new(&w.disk) };
        assert!(copy_disk_in(&pc, &w.disk, &w.to, &|_| {}, &quiet()).is_err());
        assert_eq!(pc.calls().matches("--export").count(), 1);
    }

    /// WSL 3 never lets go of a stopped machine's disk while another distro runs: every move and
    /// every snapshot failed after 90 seconds.
    #[test]
    fn a_disk_wsl_never_lets_go_of_is_copied_beside_it() {
        let w = world("kept");
        let pc = Fake { held: Mutex::new(("--export", u32::MAX)), ..Fake::new(&w.disk) };
        w.go(&pc, &w.job()).unwrap();
        let copy = w.to.join("vm").join("ext4.vhdx");
        assert_eq!(pc.disk_of(&w.disk.distro()), copy);
        assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(pc.disk_of(&w.disk.old_name())).unwrap());
        assert!(pc.calls().contains("--exec /bin/true"), "this copy is started once too");
        w.old_is_whole();

        // The rest of the old disk is written when the copy starts: a second copy has it.
        let w = world("late");
        let pc = Fake { held: Mutex::new(("--export", u32::MAX)), late: Mutex::new((1, w.disk.source())), ..Fake::new(&w.disk) };
        copy_disk_in(&pc, &w.disk, &w.to, &|_| {}, &quiet()).unwrap();
        let copy = std::fs::read(w.to.join("vm").join("ext4.vhdx")).unwrap();
        assert_eq!((copy.len() as u64, copy.last()), (MB + 1, Some(&9)));
        assert_eq!(pc.calls().matches("--exec").count(), 2, "the second copy is started too");
        assert_eq!(pc.names(), ["Ubuntu".to_string(), w.disk.distro(), w.disk.copy_name()], "one copy is registered");
        // Changed beside every copy: something starts the VM again and again.
        let w = world("started");
        let pc = Fake { held: Mutex::new(("--export", u32::MAX)), late: Mutex::new((3, w.disk.source())), ..Fake::new(&w.disk) };
        assert!(copy_disk_in(&pc, &w.disk, &w.to, &|_| {}, &quiet()).unwrap_err().contains("was started"));
        assert_eq!(pc.names(), ["Ubuntu".to_string(), w.disk.distro()]);
        assert!(!w.to.join("vm").exists());

        let (from, to, stop) = (w.disk.source(), w.temp.0.join("half"), quiet());
        stop.store(true, Ordering::SeqCst);
        assert_eq!(copy_held(&from, &to, &stop), Err(CANCELLED.to_string()));
        assert!(copy_held(&w.temp.0.join("none"), &to, &quiet()).is_err());
    }

    #[test]
    fn no_shutdown_is_ever_sent() {
        let w = world("shutdown");
        let pc = Fake::new(&w.disk);
        w.go(&pc, &w.job()).unwrap();
        delete_old(&pc, &w.book, Some(&w.disk), std::slice::from_ref(&w.root)).unwrap();
        let calls = pc.calls();
        assert!(!calls.contains("--shutdown"), "{calls}");
        let own = format!("podman-{}", w.disk.machine);
        for line in calls.lines().filter(|line| line.contains("--terminate") || line.contains("--unregister")) {
            assert!(line.contains(&own), "only Ducky's distros: {line}");
        }
        let source = include_str!("place.rs");
        assert!(!source[..source.find("#[cfg(test)]\nmod tests").unwrap_or(source.len())].contains("\"--shutdown\""));
    }

    #[test]
    fn a_worktree_works_after_the_move() {
        let w = world("tree");
        let base = w.temp.0.join("git");
        let (repo, made, _) = repo_with_worktree(&base);
        // The helper's sandbox, as chat-2 of the old root.
        run_git(&["worktree", "remove", "--force", &text(&made.join("work").join("wt"))], &repo);
        let sandbox = w.root.join("chat-2");
        let tree = sandbox.join("work").join("wt");
        std::fs::create_dir_all(sandbox.join("work")).unwrap();
        std::fs::write(sandbox.join(".last_used"), "5").unwrap();
        run_git(&["worktree", "add", "-q", "--detach", &text(&tree), "HEAD"], &repo);
        record_rows(&sandbox, &[(&repo, &tree)]);
        w.go(&Fake::new(&w.disk), &w.job()).unwrap();
        let copy = w.to.join("sandboxes").join("chat-2");
        assert_eq!(worktrees(&copy).len(), 1, "the record and the repo both name the copy");
        run_git(&["status", "--short"], &copy.join("work").join("wt"));

        // A failure after the repair points the repo back.
        let again = Job::new(w.temp.0.join("third"), 0);
        std::fs::remove_file(w.book.pointer()).unwrap();
        repair_back(&sandbox);
        assert_eq!(worktrees(&sandbox).len(), 1);
        let second = Fake { fail: Some("reg add"), ..Fake::new(&w.disk) };
        assert!(w.go(&second, &again).is_err());
        assert_eq!(worktrees(&sandbox).len(), 1, "the old worktree works again");
    }

    #[test]
    fn links_are_copied_as_links() {
        let w = world("links");
        let work = w.root.join("chat-1").join("work");
        let outside = w.temp.0.join("outside");
        for dir in [&outside, &work.join("store")] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("kept.txt"), "kept").unwrap();
        }
        link_folder(&outside, &work.join("out"));
        link_folder(&work.join("store"), &work.join("own"));
        w.go(&Fake::new(&w.disk), &w.job()).unwrap();
        let copy = w.to.join("sandboxes").join("chat-1").join("work");
        for name in ["out", "own"] {
            assert!(std::fs::symlink_metadata(copy.join(name)).unwrap().is_symlink(), "{name}");
        }
        assert_eq!(paths::norm(&copy.join("out")), paths::norm(&outside));
        assert_eq!(paths::norm(&copy.join("own")), paths::norm(&copy.join("store")), "its own old sandbox became the copy");
        delete_old(&Fake { names: Mutex::new(vec![(w.disk.distro(), PathBuf::new())]), ..Fake::new(&w.disk) }, &w.book, Some(&w.disk), std::slice::from_ref(&w.root)).unwrap();
        assert!(outside.join("kept.txt").is_file() && copy.join("own").join("kept.txt").is_file());
    }

    #[test]
    fn a_cancel_changes_no_setting() {
        let w = world("cancel");
        let (pc, job) = (Fake::new(&w.disk), w.job());
        job.cancel.store(true, Ordering::SeqCst);
        assert_eq!(w.go(&pc, &job), Err(CANCELLED.into()));
        *job.end.lock().unwrap() = Some(Err(CANCELLED.into()));
        assert_eq!(job.json()["state"], "cancelled");
        assert_eq!(w.book.folder(), None);
        assert_eq!(pc.names(), ["Ubuntu".to_string(), w.disk.distro()]);
        assert!(w.book.unfinished().is_none() && !w.to.join("sandboxes").exists());
        w.old_is_whole();
    }

    #[test]
    fn only_duckys_own_things_leave_the_old_root() {
        let w = world("own");
        for other in ["release-tree", ".walls-probe", ".ducky-kube-checked"] {
            std::fs::create_dir_all(w.root.join(other)).unwrap();
        }
        std::fs::write(w.root.join("networks.json"), "{}").unwrap();
        let names: Vec<_> = sources(std::slice::from_ref(&w.root)).into_iter().map(|(_, name)| name.to_string_lossy().into_owned()).collect();
        assert_eq!(names, [".ducky-kube-checked", ".ducky-mount-1a2b3c4d", "chat-1", "networks.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn another_duckys_vm_in_the_same_home_is_seen() {
        let temp = Temp::new("others");
        for name in ["ducky-0123456789ab", "ducky-aaaaaaaaaaaa", "ducky-0123456789ab-k8s", "_config"] {
            std::fs::create_dir_all(temp.0.join(name)).unwrap();
        }
        let disk = Disk { lima: true, machine: "ducky-0123456789ab".into(), home: temp.0.clone(), limactl: PathBuf::from("limactl"), chosen: None };
        assert_eq!(disk.others(), ["ducky-aaaaaaaaaaaa"], "not its own, nor its own cluster's");
        assert!(Disk { lima: false, ..disk }.others().is_empty(), "Windows gives each Ducky its own disk");
    }

    /// Two Duckys, one move: the second is told no until the first is done.
    #[test]
    fn one_move_holds_the_lock_and_lets_it_go() {
        let temp = Temp::new("lock");
        let book = || Book(temp.0.join("data"));
        let held = book().lock().expect("a free lock is taken");
        assert!(book().lock().is_none(), "a move runs");
        drop(held);
        assert!(book().lock().is_some());
    }

    /// Lima as a copy sees it: each start's home, which must be short enough for its sockets.
    #[cfg(unix)]
    #[derive(Default)]
    struct Lima(Mutex<Vec<PathBuf>>);

    #[cfg(unix)]
    impl Pc for Lima {
        fn run(&self, call: &Call, cancel: &AtomicBool) -> Result<String, String> {
            if call.program != Path::new("limactl") {
                return Real.run(call, cancel);
            }
            if call.args[0] == "start" {
                let (home, vm) = (PathBuf::from(&call.env[0].1), call.args.last().unwrap());
                assert!(crate::sandbox::vm::macos::socket_fits(&home, vm), "{}", home.display());
                assert!(home.join(vm).join("lima.yaml").is_file() && home.join("_config").join("user").is_file());
                std::fs::write(home.join(vm).join("disk"), "started").unwrap();
                self.0.lock().unwrap().push(home);
            }
            Ok(String::new())
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_in_a_long_folder_starts_from_a_short_one() {
        // Short by itself: a Mac's temp folder is long already.
        let temp = Temp(PathBuf::from(format!("/tmp/dl-{}", &crate::api::uuid4()[..8])));
        let disk = Disk { lima: true, machine: "ducky-0123456789ab".into(), home: temp.0.join(".ducky-lima"), limactl: "limactl".into(), chosen: None };
        for (file, text) in [("_config/user", "key"), ("ducky-0123456789ab/lima.yaml", "vm"), ("ducky-0123456789ab/disk", "mine")] {
            let file = disk.home.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        let read = |home: &Path| std::fs::read_to_string(home.join(&disk.machine).join("disk")).unwrap();
        let (long, near) = (temp.0.join("x".repeat(90)), temp.0.join("near"));
        for to in [&long, &near] {
            std::fs::create_dir_all(to).unwrap();
            let pc = Lima::default();
            copy_disk_in(&pc, &disk, to, &|_| {}, &quiet()).unwrap();
            let home = if to == &long { disk.short_home() } else { near.join("lima") };
            assert_eq!(*pc.0.lock().unwrap(), [home]);
            assert_eq!((read(&to.join("lima")), read(&disk.home)), ("started".into(), "mine".into()), "the copy itself was started");
            assert!(!disk.short_home().exists() && disk.home.join("_config").join("user").is_file());
        }
    }

    // Lima never runs on Windows, where a link to a folder isn't removed as a file either.
    #[cfg(unix)]
    #[test]
    fn a_lima_home_becomes_a_link_and_comes_back() {
        let temp = Temp::new("lima");
        let disk = Disk { lima: true, machine: "ducky-1".into(), home: temp.0.join(".ducky-lima"), limactl: "limactl".into(), chosen: None };
        let to = temp.0.join("new");
        std::fs::create_dir_all(disk.home.join("ducky-1")).unwrap();
        std::fs::create_dir_all(to.join("lima").join("ducky-1")).unwrap();
        std::fs::write(to.join("lima").join("ducky-1").join("lima.yaml"), "mounts:\n- location: \"/old/sandboxes\"\n").unwrap();
        remount(&to.join("lima"), Path::new("/old/sandboxes"), Path::new("/new/sandboxes"), &disk).unwrap();
        assert!(std::fs::read_to_string(to.join("lima").join("ducky-1").join("lima.yaml")).unwrap().contains("\"/new/sandboxes\""));
        forward(&Real, &disk, &to).unwrap();
        forward(&Real, &disk, &to).unwrap();
        assert_eq!(std::fs::read_link(&disk.home).unwrap(), to.join("lima"));
        back(&Real, &disk).unwrap();
        assert!(!std::fs::symlink_metadata(&disk.home).unwrap().is_symlink() && disk.home.join("ducky-1").is_dir());
        back(&Real, &disk).unwrap();
    }
}
