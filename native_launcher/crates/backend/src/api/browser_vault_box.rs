//! The saved Browser logins locked in one file: `<profile>/logins.vault`.
//!
//! Locking the cookie key alone left tokens in Local Storage and IndexedDB readable, so
//! every file that can hold a login goes into the vault, under one random data key.
//! The data key is wrapped by the [`Sealer`] (Windows Hello) and then by the OS seal, so
//! key and data travel together and both are needed.
//!
//! Format: `MAGIC | u32 wrapped length | wrapped key`, then per file a name piece and its
//! data in 1 MB pieces, then an end piece. A piece is `flags u8 | u32 length | AES-256-GCM`.
//! The nonce is the file and piece number; the header digest, the numbers, the flags and
//! the name are authenticated, so a changed, cut, reordered or spliced vault is refused.
//!
//! `state.json` journals each lock and unlock, so a crash at any point leaves the data as
//! it was before or after, never less: a readable copy goes only once its locked copy was
//! read back and checked. Every call here blocks: only on a blocking thread.
#![allow(clippy::disallowed_methods)]

use std::cell::Cell;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::{Aead, KeyInit, OsRng, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::api::account::vault::{browser_running, Refused, Sealer};
use crate::store::seal;

const MAGIC: &[u8; 8] = b"DUCKYBV1";
const ENTROPY: &[u8] = b"browser-vault";
const PIECE: usize = 1 << 20;
const TAG: usize = 16;
const MAX_NAME: usize = 1024;
const MAX_WRAPPED: usize = 64 * 1024;
const ZERO: [u8; 32] = [0; 32];

const LAST: u8 = 1;
const END: u8 = 2;
const NAME: u8 = 4;

const VAULT: &str = "logins.vault";
const NEW: &str = "logins.vault.new";
const PREV: &str = "logins.vault.prev";
const LOST: &str = "logins.vault.lost-";
const UNPACK: &str = "unpack.tmp";
const DONE: &str = ".done";
const STATE: &str = "state.json";
const STATE_TMP: &str = "state.json.tmp";
const KEEP_LOST_DAYS: i64 = 30;

const EB: &str = "EBWebView";
/// The key of every profile's cookies.
const LOCAL_STATE: &str = "EBWebView/Local State";
/// The folder of the browser's main profile, and what WebView2 puts before the name of any other
/// one for its folder: `WV2Profile_ducky-<six>` (`browser_profiles.rs` in the launcher).
const MAIN: &str = "Default";
const NAMED: &str = "WV2Profile_";
/// Names of removed profiles whose folder may still be there: never sealed, gone at lock.
const GONE: &str = "profiles.gone";
/// The main profile's cookies without an end date; an added one's are in `session-<name>.bin`.
const SESSION: &str = "session.bin";
/// One of those half written by a Ducky that was killed: its cookies are readable too.
const SESSION_PART: &str = ".bin.new";
// In each profile's folder: files by how their names start, and whole folders.
const PREFIXES: [(&str, &str); 4] = [("Network/", "Cookies"), ("", "Login Data"), ("", "Web Data"), ("", "SharedStorage")];
const DIRS: [&str; 8] = [
    "Local Storage", "IndexedDB", "Session Storage", "WebStorage", "databases", "File System",
    // What the person's extensions keep.
    "Local Extension Settings", "Sync Extension Settings",
];
// Pages and history Chromium keeps beside the logins: gone at lock, rebuilt by the browser.
const CACHE_DIRS: [&str; 11] = [
    "Cache", "Code Cache", "GPUCache", "DawnCache", "DawnGraphiteCache", "DawnWebGPUCache", "Service Worker", "Sessions",
    "blob_storage", "Shared Dictionary", "Site Characteristics Database",
];
const ROOT_CACHE_DIRS: [&str; 3] = ["GrShaderCache", "GraphiteDawnCache", "ShaderCache"];
const HISTORY: [&str; 10] = [
    "History", "Visited Links", "Top Sites", "Favicons", "Shortcuts", "Network Action Predictor", "Current Session",
    "Current Tabs", "Last Session", "Last Tabs",
];
const NETWORK_HISTORY: [&str; 2] = ["Network Persistent State", "Reporting and NEL"];

const IN_USE: &str = "The Browser still has your logins open. Try again in a moment.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Open,
    Locked,
}

/// Open or locked, from `state.json` alone (and a look for the vault when it is missing).
pub fn state(profile: &Path) -> State {
    match read_step(profile).0 {
        Step::Open | Step::Sealing => State::Open,
        Step::Sealed | Step::Unsealing => State::Locked,
    }
}

/// Finish or undo what a crash left. Call it before the browser opens the folder.
pub fn repair(profile: &Path) {
    if browser_running(profile) {
        return;
    }
    let disk = Disk::real();
    if let Err(e) = repair_in(profile, &disk).and_then(|()| remove_old_lost(profile, &disk, today())) {
        eprintln!("browser_vault_box: repair: {e}");
    }
}

/// Lock the saved logins into the vault. No prompt: only the sealer's encrypt is used.
pub fn lock(profile: &Path, sealer: &dyn Sealer) -> Result<(), Refused> {
    lock_with(profile, sealer, &Disk::real())
}

/// Put the saved logins back from the vault; the sealer asks the person.
pub fn unlock(profile: &Path, hwnd: isize, sealer: &dyn Sealer) -> Result<(), Refused> {
    unlock_with(profile, hwnd, sealer, &Disk::real())
}

/// No lock any more: the vault goes, the open logins stay. The browser may be on them.
pub fn leave_open(profile: &Path) -> Result<(), String> {
    let disk = Disk::real();
    if !browser_running(profile) {
        repair_in(profile, &disk).map_err(|e| e.to_string())?;
    }
    if state(profile) == State::Locked {
        return Err("Unlock the saved logins first.".into());
    }
    for name in [VAULT, PREV, NEW] {
        disk.remove(&profile.join(name)).map_err(|e| e.to_string())?;
    }
    disk.remove(&profile.join(STATE)).map_err(|e| e.to_string())
}

/// The vault's key is gone: keep the vault as `logins.vault.lost-<date>` for 30 days
/// ([`repair`] removes it then) and start empty.
pub fn set_aside(profile: &Path) -> Result<(), String> {
    if browser_running(profile) {
        return Err(IN_USE.into());
    }
    set_aside_in(profile, &Disk::real(), today()).map_err(|e| e.to_string())
}

fn set_aside_in(profile: &Path, disk: &Disk, day: i64) -> io::Result<()> {
    repair_in(profile, disk)?;
    let locked = state(profile) == State::Locked;
    let vault = profile.join(VAULT);
    if vault.is_file() {
        disk.rename(&vault, &unique(profile, &format!("{LOST}{}", day_word(day))))?;
    }
    for name in [PREV, NEW] {
        disk.remove(&profile.join(name))?;
    }
    disk.remove(&profile.join(UNPACK))?;
    if locked {
        wipe(profile, disk)?;
    }
    disk.remove(&profile.join(STATE))
}

fn remove_old_lost(profile: &Path, disk: &Disk, day: i64) -> io::Result<()> {
    let Ok(entries) = fs::read_dir(profile) else { return Ok(()) };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let old = name.strip_prefix(LOST).and_then(parse_day).is_some_and(|at| day - at > KEEP_LOST_DAYS);
        if old {
            disk.remove(&entry.path())?;
        }
    }
    Ok(())
}

// ---- the journal ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Open,
    Sealing,
    Sealed,
    Unsealing,
}

impl Step {
    fn word(self) -> &'static str {
        match self {
            Step::Open => "open",
            Step::Sealing => "sealing",
            Step::Sealed => "sealed",
            Step::Unsealing => "unsealing",
        }
    }

    fn from_word(word: &str) -> Option<Step> {
        [Step::Open, Step::Sealing, Step::Sealed, Step::Unsealing].into_iter().find(|s| s.word() == word)
    }
}

fn read_step(profile: &Path) -> (Step, u64) {
    let saved = fs::read(profile.join(STATE)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let step = saved.as_ref().and_then(|v| Some((Step::from_word(v["state"].as_str()?)?, v["n"].as_u64().unwrap_or(0))));
    step.unwrap_or_else(|| (guess(profile), 0))
}

/// No readable journal: a vault with no readable logins beside it is locked, and logins on
/// their way back from one go the rest of it.
fn guess(profile: &Path) -> Step {
    if profile.join(UNPACK).join(DONE).is_file() {
        return Step::Unsealing;
    }
    if !profile.join(VAULT).is_file() {
        return Step::Open;
    }
    let readable = collect(profile).map(|names| !names.is_empty()).unwrap_or(true);
    if readable {
        Step::Open
    } else {
        Step::Sealed
    }
}

fn write_step(profile: &Path, step: Step, n: u64, disk: &Disk) -> io::Result<()> {
    let tmp = profile.join(STATE_TMP);
    let mut file = disk.create(&tmp)?;
    disk.write(&mut file, json!({"state": step.word(), "n": n}).to_string().as_bytes())?;
    disk.sync(&file)?;
    drop(file);
    disk.rename(&tmp, &profile.join(STATE))
}

fn failed(e: io::Error) -> Refused {
    Refused::Failed(format!("Your logins couldn't be locked or unlocked: {e}"))
}

fn lock_with(profile: &Path, sealer: &dyn Sealer, disk: &Disk) -> Result<(), Refused> {
    if browser_running(profile) {
        return Err(Refused::Failed(IN_USE.into()));
    }
    repair_in(profile, disk).map_err(failed)?;
    let (step, n) = read_step(profile);
    // An empty vault would only ask Hello for nothing.
    if step == Step::Sealed || collect(profile).map_err(failed)?.is_empty() {
        return Ok(());
    }
    let key = Key::random();
    let wrapped = wrap(&key, sealer)?;
    let sealed = seal_steps(profile, &key, &wrapped, n, disk);
    if sealed.is_err() {
        let _ = repair_in(profile, disk);
    }
    sealed.map_err(failed)
}

fn seal_steps(profile: &Path, key: &Key, wrapped: &[u8], n: u64, disk: &Disk) -> io::Result<()> {
    write_step(profile, Step::Sealing, n + 1, disk)?;
    let new = profile.join(NEW);
    let packed = pack(profile, &new, key, wrapped, disk)?;
    let mut written = open_vault(&new)?;
    if read_pieces(&mut written, key, &mut Check)? != packed {
        return Err(bad("The locked copy reads back differently."));
    }
    drop(written);
    let vault = profile.join(VAULT);
    if vault.is_file() {
        disk.rename(&vault, &profile.join(PREV))?;
    }
    disk.rename(&new, &vault)?;
    write_step(profile, Step::Sealed, n + 2, disk)?;
    wipe(profile, disk)?;
    disk.remove(&profile.join(PREV))
}

fn unlock_with(profile: &Path, hwnd: isize, sealer: &dyn Sealer, disk: &Disk) -> Result<(), Refused> {
    if browser_running(profile) {
        return Err(Refused::Failed(IN_USE.into()));
    }
    repair_in(profile, disk).map_err(failed)?;
    let (step, n) = read_step(profile);
    if step == Step::Open {
        return Ok(());
    }
    let mut vault = open_vault(&profile.join(VAULT)).map_err(failed)?;
    let key = unwrap_key(&vault.wrapped, hwnd, sealer)?;
    let opened = unseal_steps(profile, &mut vault, &key, n, disk);
    drop(vault);
    if opened.is_err() {
        let _ = repair_in(profile, disk);
    }
    opened.map_err(failed)
}

fn unseal_steps(profile: &Path, vault: &mut Vault, key: &Key, n: u64, disk: &Disk) -> io::Result<()> {
    write_step(profile, Step::Unsealing, n + 1, disk)?;
    let tmp = profile.join(UNPACK);
    disk.remove(&tmp)?;
    read_pieces(vault, key, &mut Unpack { root: tmp.clone(), disk, file: None })?;
    // What a browser made while locked can't mix with the logins coming back.
    wipe(profile, disk)?;
    let done = disk.create(&tmp.join(DONE))?;
    disk.sync(&done)?;
    drop(done);
    move_into_place(profile, disk)?;
    write_step(profile, Step::Open, n + 2, disk)?;
    disk.remove(&tmp)
}

fn move_into_place(profile: &Path, disk: &Disk) -> io::Result<()> {
    let tmp = profile.join(UNPACK);
    let mut names = Vec::new();
    walk(&tmp, "", &mut names)?;
    for name in names.iter().filter(|name| name.as_str() != DONE && on_list(name)) {
        let to = at(profile, name);
        if let Some(dir) = to.parent() {
            disk.make_dir(dir)?;
        }
        disk.rename(&at(&tmp, name), &to)?;
    }
    Ok(())
}

fn repair_in(profile: &Path, disk: &Disk) -> io::Result<()> {
    disk.remove(&profile.join(STATE_TMP))?;
    let (step, n) = read_step(profile);
    let vault = profile.join(VAULT);
    match step {
        Step::Open | Step::Sealing => {
            disk.remove(&profile.join(NEW))?;
            disk.remove(&profile.join(UNPACK))?;
            restore_prev(profile, disk)?;
            if step == Step::Sealing {
                write_step(profile, Step::Open, n + 1, disk)?;
            }
        }
        Step::Sealed if !vault.is_file() => {
            // Something deleted the vault: an older one still there counts, else what is readable.
            restore_prev(profile, disk)?;
            if guess(profile) == Step::Open {
                write_step(profile, Step::Open, n + 1, disk)?;
            }
        }
        Step::Sealed => {
            disk.remove(&profile.join(NEW))?;
            disk.remove(&profile.join(UNPACK))?;
            wipe(profile, disk)?;
            disk.remove(&profile.join(PREV))?;
        }
        Step::Unsealing if profile.join(UNPACK).join(DONE).is_file() => {
            move_into_place(profile, disk)?;
            write_step(profile, Step::Open, n + 1, disk)?;
            disk.remove(&profile.join(UNPACK))?;
        }
        Step::Unsealing => {
            // Moving starts only once `.done` is written: nothing came back yet.
            disk.remove(&profile.join(UNPACK))?;
            let back = if vault.is_file() { Step::Sealed } else { Step::Open };
            write_step(profile, back, n + 1, disk)?;
        }
    }
    Ok(())
}

fn restore_prev(profile: &Path, disk: &Disk) -> io::Result<()> {
    let prev = profile.join(PREV);
    let vault = profile.join(VAULT);
    if prev.is_file() && !vault.is_file() {
        disk.rename(&prev, &vault)?;
    }
    Ok(())
}

/// Deletes the readable logins, the page cache and Chromium's history files of every profile, and
/// all of a removed one.
fn wipe(profile: &Path, disk: &Disk) -> io::Result<()> {
    let (kept, gone) = profiles(profile)?;
    let eb = profile.join(EB);
    for name in collect(profile)?.iter().filter(|name| !inside(name).is_some_and(|(_, rest)| in_dirs(rest))) {
        disk.remove(&at(profile, name))?;
    }
    for one in kept {
        let (folder, network) = (eb.join(&one), eb.join(&one).join("Network"));
        for dir in DIRS.iter().chain(CACHE_DIRS.iter()) {
            disk.remove(&folder.join(dir))?;
        }
        for leaf in leaves(&folder, &HISTORY)? {
            disk.remove(&folder.join(leaf))?;
        }
        for leaf in leaves(&network, &NETWORK_HISTORY)? {
            disk.remove(&network.join(leaf))?;
        }
    }
    for one in gone {
        disk.remove(&eb.join(&one))?;
        disk.remove(&profile.join(note_of(&one)))?;
    }
    for dir in ROOT_CACHE_DIRS {
        disk.remove(&eb.join(dir))?;
    }
    for half in leaves(profile, &["session"])?.iter().filter(|name| name.ends_with(SESSION_PART)) {
        disk.remove(&profile.join(half))?;
    }
    Ok(())
}

// ---- what goes in ----

/// `name` is a profile the person added: `ducky-<six>`.
fn is_added(name: &str) -> bool {
    let six = |id: &str| id.len() == 6 && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    name.strip_prefix("ducky-").is_some_and(six)
}

/// `folder`, in `EBWebView`, is a profile's: the main one's or one the person added.
fn is_profile(folder: &str) -> bool {
    folder == MAIN || folder.strip_prefix(NAMED).is_some_and(is_added)
}

/// The name of the profile in `folder`.
fn name_of(folder: &str) -> &str {
    folder.strip_prefix(NAMED).unwrap_or(folder)
}

/// Where the cookies without an end date of the added profile in `folder` are noted.
fn note_of(folder: &str) -> String {
    format!("session-{}.bin", name_of(folder))
}

fn is_note(name: &str) -> bool {
    name == SESSION || name.strip_prefix("session-").and_then(|rest| rest.strip_suffix(".bin")).is_some_and(is_added)
}

/// The profiles' folders, sorted: the ones to keep, and those of removed ones still there.
fn profiles(profile: &Path) -> io::Result<(Vec<String>, Vec<String>)> {
    let removed = fs::read_to_string(profile.join(GONE)).unwrap_or_default();
    let entries = match fs::read_dir(profile.join(EB)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        other => other?,
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if entry.file_type()?.is_dir() && is_profile(&name) {
            names.push(name);
        }
    }
    names.sort();
    Ok(names.into_iter().partition(|folder| folder == MAIN || !removed.lines().any(|gone| gone == name_of(folder))))
}

/// The profile a name in one's folder belongs to, and the rest of the name.
fn inside(rel: &str) -> Option<(&str, &str)> {
    rel.strip_prefix(EB)?.strip_prefix('/')?.split_once('/').filter(|(one, _)| is_profile(one))
}

/// `rest` ([`inside`]) is in one of [`DIRS`].
fn in_dirs(rest: &str) -> bool {
    DIRS.iter().any(|dir| rest.strip_prefix(dir).is_some_and(|more| more.starts_with('/')))
}

/// Every file the vault holds, by relative name with `/`: sorted, Local State (the cookies' key)
/// after all cookies.
fn collect(profile: &Path) -> io::Result<Vec<String>> {
    let (kept, gone) = profiles(profile)?;
    let mut out = leaves(profile, &["session"])?;
    out.retain(|name| !gone.iter().any(|one| *name == note_of(one)));
    for one in kept {
        for (dir, start) in PREFIXES {
            let dir = format!("{EB}/{one}/{dir}");
            let found = leaves(&at(profile, dir.trim_end_matches('/')), &[start])?;
            out.extend(found.into_iter().map(|leaf| format!("{dir}{leaf}")));
        }
        for dir in DIRS {
            let rel = format!("{EB}/{one}/{dir}");
            walk(&at(profile, &rel), &rel, &mut out)?;
        }
    }
    out.retain(|name| on_list(name));
    out.sort();
    if at(profile, LOCAL_STATE).is_file() {
        out.push(LOCAL_STATE.to_string());
    }
    Ok(out)
}

/// True only for a relative name the vault may hold; the one rule pack and unpack share.
fn on_list(rel: &str) -> bool {
    if rel.is_empty() || rel.len() > MAX_NAME || rel.contains(['\\', ':', '\0']) {
        return false;
    }
    if rel.split('/').any(|part| part.is_empty() || part == "." || part == "..") {
        return false;
    }
    if rel == LOCAL_STATE || is_note(rel) {
        return true;
    }
    let Some((_, rest)) = inside(rel) else { return false };
    let starts = |dir: &str, start: &str| rest.strip_prefix(dir).is_some_and(|leaf| !leaf.contains('/') && leaf.starts_with(start));
    in_dirs(rest) || PREFIXES.iter().any(|(dir, start)| starts(dir, start))
}

/// Files (never links) in `dir` whose name starts with one of `starts`.
fn leaves(dir: &Path, starts: &[&str]) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if entry.file_type()?.is_file() && starts.iter().any(|s| name.starts_with(s)) {
            out.push(name);
        }
    }
    out.sort();
    Ok(out)
}

/// Every file under `dir`, links not followed, as `rel/…`.
fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        let child = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(&entry.path(), &child, out)?;
        } else if kind.is_file() {
            out.push(child);
        }
    }
    Ok(())
}

fn at(base: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(base.to_path_buf(), |path, part| path.join(part))
}

// ---- the key ----

struct Key([u8; 32]);

impl Key {
    fn random() -> Key {
        let mut key = Key([0; 32]);
        OsRng.fill_bytes(&mut key.0);
        key
    }

    fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new((&self.0).into())
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        forget_bytes(&mut self.0);
    }
}

fn forget_bytes(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: a valid, aligned &mut u8; volatile so the overwrite isn't optimised away.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

fn wrap(key: &Key, sealer: &dyn Sealer) -> Result<Vec<u8>, Refused> {
    let mut inner = sealer.encrypt(&key.0)?;
    let wrapped = seal::protect(&inner, Some(ENTROPY)).map_err(|e| Refused::Failed(e.0));
    forget_bytes(&mut inner);
    wrapped
}

fn unwrap_key(wrapped: &[u8], hwnd: isize, sealer: &dyn Sealer) -> Result<Key, Refused> {
    let mut inner = seal::unprotect(wrapped, Some(ENTROPY)).map_err(|e| Refused::Failed(e.0))?;
    let opened = sealer.decrypt(&inner, hwnd);
    forget_bytes(&mut inner);
    let mut plain = opened?;
    let key = <[u8; 32]>::try_from(plain.as_slice()).map(Key);
    forget_bytes(&mut plain);
    key.map_err(|_| Refused::Failed("The saved logins' key is damaged.".into()))
}

// ---- the file ----

fn bad(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_string())
}

fn header_bytes(wrapped: &[u8]) -> Vec<u8> {
    let len = u32::try_from(wrapped.len()).unwrap_or(u32::MAX);
    [&MAGIC[..], &len.to_le_bytes(), wrapped].concat()
}

fn nonce(file_no: u32, piece: u64) -> [u8; 12] {
    let mut n = [0; 12];
    n[..4].copy_from_slice(&file_no.to_be_bytes());
    n[4..].copy_from_slice(&piece.to_be_bytes());
    n
}

fn aad(digest: &[u8; 32], file_no: u32, piece: u64, flags: u8, name_hash: &[u8; 32]) -> Vec<u8> {
    [&digest[..], &file_no.to_le_bytes(), &piece.to_le_bytes(), &[flags], &name_hash[..]].concat()
}

fn name_hash(name: &str) -> [u8; 32] {
    Sha256::digest(name.as_bytes()).into()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Summary {
    files: u32,
    bytes: u64,
}

struct Writer<'a> {
    file: File,
    disk: &'a Disk,
    cipher: Aes256Gcm,
    digest: [u8; 32],
    sum: Summary,
}

impl<'a> Writer<'a> {
    fn start(out: &Path, key: &Key, wrapped: &[u8], disk: &'a Disk) -> io::Result<Writer<'a>> {
        if wrapped.len() > MAX_WRAPPED {
            return Err(bad("The wrapped key is too long."));
        }
        let header = header_bytes(wrapped);
        let mut file = disk.create(out)?;
        disk.write(&mut file, &header)?;
        let digest = Sha256::digest(&header).into();
        Ok(Writer { file, disk, cipher: key.cipher(), digest, sum: Summary::default() })
    }

    fn piece(&mut self, file_no: u32, piece: u64, flags: u8, hash: &[u8; 32], plain: &[u8]) -> io::Result<()> {
        let aad = aad(&self.digest, file_no, piece, flags, hash);
        let sealed = self
            .cipher
            .encrypt(Nonce::from_slice(&nonce(file_no, piece)), Payload { msg: plain, aad: &aad })
            .map_err(|_| bad("Could not lock a piece."))?;
        let len = u32::try_from(sealed.len()).map_err(|_| bad("A piece is too long."))?;
        let frame = [&[flags][..], &len.to_le_bytes(), &sealed].concat();
        self.disk.write(&mut self.file, &frame)
    }

    /// One file, read 1 MB at a time; one that vanished since the listing is skipped.
    fn add(&mut self, name: &str, path: &Path) -> io::Result<()> {
        let mut src = match File::open(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        let file_no = self.sum.files;
        let hash = name_hash(name);
        let mut current = next_piece(&mut src)?;
        let flags = if current.is_empty() { NAME | LAST } else { NAME };
        self.piece(file_no, 0, flags, &ZERO, name.as_bytes())?;
        let mut piece = 1;
        while !current.is_empty() {
            // One piece ahead, so the last one is known when it is written.
            let next = next_piece(&mut src)?;
            self.piece(file_no, piece, if next.is_empty() { LAST } else { 0 }, &hash, &current)?;
            self.sum.bytes += current.len() as u64;
            piece += 1;
            current = next;
        }
        self.sum.files += 1;
        Ok(())
    }

    fn finish(mut self) -> io::Result<Summary> {
        let files = self.sum.files;
        self.piece(files, 0, END | LAST, &ZERO, &files.to_le_bytes())?;
        self.disk.sync(&self.file)?;
        Ok(self.sum)
    }
}

fn next_piece(src: &mut File) -> io::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(PIECE);
    src.take(PIECE as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Every listed file of `profile` into `out`, flushed to disk.
fn pack(profile: &Path, out: &Path, key: &Key, wrapped: &[u8], disk: &Disk) -> io::Result<Summary> {
    let mut writer = Writer::start(out, key, wrapped, disk)?;
    for name in collect(profile)? {
        writer.add(&name, &at(profile, &name))?;
    }
    writer.finish()
}

struct Vault {
    file: BufReader<File>,
    wrapped: Vec<u8>,
    digest: [u8; 32],
}

fn open_vault(path: &Path) -> io::Result<Vault> {
    let mut file = BufReader::new(File::open(path)?);
    let mut magic = [0; 8];
    read_exactly(&mut file, &mut magic)?;
    if &magic != MAGIC {
        return Err(bad("This is not a saved-logins file."));
    }
    let mut len = [0; 4];
    read_exactly(&mut file, &mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_WRAPPED {
        return Err(bad("The locked file was changed or damaged."));
    }
    let mut wrapped = vec![0; len];
    read_exactly(&mut file, &mut wrapped)?;
    let digest = Sha256::digest(header_bytes(&wrapped)).into();
    Ok(Vault { file, wrapped, digest })
}

fn read_exactly(r: &mut impl Read, buf: &mut [u8]) -> io::Result<()> {
    r.read_exact(buf).map_err(|e| if e.kind() == io::ErrorKind::UnexpectedEof { bad("The locked file is cut short.") } else { e })
}

fn read_frame(r: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut head = [0; 5];
    read_exactly(r, &mut head)?;
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if !(TAG..=PIECE + TAG).contains(&len) {
        return Err(bad("The locked file was changed or damaged."));
    }
    let mut sealed = vec![0; len];
    read_exactly(r, &mut sealed)?;
    Ok((head[0], sealed))
}

/// Where checked pieces go: nowhere (a read-back), or files under a folder.
trait Sink {
    fn begin(&mut self, name: &str) -> io::Result<()>;
    fn write(&mut self, data: &[u8]) -> io::Result<()>;
    fn end(&mut self) -> io::Result<()>;
}

struct Check;

impl Sink for Check {
    fn begin(&mut self, _name: &str) -> io::Result<()> {
        Ok(())
    }
    fn write(&mut self, _data: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn end(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Unpack<'a> {
    root: PathBuf,
    disk: &'a Disk,
    file: Option<File>,
}

impl Sink for Unpack<'_> {
    fn begin(&mut self, name: &str) -> io::Result<()> {
        self.file = Some(self.disk.create(&at(&self.root, name))?);
        Ok(())
    }
    fn write(&mut self, data: &[u8]) -> io::Result<()> {
        let file = self.file.as_mut().ok_or_else(|| bad("A piece came before its name."))?;
        self.disk.write(file, data)
    }
    fn end(&mut self) -> io::Result<()> {
        match self.file.take() {
            Some(file) => self.disk.sync(&file),
            None => Ok(()),
        }
    }
}

/// Reads every piece in order and hands each to `sink` only once it decrypted.
fn read_pieces(vault: &mut Vault, key: &Key, sink: &mut dyn Sink) -> io::Result<Summary> {
    let cipher = key.cipher();
    let digest = vault.digest;
    let open = |file_no: u32, piece: u64, flags: u8, hash: &[u8; 32], sealed: &[u8]| {
        let aad = aad(&digest, file_no, piece, flags, hash);
        cipher
            .decrypt(Nonce::from_slice(&nonce(file_no, piece)), Payload { msg: sealed, aad: &aad })
            .map_err(|_| bad("The locked file was changed or damaged."))
    };
    let mut seen = HashSet::new();
    let mut sum = Summary::default();
    loop {
        let file_no = sum.files;
        let (flags, sealed) = read_frame(&mut vault.file)?;
        if flags == END | LAST {
            if open(file_no, 0, flags, &ZERO, &sealed[..])? != file_no.to_le_bytes() {
                return Err(bad("The locked file is cut short."));
            }
            if vault.file.read(&mut [0; 1])? != 0 {
                return Err(bad("The locked file was changed or damaged."));
            }
            return Ok(sum);
        }
        if flags & !LAST != NAME {
            return Err(bad("The locked file was changed or damaged."));
        }
        let name = String::from_utf8(open(file_no, 0, flags, &ZERO, &sealed[..])?)
            .map_err(|_| bad("The locked file was changed or damaged."))?;
        if !on_list(&name) || !seen.insert(name.clone()) {
            return Err(bad("The locked file names a file it may not hold."));
        }
        sink.begin(&name)?;
        let hash = name_hash(&name);
        let (mut last, mut piece) = (flags & LAST != 0, 1);
        while !last {
            let (flags, sealed) = read_frame(&mut vault.file)?;
            if flags & !LAST != 0 {
                return Err(bad("The locked file was changed or damaged."));
            }
            let plain = open(file_no, piece, flags, &hash, &sealed[..])?;
            if plain.is_empty() {
                return Err(bad("The locked file was changed or damaged."));
            }
            sink.write(&plain)?;
            sum.bytes += plain.len() as u64;
            last = flags & LAST != 0;
            piece += 1;
        }
        sink.end()?;
        sum.files = file_no.checked_add(1).ok_or_else(|| bad("The locked file holds too many files."))?;
    }
}

// ---- the disk ----

/// Every change on disk goes through here, so a test can stop the run after any of them.
struct Disk {
    left: Option<Cell<usize>>,
}

impl Disk {
    fn real() -> Disk {
        Disk { left: None }
    }

    fn tick(&self) -> io::Result<()> {
        if let Some(left) = &self.left {
            if left.get() == 0 {
                return Err(io::Error::other("stopped"));
            }
            left.set(left.get() - 1);
        }
        Ok(())
    }

    fn make_dir(&self, dir: &Path) -> io::Result<()> {
        if dir.is_dir() {
            return Ok(());
        }
        self.tick()?;
        fs::create_dir_all(dir)
    }

    fn create(&self, path: &Path) -> io::Result<File> {
        if let Some(dir) = path.parent() {
            self.make_dir(dir)?;
        }
        self.tick()?;
        File::create(path)
    }

    fn write(&self, file: &mut File, data: &[u8]) -> io::Result<()> {
        self.tick()?;
        file.write_all(data)
    }

    fn sync(&self, file: &File) -> io::Result<()> {
        self.tick()?;
        file.sync_all()
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.tick()?;
        fs::rename(from, to)
    }

    /// A file or a whole folder; nothing there is fine.
    fn remove(&self, path: &Path) -> io::Result<()> {
        let Ok(meta) = path.symlink_metadata() else { return Ok(()) };
        self.tick()?;
        let gone = if meta.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
        match gone {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

// ---- dates ----

fn today() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs() / 86_400).unwrap_or(0))
}

/// `name`, or `name-2`, `name-3`… the first one free in `dir`.
fn unique(dir: &Path, name: &str) -> PathBuf {
    let mut path = dir.join(name);
    let mut k = 2;
    while path.symlink_metadata().is_ok() {
        path = dir.join(format!("{name}-{k}"));
        k += 1;
    }
    path
}

fn day_word(days: i64) -> String {
    let (y, m, d) = civil(days);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The day a `YYYY-MM-DD…` name starts with.
fn parse_day(text: &str) -> Option<i64> {
    let word = text.get(..10)?;
    let mut parts = word.split('-');
    let (y, m, d) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    ((1..=12).contains(&m) && (1..=31).contains(&d)).then(|| days_from_civil(y, m, d))
}

// Howard Hinnant's civil-date algorithms: days since 1970-01-01 to and from a date.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const COOKIE: &[u8] = b"SECRET-COOKIE-6f1c";
    const TOKEN: &[u8] = b"SECRET-TOKEN-a93e";

    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp() -> Dir {
        let dir = std::env::temp_dir().join(format!("ducky-vault-box-{}", crate::api::uuid4()));
        fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn put(base: &Path, rel: &str, data: &[u8]) {
        let path = at(base, rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 % 251) as u8).collect()
    }

    /// An account's folder with two profiles signed in: logins, a cache, history and files the vault
    /// leaves alone.
    fn fill(profile: &Path, big: usize) {
        put(profile, "session-ducky-work1a.bin", b"tabs at work");
        put(profile, "session-ducky-work1a.bin.new", b"half");
        put(profile, "EBWebView/WV2Profile_ducky-work1a/Network/Cookies", &[b"SQLite at work ", COOKIE].concat());
        put(profile, "EBWebView/WV2Profile_ducky-work1a/Local Extension Settings/abcd/000003.log", TOKEN);
        put(profile, "EBWebView/WV2Profile_ducky-work1a/Cache/Cache_Data/data_0", b"page");
        put(profile, "EBWebView/WV2Profile_ducky-work1a/History", b"visits");
        put(profile, "EBWebView/WV2Profile_ducky-work1a/Preferences", b"{}");
        put(profile, "session.bin", b"tabs");
        put(profile, "EBWebView/Local State", br#"{"os_crypt":{"encrypted_key":"RFBBUElrZXk="}}"#);
        put(profile, "EBWebView/Default/Network/Cookies", &[b"SQLite ", COOKIE].concat());
        put(profile, "EBWebView/Default/Network/Cookies-journal", b"");
        put(profile, "EBWebView/Default/Local Storage/leveldb/000003.log", &[b"k=", TOKEN].concat());
        put(profile, "EBWebView/Default/IndexedDB/https_site_0.indexeddb.leveldb/000005.ldb", &pattern(big));
        put(profile, "EBWebView/Default/File System/000/t/00/00000000", b"a site's own files");
        put(profile, "EBWebView/Default/Login Data", b"logins");
        put(profile, "EBWebView/Default/Web Data-journal", b"");
        put(profile, "EBWebView/Default/Cache/Cache_Data/data_0", b"page");
        put(profile, "EBWebView/Default/History", b"visits");
        put(profile, "EBWebView/Default/Network/Network Persistent State", b"visits");
        put(profile, "EBWebView/Default/Preferences", b"{}");
        put(profile, "session.bin.new", b"half");
    }

    /// The listed files and their bytes.
    fn listed(profile: &Path) -> BTreeMap<String, Vec<u8>> {
        collect(profile).unwrap().into_iter().map(|name| (name.clone(), fs::read(at(profile, &name)).unwrap())).collect()
    }

    /// Every file under `dir` and its bytes.
    fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut names = Vec::new();
        walk(dir, "", &mut names).unwrap();
        names.into_iter().map(|name| (name.clone(), fs::read(at(dir, &name)).unwrap())).collect()
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Works,
        Cancels,
        Lost,
    }

    struct Fake(Cell<Mode>);

    fn fake(mode: Mode) -> Fake {
        Fake(Cell::new(mode))
    }

    fn flip(data: &[u8]) -> Vec<u8> {
        data.iter().map(|b| b ^ 0x5a).collect()
    }

    impl Sealer for Fake {
        fn create(&self, _hwnd: isize) -> Result<(), Refused> {
            Ok(())
        }
        fn encrypt(&self, data: &[u8]) -> Result<Vec<u8>, Refused> {
            match self.0.get() {
                Mode::Lost => Err(Refused::Gone),
                _ => Ok([&b"FAKE"[..], &flip(data)].concat()),
            }
        }
        fn decrypt(&self, data: &[u8], _hwnd: isize) -> Result<Vec<u8>, Refused> {
            match self.0.get() {
                Mode::Works => data.strip_prefix(b"FAKE").map(flip).ok_or(Refused::Gone),
                Mode::Cancels => Err(Refused::Cancelled),
                Mode::Lost => Err(Refused::Gone),
            }
        }
    }

    fn packed(profile: &Path, out: &Path, key: &Key) -> Summary {
        pack(profile, out, key, b"wrapped", &Disk::real()).unwrap()
    }

    fn read_into(vault: &Path, key: &Key, dest: &Path) -> io::Result<Summary> {
        let disk = Disk::real();
        read_pieces(&mut open_vault(vault)?, key, &mut Unpack { root: dest.to_path_buf(), disk: &disk, file: None })
    }

    fn reads(bytes: &[u8], key: &Key) -> bool {
        let dir = temp();
        let path = dir.0.join("v");
        fs::write(&path, bytes).unwrap();
        open_vault(&path).and_then(|mut v| read_pieces(&mut v, key, &mut Check)).is_ok()
    }

    /// Where each piece starts and ends in a vault's bytes.
    fn frames(bytes: &[u8]) -> Vec<std::ops::Range<usize>> {
        let wrapped = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let (mut at, mut out) = (12 + wrapped, Vec::new());
        while at < bytes.len() {
            let len = u32::from_le_bytes(bytes[at + 1..at + 5].try_into().unwrap()) as usize;
            out.push(at..at + 5 + len);
            at += 5 + len;
        }
        out
    }

    #[test]
    fn empty_big_and_nested_files_come_back_the_same() {
        let (src, dest, out) = (temp(), temp(), temp());
        put(&src.0, "EBWebView/Default/Login Data-journal", b"");
        put(&src.0, "EBWebView/Default/IndexedDB/a/b/c/three_mb", &pattern(3 * PIECE + 7));
        put(&src.0, "EBWebView/Default/WebStorage/1/two_pieces_exactly", &pattern(2 * PIECE));
        put(&src.0, "EBWebView/Default/databases/Databases.db", b"db");
        put(&src.0, "session.bin", b"s");
        let key = Key::random();
        let vault = out.0.join(VAULT);
        let sum = packed(&src.0, &vault, &key);
        assert_eq!(sum, Summary { files: 5, bytes: (5 * PIECE + 7 + 3) as u64 });
        assert_eq!(read_into(&vault, &key, &dest.0).unwrap(), sum);
        assert_eq!(tree(&dest.0), tree(&src.0));
        assert!(dest.0.join("EBWebView/Default/Login Data-journal").is_file());
    }

    #[test]
    fn an_empty_profile_packs_to_an_empty_vault() {
        let (src, dest, out) = (temp(), temp(), temp());
        let key = Key::random();
        let vault = out.0.join(VAULT);
        assert_eq!(packed(&src.0, &vault, &key), Summary::default());
        assert_eq!(read_into(&vault, &key, &dest.0).unwrap(), Summary::default());
        assert!(tree(&dest.0).is_empty());
    }

    #[test]
    fn a_changed_cut_or_reordered_vault_is_refused() {
        let (src, out) = (temp(), temp());
        put(&src.0, "EBWebView/Default/IndexedDB/big", &pattern(3 * PIECE));
        let key = Key::random();
        let vault = out.0.join(VAULT);
        packed(&src.0, &vault, &key);
        let bytes = fs::read(&vault).unwrap();
        let f = frames(&bytes);
        assert_eq!(f.len(), 5, "name, three data pieces, end");
        assert!(reads(&bytes, &key));
        // One flipped byte: in the wrapped key, inside a piece, and in a flags byte.
        for at in [13, f[2].start + 100, f[3].start] {
            let mut changed = bytes.clone();
            changed[at] ^= 1;
            assert!(!reads(&changed, &key), "flipped byte at {at} was accepted");
        }
        // Cut: one byte short, without the end piece, without the last data piece.
        for len in [bytes.len() - 1, f[4].start, f[3].start] {
            assert!(!reads(&bytes[..len], &key), "cut at {len} was accepted");
        }
        // Two data pieces of the same size swapped.
        let swapped = [&bytes[..f[1].start], &bytes[f[2].clone()], &bytes[f[1].clone()], &bytes[f[3].start..]].concat();
        assert_eq!(swapped.len(), bytes.len());
        assert!(!reads(&swapped, &key));
        // Extra bytes after the end, and another key.
        assert!(!reads(&[&bytes[..], b"x"].concat(), &key));
        assert!(!reads(&bytes, &Key::random()));
    }

    #[test]
    fn names_off_the_list_are_refused_and_never_written() {
        for name in [
            "EBWebView/Default/IndexedDB/../../../evil",
            "/etc/evil",
            "C:/evil",
            "EBWebView\\Default\\IndexedDB\\evil",
            "EBWebView/Default/Preferences",
            "EBWebView/Default/IndexedDB",
            "EBWebView/Default/IndexedDB//x",
            "EBWebView/WV2Profile_ducky-work1/Login Data",
            "EBWebView/WV2Profile_ducky-WORK1A/Login Data",
            "EBWebView/WV2Profile_someone/Login Data",
            "EBWebView/ducky-work1a/Login Data",
            "EBWebView/Someone/Login Data",
            "session-Default.bin",
            "session-ducky-..bin",
            "session-ducky-work1a.bin.new",
            "profiles.gone",
            "",
        ] {
            let (out, dest) = (temp(), temp());
            let key = Key::random();
            let vault = out.0.join(VAULT);
            let disk = Disk::real();
            let mut writer = Writer::start(&vault, &key, b"wrapped", &disk).unwrap();
            writer.piece(0, 0, NAME, &ZERO, name.as_bytes()).unwrap();
            writer.piece(0, 1, LAST, &name_hash(name), b"evil").unwrap();
            writer.sum.files = 1;
            writer.finish().unwrap();
            assert!(read_into(&vault, &key, &dest.0).is_err(), "{name:?} was accepted");
            assert!(tree(&dest.0).is_empty(), "{name:?} wrote a file");
            assert!(!out.0.join("evil").exists() && !dest.0.join("evil").exists());
        }
        assert!(on_list("EBWebView/Default/Network/Cookies-journal"));
        assert!(on_list("EBWebView/Default/Session Storage/MANIFEST-000001"));
        assert!(on_list("EBWebView/WV2Profile_ducky-work1a/Network/Cookies") && on_list("session-ducky-work1a.bin"));
        assert!(on_list("EBWebView/WV2Profile_ducky-work1a/Local Extension Settings/abcd/CURRENT"));
        assert!(!on_list("EBWebView/Default/x/Login Data") && !on_list("EBWebView/Default/Network/x/Cookies"));
        assert!(!on_list("EBWebView/Default/Network/Trust Tokens"));
        assert!(!on_list("EBWebView/Default/IndexedDBx/a"));
    }

    #[test]
    fn the_vault_holds_no_known_plain_text() {
        let (profile, out) = (temp(), temp());
        fill(&profile.0, 10);
        let key = Key::random();
        let vault = out.0.join(VAULT);
        packed(&profile.0, &vault, &key);
        let bytes = fs::read(&vault).unwrap();
        let known: [&[u8]; 6] = [COOKIE, TOKEN, b"Local Storage", b"Cookies", b"logins", &key.0];
        for known in known {
            assert!(!bytes.windows(known.len()).any(|w| w == known), "{:?} is readable", String::from_utf8_lossy(known));
        }
    }

    #[test]
    fn the_key_is_wrapped_by_the_sealer_and_the_os_seal() {
        let key = Key::random();
        let wrapped = wrap(&key, &fake(Mode::Works)).unwrap_or_default();
        assert!(!wrapped.is_empty() && !wrapped.windows(32).any(|w| w == key.0));
        let back = unwrap_key(&wrapped, 0, &fake(Mode::Works));
        assert!(back.is_ok_and(|k| k.0 == key.0));
        assert!(matches!(unwrap_key(&wrapped, 0, &fake(Mode::Cancels)), Err(Refused::Cancelled)));
        assert!(matches!(unwrap_key(&wrapped, 0, &fake(Mode::Lost)), Err(Refused::Gone)));
        assert!(matches!(wrap(&key, &fake(Mode::Lost)), Err(Refused::Gone)));
    }

    #[test]
    fn lock_then_unlock_gives_everything_back() {
        let profile = temp();
        let p = &profile.0;
        fill(p, PIECE + 5);
        let before = listed(p);
        assert_eq!(state(p), State::Open);
        assert!(lock(p, &fake(Mode::Works)).is_ok());
        assert_eq!(state(p), State::Locked);
        assert!(listed(p).is_empty());
        for gone in [
            "EBWebView/Default/Cache",
            "EBWebView/Default/History",
            "EBWebView/Default/Network/Network Persistent State",
            "session.bin.new",
            "EBWebView/WV2Profile_ducky-work1a/Cache",
            "EBWebView/WV2Profile_ducky-work1a/History",
            "EBWebView/WV2Profile_ducky-work1a/Local Extension Settings",
            "session-ducky-work1a.bin.new",
        ] {
            assert!(!at(p, gone).exists(), "{gone}");
        }
        assert!(at(p, "EBWebView/WV2Profile_ducky-work1a/Preferences").is_file());
        assert!(at(p, "EBWebView/Default/Preferences").is_file(), "files off the list stay");
        assert!(p.join(VAULT).is_file() && !p.join(NEW).exists() && !p.join(PREV).exists());
        assert!(lock(p, &fake(Mode::Works)).is_ok(), "locking twice is fine");
        assert!(unlock(p, 0, &fake(Mode::Works)).is_ok());
        assert_eq!(state(p), State::Open);
        assert_eq!(listed(p), before);
        assert!(p.join(VAULT).is_file(), "the vault stays until the next lock");
        assert!(!p.join(UNPACK).exists());
        let n = read_step(p).1;
        assert!(lock(p, &fake(Mode::Works)).is_ok());
        assert!(read_step(p).1 > n, "the journal's number goes up");
        assert!(unlock(p, 0, &fake(Mode::Works)).is_ok());
        assert_eq!(listed(p), before);
    }

    #[test]
    fn the_key_of_the_cookies_comes_after_every_profiles_cookies() {
        let profile = temp();
        fill(&profile.0, 10);
        let names = collect(&profile.0).unwrap();
        assert_eq!(names.last().map(String::as_str), Some(LOCAL_STATE));
        assert_eq!(names.iter().filter(|name| name.as_str() == LOCAL_STATE).count(), 1);
        assert!(names.iter().any(|name| name == "EBWebView/WV2Profile_ducky-work1a/Network/Cookies"));
    }

    #[test]
    fn a_removed_profile_is_never_sealed_and_the_main_one_always() {
        let profile = temp();
        let p = &profile.0;
        fill(p, 10);
        // Whatever the list says, the main profile stays.
        put(p, GONE, b"ducky-work1a\nDefault\n");
        let kept = listed(p);
        assert!(!kept.keys().any(|name| name.contains("work1a")) && kept.contains_key("EBWebView/Default/Network/Cookies"));
        assert!(lock(p, &fake(Mode::Works)).is_ok());
        assert!(!at(p, "EBWebView/WV2Profile_ducky-work1a").exists() && !at(p, "session-ducky-work1a.bin").exists());
        assert!(unlock(p, 0, &fake(Mode::Works)).is_ok());
        assert_eq!(listed(p), kept);
        assert!(!at(p, "EBWebView/WV2Profile_ducky-work1a").exists());
    }

    #[test]
    fn nothing_signed_in_is_nothing_to_lock() {
        let profile = temp();
        put(&profile.0, "EBWebView/Default/Preferences", b"{}");
        assert!(lock(&profile.0, &fake(Mode::Lost)).is_ok());
        assert_eq!(state(&profile.0), State::Open);
        assert!(!profile.0.join(VAULT).exists());
    }

    #[test]
    fn a_sealer_that_cancels_or_lost_its_key_changes_nothing() {
        let profile = temp();
        let p = &profile.0;
        fill(p, 10);
        let open = tree(p);
        assert!(matches!(lock(p, &fake(Mode::Lost)), Err(Refused::Gone)));
        assert_eq!(tree(p), open);
        assert!(lock(p, &fake(Mode::Works)).is_ok());
        let locked = tree(p);
        assert!(matches!(unlock(p, 0, &fake(Mode::Cancels)), Err(Refused::Cancelled)));
        assert_eq!(tree(p), locked);
        assert!(matches!(unlock(p, 0, &fake(Mode::Lost)), Err(Refused::Gone)));
        assert_eq!(tree(p), locked);
        assert_eq!(state(p), State::Locked);
    }

    fn stops_after(n: usize) -> Disk {
        Disk { left: Some(Cell::new(n)) }
    }

    /// After a repair the logins are as before or as after: open and the same, or locked
    /// and the same once unlocked.
    fn same_as(p: &Path, before: &BTreeMap<String, Vec<u8>>, at: usize) {
        repair(p);
        if state(p) == State::Locked {
            assert!(listed(p).is_empty(), "stop {at}: readable logins beside a locked vault");
            assert!(unlock(p, 0, &fake(Mode::Works)).is_ok(), "stop {at}: the vault doesn't open");
        }
        assert_eq!(&listed(p), before, "stop {at}: logins lost");
        assert!(!p.join(NEW).exists() && !p.join(UNPACK).exists() && !p.join(STATE_TMP).exists());
    }

    #[test]
    fn a_lock_stopped_at_any_step_loses_nothing() {
        for n in 0.. {
            assert!(n < 5000, "the lock never finished");
            let profile = temp();
            let p = &profile.0;
            fill(p, PIECE + 5);
            let before = listed(p);
            let done = lock_with(p, &fake(Mode::Works), &stops_after(n)).is_ok();
            same_as(p, &before, n);
            if done {
                break;
            }
        }
    }

    #[test]
    fn a_relock_stopped_at_any_step_keeps_a_vault_that_opens() {
        for n in 0.. {
            assert!(n < 5000, "the lock never finished");
            let profile = temp();
            let p = &profile.0;
            fill(p, 10);
            assert!(lock(p, &fake(Mode::Works)).is_ok() && unlock(p, 0, &fake(Mode::Works)).is_ok());
            put(p, "EBWebView/Default/Login Data", b"newer logins");
            let before = listed(p);
            let done = lock_with(p, &fake(Mode::Works), &stops_after(n)).is_ok();
            same_as(p, &before, n);
            if done {
                break;
            }
        }
    }

    #[test]
    fn an_unlock_stopped_at_any_step_loses_nothing() {
        for n in 0.. {
            assert!(n < 5000, "the unlock never finished");
            let profile = temp();
            let p = &profile.0;
            fill(p, PIECE + 5);
            let before = listed(p);
            assert!(lock(p, &fake(Mode::Works)).is_ok());
            let done = unlock_with(p, 0, &fake(Mode::Works), &stops_after(n)).is_ok();
            same_as(p, &before, n);
            if done {
                assert_eq!(state(p), State::Open);
                break;
            }
        }
    }

    #[test]
    fn a_missing_journal_is_open_unless_only_a_vault_is_there() {
        let profile = temp();
        let p = &profile.0;
        assert_eq!(state(p), State::Open);
        fill(p, 10);
        assert!(lock(p, &fake(Mode::Works)).is_ok());
        fs::remove_file(p.join(STATE)).unwrap();
        assert_eq!(state(p), State::Locked);
        fs::write(p.join(STATE), b"not json").unwrap();
        assert_eq!(state(p), State::Locked);
        assert!(unlock(p, 0, &fake(Mode::Works)).is_ok());
        assert_eq!(state(p), State::Open);
    }

    #[test]
    fn an_unlock_cut_short_goes_on_even_without_its_journal() {
        for n in 0.. {
            assert!(n < 5000, "the unlock never finished");
            let profile = temp();
            let p = &profile.0;
            fill(p, 10);
            let before = listed(p);
            assert!(lock(p, &fake(Mode::Works)).is_ok());
            let done = unlock_with(p, 0, &fake(Mode::Works), &stops_after(n)).is_ok();
            let _ = fs::remove_file(p.join(STATE));
            same_as(p, &before, n);
            if done {
                break;
            }
        }
    }

    #[test]
    fn an_older_vault_counts_when_the_new_one_was_deleted() {
        let profile = temp();
        let p = &profile.0;
        fill(p, 10);
        let before = listed(p);
        assert!(lock(p, &fake(Mode::Works)).is_ok());
        fs::rename(p.join(VAULT), p.join(PREV)).unwrap();
        repair(p);
        assert_eq!(state(p), State::Locked);
        assert!(unlock(p, 0, &fake(Mode::Works)).is_ok());
        assert_eq!(listed(p), before);
        // With none left the Browser starts empty instead of waiting for a lock that never opens.
        assert!(lock(p, &fake(Mode::Works)).is_ok());
        fs::remove_file(p.join(VAULT)).unwrap();
        repair(p);
        assert_eq!(state(p), State::Open);
    }

    #[test]
    fn leave_open_drops_the_vault_and_keeps_the_logins() {
        let profile = temp();
        let p = &profile.0;
        fill(p, 10);
        let before = listed(p);
        assert!(lock(p, &fake(Mode::Works)).is_ok());
        assert!(leave_open(p).is_err(), "a locked vault isn't dropped");
        assert!(p.join(VAULT).is_file());
        assert!(unlock(p, 0, &fake(Mode::Works)).is_ok());
        assert!(leave_open(p).is_ok());
        assert!(!p.join(VAULT).exists() && !p.join(STATE).exists());
        assert_eq!(state(p), State::Open);
        assert_eq!(listed(p), before);
    }

    #[test]
    fn set_aside_keeps_the_lost_vault_and_removes_old_ones() {
        let profile = temp();
        let p = &profile.0;
        fill(p, 10);
        assert!(lock(p, &fake(Mode::Works)).is_ok());
        let day = days_from_civil(2026, 12, 23);
        put(p, &format!("{LOST}{}", day_word(day - 31)), b"old");
        put(p, &format!("{LOST}{}", day_word(day - 5)), b"recent");
        set_aside_in(p, &Disk::real(), day).unwrap();
        remove_old_lost(p, &Disk::real(), day).unwrap();
        assert!(!p.join(VAULT).exists());
        assert!(p.join("logins.vault.lost-2026-12-23").is_file());
        assert!(!p.join("logins.vault.lost-2026-11-22").exists());
        assert!(p.join("logins.vault.lost-2026-12-18").is_file());
        assert_eq!(state(p), State::Open);
        assert!(listed(p).is_empty());
        assert!(at(p, "EBWebView/Default/Preferences").is_file());
        // A second one the same day gets its own name.
        fill(p, 10);
        assert!(lock(p, &fake(Mode::Works)).is_ok());
        set_aside_in(p, &Disk::real(), day).unwrap();
        assert!(p.join("logins.vault.lost-2026-12-23-2").is_file());
    }

    #[test]
    fn dates_round_trip() {
        assert_eq!(day_word(0), "1970-01-01");
        assert_eq!(day_word(days_from_civil(2026, 12, 23)), "2026-12-23");
        assert_eq!(day_word(days_from_civil(2000, 2, 29)), "2000-02-29");
        assert_eq!(parse_day("2026-12-23-2"), Some(days_from_civil(2026, 12, 23)));
        assert_eq!(days_from_civil(2026, 1, 1) - days_from_civil(2025, 12, 31), 1);
        assert_eq!(parse_day("2026-13-01"), None);
        assert_eq!(parse_day("garbage"), None);
    }
}
