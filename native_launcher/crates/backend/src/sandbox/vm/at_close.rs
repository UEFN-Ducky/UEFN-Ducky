//! Closing Ducky turns its Linux machines off too, without holding up the close.
//!
//! A machine's stop takes seconds and outlives the process that asked for it. Sent from the
//! closing Ducky itself, one opened again right away started the machine in the middle of it
//! ("All pipe instances are busy", or a cluster machine that still saw the PC's drives, Dec
//! 2026). So the closing Ducky only looks into its own memory ([`left`]) and starts this
//! program again as `sandbox-close` ([`hand_over`]). That helper waits until Ducky is gone and
//! takes the locks every start waits for, held until the machine is off: a Ducky opened
//! meanwhile waits for the stop, then starts the machine fresh. A machine another Ducky uses or
//! starts, and one with a container at work in it, stays on; the idle watch looks after it.
#![allow(clippy::disallowed_methods)] // the helper's own process, plain threads and the removal's process

use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::engine::{self, Driver, Machine, PodmanDriver};
use crate::cli::{SandboxCall, EXIT_USAGE};

/// The helper's word: `sandbox-close --after <pid> [--vm] [--own <chat>,<chat>] [--cluster]`.
pub const WORD: &str = "sandbox-close";

/// Set (to anything), a close leaves the machines on: the live test rows start one Ducky after
/// another on one prepared machine.
pub const KEEP: &str = "DUCKY_KEEP_SANDBOX_VM";

/// How long the helper waits for the closing Ducky to be gone. Its launcher ends it far sooner.
const GONE_WAIT: Duration = Duration::from_secs(60);
const LOOK: Duration = Duration::from_millis(200);

/// The machines a closing Ducky leaves on with nothing of its own at work on them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Left {
    pub vm: bool,
    /// The chats whose own machine is on.
    pub own: Vec<String>,
    pub cluster: bool,
}

/// What became of one machine.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Stopped,
    /// Left as it is, and why.
    Kept(String),
    Failed(String),
}

/// From this process's memory only: no program is asked, so the close never waits for one.
pub fn left() -> Left {
    left_of(engine::every_started().into_iter().filter(|(_, engine)| engine.free_at_close()).map(|(machine, _)| machine), super::cluster::MACHINE.free_at_close())
}

fn left_of(on: impl Iterator<Item = Machine>, cluster: bool) -> Left {
    let mut left = Left { cluster, ..Left::default() };
    for machine in on {
        match machine {
            Machine::Shared => left.vm = true,
            Machine::Own(chat) => left.own.push(chat),
        }
    }
    left
}

/// Ducky is closing: start the helper for what it leaves on. False when there is nothing to stop.
pub fn hand_over() -> bool {
    let words = if std::env::var_os(KEEP).is_some() { None } else { words_for(left(), std::process::id()) };
    words.is_some_and(|words| crate::proc::start_apart(&words).is_some())
}

/// The helper's words for `left`, once `pid` is gone; None when nothing is left on.
fn words_for(left: Left, pid: u32) -> Option<Vec<OsString>> {
    if left == Left::default() {
        return None;
    }
    let mut words = vec![WORD.to_string(), "--after".into(), pid.to_string()];
    words.extend(left.vm.then(|| "--vm".to_string()));
    if !left.own.is_empty() {
        words.extend(["--own".to_string(), left.own.join(",")]);
    }
    words.extend(left.cluster.then(|| "--cluster".to_string()));
    Some(words.into_iter().map(OsString::from).collect())
}

/// `sandbox-close`: once Ducky is gone, stop what it left on. Prints what became of each
/// machine; exit 0, or 1 when a stop failed or Ducky never went away.
pub fn handle(call: &SandboxCall) -> u8 {
    let Some(pid) = call.get("--after").and_then(|pid| pid.parse::<i64>().ok()) else {
        eprintln!("{}: `--after` needs a process id\n{}", call.role.name(), call.role.usage());
        return EXIT_USAGE;
    };
    if !gone(pid, GONE_WAIT) {
        println!("kept: Ducky ({pid}) still runs");
        return 1;
    }
    let mut answers = Vec::new();
    if call.get("--vm").is_some() {
        answers.push(("the sandbox VM".to_string(), stop_vm()));
    }
    for machine in call.get("--own").unwrap_or_default().split(',').filter_map(Machine::own) {
        answers.push((format!("the own machine of {}", machine.chat().unwrap_or_default()), stop_machine(&machine)));
    }
    if call.get("--cluster").is_some() {
        let stopped = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime.block_on(super::cluster::MACHINE.stop_free()),
            Err(error) => Answer::Failed(error.to_string()),
        };
        answers.push(("the cluster machine".to_string(), stopped));
    }
    for (what, answer) in &answers {
        match answer {
            Answer::Stopped => println!("stopped: {what}"),
            Answer::Kept(why) => println!("kept: {what}: {why}"),
            Answer::Failed(why) => println!("failed: {what}: {why}"),
        }
    }
    u8::from(answers.iter().any(|(_, answer)| matches!(answer, Answer::Failed(_))))
}

/// `pid` has ended, or does within `limit`.
fn gone(pid: i64, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while crate::proc::table().contains_key(&pid) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(LOOK);
    }
    true
}

/// Stop Ducky's VM when nobody uses it ([`stop_free`]).
pub fn stop_vm() -> Answer {
    stop_machine(&Machine::Shared)
}

fn stop_machine(machine: &Machine) -> Answer {
    let driver = PodmanDriver::for_machine(machine);
    stop_free(&driver.bring_up_dir(), &driver)
}

/// Stop the machine whose bring-up folder is `dir`, unless someone needs it. The start lock and
/// the bring-up mark are held from before the first look until the machine is off. A Ducky takes
/// its share of the machine before it reads that mark, so either it is seen here or it sees the
/// mark and waits for the start lock (`VmEngine::ready_within`, `one_bring_up`).
fn stop_free(dir: &Path, driver: &dyn Driver) -> Answer {
    let kept = |why: &str| Answer::Kept(why.to_string());
    let Some(_start) = engine::hold_start_lock(dir, Duration::ZERO) else { return kept("a Ducky is starting it") };
    let Some(_mark) = engine::mark_bringing_up(dir) else { return kept("a Ducky is bringing it up") };
    if driver.others_use() {
        return kept("another Ducky uses it");
    }
    match driver.containers() {
        // Off already, or it can't say what runs in it.
        Err(why) => return Answer::Kept(format!("it does not answer ({why})")),
        Ok(ps) if engine::working_containers(&ps) > 0 => return kept("a container works in it"),
        Ok(_) => {}
    }
    driver.note_volumes();
    match driver.stop() {
        Ok(()) => Answer::Stopped,
        Err(why) => {
            // It may still run, and get new volumes.
            driver.forget_volumes();
            Answer::Failed(why.to_string())
        }
    }
}

/// For the removal of the machines: wait up to `limit` for a stop under way, and let none begin
/// while the answer is kept. Only lock files that are there count; none is made.
pub fn hold_off(app_data: &Path, limit: Duration) -> Vec<File> {
    let machines = std::iter::once(Machine::Shared).chain(engine::own_machines_in(app_data));
    let vms: Vec<PathBuf> = machines.map(|machine| machine.root(app_data).join("vm")).collect();
    hold_off_in(&vms, &super::cluster::locks_dir(), limit)
}

fn hold_off_in(vms: &[PathBuf], clusters: &Path, limit: Duration) -> Vec<File> {
    let deadline = Instant::now() + limit;
    let inside = |dir: &Path| -> Vec<PathBuf> { std::fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path()).collect() };
    let starts = vms.iter().flat_map(|vm| inside(vm)).map(|dir| dir.join(engine::START_LOCK));
    let users = inside(clusters).into_iter().filter(|file| file.to_string_lossy().ends_with(super::cluster::USERS_LOCK));
    starts.chain(users).filter_map(|path| share_within(&path, deadline)).collect()
}

/// A share of the lock file `path`: whoever holds it alone (a stop, a start) is waited for until
/// `deadline`. None when there is no such file, or it was still held then.
fn share_within(path: &Path, deadline: Instant) -> Option<File> {
    let file = std::fs::OpenOptions::new().read(true).append(true).open(path).ok()?;
    loop {
        match file.try_lock_shared() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(LOOK),
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::engine::tests::{engine as fake_engine, Shared};
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ducky-at-close-{tag}-{}", crate::api::uuid4()))
    }

    /// A running machine in memory, and the driver the helper would stop it with.
    fn machine() -> (Arc<super::super::engine::tests::FakeDriver>, Shared) {
        let (_, fake) = fake_engine(Duration::ZERO, Duration::ZERO);
        *fake.state.lock().unwrap() = (true, true);
        (Arc::clone(&fake), Shared(fake))
    }

    const STARTING: &str = "a Ducky is starting it";
    const BRINGING_UP: &str = "a Ducky is bringing it up";

    /// [`stop_free`] while nobody holds the locks that answer `free`. A program another test starts
    /// holds a copy of a lock's file until it runs, so those answers are asked again: 20 times at
    /// most. Every other answer counts at once.
    fn stop_unlocked(dir: &Path, driver: &dyn Driver, free: &[&str]) -> Answer {
        for _ in 1..20 {
            match stop_free(dir, driver) {
                Answer::Kept(why) if free.contains(&why.as_str()) => std::thread::sleep(Duration::from_millis(50)),
                answer => return answer,
            }
        }
        stop_free(dir, driver)
    }

    /// `look` holds, asked again for the same reason: a lock that was let go reads free soon.
    fn soon(look: impl Fn() -> bool) -> bool {
        (0..20).any(|_| look() || {
            std::thread::sleep(Duration::from_millis(50));
            false
        })
    }

    #[test]
    fn the_helper_is_asked_only_for_what_is_left_on() {
        assert_eq!(words_for(Left::default(), 42), None);
        let said = |left| words_for(left, 42).unwrap().into_iter().map(|word| word.into_string().unwrap()).collect::<Vec<_>>();
        let (vm, both) = (said(Left { vm: true, ..Left::default() }), said(Left { vm: true, cluster: true, ..Left::default() }));
        assert_eq!(both, ["sandbox-close", "--after", "42", "--vm", "--cluster"]);
        // Every machine this run left on is named, the chats' own ones by their chat.
        let own = |chat: &str| Machine::own(chat).unwrap();
        let all = left_of([Machine::Shared, own("chat-a"), own("chat-b")].into_iter(), false);
        let all = said(all);
        assert_eq!(all, ["sandbox-close", "--after", "42", "--vm", "--own", "chat-a,chat-b"]);
        assert_eq!(crate::cli::parse_sandbox(&all).unwrap().get("--own"), Some("chat-a,chat-b"));
        assert_eq!(said(left_of([own("chat-a")].into_iter(), false)), ["sandbox-close", "--after", "42", "--own", "chat-a"], "the shared one was not used");
        // The words reach their handler: the helper's own command line reads them.
        let call = crate::cli::parse_sandbox(&vm).unwrap();
        assert_eq!((call.get("--after"), call.get("--vm"), call.get("--cluster")), (Some("42"), Some(""), None));
        assert!(crate::cli::is_command(WORD) && crate::cli::sandbox_handler(call.role).is_some());
        assert!(crate::cli::parse_sandbox(&[WORD.to_string(), "--vm".into()]).unwrap_err().contains("missing `--after`"));
    }

    #[test]
    fn a_free_machine_is_stopped_and_its_volumes_noted() {
        let (dir, (fake, driver)) = (dir("free"), machine());
        assert_eq!(stop_free(&dir, &driver), Answer::Stopped);
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
        assert_eq!(*fake.note.lock().unwrap(), Some(true), "listed while it still ran, for an uninstall");
        assert!(soon(|| engine::hold_start_lock(&dir, Duration::ZERO).is_some()), "the next start waits for nothing");
        assert!(soon(|| !engine::bring_up_running(&dir)), "no bring-up is left marked");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_machine_someone_needs_stays_on() {
        let (dir, (fake, driver)) = (dir("busy"), machine());
        let kept = |why: &str, free: &[&str]| assert_eq!(stop_unlocked(&dir, &driver, free), Answer::Kept(why.into()));
        let both = [STARTING, BRINGING_UP];
        // A Ducky opened meanwhile holds the start lock, or brings the machine up without it.
        let start = engine::hold_start_lock(&dir, Duration::ZERO);
        kept(STARTING, &[]);
        drop(start);
        let mark = engine::mark_bringing_up(&dir);
        kept(BRINGING_UP, &[STARTING]);
        drop(mark);
        fake.others.store(true, Ordering::SeqCst);
        kept("another Ducky uses it", &both);
        fake.others.store(false, Ordering::SeqCst);
        assert_eq!(fake.ps_asked.load(Ordering::SeqCst), 0, "none of them needs a program to run");
        // A stack that keeps running after the close; an idle box is no work.
        *fake.ps.lock().unwrap() = r#"[{"Names":["db"],"State":"running"}]"#.into();
        kept("a container works in it", &both);
        assert_eq!((fake.stops.load(Ordering::SeqCst), *fake.note.lock().unwrap()), (0, None));
        // A stop that fails leaves no note: the machine may still run.
        *fake.ps.lock().unwrap() = "[]".into();
        fake.stop_fails.store(true, Ordering::SeqCst);
        let answer = stop_unlocked(&dir, &driver, &both);
        assert!(matches!(answer, Answer::Failed(_)), "{answer:?}");
        assert_eq!(*fake.note.lock().unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Closed and opened again right away: the start waits for the stop, then brings the machine
    /// up. Started in the middle of it, it failed on Windows (Dec 2026).
    #[test]
    fn a_start_waits_for_the_stop_under_way() {
        let (dir, (fake, driver)) = (dir("reopen"), machine());
        *fake.slow_power.lock().unwrap() = Duration::from_millis(600);
        let at = dir.clone();
        let closing = std::thread::spawn(move || stop_free(&at, &driver));
        let began = Instant::now();
        while fake.stops.load(Ordering::SeqCst) == 0 {
            assert!(began.elapsed() < Duration::from_secs(10), "the stop never began");
            std::thread::sleep(Duration::from_millis(5));
        }
        // The new Ducky still reads the machine running: the mark tells it to go through a start.
        assert!(engine::bring_up_running(&dir));
        let running_then = AtomicBool::new(true);
        let up = || fake.state.lock().unwrap().1;
        let reused = engine::one_bring_up(&dir, Duration::from_secs(10), &up, &|| {
            running_then.store(up(), Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(reused, Ok(false), "brought up fresh");
        assert!(!running_then.load(Ordering::SeqCst), "only once it was off");
        assert_eq!(closing.join().unwrap(), Answer::Stopped);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_helper_waits_for_ducky_to_be_gone() {
        assert!(!gone(i64::from(std::process::id()), Duration::from_millis(300)), "this process still runs");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["no-test-has-this-name", "--test-threads=1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        assert!(gone(i64::from(child.id()), Duration::from_secs(10)));
    }

    #[test]
    fn a_removal_waits_for_a_stop_and_lets_none_begin() {
        let root = dir("removal");
        let (vm, clusters) = (root.join("vm"), root.join("clusters"));
        let own = root.join("machines").join("chat-a").join("vm");
        let vms = [vm.clone(), own.clone()];
        assert!(hold_off_in(&vms, &clusters, Duration::from_secs(5)).is_empty(), "a PC that never had one waits for nothing");
        assert!(!root.exists(), "and gets no file");
        let bring_up = vm.join("bring-up-ducky-1");
        let stop = engine::hold_start_lock(&bring_up, Duration::ZERO).unwrap();
        std::fs::create_dir_all(vm.join("podman")).unwrap();
        std::fs::create_dir_all(&clusters).unwrap();
        std::fs::write(clusters.join(format!("one-k8s{}", super::super::cluster::USERS_LOCK)), "").unwrap();
        std::fs::write(clusters.join("one-k8s.lock"), "").unwrap();
        assert_eq!(hold_off_in(&vms, &clusters, Duration::ZERO).len(), 1, "still stopping at the limit: the removal goes on and says what it finds");
        let ends = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(stop);
        });
        let began = Instant::now();
        let held = hold_off_in(&vms, &clusters, Duration::from_secs(10));
        assert!(began.elapsed() >= Duration::from_millis(300), "it waited for the stop");
        let own_bring_up = own.join("bring-up-ducky-2");
        drop(engine::hold_start_lock(&own_bring_up, Duration::ZERO).unwrap());
        let theirs = hold_off_in(&vms[1..], &root.join("none"), Duration::from_secs(10));
        assert_eq!(theirs.len(), 1, "a chat's own machine is held off too");
        assert!(engine::hold_start_lock(&own_bring_up, Duration::ZERO).is_none());
        drop(theirs);
        assert_eq!(held.len(), 2, "the VM's start lock and the cluster machine's");
        ends.join().unwrap();
        assert!(engine::hold_start_lock(&bring_up, Duration::ZERO).is_none(), "no stop begins under the removal");
        drop(held);
        assert!(soon(|| engine::hold_start_lock(&bring_up, Duration::ZERO).is_some()));
        let _ = std::fs::remove_dir_all(&root);
    }
}
