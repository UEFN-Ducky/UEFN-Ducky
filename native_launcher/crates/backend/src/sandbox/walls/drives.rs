//! A drive letter per walled sandbox (S1.18b). Node and libgit2 look at every folder above
//! the one they work in; when the sandbox folder is a drive root nothing is above it, so no
//! rule ever lists a parent folder. Windows only: elsewhere a [`Lease`] is the folder itself.
//!
//! A letter stays mapped while its sandbox is idle (build caches remember it) and is saved in
//! the sandbox, so the next run asks for the same one. Out of letters, the sandbox idle the
//! longest gives its letter up; none idle, the call waits for a busy sandbox of this process
//! (none busy: no wait), then answers [`NO_LETTER`] with what holds the letters.
//! One start needs several letters (its sandbox, the tools, sometimes the build folder): they
//! are taken all or none ([`for_run`]). Taken one by one, a start that got the PC's last letter
//! waited the whole time for the only busy sandbox: itself.
//! Every OS call goes through [`Dos`], so the tests run on any OS.
//!
//! Other Ducky processes (a test copy, `sandbox-check`) pick letters at the same moment, and
//! the lock here is per process: a `map` that fails is judged by what the letter points at
//! afterwards (never by `subst`'s wording, which Windows translates), and a letter that points
//! anywhere but its slot's folder is never unmapped.
//!
//! Every letter a process maps is recorded (with its folder and the process) in one record per
//! Windows user ([`Ledger`]), shared by every Ducky process whatever its data folder (the app, a
//! test copy, a test backend on its own data root, `sandbox-check`). A row is the proof that a
//! mapping was Ducky's: the first lease of a run, and any lease that finds no letter, unmaps
//! what processes that are gone left ([`release_stale`]). A letter with no row is never unmapped.
#![allow(clippy::disallowed_methods)] // called in spawn_blocking

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const NO_LETTER: &str = "No drive letter is free";
/// The letter a sandbox had last time, in its own folder.
const SAVED: &str = ".drive-letter";
const WAIT: Duration = Duration::from_secs(60);
/// Idle sandboxes never hold the last letters of the PC: this many stay free always, alone or
/// not, so another Ducky gets one even though this one is quiet (a second Ducky that never got a
/// letter records none, so it can't be counted: the reserve can't depend on seeing it). S1.18b.
/// Three: what one start needs at most (its sandbox, the tools, the build folder).
const RESERVE_FOR_OTHERS: usize = 3;

/// One recorded mapping.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Mapped {
    letter: char,
    target: PathBuf,
    pid: u32,
}

/// The record every Ducky process of this Windows user shares. Each process writes only its
/// own rows, so two writing at once lose nothing.
pub(crate) trait Ledger: Send + Sync {
    /// Every process's rows.
    fn read(&self) -> Vec<Mapped>;
    /// `pid`'s rows, replacing what it recorded before (none: the process is forgotten).
    fn write(&self, pid: u32, rows: &[Mapped]);
}

/// Where this process records its letters, and how it tells a live Ducky from one that is gone.
pub(crate) struct Record {
    pub ledger: Box<dyn Ledger>,
    pub pid: u32,
    pub alive: fn(u32) -> bool,
}

/// One process's rows as the ledger keeps them.
#[cfg(any(windows, test))]
fn rows_text(rows: &[Mapped]) -> String {
    let rows: Vec<serde_json::Value> = rows.iter().map(|m| serde_json::json!({"letter": m.letter.to_string(), "target": m.target.to_string_lossy()})).collect();
    serde_json::Value::from(rows).to_string()
}

/// Unreadable text is no rows: it only means less to clean.
#[cfg(any(windows, test))]
fn rows_from(pid: u32, text: &str) -> Vec<Mapped> {
    let Ok(rows) = serde_json::from_str::<serde_json::Value>(text) else { return Vec::new() };
    rows.as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let letter = row["letter"].as_str()?.chars().next()?.to_ascii_uppercase();
            Some(Mapped { letter, target: PathBuf::from(row["target"].as_str()?), pid })
        })
        .collect()
}

/// The OS side: which letters exist and what a mapped one points at.
pub(crate) trait Dos: Send {
    /// Every letter in use on this PC (drives, network shares, mappings).
    fn used(&self) -> Vec<char>;
    /// The folder a mapped letter points at, `None` when it isn't a mapping (or is gone).
    fn target(&self, letter: char) -> Option<PathBuf>;
    fn map(&mut self, letter: char, path: &Path) -> Result<(), String>;
    fn unmap(&mut self, letter: char);
}

struct Slot {
    letter: char,
    path: PathBuf,
    users: usize,
    idle_since: Instant,
    /// The tools and build folders: never handed to a sandbox.
    shared: bool,
    /// Its sandbox went away while the letter was busy: unmapped when the last user lets go.
    gone: bool,
}

struct State {
    slots: Vec<Slot>,
    dos: Box<dyn Dos>,
    /// `release_stale` ran this run.
    stale_checked: bool,
}

/// A folder that asks for a letter, the letter it had last time, and whether it is shared.
type Wanted<'a> = (&'a Path, Option<char>, bool);

pub(crate) struct Drives {
    state: Mutex<State>,
    freed: Condvar,
    letters: Vec<char>,
    wait: Duration,
    record: Option<Record>,
}

/// A held letter: dropping it gives it back (the mapping stays until another sandbox needs it).
pub struct Lease {
    letter: Option<char>,
    path: PathBuf,
    drives: Option<Arc<Drives>>,
}

impl std::fmt::Debug for Lease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lease").field("letter", &self.letter).field("path", &self.path).finish_non_exhaustive()
    }
}

impl Lease {
    fn plain(path: &Path) -> Self {
        Self { letter: None, path: path.to_path_buf(), drives: None }
    }

    pub fn letter(&self) -> Option<char> {
        self.letter
    }

    /// The real folder.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Where programs see it: `X:\` on Windows, the folder itself elsewhere.
    pub fn root(&self) -> PathBuf {
        self.letter.map_or_else(|| self.path.clone(), |letter| PathBuf::from(format!("{letter}:\\")))
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let (Some(drives), Some(letter)) = (&self.drives, self.letter) {
            drives.give_back(letter);
        }
    }
}

/// One folder, compared as Windows does (case and a trailing slash don't count).
fn same(a: &Path, b: &Path) -> bool {
    let text = |p: &Path| p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_string();
    text(a).eq_ignore_ascii_case(&text(b))
}

impl Drives {
    #[cfg(test)]
    pub(crate) fn new(dos: Box<dyn Dos>, letters: Vec<char>, wait: Duration) -> Arc<Self> {
        Self::recorded(dos, letters, wait, None)
    }

    pub(crate) fn recorded(dos: Box<dyn Dos>, letters: Vec<char>, wait: Duration, record: Option<Record>) -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(State { slots: Vec::new(), dos, stale_checked: false }), freed: Condvar::new(), letters, wait, record })
    }

    /// What processes that are gone left: each of their recorded letters that still points at
    /// its recorded folder, and that no live Ducky (this one or another) holds, is unmapped;
    /// then their rows go. A letter that points anywhere else now is left alone, and so is
    /// every letter with no row. A live Ducky's rows stay.
    fn release_stale(&self, state: &mut State) {
        state.stale_checked = true;
        let Some(record) = &self.record else { return };
        let rows = record.ledger.read();
        let mut living = BTreeMap::new();
        for row in &rows {
            living.entry(row.pid).or_insert_with(|| row.pid == record.pid || (record.alive)(row.pid));
        }
        let held: Vec<char> = rows.iter().filter(|row| row.pid != record.pid && living[&row.pid]).map(|row| row.letter).collect();
        for row in rows.iter().filter(|row| !living[&row.pid]) {
            let leased = held.contains(&row.letter) || state.slots.iter().any(|slot| slot.letter == row.letter);
            if !leased && state.dos.target(row.letter).is_some_and(|target| same(&target, &row.target)) {
                state.dos.unmap(row.letter);
            }
        }
        for (pid, _) in living.iter().filter(|(_, living)| !**living) {
            record.ledger.write(*pid, &[]);
        }
        self.save(state);
    }

    /// Record this process's letters now (after a map or an unmap).
    fn save(&self, state: &State) {
        let Some(record) = &self.record else { return };
        let ours: Vec<Mapped> = state.slots.iter().map(|slot| Mapped { letter: slot.letter, target: slot.path.clone(), pid: record.pid }).collect();
        record.ledger.write(record.pid, &ours);
    }

    /// The letters other live Ducky processes record.
    fn others_letters(&self) -> Vec<char> {
        let Some(record) = &self.record else { return Vec::new() };
        record.ledger.read().into_iter().filter(|row| row.pid != record.pid && (record.alive)(row.pid)).map(|row| row.letter).collect()
    }

    /// [`NO_LETTER`] with what holds the letters: this Ducky's running sandboxes, other live
    /// Ducky processes, and drives and mappings Ducky did not make.
    fn refusal(&self, state: &State, busy: usize, needed: usize) -> String {
        let used = state.dos.used();
        let free = self.letters.iter().filter(|letter| !used.contains(letter)).count();
        // Some are free, only too few: said, or the sentence is wrong for whoever looks.
        let few = if free > 0 { format!(" for this start (it needs {needed}, {free} free)") } else { String::new() };
        let others: Vec<char> = self.others_letters().into_iter().filter(|letter| self.letters.contains(letter)).collect();
        let ours = |letter: &char| state.slots.iter().any(|slot| slot.letter == *letter);
        let foreign = self.letters.iter().filter(|letter| used.contains(letter) && !ours(letter) && !others.contains(letter)).count();
        let advice = if busy > 0 {
            "Try again when one of them finishes."
        } else if !others.is_empty() {
            "Close the other Ducky or wait for it to finish, then try again."
        } else {
            "Free a drive letter (`subst X: /D` removes a mapping), then try again."
        };
        format!(
            "{NO_LETTER}{few}: {busy} sandboxes are running walled programs right now, {} letters are held by other running Ducky processes and {foreign} by drives and mappings Ducky did not make. {advice}",
            others.len()
        )
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn lease(self: &Arc<Self>, path: &Path, saved: Option<char>, shared: bool) -> Result<Lease, String> {
        Ok(self.lease_all(&[(path, saved, shared)])?.remove(0))
    }

    /// A letter for each of `wanted`, or none of them: a start that waits holds no letter, so
    /// starts never wait for themselves or for each other.
    pub(crate) fn lease_all(self: &Arc<Self>, wanted: &[Wanted]) -> Result<Vec<Lease>, String> {
        let deadline = Instant::now() + self.wait;
        let mut state = self.lock();
        if !state.stale_checked {
            self.release_stale(&mut state);
        }
        let mut rechecked = false;
        loop {
            if let Some(letters) = self.take_all(&mut state, wanted)? {
                self.yield_idle(&mut state);
                self.save(&state);
                let lease = |(letter, (path, ..)): (char, &Wanted)| Lease { letter: Some(letter), path: path.to_path_buf(), drives: Some(Arc::clone(self)) };
                return Ok(letters.into_iter().zip(wanted).map(lease).collect());
            }
            // No letter: a Ducky process may have died since this one's first lease.
            if !rechecked {
                rechecked = true;
                self.release_stale(&mut state);
                continue;
            }
            // Only a busy sandbox of this process can free a letter here: none, no wait.
            let busy = state.slots.iter().filter(|slot| !slot.shared && slot.users > 0).count();
            let left = deadline.saturating_duration_since(Instant::now());
            if busy == 0 || left.is_zero() {
                return Err(self.refusal(&state, busy, wanted.len()));
            }
            state = self.freed.wait_timeout(state, left).unwrap_or_else(|poisoned| poisoned.into_inner()).0;
        }
    }

    /// A letter for each of `wanted` now. One missing (or failing): what this call took goes
    /// back, and the letters it mapped are unmapped.
    fn take_all(&self, state: &mut State, wanted: &[Wanted]) -> Result<Option<Vec<char>>, String> {
        let mut letters = Vec::new();
        let mut mapped = Vec::new();
        for (path, saved, shared) in wanted {
            let had = state.slots.iter().any(|slot| same(&slot.path, path));
            let took = self.take(state, path, *saved, *shared);
            if let Ok(Some(letter)) = took {
                letters.push(letter);
                mapped.push(!had);
                continue;
            }
            for (letter, new) in letters.into_iter().zip(mapped) {
                let Some(at) = state.slots.iter().position(|slot| slot.letter == letter) else { continue };
                state.slots[at].users -= 1;
                if new {
                    self.unmap_slot(state, at);
                }
            }
            return took.map(|_| None);
        }
        Ok(Some(letters))
    }

    /// A letter for `path` now, or `None` when every letter is busy.
    fn take(&self, state: &mut State, path: &Path, saved: Option<char>, shared: bool) -> Result<Option<char>, String> {
        // Already ours: check it still points here (letters vanish at logoff).
        if let Some(at) = state.slots.iter().position(|slot| same(&slot.path, path)) {
            let letter = state.slots[at].letter;
            match state.dos.target(letter) {
                Some(target) if same(&target, path) => {}
                // Vanished: map it again. A failure is judged like any free letter's, below.
                None if !state.dos.used().contains(&letter) && state.dos.map(letter, path).is_ok() => {}
                // Something else holds the letter now: find another.
                _ => {
                    state.slots.remove(at);
                    return self.take(state, path, saved, shared);
                }
            }
            state.slots[at].users += 1;
            return Ok(Some(letter));
        }
        // A free letter, the saved one first; one already pointing here (an earlier run) is free too.
        let used = state.dos.used();
        let order: Vec<char> = saved.into_iter().chain(self.letters.iter().copied()).filter(|letter| self.letters.contains(letter)).collect();
        for letter in order {
            if state.slots.iter().any(|slot| slot.letter == letter) {
                continue;
            }
            let ours = state.dos.target(letter).is_some_and(|target| same(&target, path));
            if used.contains(&letter) && !ours {
                continue; // the PC's: never
            }
            if !ours {
                if let Err(error) = state.dos.map(letter, path) {
                    // Another Ducky process may have taken the letter since `used` was read.
                    match state.dos.target(letter) {
                        Some(target) if same(&target, path) => {} // it mapped this very folder: use it
                        Some(_) => continue,
                        None if state.dos.used().contains(&letter) => continue,
                        // Still free: the failure is about the folder (missing), not the letter.
                        None => return Err(error),
                    }
                }
            }
            state.slots.push(Slot { letter, path: path.to_path_buf(), users: 1, idle_since: Instant::now(), shared, gone: false });
            return Ok(Some(letter));
        }
        // The sandbox idle the longest gives its letter up; a busy one never does.
        let idle = state.slots.iter().enumerate().filter(|(_, slot)| slot.users == 0 && !slot.shared).min_by_key(|(_, slot)| slot.idle_since).map(|(at, _)| at);
        let Some(at) = idle else { return Ok(None) };
        let slot = state.slots.remove(at);
        let letter = slot.letter;
        match state.dos.target(letter) {
            Some(target) if same(&target, &slot.path) => state.dos.unmap(letter),
            None if !state.dos.used().contains(&letter) => {} // vanished: free already
            // Someone else's now: never unmapped. Its slot is gone; look again.
            _ => return self.take(state, path, saved, shared),
        }
        if let Err(error) = state.dos.map(letter, path) {
            self.save(state); // the slot is gone and the letter is free: the record says so
            return Err(error);
        }
        state.slots.push(Slot { letter, path: path.to_path_buf(), users: 1, idle_since: Instant::now(), shared, gone: false });
        Ok(Some(letter))
    }

    fn give_back(&self, letter: char) {
        let mut state = self.lock();
        if let Some(at) = state.slots.iter().position(|slot| slot.letter == letter) {
            let slot = &mut state.slots[at];
            slot.users = slot.users.saturating_sub(1);
            if slot.users == 0 {
                slot.idle_since = Instant::now();
                if slot.gone {
                    self.unmap_slot(&mut state, at);
                }
            }
        }
        self.yield_idle(&mut state);
        drop(state);
        self.freed.notify_all();
    }

    /// Idle sandboxes give letters back, the one idle the longest first, until
    /// [`RESERVE_FOR_OTHERS`] of the pool are free. A running sandbox (a user) and a shared
    /// tools/build folder always keep theirs. The reserve holds whether or not another Ducky is
    /// seen; with a tiny pool it shrinks so one sandbox can still keep a letter (the tests).
    fn yield_idle(&self, state: &mut State) {
        let reserve = RESERVE_FOR_OTHERS.min(self.letters.len().saturating_sub(1));
        loop {
            let used = state.dos.used();
            if self.letters.iter().filter(|letter| !used.contains(letter)).count() >= reserve {
                break;
            }
            let Some(at) = state
                .slots
                .iter()
                .enumerate()
                .filter(|(_, slot)| slot.users == 0 && !slot.shared)
                .min_by_key(|(_, slot)| slot.idle_since)
                .map(|(at, _)| at)
            else {
                break; // nothing idle to give back: every letter is busy or shared
            };
            self.unmap_slot(state, at);
        }
    }

    /// `path`'s sandbox is going away: its letter is unmapped now when idle, else when its
    /// last user lets go. Without this a cleared sandbox keeps its letter until Ducky closes.
    /// The shared tools and build letters are never forgotten here.
    pub(crate) fn forget(&self, path: &Path) {
        let mut state = self.lock();
        let Some(at) = state.slots.iter().position(|slot| !slot.shared && same(&slot.path, path)) else { return };
        if state.slots[at].users > 0 {
            state.slots[at].gone = true;
            return;
        }
        self.unmap_slot(&mut state, at);
        drop(state);
        self.freed.notify_all();
    }

    /// Drop slot `at`, unmapping its letter when it still points at the slot's folder.
    fn unmap_slot(&self, state: &mut State, at: usize) {
        let slot = state.slots.remove(at);
        if state.dos.target(slot.letter).is_some_and(|target| same(&target, &slot.path)) {
            state.dos.unmap(slot.letter);
        }
        self.save(state);
    }

    pub(crate) fn release_all(&self) {
        let mut state = self.lock();
        let slots: Vec<Slot> = std::mem::take(&mut state.slots);
        // A shared folder's letter another live Ducky also records stays for that one.
        let held = self.others_letters();
        for slot in slots {
            // One that points elsewhere now is someone else's.
            if !held.contains(&slot.letter) && state.dos.target(slot.letter).is_some_and(|target| same(&target, &slot.path)) {
                state.dos.unmap(slot.letter);
            }
        }
        self.save(&state);
    }
}

/// The process is still running (a reused id counts as running: the safe side).
#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: a handle we open and close here; the exit code is written to a local.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        !ok || code == STILL_ACTIVE as u32
    }
}

/// The ledger on Windows: one value per process (its id) under a key of the user's own
/// registry hive. Why there: it is per Windows user by the OS itself, only that user writes
/// it, and no environment variable moves it, so a test backend with redirected app data and
/// profile folders writes the same record as the app. The key is volatile: it goes at logoff,
/// when the mappings go too.
#[cfg(windows)]
struct Registry(&'static str);

#[cfg(windows)]
const LEDGER_KEY: &str = r"Software\UEFN-Ducky-DriveLetters";

#[cfg(windows)]
impl Registry {
    /// Runs `f` on the key (made when missing); `None` when the registry refuses.
    fn with<T>(&self, f: impl FnOnce(windows_sys::Win32::System::Registry::HKEY) -> T) -> Option<T> {
        use windows_sys::Win32::System::Registry::{RegCloseKey, RegCreateKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_VOLATILE};
        let path: Vec<u16> = self.0.encode_utf16().chain([0]).collect();
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: `path` is NUL-terminated and outlives the call; `key` is a local the call fills.
        let made = unsafe { RegCreateKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, std::ptr::null(), REG_OPTION_VOLATILE, KEY_READ | KEY_WRITE, std::ptr::null(), &mut key, std::ptr::null_mut()) };
        if made != 0 {
            return None;
        }
        let out = f(key);
        // SAFETY: the key opened above, closed once.
        unsafe { RegCloseKey(key) };
        Some(out)
    }
}

#[cfg(windows)]
impl Ledger for Registry {
    fn read(&self) -> Vec<Mapped> {
        use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
        use windows_sys::Win32::System::Registry::RegEnumValueW;
        self.with(|key| {
            let mut rows = Vec::new();
            let mut data = vec![0u8; 64 * 1024];
            // ponytail: at most 4096 processes' values; a user never has that many Duckys.
            for index in 0..4096 {
                let mut name = [0u16; 32];
                let (mut name_len, mut data_len) = (name.len() as u32, data.len() as u32);
                // SAFETY: both buffers are ours, with their sizes passed in and the used sizes written back.
                let got = unsafe { RegEnumValueW(key, index, name.as_mut_ptr(), &mut name_len, std::ptr::null(), std::ptr::null_mut(), data.as_mut_ptr(), &mut data_len) };
                match got {
                    ERROR_SUCCESS => {}
                    ERROR_MORE_DATA => continue, // not a value Ducky wrote
                    _ => break,                  // ERROR_NO_MORE_ITEMS, or the registry refuses
                }
                let Ok(pid) = String::from_utf16_lossy(&name[..name_len as usize]).parse::<u32>() else { continue };
                rows.extend(rows_from(pid, &String::from_utf8_lossy(&data[..data_len as usize])));
            }
            rows
        })
        .unwrap_or_default()
    }

    fn write(&self, pid: u32, rows: &[Mapped]) {
        use windows_sys::Win32::System::Registry::{RegDeleteValueW, RegSetValueExW, REG_BINARY};
        let name: Vec<u16> = pid.to_string().encode_utf16().chain([0]).collect();
        let text = rows_text(rows);
        // A failed write only means the next run has less to clean.
        self.with(|key| {
            // SAFETY: `name` is NUL-terminated; `text` is passed with its length; both outlive the calls.
            unsafe {
                if rows.is_empty() {
                    RegDeleteValueW(key, name.as_ptr());
                } else {
                    RegSetValueExW(key, name.as_ptr(), 0, REG_BINARY, text.as_ptr(), text.len() as u32);
                }
            }
        });
    }
}

/// `subst`, and `GetLogicalDrives` for what the PC uses. No admin needed.
struct Subst;

fn subst(args: &[&std::ffi::OsStr]) -> Result<String, String> {
    #[allow(unused_mut)]
    let mut command = std::process::Command::new("subst");
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000); // CREATE_NO_WINDOW
    let out = command.args(args).output().map_err(|error| error.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() { Ok(text) } else { Err(format!("subst failed: {text} {}", String::from_utf8_lossy(&out.stderr).trim())) }
}

impl Dos for Subst {
    fn used(&self) -> Vec<char> {
        #[cfg(windows)]
        {
            // SAFETY: no arguments; returns a bit mask of the letters in use.
            let mask = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
            (0..26u8).filter(|bit| mask & (1 << bit) != 0).map(|bit| (b'A' + bit) as char).collect()
        }
        #[cfg(not(windows))]
        Vec::new()
    }

    fn target(&self, letter: char) -> Option<PathBuf> {
        // Asked of Windows, not of `subst`: a lease looks at every letter, and a program started
        // for each took seconds on a PC with few letters free.
        #[cfg(windows)]
        {
            let name: Vec<u16> = format!("{letter}:").encode_utf16().chain([0]).collect();
            let mut found = vec![0u16; 32 * 1024];
            // SAFETY: `name` is NUL-terminated; the buffer is ours, passed with its length.
            let len = unsafe { windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW(name.as_ptr(), found.as_mut_ptr(), found.len() as u32) } as usize;
            // The current mapping comes first, each ended by a NUL; a real drive is `\Device\…`.
            let current = found[..len].split(|unit| *unit == 0).next()?;
            String::from_utf16_lossy(current).strip_prefix(r"\??\").map(PathBuf::from)
        }
        #[cfg(not(windows))]
        {
            let _ = letter;
            None
        }
    }

    fn map(&mut self, letter: char, path: &Path) -> Result<(), String> {
        subst(&[format!("{letter}:").as_ref(), path.as_os_str()]).map(drop)
    }

    fn unmap(&mut self, letter: char) {
        let _ = subst(&[format!("{letter}:").as_ref(), "/D".as_ref()]);
    }
}

/// The letters a sandbox may get, in this order. B and A come last: free on a PC without a
/// floppy drive, and better than refusing a start when D to Z are taken.
fn pool() -> Vec<char> {
    ('D'..='Z').chain(['B', 'A']).collect()
}

static DRIVES: LazyLock<Arc<Drives>> = LazyLock::new(|| {
    // Windows only: macOS and Linux never map a letter, so there is nothing to record.
    #[cfg(windows)]
    let record = Some(Record { ledger: Box::new(Registry(LEDGER_KEY)), pid: std::process::id(), alive: pid_alive });
    #[cfg(not(windows))]
    let record = None;
    Drives::recorded(Box::new(Subst), pool(), WAIT, record)
});

/// Unmap what Ducky processes that are gone left (see [`Drives`]); the first `lease` / `tools`
/// / `build` of a run does it before picking a letter, and any lease that finds no letter does
/// it again, so this is only for a caller that wants it sooner.
pub fn release_stale() {
    if cfg!(windows) {
        let mut state = DRIVES.lock();
        DRIVES.release_stale(&mut state);
    }
}

/// The sandbox's letter from its last run.
fn saved_letter(sandbox: &Path) -> Option<char> {
    std::fs::read_to_string(sandbox.join(SAVED)).ok().and_then(|text| text.trim().chars().next()).map(|c| c.to_ascii_uppercase())
}

/// `sandbox` on its own drive letter, the same as last time when it is free, with every other
/// letter a start in it needs mapped too (all or none). The lease is the sandbox's own; the
/// tools and build letters are shared ones, which stay mapped once they are.
pub fn for_run(sandbox: &Path) -> Result<Lease, String> {
    if !cfg!(windows) {
        return Ok(Lease::plain(sandbox));
    }
    let (tools, target) = (crate::sandbox::paths::tools_root(), crate::sandbox::paths::cargo_target_root());
    made(&tools, "tools")?;
    let mut wanted: Vec<Wanted> = vec![(sandbox, saved_letter(sandbox), false), (&tools, None, true)];
    if crate::sandbox::paths::build_folder(sandbox) == target {
        made(&target, "build")?;
        wanted.push((&target, None, true));
    }
    Ok(DRIVES.lease_all(&wanted)?.remove(0))
}

/// `sandbox` on its own drive letter: the same letter as last time when it is free.
pub fn lease(sandbox: &Path) -> Result<Lease, String> {
    if !cfg!(windows) {
        return Ok(Lease::plain(sandbox));
    }
    let saved = saved_letter(sandbox);
    let lease = DRIVES.lease(sandbox, saved, false)?;
    if lease.letter != saved {
        if let Some(letter) = lease.letter {
            let _ = std::fs::write(sandbox.join(SAVED), letter.to_string());
        }
    }
    Ok(lease)
}

fn shared(path: &Path) -> Result<Lease, String> {
    if !cfg!(windows) {
        return Ok(Lease::plain(path));
    }
    DRIVES.lease(path, None, true)
}

/// The one letter for Ducky's tools folder.
pub fn tools() -> Result<Lease, String> {
    shared(&crate::sandbox::paths::tools_root())
}

/// The one letter for the shared Rust build folder.
pub fn build() -> Result<Lease, String> {
    let folder = crate::sandbox::paths::cargo_target_root();
    if cfg!(windows) {
        made(&folder, "build")?;
    }
    shared(&folder)
}

/// A shared folder (`what`: "build", "tools") exists before it gets a letter or a bind: nothing
/// else makes it before the first build or the first tool download, and `subst` answers a
/// missing folder with a bare "Path not found". It takes its owner and rights from Ducky's own
/// folder above it. A folder that can't be made is a refusal that names it.
pub(super) fn made(folder: &Path, what: &str) -> Result<(), String> {
    crate::sandbox::paths::private_base_first(folder)?;
    std::fs::create_dir_all(folder).map_err(|error| format!("Ducky could not create its shared {what} folder {}: {error}", folder.display()))
}

/// `path` (under `root`) written on `letter`; any other path comes back unchanged.
pub fn spell(letter: char, root: &Path, path: &Path) -> PathBuf {
    let text = |part: Component| part.as_os_str().to_string_lossy().to_lowercase();
    let mut rest = path.components();
    for part in root.components() {
        match rest.next() {
            Some(mine) if text(mine) == text(part) => {}
            _ => return path.to_path_buf(),
        }
    }
    let mut out = PathBuf::from(format!("{letter}:\\"));
    out.extend(rest);
    out
}

/// `sandbox` is going away: give its letter back now (see [`Drives::forget`]).
pub fn forget(sandbox: &Path) {
    if cfg!(windows) {
        DRIVES.forget(sandbox);
    }
}

/// Unmap every letter Ducky made (shutdown).
pub fn release_all() {
    if cfg!(windows) {
        DRIVES.release_all();
    }
}

/// Remove the `appdata\Local\Packages\sandbox.*` folders Windows leaves in a sandbox.
pub fn sweep(sandbox: &Path) {
    let packages = sandbox.join("appdata").join("Local").join("Packages");
    for entry in std::fs::read_dir(packages).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with("sandbox.") && entry.path().is_dir() {
            crate::sandbox::paths::remove_tree(&entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn the_shared_build_folder_is_made_before_it_gets_a_letter() {
        let base = std::env::temp_dir().join(format!("ducky-build-folder-{}", std::process::id()));
        let folder = base.join("fresh").join("cargo-target");
        assert!(!folder.exists());
        made(&folder, "build").unwrap();
        assert!(folder.is_dir());
        made(&folder, "build").unwrap(); // there already: fine
        // In `build()` the folder is made first, then mapped.
        let source = include_str!("drives.rs");
        let body = &source[source.find("pub fn build()").unwrap()..];
        assert!(body.find("made(&folder, \"build\")?").unwrap() < body.find("shared(&folder)").unwrap());
        // One that can't be made is a refusal naming it, never a bare `subst` line.
        let file = base.join("a-file");
        std::fs::write(&file, "x").unwrap();
        let why = made(&file.join("cargo-target"), "build").unwrap_err();
        assert!(why.starts_with("Ducky could not create its shared build folder ") && why.contains("a-file"), "{why}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A pretend PC: drives it uses itself, and the mappings made.
    #[derive(Default)]
    struct Pc {
        own: Vec<char>,
        maps: BTreeMap<char, PathBuf>,
        mapped: usize,
        /// Another process maps this letter (to that folder) just before our `map` of it: once.
        race: BTreeMap<char, PathBuf>,
        /// The folder to map is missing: every `map` fails and changes nothing.
        missing: bool,
    }

    // `subst`'s own lines on a German Windows: the code must never read them.
    const TAKEN: &str = "subst failed: Laufwerk wurde bereits mit SUBST zugeordnet";
    const MISSING: &str = "subst failed: Der Pfad wurde nicht gefunden";

    struct Fake(Arc<Mutex<Pc>>);

    impl Dos for Fake {
        fn used(&self) -> Vec<char> {
            let pc = self.0.lock().unwrap();
            pc.own.iter().copied().chain(pc.maps.keys().copied()).collect()
        }
        fn target(&self, letter: char) -> Option<PathBuf> {
            self.0.lock().unwrap().maps.get(&letter).cloned()
        }
        fn map(&mut self, letter: char, path: &Path) -> Result<(), String> {
            let mut pc = self.0.lock().unwrap();
            if pc.missing {
                return Err(MISSING.into());
            }
            if let Some(theirs) = pc.race.remove(&letter) {
                pc.maps.insert(letter, theirs);
                return Err(TAKEN.into());
            }
            pc.maps.insert(letter, path.to_path_buf());
            pc.mapped += 1;
            Ok(())
        }
        fn unmap(&mut self, letter: char) {
            self.0.lock().unwrap().maps.remove(&letter);
        }
    }

    fn setup(letters: &str, own: &str, wait_ms: u64) -> (Arc<Drives>, Arc<Mutex<Pc>>) {
        let pc = Arc::new(Mutex::new(Pc { own: own.chars().collect(), ..Pc::default() }));
        (Drives::new(Box::new(Fake(Arc::clone(&pc))), letters.chars().collect(), Duration::from_millis(wait_ms)), pc)
    }

    fn sbx(name: &str) -> PathBuf {
        PathBuf::from(r"C:\ProgramData\UEFN-Ducky-S-1-5-21-1\sandboxes").join(name)
    }

    #[test]
    fn the_same_sandbox_gets_the_same_letter() {
        let (drives, pc) = setup("XYZ", "", 10);
        let first = drives.lease(&sbx("a"), None, false).unwrap();
        let again = drives.lease(&sbx("a"), None, false).unwrap();
        assert_eq!(first.letter(), again.letter());
        drop((first, again));
        assert_eq!(drives.lease(&sbx("a"), None, false).unwrap().letter(), Some('X'));
        assert_eq!(pc.lock().unwrap().mapped, 1, "an idle mapping stays");
        // The saved letter is asked for first.
        let (drives, _) = setup("XYZ", "", 10);
        assert_eq!(drives.lease(&sbx("b"), Some('Z'), false).unwrap().letter(), Some('Z'));
    }

    #[test]
    fn with_d_to_z_taken_a_start_still_gets_b_and_a() {
        let pc = Arc::new(Mutex::new(Pc { own: ('C'..='Z').collect(), ..Pc::default() }));
        let drives = Drives::new(Box::new(Fake(Arc::clone(&pc))), pool(), Duration::from_millis(10));
        let (a, tools) = (sbx("a"), own_root().join("tools"));
        let held = drives.lease_all(&[(&a, None, false), (&tools, None, true)]).unwrap();
        assert_eq!(held.iter().map(Lease::letter).collect::<Vec<_>>(), [Some('B'), Some('A')]);
        assert_eq!(pool()[0], 'D', "the usual letters first");
        assert!(!pool().contains(&'C'));
    }

    #[test]
    fn a_letter_the_pc_uses_is_never_taken() {
        let (drives, _) = setup("XY", "X", 10);
        assert_eq!(drives.lease(&sbx("a"), Some('X'), false).unwrap().letter(), Some('Y'));
    }

    #[test]
    fn an_idle_letter_is_reused_and_a_busy_one_never() {
        let (drives, pc) = setup("XY", "", 10);
        let a = drives.lease(&sbx("a"), None, false).unwrap();
        let b = drives.lease(&sbx("b"), None, false).unwrap();
        let (a_letter, b_letter) = (a.letter(), b.letter());
        drop(a);
        let c = drives.lease(&sbx("c"), None, false).unwrap();
        assert_eq!(c.letter(), a_letter, "a's idle letter");
        assert_eq!(pc.lock().unwrap().maps[&a_letter.unwrap()], sbx("c"));
        assert_eq!(pc.lock().unwrap().maps[&b_letter.unwrap()], sbx("b"), "b is busy: its letter stays");
        // Shared letters (tools, build) are never handed over either.
        let (drives, _) = setup("T", "", 10);
        drop(drives.lease(Path::new(r"C:\tools"), None, true).unwrap());
        assert!(drives.lease(&sbx("a"), None, false).is_err());
    }

    #[test]
    fn no_letter_after_the_wait() {
        let (drives, _) = setup("X", "", 50);
        let _held = drives.lease(&sbx("a"), None, false).unwrap();
        let started = Instant::now();
        let said = drives.lease(&sbx("b"), None, false).unwrap_err();
        assert!(said.starts_with(NO_LETTER) && said.contains("1 sandboxes"), "{said}");
        assert!(started.elapsed() >= Duration::from_millis(50));
    }

    #[test]
    fn a_start_that_gets_only_some_of_its_letters_answers_at_once_and_keeps_none() {
        // One letter free, the start needs two. The wait is 30 s and is not taken: the only
        // busy sandbox would be this start itself.
        let (drives, pc) = setup("XY", "X", 30_000);
        let (a, tools) = (sbx("a"), own_root().join("tools"));
        let started = Instant::now();
        let said = drives.lease_all(&[(&a, None, false), (&tools, None, true)]).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "answered at once");
        assert!(said.starts_with(NO_LETTER) && said.contains("it needs 2, 1 free") && said.contains("0 sandboxes are running"), "{said}");
        assert!(pc.lock().unwrap().maps.is_empty() && drives.lock().slots.is_empty(), "the last letter is free again");
        // The second letter comes free: both are leased.
        pc.lock().unwrap().own.clear();
        let held = drives.lease_all(&[(&a, None, false), (&tools, None, true)]).unwrap();
        assert_eq!(held.iter().map(Lease::letter).collect::<Vec<_>>(), [Some('X'), Some('Y')]);
    }

    #[test]
    fn a_failed_start_leaves_a_running_one_its_letter() {
        let (drives, pc) = setup("XY", "Y", 10);
        let (a, tools) = (sbx("a"), own_root().join("tools"));
        let running = drives.lease(&a, None, false).unwrap();
        assert!(drives.lease_all(&[(&a, None, false), (&tools, None, true)]).is_err());
        assert_eq!(pc.lock().unwrap().maps.get(&'X'), Some(&a), "the program in it still runs on X");
        assert_eq!(drives.lock().slots[0].users, 1);
        drop(running);
    }

    #[test]
    fn a_letter_freed_during_the_wait_is_taken() {
        let (drives, _) = setup("X", "", 5_000);
        let held = drives.lease(&sbx("a"), None, false).unwrap();
        let other = Arc::clone(&drives);
        let waiter = std::thread::spawn(move || other.lease(&sbx("b"), None, false).map(|lease| lease.letter()));
        std::thread::sleep(Duration::from_millis(50));
        drop(held);
        assert_eq!(waiter.join().unwrap().unwrap(), Some('X'));
    }

    #[test]
    fn a_cleared_sandbox_gives_its_idle_letter_back_at_once() {
        // Five letters: with S and T taken three stay free, so the reserve takes none back.
        let (drives, pc, ledger) = recorded_setup("STUVW", |_| false, &[], &[]);
        drop(drives.lease(&sbx("a"), None, false).unwrap());
        let tools = drives.lease(&own_root().join("tools"), None, true).unwrap();
        assert_eq!(pc.lock().unwrap().maps.get(&'S'), Some(&sbx("a")), "idle: it stays mapped");
        drives.forget(&sbx("a"));
        let maps = pc.lock().unwrap().maps.clone();
        assert!(!maps.contains_key(&'S'), "the cleared sandbox's letter is unmapped");
        assert_eq!(maps.get(&'T'), Some(&own_root().join("tools")), "the shared tools letter stays");
        assert_eq!(ledger.all(), [row('T', own_root().join("tools"), OURS)], "and the record says so");
        drives.forget(&own_root().join("tools"));
        assert!(pc.lock().unwrap().maps.contains_key(&'T'), "a shared letter is never forgotten");
        drop(tools);
    }

    #[test]
    fn a_cleared_sandbox_still_running_gives_its_letter_back_when_it_stops() {
        let (drives, pc, ledger) = recorded_setup("S", |_| false, &[], &[]);
        let held = drives.lease(&sbx("a"), None, false).unwrap();
        drives.forget(&sbx("a"));
        assert_eq!(pc.lock().unwrap().maps.get(&'S'), Some(&sbx("a")), "busy: never pulled from under a program");
        drop(held);
        assert!(pc.lock().unwrap().maps.is_empty(), "unmapped when the last user lets go");
        assert!(ledger.all().is_empty());
        // The letter is free for the next sandbox.
        assert_eq!(drives.lease(&sbx("b"), None, false).unwrap().letter(), Some('S'));
    }

    #[test]
    fn the_teardown_gives_the_letter_back() {
        let source = include_str!("../walls.rs");
        let body = &source[source.find("pub fn teardown(sandbox: &Path)").unwrap()..];
        assert!(body[..body.find('}').unwrap()].contains("drives::forget(sandbox)"));
    }

    #[test]
    fn a_vanished_mapping_is_mapped_again() {
        let (drives, pc) = setup("XY", "", 10);
        drop(drives.lease(&sbx("a"), None, false).unwrap());
        pc.lock().unwrap().maps.clear(); // logoff
        assert_eq!(drives.lease(&sbx("a"), None, false).unwrap().letter(), Some('X'));
        let pc = pc.lock().unwrap();
        assert_eq!((pc.mapped, &pc.maps[&'X']), (2, &sbx("a")));
    }

    // ── another Ducky process picks letters at the same moment ──

    #[test]
    fn a_letter_another_process_took_in_between_is_skipped() {
        // A and B both see H free; A maps H, B's `subst H:` fails, B leases I (J, K and L stay free).
        let (drives, pc) = setup("HIJKL", "", 10);
        pc.lock().unwrap().race.insert('H', sbx("theirs"));
        assert_eq!(drives.lease(&sbx("b"), None, false).unwrap().letter(), Some('I'));
        let maps = pc.lock().unwrap().maps.clone();
        assert_eq!((maps.get(&'H'), maps.get(&'I')), (Some(&sbx("theirs")), Some(&sbx("b"))));
        // The other process mapped this very folder (the shared tools folder): H is used as it is.
        let (drives, pc) = setup("HI", "", 10);
        let tools = own_root().join("tools");
        pc.lock().unwrap().race.insert('H', tools.clone());
        assert_eq!(drives.lease(&tools, None, true).unwrap().letter(), Some('H'));
        assert_eq!(pc.lock().unwrap().maps.len(), 1);
        // Every letter taken that way: no letter, and theirs stay mapped.
        let (drives, pc) = setup("H", "", 10);
        pc.lock().unwrap().race.insert('H', sbx("theirs"));
        assert!(drives.lease(&sbx("b"), None, false).unwrap_err().starts_with(NO_LETTER));
        assert_eq!(pc.lock().unwrap().maps.get(&'H'), Some(&sbx("theirs")));
        // A vanished letter of ours that another process took meanwhile: the next one.
        let (drives, pc) = setup("HI", "", 10);
        drop(drives.lease(&sbx("a"), None, false).unwrap());
        pc.lock().unwrap().maps.clear(); // logoff
        pc.lock().unwrap().race.insert('H', sbx("theirs"));
        assert_eq!(drives.lease(&sbx("a"), None, false).unwrap().letter(), Some('I'));
    }

    #[test]
    fn a_missing_folder_answers_the_error_and_keeps_no_slot() {
        let (drives, pc) = setup("HI", "", 10);
        pc.lock().unwrap().missing = true;
        assert_eq!(drives.lease(&sbx("gone"), None, false).unwrap_err(), MISSING);
        assert!(drives.lock().slots.is_empty() && pc.lock().unwrap().maps.is_empty());
        pc.lock().unwrap().missing = false;
        assert_eq!(drives.lease(&sbx("gone"), None, false).unwrap().letter(), Some('H'), "H was never spent");
    }

    #[test]
    fn an_idle_letter_that_cannot_be_mapped_again_is_left_free() {
        let (drives, pc) = setup("X", "", 10);
        drop(drives.lease(&sbx("a"), None, false).unwrap());
        pc.lock().unwrap().missing = true;
        assert_eq!(drives.lease(&sbx("gone"), None, false).unwrap_err(), MISSING);
        assert!(drives.lock().slots.is_empty() && pc.lock().unwrap().maps.is_empty(), "no slot kept, X free");
        pc.lock().unwrap().missing = false;
        assert_eq!(drives.lease(&sbx("c"), None, false).unwrap().letter(), Some('X'));
    }

    #[test]
    fn a_letter_that_points_elsewhere_now_is_never_unmapped() {
        let theirs = PathBuf::from(r"C:\Users\p\Projects");
        // An idle slot whose letter someone else holds now is not handed over.
        let (drives, pc) = setup("X", "", 10);
        drop(drives.lease(&sbx("a"), None, false).unwrap());
        pc.lock().unwrap().maps.insert('X', theirs.clone());
        assert!(drives.lease(&sbx("b"), None, false).unwrap_err().starts_with(NO_LETTER));
        assert_eq!(pc.lock().unwrap().maps.get(&'X'), Some(&theirs));
        // Shutdown unmaps ours only.
        let (drives, pc) = setup("XY", "", 10);
        let _a = drives.lease(&sbx("a"), None, false).unwrap();
        let _b = drives.lease(&sbx("b"), None, false).unwrap();
        pc.lock().unwrap().maps.insert('X', theirs.clone());
        drives.release_all();
        assert_eq!(pc.lock().unwrap().maps, BTreeMap::from([('X', theirs)]));
    }

    // ── letters a Ducky process that is gone left (S1.18w) ──

    const OURS: u32 = 1;
    const GONE: u32 = 999;
    const LIVE: u32 = 555;

    fn own_root() -> PathBuf {
        PathBuf::from(r"C:\ProgramData\UEFN-Ducky-S-1-5-21-1")
    }

    /// A test backend's sandbox on its own data root (a pytest temp folder).
    fn test_sbx(run: u32, name: &str) -> PathBuf {
        PathBuf::from(format!(r"C:\Users\p\AppData\Local\Temp\pytest-{run}\data\sandboxes")).join(name)
    }

    fn row(letter: char, target: PathBuf, pid: u32) -> Mapped {
        Mapped { letter, target, pid }
    }

    /// The user's one record, as every pretend process sees it.
    #[derive(Clone, Default)]
    struct Rows(Arc<Mutex<Vec<Mapped>>>);

    impl Rows {
        fn all(&self) -> Vec<Mapped> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Ledger for Rows {
        fn read(&self) -> Vec<Mapped> {
            self.all()
        }
        fn write(&self, pid: u32, rows: &[Mapped]) {
            let mut all = self.0.lock().unwrap();
            all.retain(|row| row.pid != pid);
            all.extend_from_slice(rows);
        }
    }

    /// Drives over a pretend PC whose letters `maps` are mapped, with `rows` recorded before.
    fn recorded_setup(letters: &str, alive: fn(u32) -> bool, maps: &[(char, PathBuf)], rows: &[Mapped]) -> (Arc<Drives>, Arc<Mutex<Pc>>, Rows) {
        let ledger = Rows(Arc::new(Mutex::new(rows.to_vec())));
        let pc = Arc::new(Mutex::new(Pc { maps: maps.iter().cloned().collect(), ..Pc::default() }));
        let record = Record { ledger: Box::new(ledger.clone()), pid: OURS, alive };
        (Drives::recorded(Box::new(Fake(Arc::clone(&pc))), letters.chars().collect(), Duration::from_millis(10), Some(record)), pc, ledger)
    }

    #[test]
    fn a_gone_processs_letters_are_unmapped_at_the_first_lease_whatever_its_data_root() {
        // S and T were mapped by test backends on two other data roots; both are gone.
        let (a, tools) = (test_sbx(1, "a"), test_sbx(2, "tools"));
        let rows = [row('S', a.clone(), GONE), row('T', tools.clone(), GONE + 1)];
        let (drives, pc, ledger) = recorded_setup("ST", |_| false, &[('S', a), ('T', tools)], &rows);
        let lease = drives.lease(&sbx("b"), Some('S'), false).unwrap();
        assert_eq!(lease.letter(), Some('S'), "S is free again and leased fresh");
        let maps = pc.lock().unwrap().maps.clone();
        assert_eq!(maps.get(&'S'), Some(&sbx("b")));
        assert!(!maps.contains_key(&'T'), "the gone process's T is unmapped");
        assert_eq!(ledger.all(), [row('S', sbx("b"), OURS)], "their rows are gone, ours is written");
    }

    #[test]
    fn a_letter_with_no_row_or_another_target_is_left_alone() {
        let theirs = PathBuf::from(r"C:\Users\p\Projects");
        let own_subst = PathBuf::from(r"D:\Shared");
        // S was Ducky's and points elsewhere now; T is the person's own `subst`: no row at all.
        let (drives, pc, ledger) = recorded_setup("ST", |_| false, &[('S', theirs.clone()), ('T', own_subst.clone())], &[row('S', sbx("a"), GONE)]);
        let said = drives.lease(&sbx("b"), None, false).unwrap_err();
        assert!(said.starts_with(NO_LETTER) && said.contains("2 by drives and mappings Ducky did not make"), "{said}");
        let maps = pc.lock().unwrap().maps.clone();
        assert_eq!((maps.get(&'S'), maps.get(&'T')), (Some(&theirs), Some(&own_subst)));
        assert!(ledger.all().is_empty(), "the gone process's row is dropped");
    }

    #[test]
    fn a_live_ducky_keeps_its_letters() {
        let theirs = row('S', sbx("a"), LIVE);
        let (drives, pc, ledger) = recorded_setup("ST", |pid| pid == LIVE, &[('S', sbx("a"))], std::slice::from_ref(&theirs));
        let lease = drives.lease(&sbx("b"), Some('S'), false).unwrap();
        assert_eq!(lease.letter(), Some('T'));
        assert_eq!(pc.lock().unwrap().maps.get(&'S'), Some(&sbx("a")), "the other Ducky's letter stays");
        let rows = ledger.all();
        assert!(rows.contains(&theirs) && rows.contains(&row('T', sbx("b"), OURS)), "{rows:?}");
        // No letter left while ours is busy: after the wait, the refusal counts the other Ducky too.
        drop(lease);
        let held = drives.lease(&sbx("b"), None, false).unwrap();
        let said = drives.lease(&sbx("c"), None, false).unwrap_err();
        assert!(said.contains("1 sandboxes are running") && said.contains("1 letters are held by other running Ducky processes") && said.contains("0 by drives"), "{said}");
        drop(held);
    }

    #[test]
    fn an_idle_sandbox_yields_its_letter_to_another_live_ducky_but_a_busy_one_keeps_it() {
        // Another Ducky runs on this PC (it records a letter of its own, off our pool), so this
        // one leaves letters free for it: an idle sandbox hands its letter back, a running one
        // keeps it. One Ducky holding every letter for idle sandboxes was the S1.18b bug.
        let other = row('Z', sbx("other"), LIVE);
        let (drives, pc, _ledger) = recorded_setup("ST", |pid| pid == LIVE, &[], std::slice::from_ref(&other));
        let busy = drives.lease(&sbx("a"), None, false).unwrap(); // S: stays running
        let idle = drives.lease(&sbx("b"), None, false).unwrap(); // T
        drop(idle); // T goes idle: with another Ducky present, its letter is handed back
        let maps = pc.lock().unwrap().maps.clone();
        assert_eq!(maps.get(&busy.letter().unwrap()), Some(&sbx("a")), "a running sandbox keeps its letter");
        assert!(!maps.values().any(|path| path == &sbx("b")), "the idle sandbox's letter was handed back");
        drop(busy);
    }

    #[test]
    fn a_ducky_that_starts_later_finds_letters_beside_a_quiet_one() {
        let letters = "EFGHIJKLMNOPQRSTUVWXYZ";
        let (first, pc, ledger) = recorded_setup(letters, |_| true, &[], &[]);
        let running = first.lease(&sbx("running"), None, false).unwrap();
        for n in 0..30 {
            drop(first.lease(&sbx(&format!("idle-{n}")), None, false).unwrap());
        }
        assert_eq!(pc.lock().unwrap().maps.len(), letters.len() - RESERVE_FOR_OTHERS);
        // The first one does nothing from here on.
        let record = Record { ledger: Box::new(ledger.clone()), pid: LIVE, alive: |_| true };
        let second = Drives::recorded(Box::new(Fake(Arc::clone(&pc))), letters.chars().collect(), Duration::from_millis(10), Some(record));
        let held: Vec<Lease> = (0..RESERVE_FOR_OTHERS).map(|n| second.lease(&test_sbx(1, &n.to_string()), None, false).unwrap()).collect();
        assert_eq!(held.len(), RESERVE_FOR_OTHERS);
        assert_eq!(pc.lock().unwrap().maps.get(&running.letter().unwrap()), Some(&sbx("running")), "a running program keeps its letter");
    }

    #[test]
    fn an_idle_letter_stays_mapped_when_this_ducky_is_alone() {
        // No other live Ducky: idle letters stay mapped so the next run reuses the build cache.
        let (drives, pc, _ledger) = recorded_setup("ST", |_| false, &[], &[]);
        drop(drives.lease(&sbx("a"), None, false).unwrap());
        assert_eq!(pc.lock().unwrap().maps.get(&'S'), Some(&sbx("a")), "idle mapping stays when alone");
    }

    #[test]
    fn a_letter_a_live_ducky_took_over_is_not_unmapped_with_the_gone_ones_row() {
        // The gone process mapped T to the shared tools folder; a live one uses that same T now.
        let tools = own_root().join("tools");
        let rows = [row('T', tools.clone(), GONE), row('T', tools.clone(), LIVE)];
        let (drives, pc, ledger) = recorded_setup("T", |pid| pid == LIVE, &[('T', tools.clone())], &rows);
        // This process takes it over too: mapped here already, so it is used as it is.
        let lease = drives.lease(&tools, None, true).unwrap();
        assert_eq!((lease.letter(), pc.lock().unwrap().maps.get(&'T')), (Some('T'), Some(&tools)));
        assert!(!ledger.all().iter().any(|row| row.pid == GONE));
        // Shutdown here leaves T for the live one.
        drop(lease);
        drives.release_all();
        assert_eq!(pc.lock().unwrap().maps.get(&'T'), Some(&tools));
        assert_eq!(ledger.all(), [row('T', tools, LIVE)]);
    }

    #[test]
    fn start_up_unmaps_a_gone_processs_letters_before_any_lease() {
        // S: a killed Ducky's. T: the person's own `subst` (no row). U: a live Ducky's.
        let (gone, own_subst, live) = (test_sbx(1, "a"), PathBuf::from(r"D:\Shared"), sbx("live"));
        let rows = [row('S', gone.clone(), GONE), row('U', live.clone(), LIVE)];
        let (drives, pc, ledger) = recorded_setup("STU", |pid| pid == LIVE, &[('S', gone), ('T', own_subst.clone()), ('U', live.clone())], &rows);
        let mut state = drives.lock();
        drives.release_stale(&mut state);
        drop(state);
        assert_eq!(pc.lock().unwrap().maps, BTreeMap::from([('T', own_subst), ('U', live.clone())]));
        assert_eq!(ledger.all(), [row('U', live, LIVE)]);
    }

    #[test]
    fn a_normal_exit_unmaps_every_letter_and_clears_the_record() {
        let (drives, pc, ledger) = recorded_setup("STUVW", |_| false, &[], &[]);
        // Released and idle, with three letters free: it stays mapped for the sandbox's next run.
        drop(drives.lease(&sbx("a"), None, false).unwrap());
        assert_eq!(pc.lock().unwrap().maps.get(&'S'), Some(&sbx("a")));
        // Still held when the backend stops.
        let _held = drives.lease(&sbx("b"), None, false).unwrap();
        assert_eq!(ledger.all().len(), 2);
        drives.release_all();
        assert!(pc.lock().unwrap().maps.is_empty(), "nothing of Ducky's is left mapped");
        assert!(ledger.all().is_empty(), "and nothing is recorded for a later start to clean");
    }

    static LATER_ALIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

    #[test]
    fn a_process_that_dies_later_gives_its_letters_back_when_none_is_free() {
        use std::sync::atomic::Ordering;
        LATER_ALIVE.store(true, Ordering::SeqCst);
        let other = test_sbx(3, "x");
        let (drives, pc, ledger) = recorded_setup("ST", |_| LATER_ALIVE.load(Ordering::SeqCst), &[('T', other.clone())], &[row('T', other, LIVE)]);
        let a = drives.lease(&sbx("a"), None, false).unwrap(); // the first lease: the other is alive
        assert_eq!(a.letter(), Some('S'));
        LATER_ALIVE.store(false, Ordering::SeqCst);
        let b = drives.lease(&sbx("b"), None, false).unwrap();
        assert_eq!(b.letter(), Some('T'), "looked again when no letter was free");
        assert_eq!(pc.lock().unwrap().maps.get(&'T'), Some(&sbx("b")));
        assert!(!ledger.all().iter().any(|row| row.pid == LIVE));
    }

    #[test]
    fn no_wait_when_nothing_of_this_process_can_free_a_letter() {
        // Every letter is a mapping Ducky did not make; the wait is 30 s and is not taken.
        let theirs = PathBuf::from(r"C:\Users\p\Projects");
        let pc = Arc::new(Mutex::new(Pc { maps: [('S', theirs.clone()), ('T', theirs)].into(), ..Pc::default() }));
        let drives = Drives::new(Box::new(Fake(Arc::clone(&pc))), "ST".chars().collect(), Duration::from_secs(30));
        let started = Instant::now();
        let said = drives.lease(&sbx("a"), None, false).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "answered at once, not after the wait");
        assert!(said.starts_with(NO_LETTER), "{said}");
        assert!(said.contains("0 sandboxes are running") && said.contains("0 letters are held by other running Ducky") && said.contains("2 by drives and mappings Ducky did not make"), "{said}");
        assert!(said.contains("Free a drive letter"), "{said}");
    }

    #[test]
    fn an_unreadable_record_never_blocks_a_lease() {
        assert!(rows_from(7, "{{ not json").is_empty());
        assert!(rows_from(7, r#"[{"letter": "", "target": "x"}, {"target": "x"}, 4]"#).is_empty());
        let rows = [row('S', sbx("a"), 7), row('T', own_root().join("tools"), 7)];
        assert_eq!(rows_from(7, &rows_text(&rows)), rows);
        // No record at all: still leases.
        let (drives, _) = setup("S", "", 10);
        assert_eq!(drives.lease(&sbx("a"), None, false).unwrap().letter(), Some('S'));
    }

    /// Read only: every mapping `subst` lists is the one `target` answers, and C: is none.
    #[cfg(windows)]
    #[test]
    fn a_letters_target_is_the_one_subst_lists() {
        for line in subst(&[]).unwrap().lines() {
            let (drive, folder) = line.split_once("=>").unwrap();
            let target = Subst.target(drive.trim().chars().next().unwrap());
            // One that went away meanwhile (another Ducky's) is no fault.
            assert!(target.is_none() || target == Some(PathBuf::from(folder.trim())), "{line}: {target:?}");
        }
        assert_eq!(Subst.target('C'), None, "a real drive is no mapping");
    }

    /// The real per-user record, on a key of this test's own.
    #[cfg(windows)]
    #[test]
    fn the_registry_ledger_keeps_each_processs_rows() {
        use windows_sys::Win32::System::Registry::{RegDeleteKeyW, HKEY_CURRENT_USER};
        let key: &'static str = Box::leak(format!(r"Software\UEFN-Ducky-DriveLetters-test-{}", std::process::id()).into_boxed_str());
        let ledger = Registry(key);
        assert!(ledger.read().is_empty());
        ledger.write(11, &[row('S', sbx("a"), 11), row('T', own_root().join("tools"), 11)]);
        ledger.write(22, &[row('U', test_sbx(1, "ü b"), 22)]);
        ledger.write(11, &[row('S', sbx("a"), 11)]);
        let mut rows = ledger.read();
        rows.sort_by_key(|row| row.pid);
        assert_eq!(rows, [row('S', sbx("a"), 11), row('U', test_sbx(1, "ü b"), 22)]);
        ledger.write(11, &[]);
        assert_eq!(ledger.read(), [row('U', test_sbx(1, "ü b"), 22)]);
        let path: Vec<u16> = key.encode_utf16().chain([0]).collect();
        // SAFETY: `path` is NUL-terminated and outlives the call.
        assert_eq!(unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, path.as_ptr()) }, 0, "the test's key is removed");
    }

    #[test]
    fn spell_writes_a_path_on_the_letter() {
        let root = sbx("a");
        assert_eq!(spell('S', &root, &root.join("work").join("x.txt")), PathBuf::from(r"S:\").join("work").join("x.txt"));
        assert_eq!(spell('S', &root, &root), PathBuf::from(r"S:\"));
        let elsewhere = PathBuf::from(r"C:\Windows\System32");
        assert_eq!(spell('S', &root, &elsewhere), elsewhere);
    }
}
