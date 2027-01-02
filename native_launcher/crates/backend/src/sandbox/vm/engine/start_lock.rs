//! Who starts the machine: one start at a time over every Ducky on this PC, and who still uses it.

use super::*;

/// Longest wait for another process's bring-up of the same machine (a first set-up took
/// 150 s, S1.3).
pub(super) const BRING_UP_WAIT: Duration = Duration::from_secs(15 * 60);
/// Files in a machine's bring-up folder (`PodmanDriver::bring_up_dir`).
pub(in crate::sandbox::vm) const START_LOCK: &str = "start.lock";
/// Held only while a bring-up runs (inside [`START_LOCK`], after its look found the machine
/// not up for this folder): a holder of the start lock that only looks is no bring-up. The stop
/// after a close holds it too (`at_close`): a start then waits for the stop.
pub(super) const BRINGING_UP: &str = "bringing-up.lock";
pub(super) const BRING_UP_ANSWER: &str = "bring-up.json";

/// Holds `dir/start.lock`; with it, whether another holder was waited for. Polls, so a caller
/// cut off by its own limit lets go. None: the file can't be opened, or another holder kept
/// it for `wait`.
#[allow(clippy::disallowed_methods)] // a small file, from a driver thread
pub(in crate::sandbox::vm) fn hold_start_lock(dir: &Path, wait: Duration) -> Option<(std::fs::File, bool)> {
    let _ = std::fs::create_dir_all(dir);
    let file = std::fs::OpenOptions::new().create(true).append(true).read(true).open(dir.join(START_LOCK)).ok()?;
    let deadline = Instant::now() + wait;
    let mut waited = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Some((file, waited)),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                waited = true;
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(_) => return None,
        }
    }
}

/// Another process is bringing the machine up now (it holds `dir/`[`BRINGING_UP`]). The
/// machine may already answer (running, `podman info` ok) before that bring-up has mounted
/// the folder again, and a box made in that gap fails `statfs /ducky/data/<sandbox>/…`.
/// A holder of the start lock that is only looking ([`one_bring_up`]'s `up`) does not count:
/// counting it sent every backend that read Ready into a start of its own, each looking under
/// the lock in turn, so ready calls queued past their patience (`This sandbox's VM box isn't
/// running yet`, stops refused, volumes left in use). Never waits.
#[allow(clippy::disallowed_methods)] // a small file, from a driver thread
pub(in crate::sandbox::vm) fn bring_up_running(dir: &Path) -> bool {
    let Ok(file) = std::fs::OpenOptions::new().append(true).read(true).open(dir.join(BRINGING_UP)) else { return false };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// `dir/`[`BRINGING_UP`], held for the bring-up that follows. None when it can't be opened
/// or another process holds it (a bring-up without the start lock): the bring-up runs anyway.
#[allow(clippy::disallowed_methods)] // a small file, from a driver thread
pub(in crate::sandbox::vm) fn mark_bringing_up(dir: &Path) -> Option<std::fs::File> {
    let _ = std::fs::create_dir_all(dir);
    let file = std::fs::OpenOptions::new().create(true).append(true).read(true).open(dir.join(BRINGING_UP)).ok()?;
    file.try_lock().ok().map(|()| file)
}

/// One bring-up of a machine at a time, across every process that uses it (the live tests'
/// backends, a second Ducky window): several at once each remounted the folder, re-ran the
/// guest firewall and restarted the engine under the others' new boxes (`statfs
/// /ducky/data/<sandbox>/…: no such file`, on WSL and on Lima). After taking the lock it
/// looks again (`up`: ready, with this Ducky's folder mounted): a bring-up another process
/// just finished is not redone. True from the second return: it was reused.
pub(in crate::sandbox::vm) fn one_bring_up(dir: &Path, wait: Duration, up: &dyn Fn() -> bool, bring_up: &dyn Fn() -> VmResult<()>) -> VmResult<bool> {
    let held = hold_start_lock(dir, wait);
    match &held {
        None => eprintln!("sandbox_vm: pid {} brings the VM up without the machine-wide start lock ({})", std::process::id(), dir.display()),
        Some((_, waited)) => {
            if up() {
                return Ok(true);
            }
            eprintln!("sandbox_vm: pid {} brings the VM up (waited for another: {waited})", std::process::id());
        }
    }
    let _bringing = mark_bringing_up(dir);
    bring_up().map(|()| false)
}

#[allow(clippy::disallowed_methods)] // a small file, from a driver thread
pub(super) fn save_bring_up(dir: &Path, answer: &serde_json::Value) {
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(dir.join(BRING_UP_ANSWER), answer.to_string());
}

#[allow(clippy::disallowed_methods)] // a small file, from a driver thread
pub(super) fn saved_bring_up(dir: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(dir.join(BRING_UP_ANSWER)).ok()?).ok()
}

/// Every process that reaches for a machine holds a shared lock on this file in its bring-up
/// folder, so a process about to stop the machine (idle, app shutdown) sees whether another
/// one still uses it.
pub(super) const USERS_LOCK: &str = "users.lock";

/// What this process keeps about one machine, whichever [`PodmanDriver`] asks ([`here`]).
#[derive(Default)]
pub(super) struct Here {
    /// This process's share of the machine's [`USERS_LOCK`].
    pub(super) user: Mutex<Option<std::fs::File>>,
    /// A look at the machine and its stop never overlap (Windows). `podman machine list` asks WSL
    /// whether the distro runs, then runs a command in it (`wsl -d <distro> sh`): a stop that ends
    /// between the two has that command boot the distro again, with nothing left to stop it
    /// (walls soak-x64: the VM back up a minute after its idle stop).
    pub(super) looking: std::sync::RwLock<()>,
    /// [`PodmanDriver::mounted_here`] was answered for the machine as it runs now. Off, its mount is
    /// gone: another program can boot the distro next, without Ducky's folder and without what keeps
    /// it on, and it reads Ready like Ducky's own start.
    pub(super) mount_asked: std::sync::atomic::AtomicBool,
}

/// The one [`Here`] of the machine whose bring-up folder is `dir`.
pub(super) fn here(dir: PathBuf) -> Arc<Here> {
    static ALL: Mutex<BTreeMap<PathBuf, Arc<Here>>> = Mutex::new(BTreeMap::new());
    Arc::clone(ALL.lock().unwrap_or_else(|p| p.into_inner()).entry(dir).or_default())
}

#[allow(clippy::disallowed_methods)] // a small file, from a driver thread
pub(super) fn open_users_lock(dir: &Path) -> Option<std::fs::File> {
    let _ = std::fs::create_dir_all(dir);
    std::fs::OpenOptions::new().create(true).append(true).read(true).open(dir.join(USERS_LOCK)).ok()
}

/// This process uses the machine: it holds its share (once; a share it already holds stays).
pub(super) fn note_user_in(slot: &Mutex<Option<std::fs::File>>, dir: &Path) {
    let mut mine = slot.lock().unwrap_or_else(|p| p.into_inner());
    if mine.is_none() {
        *mine = open_users_lock(dir).filter(|file| file.try_lock_shared().is_ok());
    }
}

/// Another process holds a share of the machine. Asked only by a stop (idle or shutdown), so
/// this process's own share is let go first (two handles conflict inside one process too) and
/// is not taken back: an idle process is no user, and holds a share again only when it uses
/// the machine ([`note_user_in`]). Taking it back kept two idle processes holding the machine
/// up for each other for good (vm-fallback-x64: `idle_due` true, nothing held, never stopped).
pub(super) fn others_use_in(slot: &Mutex<Option<std::fs::File>>, dir: &Path) -> bool {
    let mut mine = slot.lock().unwrap_or_else(|p| p.into_inner());
    drop(mine.take());
    let Some(probe) = open_users_lock(dir) else { return false };
    // Alone: the probe's lock goes with it.
    matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}
