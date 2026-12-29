//! The Linux VM's leftover file cache goes back to Windows.
//!
//! Linux keeps every file a build, pull or scan read in memory. WSL gives that back only
//! while its VM is idle, and a VM with a running container never is: 17 GB stayed for hours.
//! The idle watch ([`super::idle::watch`]) calls [`tick`]; when a look is due it reads the VM's
//! `/proc/meminfo` on its own thread and, when [`decide`] says so, empties the cache. Never a
//! loop: at most once in [`BACK_EVERY`], and only above [`CACHE_MB`]. The person's `.wslconfig`
//! is never written and WSL is never shut down.
//!
//! Windows only. Lima's VM on Linux and the Mac keeps what it does today: emptying its cache
//! helps the PC only if QEMU or Apple's hypervisor hands freed pages back, which nobody has
//! tried here.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::contracts::{EngineState, Health};
use super::engine;

/// File cache above this is worth giving back.
const CACHE_MB: u64 = 2048;
/// Seconds without a big job before the cache counts as leftover.
const QUIET_S: u64 = 60;
/// Seconds between two times the cache is emptied.
const BACK_EVERY: u64 = 5 * 60;
/// Seconds between two looks, and between two times it is emptied, while the PC is short.
const SHORT_EVERY: u64 = 60;
/// Seconds between two looks.
const LOOK_EVERY: u64 = 2 * 60;
/// Less of the PC's memory free than this (percent) is short.
const SHORT_PERCENT: f64 = 15.0;
/// MB the VM's disk moves within the look's three seconds while something works on it.
const BUSY_MB: u64 = 30;
/// How long the VM may take to answer a look; one that doesn't is left alone.
const LOOK_LIMIT: Duration = Duration::from_secs(20);
/// Emptying writes what is unsaved to the disk first.
const BACK_LIMIT: Duration = Duration::from_secs(120);
/// Windows takes the pages back over about a minute.
const SETTLE: Duration = Duration::from_secs(60);

/// The numbers, how many containers run (each has one `conmon`), and the disk's traffic twice:
/// a scan, an image load or a cluster start shows there, whoever began it.
const LOOK: &str = "cat /proc/meminfo; echo \"containers $(pgrep -c conmon)\"; grep -E '^pgpg(in|out) ' /proc/vmstat; sleep 3; grep -E '^pgpg(in|out) ' /proc/vmstat";
/// As root. The numbers after it, for the log.
const GIVE_BACK: &str = "sync; echo 3 > /proc/sys/vm/drop_caches; echo 1 > /proc/sys/vm/compact_memory; cat /proc/meminfo";

/// What the VM's memory holds, in MB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Memory {
    pub programs_mb: u64,
    pub cache_mb: u64,
}

impl Memory {
    /// `programs 2 GB, file cache 16.9 GB`.
    pub fn text(&self) -> String {
        format!("programs {}, file cache {}", gb(self.programs_mb), gb(self.cache_mb))
    }
}

fn gb(mb: u64) -> String {
    let text = format!("{:.1}", mb as f64 / 1024.0);
    format!("{} GB", text.strip_suffix(".0").unwrap_or(&text))
}

/// A `/proc/meminfo` text. Shared memory is counted in `Cached` but can't be dropped, so it is
/// the programs'.
fn memory_of(text: &str) -> Option<Memory> {
    let kb = |name: &str| text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':')?.split_whitespace().next()?.parse::<u64>().ok());
    let (total, free) = (kb("MemTotal")?, kb("MemFree")?);
    let cache = (kb("Cached")? + kb("Buffers").unwrap_or(0) + kb("SReclaimable").unwrap_or(0)).saturating_sub(kb("Shmem").unwrap_or(0));
    Some(Memory { programs_mb: total.saturating_sub(free).saturating_sub(cache) / 1024, cache_mb: cache / 1024 })
}

/// What one [`LOOK`] saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    memory: Memory,
    containers: Option<u32>,
    disk_busy: bool,
}

fn seen_of(text: &str) -> Option<Seen> {
    let number = |line: &str| line.split_whitespace().nth(1)?.parse::<u64>().ok();
    let moved: Vec<u64> = text.lines().filter(|l| l.starts_with("pgpgin ") || l.starts_with("pgpgout ")).filter_map(number).collect();
    // In and out, before and after the wait; in KB.
    let disk_busy = matches!(moved[..], [a, b, c, d] if (c + d).saturating_sub(a + b) / 1024 >= BUSY_MB);
    let containers = text.lines().find(|l| l.starts_with("containers ")).and_then(number).and_then(|n| u32::try_from(n).ok());
    Some(Seen { memory: memory_of(text)?, containers, disk_busy })
}

/// Empty the cache now? `busy`: a build, pull or scan works. `quiet_s`: seconds since the last
/// one ended. `since_last_s`: seconds since the cache was last emptied (None: never).
fn decide(cache_mb: u64, busy: bool, quiet_s: u64, since_last_s: Option<u64>, pc_free_percent: f64) -> bool {
    if cache_mb <= CACHE_MB || busy {
        return false;
    }
    let short = pc_free_percent < SHORT_PERCENT;
    let wait = if short { SHORT_EVERY } else { BACK_EVERY };
    (short || quiet_s >= QUIET_S) && since_last_s.is_none_or(|s| s >= wait)
}

/// Is it time to ask the VM? `quiet_s`: None while a big job runs. A job that ended is looked
/// after as soon as it was quiet for long enough.
fn look_due(since_look_s: Option<u64>, quiet_s: Option<u64>, pc_free_percent: f64) -> bool {
    let (Some(quiet), Some(since)) = (quiet_s, since_look_s) else { return quiet_s.is_some() };
    let ended_since = quiet >= QUIET_S && since > quiet.saturating_sub(QUIET_S) && quiet < LOOK_EVERY;
    since >= LOOK_EVERY || (ended_since && since >= QUIET_S) || (pc_free_percent < SHORT_PERCENT && since >= SHORT_EVERY)
}

#[derive(Default)]
struct State {
    looked: Option<Instant>,
    emptied: Option<Instant>,
    seen: Option<Seen>,
    /// The last time it was emptied: the cache before and after, and what Windows got back.
    given: Option<(u64, u64, Option<u64>)>,
}

static STATE: Mutex<State> = Mutex::new(State { looked: None, emptied: None, seen: None, given: None });
static LOOKING: AtomicBool = AtomicBool::new(false);

fn with<T>(state: &Mutex<State>, f: impl FnOnce(&mut State) -> T) -> T {
    f(&mut state.lock().unwrap_or_else(|p| p.into_inner()))
}

fn since(at: Option<Instant>, now: Instant) -> Option<u64> {
    at.map(|at| now.saturating_duration_since(at).as_secs())
}

/// What a look needs from the PC; tests fake it.
trait Pc {
    /// Ducky's VM runs. Asked before every call, and never starts it.
    fn up(&self) -> bool;
    fn sh(&self, root: bool, script: &str, limit: Duration) -> Result<String, String>;
    /// Seconds since the last build, pull or backup ended; None while one runs.
    fn quiet_s(&self) -> Option<u64>;
    fn free_percent(&self) -> f64;
    /// MB Windows holds for the VM; None when it doesn't say.
    fn reserved_mb(&self) -> Option<u64>;
    fn settle(&self);
}

/// The shared machine: on Windows all distros are one VM, so its cache is everybody's, and the idle
/// watch of that machine alone comes here (`idle::watch`).
struct ThisPc;

impl Pc for ThisPc {
    fn up(&self) -> bool {
        engine::started().is_some_and(|engine| matches!(engine.state(), EngineState::Ready))
    }

    fn sh(&self, root: bool, script: &str, limit: Duration) -> Result<String, String> {
        crate::sandbox::proxy::vm_sh(&super::Machine::Shared, root, script, Vec::new(), limit)
    }

    fn quiet_s(&self) -> Option<u64> {
        crate::sandbox::health_watch::quiet_for().map(|quiet| quiet.as_secs())
    }

    fn free_percent(&self) -> f64 {
        free_percent()
    }

    fn reserved_mb(&self) -> Option<u64> {
        let held: u64 = crate::proc::table().values().filter(|p| p.name.to_ascii_lowercase().starts_with("vmmem")).map(|p| p.private.max(p.rss)).sum();
        Some(held / (1024 * 1024)).filter(|mb| *mb > 0)
    }

    #[allow(clippy::disallowed_methods)] // on the look's own thread
    fn settle(&self) {
        std::thread::sleep(SETTLE);
    }
}

/// The PC's free memory in percent: RAM, or what Windows may still promise (RAM and page file)
/// when that is less. 100 when Windows doesn't say.
fn free_percent() -> f64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: a zeroed plain struct with its length set; the call only fills it.
        let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: a valid pointer to the struct above.
        if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 {
            let percent = |free: u64, all: u64| if all == 0 { 100.0 } else { free as f64 * 100.0 / all as f64 };
            return percent(status.ullAvailPhys, status.ullTotalPhys).min(percent(status.ullAvailPageFile, status.ullTotalPageFile));
        }
    }
    100.0
}

/// One look, and the cache emptied when it is leftover. The sentence for the log when it was.
fn look(pc: &dyn Pc, state: &Mutex<State>, now: Instant) -> Option<String> {
    with(state, |s| s.looked = Some(now));
    if !pc.up() {
        with(state, |s| s.seen = None);
        return None;
    }
    let seen = pc.sh(false, LOOK, LOOK_LIMIT).ok().as_deref().and_then(seen_of)?;
    let (before, emptied) = with(state, |s| (s.seen.replace(seen), s.emptied));
    // The last container just stopped: nothing is left that reads the files again.
    let last_stopped = seen.containers == Some(0) && before.and_then(|b| b.containers).is_some_and(|n| n > 0);
    let quiet = pc.quiet_s();
    let last = since(emptied, now).filter(|s| !last_stopped || *s < SHORT_EVERY);
    if !decide(seen.memory.cache_mb, quiet.is_none() || seen.disk_busy, quiet.unwrap_or(0), last, pc.free_percent()) {
        return None;
    }
    let held = pc.reserved_mb();
    // Counted before it runs: a VM that hangs on it is not asked again at once.
    with(state, |s| s.emptied = Some(now));
    let after = pc.sh(true, GIVE_BACK, BACK_LIMIT).ok().as_deref().and_then(memory_of)?;
    pc.settle();
    let back = held.zip(pc.reserved_mb()).map(|(was, is)| was.saturating_sub(is));
    with(state, |s| {
        s.seen = Some(Seen { memory: after, ..seen });
        s.given = Some((seen.memory.cache_mb, after.cache_mb, back));
    });
    let got = back.map_or_else(|| "Windows did not say how much it got back".into(), |mb| format!("Windows got {} back", gb(mb)));
    Some(format!("the Linux VM's file cache went from {} to {}; {got}", gb(seen.memory.cache_mb), gb(after.cache_mb)))
}

/// The idle watch's regular call. Cheap: a look that is due runs on its own thread, one at a time.
pub fn tick() {
    if !cfg!(windows) {
        return;
    }
    let looked = with(&STATE, |s| since(s.looked, Instant::now()));
    if !look_due(looked, ThisPc.quiet_s(), free_percent()) || LOOKING.swap(true, Ordering::SeqCst) {
        return;
    }
    let started = std::thread::Builder::new().name("sandbox-vm-memory".into()).spawn(|| {
        if let Some(said) = look(&ThisPc, &STATE, Instant::now()) {
            // On stderr, as the engine's own lines: the backend installs no `tracing` subscriber.
            eprintln!("sandbox_vm: {said}");
        }
        LOOKING.store(false, Ordering::SeqCst);
    });
    if started.is_err() {
        LOOKING.store(false, Ordering::SeqCst);
    }
}

/// The VM's memory at the last look; None when it is off or was never asked.
pub fn now() -> Option<Memory> {
    with(&STATE, |s| s.seen.map(|seen| seen.memory))
}

/// `ducky_health`'s `vm_memory`, from the last look: asks the VM nothing.
pub fn health() -> Value {
    with(&STATE, |s| health_of(s, Instant::now()))
}

fn health_of(state: &State, now: Instant) -> Value {
    let Some(seen) = state.seen else { return Value::Null };
    let tenths = |mb: u64| (mb as f64 / 1024.0 * 10.0).round() / 10.0;
    let mut out = json!({
        "text": seen.memory.text(),
        "programs_gb": tenths(seen.memory.programs_mb),
        "file_cache_gb": tenths(seen.memory.cache_mb),
        "looked_s_ago": since(state.looked, now),
    });
    if let Some((before, after, back)) = state.given {
        out["last_emptied"] = json!({"s_ago": since(state.emptied, now), "cache_before_gb": tenths(before), "cache_after_gb": tenths(after), "back_to_windows_gb": back.map(tenths)});
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WSL's own, the lines that count and some that don't: 16.9 GB of cache.
    const MEMINFO: &str = "MemTotal:       32788444 kB\nMemFree:        12914688 kB\nMemAvailable:   30016120 kB\nBuffers:           81920 kB\nCached:         17301504 kB\nSwapCached:            0 kB\nShmem:            102400 kB\nSlab:             812044 kB\nSReclaimable:     440320 kB\nSUnreclaim:       371724 kB\n";

    fn said(meminfo: &str, containers: &str, moved_mb: u64) -> String {
        format!("{meminfo}containers {containers}\npgpgin 1000\npgpgout 2000\npgpgin {}\npgpgout 2000\n", 1000 + moved_mb * 1024)
    }

    #[test]
    fn the_cache_is_told_from_the_programs() {
        let memory = memory_of(MEMINFO).unwrap();
        assert_eq!(memory, Memory { programs_mb: 2101, cache_mb: 17306 });
        assert_eq!(memory.text(), "programs 2.1 GB, file cache 16.9 GB");
        assert_eq!(memory_of("MemTotal: 1 kB\n"), None);
        assert_eq!(memory_of(""), None);
    }

    #[test]
    fn a_look_reads_containers_and_the_disks_traffic() {
        let seen = seen_of(&said(MEMINFO, "3", 0)).unwrap();
        assert_eq!((seen.containers, seen.disk_busy), (Some(3), false));
        assert!(seen_of(&said(MEMINFO, "3", 400)).unwrap().disk_busy, "a scan reads the disk");
        assert_eq!(seen_of(&said(MEMINFO, "", 0)).unwrap().containers, None, "no pgrep: not known");
        assert_eq!(seen_of("sh: not found"), None);
    }

    #[test]
    fn only_leftover_cache_is_given_back() {
        assert!(decide(17_000, false, 60, None, 40.0));
        assert!(!decide(2048, false, 600, None, 40.0), "2 GB is no leftover");
        assert!(!decide(17_000, true, 600, None, 40.0), "a build still reads it");
        assert!(!decide(17_000, true, 600, None, 5.0), "not even on a full PC");
        assert!(!decide(17_000, false, 59, None, 40.0), "not quiet for long enough");
        assert!(!decide(17_000, false, 600, Some(299), 40.0) && decide(17_000, false, 600, Some(300), 40.0), "once in 5 minutes");
        // A PC that runs short: at once, but never in a loop.
        assert!(decide(17_000, false, 0, Some(100), 14.0));
        assert!(!decide(17_000, false, 0, Some(59), 14.0));
    }

    #[test]
    fn a_look_comes_every_two_minutes_after_a_job_and_never_during_one() {
        assert!(look_due(None, Some(0), 50.0), "never looked");
        assert!(!look_due(None, None, 50.0) && !look_due(Some(9999), None, 5.0), "a big job runs");
        assert!(!look_due(Some(119), Some(9999), 50.0) && look_due(Some(120), Some(9999), 50.0));
        // The job ended a minute ago and the last look was before that minute was over.
        assert!(look_due(Some(70), Some(60), 50.0) && !look_due(Some(70), Some(30), 50.0));
        assert!(look_due(Some(60), Some(5), 10.0) && !look_due(Some(59), Some(5), 10.0), "a full PC");
    }

    struct Fake {
        up: bool,
        looks: Mutex<Vec<String>>,
        calls: Mutex<Vec<(bool, String)>>,
        reserved: Mutex<Vec<u64>>,
    }

    fn fake(up: bool, looks: &[String]) -> Fake {
        Fake { up, looks: Mutex::new(looks.iter().rev().cloned().collect()), calls: Mutex::default(), reserved: Mutex::new(vec![4403, 31334]) }
    }

    impl Pc for Fake {
        fn up(&self) -> bool {
            self.up
        }
        fn sh(&self, root: bool, script: &str, _: Duration) -> Result<String, String> {
            self.calls.lock().unwrap().push((root, script.into()));
            self.looks.lock().unwrap().pop().ok_or_else(|| "the Linux VM did not answer within 20 s".into())
        }
        fn quiet_s(&self) -> Option<u64> {
            Some(600)
        }
        fn free_percent(&self) -> f64 {
            40.0
        }
        fn reserved_mb(&self) -> Option<u64> {
            self.reserved.lock().unwrap().pop()
        }
        fn settle(&self) {}
    }

    const EMPTIED: &str = "MemTotal: 32788444 kB\nMemFree: 29509632 kB\nBuffers: 0 kB\nCached: 1126400 kB\nShmem: 0 kB\n";

    #[test]
    fn the_cache_is_emptied_once_and_health_says_what_came_back() {
        let state = Mutex::new(State::default());
        assert_eq!(health_of(&state.lock().unwrap(), Instant::now()), Value::Null);
        let pc = fake(true, &[said(MEMINFO, "2", 0), EMPTIED.into(), said(MEMINFO, "2", 0)]);
        let t0 = Instant::now();
        let line = look(&pc, &state, t0).unwrap();
        assert_eq!(line, "the Linux VM's file cache went from 16.9 GB to 1.1 GB; Windows got 26.3 GB back");
        assert_eq!(*pc.calls.lock().unwrap(), [(false, LOOK.to_string()), (true, GIVE_BACK.to_string())], "only the emptying is root's");
        let health = health_of(&state.lock().unwrap(), t0);
        assert_eq!((&health["file_cache_gb"], &health["last_emptied"]["back_to_windows_gb"]), (&json!(1.1), &json!(26.3)));
        assert_eq!(health["text"], "programs 2.1 GB, file cache 1.1 GB");
        // Full again two minutes later: it waits.
        assert_eq!(look(&pc, &state, t0 + Duration::from_secs(120)), None);
        assert_eq!(pc.calls.lock().unwrap().len(), 3);
    }

    #[test]
    fn the_last_container_to_stop_does_not_wait_five_minutes() {
        let t0 = Instant::now();
        let state = Mutex::new(State { emptied: Some(t0), ..State::default() });
        let pc = fake(true, &[said(MEMINFO, "1", 0), said(MEMINFO, "0", 0), EMPTIED.into()]);
        assert_eq!(look(&pc, &state, t0 + Duration::from_secs(90)), None, "one still runs");
        assert!(look(&pc, &state, t0 + Duration::from_secs(210)).is_some());
    }

    #[test]
    fn a_vm_that_is_off_gets_no_call_and_a_silent_one_is_left_alone() {
        let state = Mutex::new(State::default());
        let off = fake(false, &[]);
        assert_eq!(look(&off, &state, Instant::now()), None);
        assert!(off.calls.lock().unwrap().is_empty());
        let silent = fake(true, &[]);
        assert_eq!(look(&silent, &state, Instant::now()), None);
        assert_eq!(silent.calls.lock().unwrap().len(), 1, "asked once, never emptied");
        assert!(state.lock().unwrap().emptied.is_none());
    }

    #[test]
    fn the_script_empties_the_cache_and_touches_nothing_else() {
        assert!(GIVE_BACK.starts_with("sync; echo 3 > /proc/sys/vm/drop_caches; echo 1 > /proc/sys/vm/compact_memory"));
        let code = include_str!("memory_back.rs").split("#[cfg(test)]\nmod tests").next().unwrap().replace("//!", "");
        assert!(!code.contains("--shutdown") && !code.contains("fs::write"));
        assert!(include_str!("idle.rs").contains("super::memory_back::tick();"), "the idle watch calls it");
    }
}
