//! A build into a folder or a file instead of an image.
//!
//! `podman build --output` doesn't work with the remote client, which is how Windows talks to
//! the VM. So the build makes a normal image under its staging name, a container is made from
//! it and never started, its files are exported as one archive, and both are dropped.
//!
//! The archive is unpacked in a private folder no sandbox program can write to: one that could
//! swap a folder for a link meanwhile would steer Ducky's writes out of the sandbox. The
//! finished folder is moved into place whole. An old one is replaced only when Ducky made it,
//! which a list outside the sandbox remembers.

#![allow(clippy::disallowed_methods)] // sync code; async callers wrap it in spawn_blocking

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use super::Options;
use crate::sandbox::paths;
use crate::sandbox::vm::{Engine, JobSpec, OperationKey, OwnerKey};

/// Copying the files of a big image takes a while.
const COPY_TIMEOUT: Duration = Duration::from_secs(1800);
const MAX_BYTES: u64 = 20 << 30;
const MAX_ENTRIES: u64 = 500_000;
/// A name or link target longer than this is no real one.
const MAX_NAME: u64 = 1 << 20;
const BLOCK: usize = 512;
/// An image from `scratch` has no command, and a container needs one. It never runs.
const NO_COMMAND: &str = "/ducky-never-runs";

/// Where a build's result goes.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Output {
    #[default]
    Image,
    /// A folder in the sandbox.
    Folder(String),
    /// One tar file in the sandbox.
    Tar(String),
    /// Only run it: a test or lint stage, of which only the result counts.
    Nothing,
}

pub fn parse(options: &Options) -> Result<Output, String> {
    let text = options.output.as_deref().unwrap_or_default().trim();
    let named = |path: &str| {
        let path = path.trim();
        if path.is_empty() { Err("Say where the build's files go, e.g. folder:work/dist.".to_string()) } else { Ok(path.to_string()) }
    };
    match text {
        "" | "image" => Ok(Output::Image),
        "none" => Ok(Output::Nothing),
        _ => match text.split_once(':') {
            Some(("folder", path)) => named(path).map(Output::Folder),
            Some(("tar", _)) if options.platforms.len() > 1 => Err("A tar file holds one platform. Use folder:<path>: each platform gets its own folder.".into()),
            Some(("tar", path)) => named(path).map(Output::Tar),
            _ => Err(format!("'{text}' is not an output: use image, folder:<path>, tar:<path> or none.")),
        },
    }
}

/// The arguments for `podman build`: always none, the files are copied out afterwards
/// ([`deliver`]). An output that makes no sense is refused here, before the build.
pub fn args(options: &Options) -> Result<Vec<String>, String> {
    parse(options).map(|_| Vec::new())
}

/// Where the files go on this PC, checked before the build starts. None: no files.
pub fn destination(output: &Output, sandbox: &Path, conv_id: &str, context: &Path) -> Result<Option<PathBuf>, String> {
    let (Output::Folder(given) | Output::Tar(given)) = output else { return Ok(None) };
    let path = Path::new(given);
    let climbs = path.components().any(|part| part == Component::ParentDir);
    let path = if path.is_absolute() { path.to_path_buf() } else { sandbox.join(path) };
    let work = sandbox.join("work");
    if climbs || !paths::is_sandbox_path(&path, conv_id) || !paths::is_inside(&path, &work) {
        return Err(format!("The output '{given}' must be inside this sandbox's work folder."));
    }
    if paths::is_inside(&work, &path) || paths::is_inside(context, &path) {
        return Err(format!("The output '{given}' would replace the build's own files. Use a folder of its own, e.g. work/dist."));
    }
    may_replace(&path, &ledger_path(conv_id)?)?;
    Ok(Some(path))
}

// ---------------------------------------------------------------- what Ducky made

static LEDGER: Mutex<()> = Mutex::new(());

fn ledger_path(conv_id: &str) -> Result<PathBuf, String> {
    Ok(crate::app_data_dir().join("sandbox-builds").join("outputs").join(format!("{}.json", paths::valid_conv(conv_id)?)))
}

fn ledger_key(path: &Path) -> String {
    paths::norm(path).to_string_lossy().into_owned()
}

/// What tells this file or folder from another one of the same name: when it was made and, on
/// Linux, where some disks don't know that, its number on the disk.
fn made_at(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    let made = meta.created().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map(|at| at.as_nanos());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!("{}:{}:{}", meta.dev(), meta.ino(), made.unwrap_or(0)))
    }
    #[cfg(not(unix))]
    made.map(|at| at.to_string())
}

fn read_ledger(ledger: &Path) -> BTreeMap<String, String> {
    fs::read(ledger).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

fn remember(path: &Path, ledger: &Path) -> Result<(), String> {
    let _held = LEDGER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut made = read_ledger(ledger);
    made.retain(|path, _| Path::new(path).exists());
    if let Some(at) = made_at(path) {
        made.insert(ledger_key(path), at);
    }
    if let Some(dir) = ledger.parent() {
        fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    fs::write(ledger, serde_json::to_vec(&made).map_err(|error| error.to_string())?).map_err(|error| error.to_string())
}

fn may_replace(path: &Path, ledger: &Path) -> Result<(), String> {
    let Ok(meta) = fs::symlink_metadata(path) else { return Ok(()) };
    let empty = meta.is_dir() && !meta.file_type().is_symlink() && fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none());
    let ours = || made_at(path).is_some_and(|at| read_ledger(ledger).get(&ledger_key(path)) == Some(&at));
    if empty || ours() {
        return Ok(());
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    Err(format!("'{name}' is already there and no build made it, so it stays. Choose another output, or move it away first."))
}

// ---------------------------------------------------------------- copying the files out

/// What a build put on this PC.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Made {
    pub path: PathBuf,
    pub files: u64,
    pub bytes: u64,
    /// Devices, and links to folders that Windows can't hold here, by name.
    pub left_out: Vec<String>,
}

impl Made {
    /// `work/dist/server, 1 file, 9 MB`; the path as it stands in the sandbox.
    pub fn text(&self, sandbox: &Path) -> String {
        let path = self.path.strip_prefix(sandbox).unwrap_or(&self.path).to_string_lossy().replace('\\', "/");
        let left = match self.left_out.len() {
            0 => String::new(),
            n => format!("; {n} left out that a folder here can't hold, like {}", self.left_out.iter().take(3).cloned().collect::<Vec<_>>().join(", ")),
        };
        format!("{path}, {} file{}, {}{left}", self.files, if self.files == 1 { "" } else { "s" }, size_text(self.bytes))
    }
}

fn size_text(bytes: u64) -> String {
    match bytes {
        0..=999 => format!("{bytes} bytes"),
        1_000..=999_999 => format!("{} KB", (bytes as f64 / 1e3).round()),
        1_000_000..=999_999_999 => format!("{} MB", (bytes as f64 / 1e6).round()),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

/// A finished build whose image is no image to keep.
pub struct Built<'a> {
    pub output: &'a Output,
    /// The image's staging name.
    pub staging: &'a str,
    pub build: u64,
    pub platforms: &'a [String],
    /// From [`destination`].
    pub dest: Option<&'a Path>,
    pub conv_id: &'a str,
}

/// Where a build's files are unpacked before they move into place: in the sandboxes' own folder,
/// the only one Linux' and macOS' VM sees. The same disk, so moving is a rename; the name is no
/// chat's, so no sandbox may write there.
fn private_folder() -> Result<PathBuf, String> {
    Ok(paths::ensure_root()?.join(".ducky-build-output"))
}

/// After a good build with an output that is no image: its files are put in place and the
/// image is dropped, also when that fails. None: nothing to put anywhere.
/// `to_box` is a path as Podman's client sees it.
pub fn deliver(engine: &dyn Engine, owner: &OwnerKey, built: &Built, to_box: &dyn Fn(&Path) -> Option<String>) -> Result<Option<Made>, String> {
    let run = |args: &[String]| -> Result<(), String> {
        let job = JobSpec { program: "podman".into(), args: args.to_vec(), cwd: None, env: Vec::new(), timeout: COPY_TIMEOUT };
        let out = engine.run(&OperationKey(format!("build-output-{}", crate::api::uuid4())), owner, &job).map_err(|error| error.to_string())?;
        if out.exit_code == 0 { Ok(()) } else { Err(super::clean(String::from_utf8_lossy(&out.stderr).trim())) }
    };
    let place = Place {
        container: format!("ducky-{}-output-{}", super::short(owner), built.build),
        to_box,
        inside: &|path| paths::is_sandbox_path(path, built.conv_id),
        private: private_folder()?,
        ledger: ledger_path(built.conv_id)?,
    };
    deliver_with(&run, built, &place)
}

type Runs<'a> = &'a dyn Fn(&[String]) -> Result<(), String>;

struct Place<'a> {
    /// The name of the container the files come from.
    container: String,
    to_box: &'a dyn Fn(&Path) -> Option<String>,
    /// Whether a path is still in the chat's sandbox, links followed.
    inside: &'a dyn Fn(&Path) -> bool,
    private: PathBuf,
    ledger: PathBuf,
}

fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

fn deliver_with(run: Runs, built: &Built, place: &Place) -> Result<Option<Made>, String> {
    if *built.output == Output::Image {
        return Ok(None);
    }
    let side = place.private.join(crate::api::uuid4());
    let made = match built.dest {
        Some(dest) if *built.output != Output::Nothing => copy_out(run, built, place, &side, dest).map(Some),
        _ => Ok(None),
    };
    let _ = fs::remove_dir_all(&side);
    // Only this name goes: a cached build can share its image with one the chat keeps.
    // `--no-prune` keeps the layers, so the next build still finds them in the cache.
    let _ = run(&words(&["rmi", "--no-prune", built.staging]));
    made
}

fn copy_out(run: Runs, built: &Built, place: &Place, side: &Path, dest: &Path) -> Result<Made, String> {
    let container = place.container.as_str();
    fs::create_dir_all(side).map_err(|error| format!("Couldn't make room for the build's files: {error}"))?;
    let export = |platform: Option<&str>, to: &Path| -> Result<(), String> {
        let to = (place.to_box)(to).ok_or("Ducky's Linux VM can't reach the folder for the build's files.")?;
        let mut create = words(&["create", "--pull=never", "--network=none", "--name", container]);
        create.extend(platform.map(|platform| format!("--platform={platform}")));
        create.extend(words(&[built.staging, NO_COMMAND]));
        let copied = run(&create).and_then(|()| run(&words(&["export", "-o", &to, container])));
        // `-v`: with the volumes the image declares.
        let _ = run(&words(&["rm", "-f", "-v", container]));
        copied.map_err(|error| format!("Couldn't copy the build's files out: {error}"))
    };
    let mut made = Made { path: dest.to_path_buf(), ..Default::default() };
    let ready = side.join("ready");
    let archive = side.join("files.tar");
    if matches!(built.output, Output::Tar(_)) {
        export(built.platforms.first().map(String::as_str), &ready)?;
        made.files = 1;
        made.bytes = fs::metadata(&ready).map_err(|error| error.to_string())?.len();
    } else {
        let several = built.platforms.len() > 1;
        let platforms: Vec<Option<&str>> = if built.platforms.is_empty() { vec![None] } else { built.platforms.iter().map(|p| Some(p.as_str())).collect() };
        for platform in platforms {
            let into = match platform.filter(|_| several) {
                Some(platform) => ready.join(platform.replace('/', "_")),
                None => ready.clone(),
            };
            export(platform, &archive)?;
            unpack(&mut BufReader::new(File::open(&archive).map_err(|error| error.to_string())?), &into, &mut made)?;
            fs::remove_file(&archive).map_err(|error| error.to_string())?;
        }
    }
    // Again, right before: the build took its time, and a program may have put a link there.
    if !(place.inside)(dest) {
        return Err("The output's folder leads out of this sandbox now, so nothing was copied.".into());
    }
    may_replace(dest, &place.ledger)?;
    swap(&ready, dest, &side.join("old"), &place.ledger)?;
    Ok(made)
}

/// `ready` takes `dest`'s place in one move; the old one comes back when that fails.
fn swap(ready: &Path, dest: &Path, old: &Path, ledger: &Path) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let had = fs::symlink_metadata(dest).is_ok();
    if had {
        fs::rename(dest, old).map_err(|error| format!("Couldn't replace the last output, it is unchanged (is a file in it open?): {error}"))?;
    }
    if let Err(error) = fs::rename(ready, dest) {
        if had {
            let _ = fs::rename(old, dest);
        }
        return Err(format!("Couldn't put the build's files in place: {error}"));
    }
    remember(dest, ledger)
}

// ---------------------------------------------------------------- the archive

fn text(bytes: &[u8]) -> Result<String, String> {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    String::from_utf8(bytes[..end].to_vec()).map_err(|_| "A file name in the build's output is not readable text.".into())
}

fn number(bytes: &[u8]) -> Result<u64, String> {
    const BAD: &str = "The build's files came damaged (a bad number).";
    if bytes[0] & 0x80 != 0 {
        // Sizes above 8 GB are written as plain bytes.
        return bytes[1..].iter().try_fold(u64::from(bytes[0] & 0x7f), |value, byte| value.checked_mul(256)?.checked_add(u64::from(*byte))).ok_or_else(|| BAD.into());
    }
    let digits = text(bytes)?;
    match digits.trim() {
        "" => Ok(0),
        digits => u64::from_str_radix(digits, 8).map_err(|_| BAD.into()),
    }
}

/// An entry's name inside the folder; empty for the folder itself.
fn entry_name(raw: &str) -> Result<String, String> {
    let parts: Vec<&str> = raw.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
    if parts.contains(&"..") {
        return Err(format!("The build's output holds a name that leaves its folder ({raw}), so nothing was copied."));
    }
    if cfg!(windows) {
        if let Some(bad) = parts.iter().find(|part| !windows_name(part)) {
            return Err(format!("Windows can't hold a file called '{bad}' ({raw}), so nothing was copied. Use tar:<path> as the output, or copy only what you need into the last stage."));
        }
    }
    Ok(parts.join("/"))
}

fn windows_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.ends_with(|c: char| c.is_ascii_digit()));
    !device && !name.ends_with(['.', ' ']) && !name.contains(|c: char| c.is_control() || "<>:\"|?*\\".contains(c))
}

/// Where the link at `path` leads, as a name inside the folder. An absolute target starts at
/// the image's root, which is the folder; a relative one that climbs out of it is refused.
fn link_target(path: &str, target: &str) -> Result<String, String> {
    let absolute = target.starts_with('/');
    let mut at: Vec<&str> = if absolute { Vec::new() } else { path.split('/').collect() };
    at.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." if at.pop().is_none() && !absolute => {
                return Err(format!("The build's output holds a link that leaves its folder ({path} -> {target}), so nothing was copied."));
            }
            ".." => {}
            part => at.push(part),
        }
    }
    Ok(at.join("/"))
}

/// What a link finally names, with the links on the way followed.
#[cfg_attr(not(windows), allow(dead_code))]
fn follow(links: &BTreeMap<String, String>, name: &str) -> Option<String> {
    let mut name = name.to_string();
    for _ in 0..40 {
        let ends = name.match_indices('/').map(|(at, _)| at).chain([name.len()]);
        let found = ends.into_iter().find_map(|end| links.get(&name[..end]).map(|target| (end, target)));
        let Some((end, target)) = found else { return Some(name) };
        let rest = name[end..].trim_start_matches('/');
        name = [target.as_str(), rest].iter().filter(|part| !part.is_empty()).copied().collect::<Vec<_>>().join("/");
    }
    None
}

fn taken(name: &str, error: io::Error) -> String {
    if error.kind() == io::ErrorKind::AlreadyExists {
        format!("The build's output holds '{name}' twice (or two names that differ only in upper and lower case), so nothing was copied.")
    } else {
        format!("Couldn't write '{name}': {error}")
    }
}

/// Folders and files the engine puts into each container; not the image's.
fn engines_own(name: &str) -> bool {
    matches!(name, "dev" | "proc" | "sys" | ".dockerenv" | "run/.containerenv") || ["dev/", "proc/", "sys/"].iter().any(|dir| name.starts_with(dir))
}

/// Writes the archive's files into the new folder `into`, adding to `made`. Links are made
/// last, so no file is ever written through one.
fn unpack(input: &mut dyn Read, into: &Path, made: &mut Made) -> Result<(), String> {
    const CUT: &str = "The build's files came incomplete.";
    fs::create_dir_all(into).map_err(|error| error.to_string())?;
    let mut links = BTreeMap::<String, String>::new();
    let (mut long_name, mut long_link, mut long_size) = (None::<String>, None::<String>, None::<u64>);
    let mut entries = 0u64;
    let mut block = [0u8; BLOCK];
    loop {
        input.read_exact(&mut block).map_err(|_| CUT)?;
        if block.iter().all(|b| *b == 0) {
            break;
        }
        let sum: u64 = block.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { 32 } else { u64::from(*b) }).sum();
        if sum != number(&block[148..156])? {
            return Err("The build's files came damaged (a wrong checksum).".into());
        }
        entries += 1;
        if entries > MAX_ENTRIES {
            return Err(format!("The build's output has more than {MAX_ENTRIES} files. Use tar:<path> instead."));
        }
        let (kind, stated) = (block[156], number(&block[124..136])?);
        if matches!(kind, b'x' | b'g' | b'L' | b'K') {
            if stated > MAX_NAME {
                return Err("The build's files came damaged (a name is too long).".into());
            }
            let mut data = vec![0u8; stated as usize];
            input.read_exact(&mut data).map_err(|_| CUT)?;
            skip(input, padding(stated)).map_err(|_| CUT)?;
            match kind {
                b'L' => long_name = Some(text(&data)?),
                b'K' => long_link = Some(text(&data)?),
                b'x' => {
                    for (key, value) in records(&data)? {
                        match key.as_str() {
                            "path" => long_name = Some(value),
                            "linkpath" => long_link = Some(value),
                            "size" => long_size = Some(value.parse().map_err(|_| "The build's files came damaged (a bad size).")?),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        let size = long_size.take().unwrap_or(stated);
        let raw = match long_name.take() {
            Some(name) => name,
            None => match (&block[257..262] == b"ustar", text(&block[345..500])?) {
                (true, prefix) if !prefix.is_empty() => format!("{prefix}/{}", text(&block[..100])?),
                _ => text(&block[..100])?,
            },
        };
        let link = match long_link.take() {
            Some(link) => link,
            None => text(&block[157..257])?,
        };
        let mode = number(&block[100..108])?;
        let held = size.checked_add(padding(size)).ok_or(CUT)?;
        // Before the name is judged: what the engine adds is none of the build's.
        if engines_own(raw.trim_start_matches("./").trim_matches('/')) {
            skip(input, held).map_err(|_| CUT)?;
            continue;
        }
        let name = entry_name(&raw)?;
        let path = into.join(&name);
        if let Some(parent) = path.parent().filter(|_| !name.is_empty()) {
            fs::create_dir_all(parent).map_err(|error| format!("Couldn't write '{name}': {error}"))?;
        }
        match kind {
            b'5' => {
                fs::create_dir_all(&path).map_err(|error| taken(&name, error))?;
                skip(input, held).map_err(|_| CUT)?;
            }
            b'0' | 0 | b'7' => {
                made.bytes = made.bytes.saturating_add(size);
                if made.bytes > MAX_BYTES {
                    return Err(format!("The build's output is bigger than {} GB, so nothing was copied.", MAX_BYTES >> 30));
                }
                let mut file = File::options().write(true).create_new(true).open(&path).map_err(|error| taken(&name, error))?;
                let copied = io::copy(&mut Read::take(&mut *input, size), &mut file).map_err(|error| format!("Couldn't write '{name}': {error}"))?;
                if copied != size {
                    return Err(CUT.into());
                }
                file.flush().map_err(|error| error.to_string())?;
                set_mode(&path, mode);
                skip(input, padding(size)).map_err(|_| CUT)?;
                made.files += 1;
            }
            b'1' => {
                let target = entry_name(&link)?;
                if !into.join(&target).is_file() || links.contains_key(&target) {
                    return Err(format!("The build's output holds a link to nothing ({name} -> {link}), so nothing was copied."));
                }
                fs::hard_link(into.join(&target), &path).map_err(|error| taken(&name, error))?;
                skip(input, held).map_err(|_| CUT)?;
                made.files += 1;
            }
            b'2' => {
                if name.is_empty() || links.insert(name.clone(), link_target(&name, &link)?).is_some() {
                    return Err(format!("The build's output holds the link '{name}' twice, so nothing was copied."));
                }
                skip(input, held).map_err(|_| CUT)?;
            }
            // A device or a pipe: nothing a folder can hold.
            _ => {
                made.left_out.push(name);
                skip(input, held).map_err(|_| CUT)?;
            }
        }
    }
    for (name, target) in &links {
        if name.match_indices('/').any(|(at, _)| links.contains_key(&name[..at])) {
            return Err(format!("The build's output holds '{name}' behind a link, so nothing was copied."));
        }
        if !make_link(into, &links, name, target)? {
            made.left_out.push(name.clone());
        }
    }
    Ok(())
}

/// Bytes that fill an entry up to a whole block.
fn padding(size: u64) -> u64 {
    (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64
}

fn skip(input: &mut dyn Read, bytes: u64) -> io::Result<()> {
    if io::copy(&mut Read::take(&mut *input, bytes), &mut io::sink())? == bytes {
        Ok(())
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

/// `<length> <key>=<value>\n`, one after the other.
fn records(mut data: &[u8]) -> Result<Vec<(String, String)>, String> {
    const BAD: &str = "The build's files came damaged (a bad name record).";
    let mut out = Vec::new();
    while !data.is_empty() {
        let space = data.iter().position(|b| *b == b' ').ok_or(BAD)?;
        let length: usize = std::str::from_utf8(&data[..space]).ok().and_then(|n| n.parse().ok()).ok_or(BAD)?;
        if length <= space + 1 || length > data.len() {
            return Err(BAD.into());
        }
        // Other records (file attributes) may hold any bytes.
        if let Some((key, value)) = std::str::from_utf8(&data[space + 1..length - 1]).ok().and_then(|record| record.split_once('=')) {
            out.push((key.to_string(), value.to_string()));
        }
        data = &data[length..];
    }
    Ok(out)
}

/// Whoever may run it still may; never set-user-id, and always writable by the person.
#[cfg(unix)]
fn set_mode(path: &Path, mode: u64) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode((mode as u32 & 0o777) | 0o600));
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u64) {}

/// Relative, and without a `..` after its start: it stays right when the folder moves.
#[cfg(unix)]
fn make_link(into: &Path, _: &BTreeMap<String, String>, name: &str, target: &str) -> Result<bool, String> {
    let up = "../".repeat(name.matches('/').count());
    let target = if up.is_empty() && target.is_empty() { "." } else { target };
    std::os::unix::fs::symlink(format!("{up}{target}"), into.join(name)).map_err(|error| taken(name, error))?;
    Ok(true)
}

/// Windows lets only some accounts make links, so a link to a file becomes a second name of
/// that file. False: it leads to a folder or to nothing.
#[cfg(not(unix))]
fn make_link(into: &Path, links: &BTreeMap<String, String>, name: &str, target: &str) -> Result<bool, String> {
    let Some(file) = follow(links, target).map(|target| into.join(target)).filter(|file| file.is_file()) else { return Ok(false) };
    fs::hard_link(file, into.join(name)).map_err(|error| taken(name, error))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct Tar(Vec<u8>);

    impl Tar {
        fn entry(mut self, name: &str, kind: u8, data: &[u8], link: &str) -> Self {
            let mut head = [0u8; BLOCK];
            head[..name.len()].copy_from_slice(name.as_bytes());
            head[100..108].copy_from_slice(b"0000755\0");
            head[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
            head[156] = kind;
            head[157..157 + link.len()].copy_from_slice(link.as_bytes());
            head[257..263].copy_from_slice(b"ustar\0");
            head[148..156].copy_from_slice(b"        ");
            let sum: u64 = head.iter().map(|b| u64::from(*b)).sum();
            head[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            self.0.extend(head);
            self.0.extend(data);
            self.0.extend(vec![0u8; padding(data.len() as u64) as usize]);
            self
        }
        fn file(self, name: &str, data: &str) -> Self {
            self.entry(name, b'0', data.as_bytes(), "")
        }
        fn end(mut self) -> Vec<u8> {
            self.0.extend([0u8; 2 * BLOCK]);
            self.0
        }
    }

    /// A folder of the test's own, and a Podman that exports `archive`.
    struct Bench {
        dir: PathBuf,
        archive: Vec<u8>,
        calls: RefCell<Vec<Vec<String>>>,
        /// The output's folder leads elsewhere by now.
        moved: Cell<bool>,
    }

    impl Bench {
        fn new(archive: Vec<u8>) -> Self {
            let dir = std::env::temp_dir().join(format!("ducky-build-output-{}", crate::api::uuid4()));
            fs::create_dir_all(&dir).unwrap();
            Self { dir, archive, calls: RefCell::default(), moved: Cell::new(false) }
        }
        fn deliver(&self, output: &Output, platforms: &[String]) -> Result<Option<Made>, String> {
            let run = |args: &[String]| -> Result<(), String> {
                self.calls.borrow_mut().push(args.to_vec());
                if args[0] == "export" {
                    fs::write(&args[2], &self.archive).unwrap();
                }
                Ok(())
            };
            let dest = self.dist();
            let built = Built { output, staging: "ducky-b2e65e88/staging-1", build: 1, platforms, dest: Some(&dest), conv_id: "c" };
            let place = Place {
                container: "out-1".into(),
                to_box: &|path| Some(path.to_string_lossy().into_owned()),
                inside: &|path| path.starts_with(self.dir.join("work")) && !self.moved.get(),
                private: self.dir.join("private"),
                ledger: self.dir.join("ledger.json"),
            };
            deliver_with(&run, &built, &place)
        }
        fn dist(&self) -> PathBuf {
            self.dir.join("work").join("dist")
        }
        fn called(&self, name: &str) -> usize {
            self.calls.borrow().iter().filter(|call| call[0] == name).count()
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn folder() -> Output {
        Output::Folder("work/dist".into())
    }

    #[test]
    fn the_builds_files_lie_where_the_vm_sees_them() {
        let folder = private_folder().unwrap();
        assert!(folder.starts_with(paths::root()), "Lima mounts the sandboxes' folder only: {}", folder.display());
        assert!(super::super::seen_by_build(&folder.join("x").join("files.tar")).is_some());
        assert!(!paths::is_sandbox_path(&folder, "some-chat"));
        assert!(!paths::is_chat_sandbox(&folder), "no list and no prune takes it for a sandbox");
    }

    #[test]
    fn the_folder_is_swapped_whole() {
        let mut bench = Bench::new(Tar::default().file("old.txt", "1").file("app/a.txt", "one").end());
        bench.deliver(&folder(), &[]).unwrap();
        bench.archive = Tar::default().file("app/a.txt", "two").end();
        let made = bench.deliver(&folder(), &[]).unwrap().unwrap();
        assert_eq!((made.files, made.bytes), (1, 3));
        assert_eq!(fs::read_to_string(bench.dist().join("app").join("a.txt")).unwrap(), "two");
        assert!(!bench.dist().join("old.txt").exists(), "nothing of the last build is left");

        // A damaged copy changes nothing.
        bench.archive.truncate(700);
        assert!(bench.deliver(&folder(), &[]).unwrap_err().contains("incomplete"));
        assert_eq!(fs::read_to_string(bench.dist().join("app").join("a.txt")).unwrap(), "two");
        assert_eq!(fs::read_dir(bench.dir.join("private")).unwrap().count(), 0, "no side folder stays");
    }

    #[test]
    fn a_foreign_folder_is_not_replaced() {
        let bench = Bench::new(Tar::default().file("server", "x").end());
        fs::create_dir_all(bench.dist()).unwrap();
        fs::write(bench.dist().join("mine.txt"), "mine").unwrap();
        let why = bench.deliver(&folder(), &[]).unwrap_err();
        assert!(why.contains("no build made it"), "{why}");
        assert_eq!(fs::read_to_string(bench.dist().join("mine.txt")).unwrap(), "mine");
        assert_eq!(bench.called("rmi"), 1, "the image is dropped all the same");
        // An empty folder holds nothing to lose.
        fs::remove_file(bench.dist().join("mine.txt")).unwrap();
        assert!(bench.deliver(&folder(), &[]).is_ok());
        // The way there was swapped for a link while the build ran.
        bench.moved.set(true);
        assert!(bench.deliver(&folder(), &[]).unwrap_err().contains("out of this sandbox"));
    }

    #[test]
    fn a_scratch_image_is_copied_out() {
        let bench = Bench::new(Tar::default().entry("dev/", b'5', b"", "").file("server", "a program").end());
        let made = bench.deliver(&folder(), &[]).unwrap().unwrap();
        assert_eq!(made.text(&bench.dir), "work/dist, 1 file, 9 bytes");
        assert!(!bench.dist().join("dev").exists(), "the engine's own folders are left out");
        let calls = bench.calls.borrow();
        assert_eq!(calls.iter().map(|call| call[0].as_str()).collect::<Vec<_>>(), ["create", "export", "rm", "rmi"]);
        assert_eq!(calls[0][5..], ["ducky-b2e65e88/staging-1", NO_COMMAND], "an image without a command still makes a container");
        assert!(!calls.iter().any(|call| call[0] == "start"));
    }

    #[test]
    fn a_link_out_of_the_folder_is_refused() {
        for bad in [
            Tar::default().entry("a/link", b'2', b"", "../../etc"),
            Tar::default().file("../escape", "x"),
            Tar::default().entry("hard", b'1', b"", "../x"),
            Tar::default().entry("hard", b'1', b"", "missing"),
            Tar::default().entry("d", b'2', b"", "e").entry("d/f", b'2', b"", "g"),
        ] {
            let bench = Bench::new(bad.end());
            assert!(bench.deliver(&folder(), &[]).unwrap_err().contains("nothing was copied"));
            assert!(!bench.dist().exists());
        }
        // An absolute link starts at the image's root: it stays in the folder.
        let good = Tar::default().file("bin/busybox", "box").entry("bin/sh", b'2', b"", "/bin/busybox").entry("sh", b'2', b"", "bin/sh");
        let bench = Bench::new(good.end());
        bench.deliver(&folder(), &[]).unwrap();
        for link in ["bin/sh", "sh"] {
            assert_eq!(fs::read_to_string(bench.dist().join(link)).unwrap(), "box", "{link}");
        }
        assert_eq!(link_target("a/b", "/../../x").unwrap(), "x");
        let links = [("a".to_string(), "b".to_string()), ("b/c".to_string(), "d".to_string()), ("x".to_string(), "x".to_string())].into();
        assert_eq!(follow(&links, "a/c/e").as_deref(), Some("d/e"));
        assert_eq!(follow(&links, "x"), None, "a link to itself ends");
    }

    #[test]
    fn only_run_it_keeps_no_image() {
        let bench = Bench::new(Vec::new());
        assert_eq!(bench.deliver(&Output::Nothing, &[]), Ok(None));
        assert_eq!(*bench.calls.borrow(), [words(&["rmi", "--no-prune", "ducky-b2e65e88/staging-1"])]);
        assert!(!bench.dist().exists());
    }

    #[test]
    fn each_platform_gets_its_folder_and_a_tar_stays_one_file() {
        let archive = Tar::default().file("server", "x").end();
        let bench = Bench::new(archive.clone());
        let made = bench.deliver(&folder(), &["linux/amd64".into(), "linux/arm64".into()]).unwrap().unwrap();
        assert_eq!(made.files, 2);
        assert!(bench.dist().join("linux_amd64").join("server").is_file() && bench.dist().join("linux_arm64").join("server").is_file());
        assert!(bench.calls.borrow().iter().any(|call| call[0] == "create" && call.contains(&"--platform=linux/arm64".to_string())));

        let bench = Bench::new(archive.clone());
        bench.deliver(&Output::Tar("work/dist".into()), &[]).unwrap();
        assert_eq!(fs::read(bench.dist()).unwrap(), archive);
    }

    #[test]
    fn the_output_is_read_and_its_place_checked() {
        let read = |text: &str| parse(&Options { output: Some(text.into()), ..Default::default() });
        assert_eq!(parse(&Options::default()), Ok(Output::Image));
        assert_eq!((read("folder:work/dist"), read("none")), (Ok(folder()), Ok(Output::Nothing)));
        assert!(read("folder:").is_err() && read("registry").is_err());
        let two = Options { output: Some("tar:work/a.tar".into()), platforms: vec!["linux/amd64".into(), "linux/arm64".into()], ..Default::default() };
        assert!(args(&two).unwrap_err().contains("one platform"));

        let id = format!("b2e65e88-output-{}", crate::api::uuid4());
        let sandbox = paths::root().join(&id);
        let context = sandbox.join("work").join("app");
        fs::create_dir_all(&context).unwrap();
        let place = |path: &str| destination(&Output::Folder(path.into()), &sandbox, &id, &context);
        assert_eq!(place("work/dist"), Ok(Some(sandbox.join("work/dist"))));
        for bad in ["work", "work/app", "work/../../x", "elsewhere", std::env::temp_dir().to_str().unwrap()] {
            assert!(place(bad).is_err(), "{bad}");
        }
        let _ = fs::remove_dir_all(&sandbox);
        assert!(["a:b", "nul.txt", "COM1", "end.", "File::Copy"].iter().all(|name| !windows_name(name)) && windows_name("common.txt"));
    }
}
