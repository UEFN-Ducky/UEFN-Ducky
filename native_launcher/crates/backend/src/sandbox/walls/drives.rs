//! A drive letter per walled sandbox (S1.18b). Node and libgit2 look at every folder above
//! the one they work in; when the sandbox folder is a drive root nothing is above it, so no
//! rule ever lists a parent folder. Windows only: elsewhere a [`Lease`] is the folder itself.
//!
//! A letter stays mapped while its sandbox is idle (build caches remember it) and is saved in
//! the sandbox, so the next run asks for the same one. Out of letters, the sandbox idle the
//! longest gives its letter up; none idle, the call waits, then answers [`NO_LETTER`].
//! Every OS call goes through [`Dos`], so the tests run on any OS.
#![allow(clippy::disallowed_methods)] // called in spawn_blocking

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const NO_LETTER: &str = "No drive letter is free";
/// The letter a sandbox had last time, in its own folder.
const SAVED: &str = ".drive-letter";
const WAIT: Duration = Duration::from_secs(60);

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
}

struct State {
    slots: Vec<Slot>,
    dos: Box<dyn Dos>,
}

pub(crate) struct Drives {
    state: Mutex<State>,
    freed: Condvar,
    letters: Vec<char>,
    wait: Duration,
}

/// A held letter: dropping it gives it back (the mapping stays until another sandbox needs it).
pub struct Lease {
    letter: Option<char>,
    path: PathBuf,
    drives: Option<Arc<Drives>>,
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
    pub(crate) fn new(dos: Box<dyn Dos>, letters: Vec<char>, wait: Duration) -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(State { slots: Vec::new(), dos }), freed: Condvar::new(), letters, wait })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn lease(self: &Arc<Self>, path: &Path, saved: Option<char>, shared: bool) -> Result<Lease, String> {
        let deadline = Instant::now() + self.wait;
        let mut state = self.lock();
        loop {
            if let Some(letter) = self.take(&mut state, path, saved, shared)? {
                return Ok(Lease { letter: Some(letter), path: path.to_path_buf(), drives: Some(Arc::clone(self)) });
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let busy = state.slots.iter().filter(|slot| !slot.shared && slot.users > 0).count();
                return Err(format!(
                    "{NO_LETTER}: {busy} sandboxes are running walled programs right now. Try again when one of them finishes."
                ));
            }
            state = self.freed.wait_timeout(state, left).unwrap_or_else(|poisoned| poisoned.into_inner()).0;
        }
    }

    /// A letter for `path` now, or `None` when every letter is busy.
    fn take(&self, state: &mut State, path: &Path, saved: Option<char>, shared: bool) -> Result<Option<char>, String> {
        // Already ours: check it still points here (letters vanish at logoff).
        if let Some(at) = state.slots.iter().position(|slot| same(&slot.path, path)) {
            let letter = state.slots[at].letter;
            match state.dos.target(letter) {
                Some(target) if same(&target, path) => {}
                None if !state.dos.used().contains(&letter) => state.dos.map(letter, path)?,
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
                state.dos.map(letter, path)?;
            }
            state.slots.push(Slot { letter, path: path.to_path_buf(), users: 1, idle_since: Instant::now(), shared });
            return Ok(Some(letter));
        }
        // The sandbox idle the longest gives its letter up; a busy one never does.
        let idle = state.slots.iter().enumerate().filter(|(_, slot)| slot.users == 0 && !slot.shared).min_by_key(|(_, slot)| slot.idle_since).map(|(at, _)| at);
        let Some(at) = idle else { return Ok(None) };
        let letter = state.slots.remove(at).letter;
        state.dos.unmap(letter);
        state.dos.map(letter, path)?;
        state.slots.push(Slot { letter, path: path.to_path_buf(), users: 1, idle_since: Instant::now(), shared });
        Ok(Some(letter))
    }

    fn give_back(&self, letter: char) {
        let mut state = self.lock();
        if let Some(slot) = state.slots.iter_mut().find(|slot| slot.letter == letter) {
            slot.users = slot.users.saturating_sub(1);
            if slot.users == 0 {
                slot.idle_since = Instant::now();
            }
        }
        drop(state);
        self.freed.notify_all();
    }

    pub(crate) fn release_all(&self) {
        let mut state = self.lock();
        let letters: Vec<char> = state.slots.drain(..).map(|slot| slot.letter).collect();
        for letter in letters {
            state.dos.unmap(letter);
        }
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
        // Lines read `X:\: => C:\folder`.
        let listing = subst(&[]).ok()?;
        listing.lines().find_map(|line| {
            let (drive, target) = line.split_once("=>")?;
            drive.trim().chars().next().filter(|first| first.eq_ignore_ascii_case(&letter)).map(|_| PathBuf::from(target.trim()))
        })
    }

    fn map(&mut self, letter: char, path: &Path) -> Result<(), String> {
        subst(&[format!("{letter}:").as_ref(), path.as_os_str()]).map(drop)
    }

    fn unmap(&mut self, letter: char) {
        let _ = subst(&[format!("{letter}:").as_ref(), "/D".as_ref()]);
    }
}

static DRIVES: LazyLock<Arc<Drives>> = LazyLock::new(|| Drives::new(Box::new(Subst), ('D'..='Z').collect(), WAIT));

/// `sandbox` on its own drive letter: the same letter as last time when it is free.
pub fn lease(sandbox: &Path) -> Result<Lease, String> {
    if !cfg!(windows) {
        return Ok(Lease::plain(sandbox));
    }
    let saved = std::fs::read_to_string(sandbox.join(SAVED)).ok().and_then(|text| text.trim().chars().next()).map(|c| c.to_ascii_uppercase());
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
    shared(&crate::sandbox::paths::cargo_target_root())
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

    /// A pretend PC: drives it uses itself, and the mappings made.
    #[derive(Default)]
    struct Pc {
        own: Vec<char>,
        maps: BTreeMap<char, PathBuf>,
        mapped: usize,
    }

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
    fn a_vanished_mapping_is_mapped_again() {
        let (drives, pc) = setup("XY", "", 10);
        drop(drives.lease(&sbx("a"), None, false).unwrap());
        pc.lock().unwrap().maps.clear(); // logoff
        assert_eq!(drives.lease(&sbx("a"), None, false).unwrap().letter(), Some('X'));
        let pc = pc.lock().unwrap();
        assert_eq!((pc.mapped, &pc.maps[&'X']), (2, &sbx("a")));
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
