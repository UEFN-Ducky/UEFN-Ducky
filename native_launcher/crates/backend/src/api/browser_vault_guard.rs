//! One program at a time locks or unlocks a browser profile's saved logins.
//!
//! A Ducky that was killed leaves a helper behind (`--browser-relock`) that locks the logins
//! once Ducky and its browser are gone. If a new Ducky starts meanwhile, both would work on
//! the same profile and the helper could lock it away under the new one's open browser: the
//! logins are lost. So a Ducky owns `<profile>/vault.lock` for as long as it has the profile
//! open, and the helper gives up when it can't own it, or when the vault is no longer open.
//!
//! Every call here blocks: only on a blocking thread.
#![allow(clippy::disallowed_methods)]

use std::fs::{File, OpenOptions};
use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};

use crate::api::account::vault;
use crate::api::browser_vault_box;

const LOCK_FILE: &str = "vault.lock";
const RETRY: Duration = Duration::from_millis(200);
const BROWSER_LIMIT: Duration = Duration::from_secs(120);
const OWN_LIMIT: Duration = Duration::from_secs(5);

/// The profile's vault is this program's while this lives; dropping it lets go at once.
/// The open file is the lock, so a crash lets go too.
pub struct Owner(#[allow(dead_code)] File);

/// Own the profile's vault, trying every 200 ms until `wait` is over. None: someone else has it.
pub fn own(profile: &Path, wait: Duration) -> Option<Owner> {
    let _ = std::fs::create_dir_all(profile);
    let path = profile.join(LOCK_FILE);
    let deadline = Instant::now() + wait;
    loop {
        if let Some(file) = try_own(&path) {
            return Some(Owner(file));
        }
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        std::thread::sleep(RETRY.min(deadline - now));
    }
}

#[cfg(windows)]
fn try_own(path: &Path) -> Option<File> {
    use std::os::windows::fs::OpenOptionsExt;
    // No sharing: a second open of the file fails until the first handle closes.
    OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0).open(path).ok()
}

#[cfg(not(windows))]
fn try_own(path: &Path) -> Option<File> {
    use std::os::unix::io::AsRawFd;
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).ok()?;
    // SAFETY: flock on a descriptor this File owns; it lets go when the File closes.
    let got = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    got.then_some(file)
}

/// Start the helper that locks `profile` again once this process and its browser have
/// exited, however they exit: outside Ducky's job, so it outlives a kill. The caller keeps
/// it to stop it again when the person turns the lock off.
pub fn start_helper(profile: &Path) -> Option<Child> {
    let mut cmd = std::process::Command::new(std::env::current_exe().ok()?);
    cmd.arg("--browser-relock")
        .arg(std::process::id().to_string())
        .arg(profile)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW; breakaway from the
        // job first, and without it when the job doesn't allow breakaway.
        cmd.creation_flags(0x8 | 0x200 | 0x0800_0000 | 0x0100_0000);
        if let Ok(child) = cmd.spawn() {
            return Some(child);
        }
        cmd.creation_flags(0x8 | 0x200 | 0x0800_0000);
    }
    cmd.spawn().ok()
}

/// `--browser-relock <pid> <profile>`: once `pid` and its browser are gone, lock the
/// profile's logins with Windows Hello. 0: locked, or a new Ducky has the profile; 1: failed.
pub fn relock_after(pid: u32, profile: &Path) -> i32 {
    relock_with(pid, profile, OWN_LIMIT, |profile| {
        match vault::hello().and_then(|sealer| browser_vault_box::lock(profile, sealer.as_ref())) {
            Ok(()) => 0,
            Err(why) => {
                eprintln!("browser_vault_guard: relock: {}", why.words());
                1
            }
        }
    })
}

fn relock_with(pid: u32, profile: &Path, own_wait: Duration, lock: impl FnOnce(&Path) -> i32) -> i32 {
    wait_for_exit(pid);
    let deadline = Instant::now() + BROWSER_LIMIT;
    while vault::browser_running(profile) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
    }
    if !profile.is_dir() {
        return 0; // deleted, or an account took it over: owning it would make it again
    }
    let Some(_owner) = own(profile, own_wait) else { return 0 };
    // Ducky may have died in the middle of locking: then the rest of the readable logins go now.
    browser_vault_box::repair(profile);
    if !matches!(browser_vault_box::state(profile), browser_vault_box::State::Open) {
        return 0;
    }
    lock(profile)
}

#[cfg(windows)]
fn wait_for_exit(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    // SAFETY: a handle we open, wait on and close; a gone pid gives a null handle.
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !h.is_null() {
            WaitForSingleObject(h, 4_000_000_000); // ~46 days: the longest finite wait
            CloseHandle(h);
        }
    }
}

#[cfg(not(windows))]
fn wait_for_exit(pid: u32) {
    while pid != 0 && Path::new(&format!("/proc/{pid}")).exists() {
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};

    const CHILD: &str = "DUCKY_VAULT_GUARD_CHILD";
    const ROUNDS: usize = 50;

    fn profile() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-vault-guard-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Own the profile `ROUNDS` times; while owning, a marker only one owner may make must
    /// be free. Panics when two own it at once.
    fn take_turns(profile: &Path) {
        let marker = profile.join("inside");
        for _ in 0..ROUNDS {
            let owner = own(profile, Duration::from_secs(30)).expect("never got the vault");
            File::options().write(true).create_new(true).open(&marker).expect("two owners at once");
            std::thread::sleep(Duration::from_millis(2));
            std::fs::remove_file(&marker).unwrap();
            drop(owner);
        }
    }

    #[test]
    fn two_threads_never_own_it_together() {
        let dir = profile();
        let (a, b) = (dir.clone(), dir.clone());
        let one = std::thread::spawn(move || take_turns(&a));
        let two = std::thread::spawn(move || take_turns(&b));
        assert!(one.join().is_ok() && two.join().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The other side of the process race: runs only when the parent test starts this
    /// binary again with the profile in `CHILD`.
    #[test]
    fn vault_guard_child_side() {
        if let Some(dir) = std::env::var_os(CHILD) {
            take_turns(Path::new(&dir));
        }
    }

    #[test]
    fn two_processes_never_own_it_together() {
        let dir = profile();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["vault_guard_child_side", "--test-threads=1"])
            .env(CHILD, &dir)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        take_turns(&dir);
        assert!(child.wait().unwrap().success(), "the other process saw two owners");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dropped_owner_frees_at_once() {
        let dir = profile();
        let first = own(&dir, Duration::ZERO).expect("free at first");
        assert!(own(&dir, Duration::ZERO).is_none(), "owned twice");
        drop(first);
        let start = Instant::now();
        assert!(own(&dir, Duration::ZERO).is_some(), "not freed by the drop");
        assert!(start.elapsed() < RETRY);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_short_wait_gives_up_while_someone_owns_it() {
        let dir = profile();
        let _held = own(&dir, Duration::ZERO).unwrap();
        let start = Instant::now();
        assert!(own(&dir, Duration::from_millis(500)).is_none());
        assert!(start.elapsed() >= Duration::from_millis(500));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_helper_does_nothing_while_another_holds_the_lock() {
        let dir = profile();
        let held = own(&dir, Duration::ZERO).unwrap();
        let locked = AtomicBool::new(false);
        // pid 0 is never a process to wait for; nothing holds a browser lockfile here.
        let code = relock_with(0, &dir, Duration::from_millis(300), |_| {
            locked.store(true, Ordering::SeqCst);
            1
        });
        assert_eq!(code, 0);
        assert!(!locked.load(Ordering::SeqCst), "locked while a new Ducky had the profile");
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_helper_locks_an_open_folder_and_leaves_a_locked_one() {
        let dir = profile();
        let locks = std::cell::Cell::new(0);
        let run = || {
            relock_with(0, &dir, Duration::from_millis(300), |_| {
                locks.set(locks.get() + 1);
                7
            })
        };
        assert_eq!((run(), locks.get()), (7, 1), "open: locked");
        // Locked, but the Ducky that did it died before the last readable file was gone.
        std::fs::write(dir.join("logins.vault"), b"sealed").unwrap();
        std::fs::write(dir.join("state.json"), br#"{"state":"sealed","n":2}"#).unwrap();
        std::fs::write(dir.join("session.bin"), b"readable").unwrap();
        assert_eq!((run(), locks.get()), (0, 1), "locked already");
        assert!(!dir.join("session.bin").exists(), "what was still readable is gone");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((run(), locks.get(), dir.exists()), (0, 1, false), "a folder that is gone stays gone");
    }
}
