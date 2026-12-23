//! Keep Ducky's window usable while the PC is busy (`frontend/busy_pc.py`'s heartbeat part;
//! since 1.2.534 nothing did it). Nov 17 2026: 5,306 window freezes in 5 hours on a PC whose
//! graphics card was 96% full.
//!
//! Every [`EVERY_S`], on its own timer:
//! - how full the graphics card is goes into `launcher/gpu.json`; a start within ten minutes
//!   of a full card draws the window without the card (Ducky-Launcher's `gpu_was_full`);
//! - while the card is full ([`low_memory::GPU_FULL_SHARE`], until it is back under
//!   [`ROOM_SHARE`]) or the window is drawn without it, the windows hear [`DRAW_EVENT`] with
//!   `light: true` on every sample (a window opened later hears it within 30 s), and once with
//!   `light: false` when it ends (web `utils/lightDraw`);
//! - the window's processes (the window's own and the WebView2 under it) still at Normal
//!   priority go to Above Normal, so UEFN and background jobs can't push them aside.
//!
//! The card is read with [`low_memory::gpu_read`], the graphics-memory warning's own
//! measurement: from the OS, never from UEFN.
//!
//! - the last sample is kept for the window's freeze reports ([`freeze_meta`]): a freeze of
//!   [`FREEZE_MS`] or more says how full the card and the PC's memory were;
//! - a window drawn without the card says once, after [`ROOM_BEATS`] samples with room on the
//!   card, that a restart of Ducky draws with it again ([`Room`]).
//!
//! ponytail: Python's sample also had the PC's CPU share (`pc_cpu`); this one has none.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::low_memory::{self, GPU_FULL_SHARE};
use crate::api::reports::boot::{is_webview, window_of};
use crate::api::Api;
use crate::notify::{self, Alert};
use crate::proc::Table;

pub const EVERY_S: u64 = 30;
/// Light drawing ends once the card is back under this.
pub const ROOM_SHARE: f64 = 0.80;
pub const DRAW_EVENT: &str = "pc_draw";
/// WebView2's switch for drawing without the card (the launcher sets it on a start after a full card).
pub const SOFTWARE_ARG: &str = "--disable-gpu";
pub const BROWSER_ARGS_ENV: &str = "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS";
pub const NORMAL: u32 = 0x20;
pub const ABOVE_NORMAL: u32 = 0x8000;
/// A window freeze this long or longer is recorded with the PC's last sample.
pub const FREEZE_MS: f64 = 200.0;
/// Samples in a row with room on the card before a window drawn without it says so.
pub const ROOM_BEATS: u32 = 2;

/// The last sample (`gpu`: share of the card in use, `free_gb`), 30 s old at most.
static PC_NOW: Mutex<Option<Map<String, Value>>> = Mutex::new(None);
/// This window is drawn without the card.
static SOFT: AtomicBool = AtomicBool::new(false);

/// What one sample leaves for the freeze reports.
pub fn pc_now(share: Option<f64>, free_gb: Option<f64>) -> Map<String, Value> {
    let mut now = Map::new();
    if let Some(share) = share {
        now.insert("gpu".into(), json!(share));
    }
    if let Some(free) = free_gb {
        now.insert("free_gb".into(), json!(free));
    }
    now
}

/// `freeze_meta`: the fields a window freeze is recorded with (`pc_gpu`, `pc_free_gb`, and
/// `pc_soft` while the window is drawn without the card); none for a short one or another kind.
pub fn freeze_meta(kind: &str, duration_ms: f64) -> Map<String, Value> {
    let now = PC_NOW.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default();
    freeze_meta_of(kind, duration_ms, &now, SOFT.load(Ordering::Relaxed))
}

fn freeze_meta_of(kind: &str, duration_ms: f64, now: &Map<String, Value>, soft: bool) -> Map<String, Value> {
    if kind != "ui_stall" || duration_ms < FREEZE_MS {
        return Map::new();
    }
    let mut meta: Map<String, Value> = now.iter().map(|(name, value)| (format!("pc_{name}"), value.clone())).collect();
    if soft {
        meta.insert("pc_soft".into(), json!(1.0));
    }
    meta
}

/// A window drawn without the card, between samples: how many in a row had room on it, and
/// whether the person was told (once per run: only a new start draws with the card again).
#[derive(Default)]
pub struct Room {
    beats: u32,
    told: bool,
}

impl Room {
    /// True when this sample is the one to tell (`gpu_back`). An unknown card counts nothing.
    pub fn back(&mut self, share: Option<f64>, without_gpu: bool) -> bool {
        let Some(share) = share else { return false };
        if self.told || !without_gpu {
            return false;
        }
        self.beats = if share < ROOM_SHARE { self.beats + 1 } else { 0 };
        if self.beats < ROOM_BEATS {
            return false;
        }
        self.told = true;
        true
    }
}

/// The notice that the card has room again.
pub fn gpu_back_alert(share: f64) -> Alert {
    Alert {
        title: "UEFN Ducky".into(),
        status: "Drawing without the graphics card. Restart Ducky to use it again.".into(),
        level: "info".into(),
        detail: format!(
            "The card was full when Ducky started, so its window (3D panels too) is drawn on the CPU. It is {:.0}% full now: close and reopen Ducky (not UEFN) for smooth 3D.",
            share * 100.0
        ),
        ..Alert::default()
    }
}

/// What one sample does: the events for the windows and the note for the launcher.
#[derive(Debug, Default, PartialEq)]
pub struct Beat {
    pub events: Vec<Value>,
    pub note: Option<Value>,
}

/// Light drawing between samples.
#[derive(Default)]
pub struct Draw {
    light: bool,
}

impl Draw {
    /// Light drawing for this sample of the card (`None`: unknown): on from a full card until it
    /// is back under [`ROOM_SHARE`], and always while the window is drawn without the card.
    /// Returns the event to send: every sample while on, once when it ends.
    pub fn decide(&mut self, share: Option<f64>, without_gpu: bool) -> Option<Value> {
        let was = self.light;
        self.light = without_gpu || share.is_some_and(|share| share >= GPU_FULL_SHARE || (was && share >= ROOM_SHARE));
        (self.light || was).then(|| json!({"type": DRAW_EVENT, "light": self.light}))
    }

    /// One 30 s sample at `now` (seconds since 1970). An unknown card writes no note.
    pub fn beat(&mut self, share: Option<f64>, without_gpu: bool, now: f64) -> Beat {
        Beat {
            events: self.decide(share, without_gpu).into_iter().collect(),
            note: share.map(|share| json!({"share": share, "at": now})),
        }
    }
}

/// This window was started without the card (the launcher put [`SOFTWARE_ARG`] in its args).
pub fn drawing_without_gpu(browser_args: &str) -> bool {
    browser_args.split_whitespace().any(|arg| arg == SOFTWARE_ARG)
}

/// The processes that draw Ducky's window: the window's own and the WebView2 processes under
/// it (the backend's browser panes too). Never the backend, agents, terminals or tool servers:
/// the backend has the window's program name, so a name alone can't tell them apart.
pub fn window_pids(procs: &Table, window: i64) -> Vec<i64> {
    crate::proc::tree(procs, window).into_iter().filter(|pid| *pid == window || procs.get(pid).is_some_and(|proc| is_webview(&proc.name))).collect()
}

/// A process's priority class as the OS gives it, and setting one.
pub trait Priorities {
    /// None when the process is gone or not ours to open.
    fn class(&mut self, pid: i64) -> Option<u32>;
    fn set(&mut self, pid: i64, class: u32) -> bool;
}

/// Above Normal for `pids` still at Normal; how many were raised. WebView2 puts a hidden
/// page's process at Idle on purpose: those are left alone.
pub fn raise(pids: &[i64], os: &mut impl Priorities) -> usize {
    pids.iter().filter(|pid| os.class(**pid) == Some(NORMAL) && os.set(**pid, ABOVE_NORMAL)).count()
}

/// Windows' priority classes (OpenProcess with SET_INFORMATION | QUERY_LIMITED_INFORMATION).
#[cfg(windows)]
pub struct Os;

#[cfg(windows)]
impl Os {
    fn with<T>(pid: i64, run: impl FnOnce(windows_sys::Win32::Foundation::HANDLE) -> T) -> Option<T> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION};
        let pid = u32::try_from(pid).ok()?;
        // SAFETY: the handle is checked, used only inside `run` and closed once.
        unsafe {
            let handle = OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let out = run(handle);
            CloseHandle(handle);
            Some(out)
        }
    }
}

#[cfg(windows)]
impl Priorities for Os {
    fn class(&mut self, pid: i64) -> Option<u32> {
        // SAFETY: a live handle from `with`.
        Os::with(pid, |handle| unsafe { windows_sys::Win32::System::Threading::GetPriorityClass(handle) }).filter(|class| *class != 0)
    }

    fn set(&mut self, pid: i64, class: u32) -> bool {
        // SAFETY: a live handle from `with`.
        Os::with(pid, |handle| unsafe { windows_sys::Win32::System::Threading::SetPriorityClass(handle, class) != 0 }).unwrap_or(false)
    }
}

/// The window's processes raised, when Ducky runs under its window. Blocks.
#[cfg(windows)]
fn raise_window_priority() -> usize {
    let procs = crate::proc::table();
    raise(&window_processes(&procs, i64::from(std::process::id())), &mut Os)
}

/// The window's processes for the backend `me`; none when it runs without a window.
pub fn window_processes(procs: &Table, me: i64) -> Vec<i64> {
    window_of(procs, me).map(|window| window_pids(procs, window)).unwrap_or_default()
}

#[cfg(not(windows))]
fn raise_window_priority() -> usize {
    0
}

/// `launcher/gpu.json` under Ducky's data folder. Blocks.
#[allow(clippy::disallowed_methods)]
fn write_note(data: &Path, note: &Value) -> std::io::Result<()> {
    let dir = data.join("launcher");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("gpu.json"), note.to_string())
}

fn unix_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|since| since.as_secs_f64()).unwrap_or_default()
}

/// The busy-PC loop, started once per app start; its own timer.
pub fn start(api: Arc<Api>) {
    tokio::spawn(async move {
        let without_gpu = drawing_without_gpu(&std::env::var(BROWSER_ARGS_ENV).unwrap_or_default());
        SOFT.store(without_gpu, Ordering::Relaxed);
        let (mut draw, mut room) = (Draw::default(), Room::default());
        let mut tick = tokio::time::interval(Duration::from_secs(EVERY_S));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let (info, ram) = tokio::task::spawn_blocking(|| (low_memory::gpu_read(), low_memory::ram_gb())).await.unwrap_or_default();
            let share = info.as_ref().and_then(low_memory::gpu_share);
            *PC_NOW.lock().unwrap_or_else(|e| e.into_inner()) = Some(pc_now(share, ram.map(|(free, _)| (free * 100.0).round() / 100.0)));
            if room.back(share, without_gpu) {
                notify::alert(&api, gpu_back_alert(share.unwrap_or_default()));
            }
            let beat = draw.beat(share, without_gpu, unix_now());
            if !beat.events.is_empty() {
                api.publish(beat.events);
            }
            let note = beat.note;
            let _ = tokio::task::spawn_blocking(move || {
                if let Some(note) = note {
                    let _ = write_note(&crate::app_data_dir(), &note);
                }
                raise_window_priority()
            })
            .await;
        }
    });
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::proc::Proc;

    fn on() -> Value {
        json!({"type": "pc_draw", "light": true})
    }

    fn off() -> Value {
        json!({"type": "pc_draw", "light": false})
    }

    #[test]
    fn a_full_card_writes_the_note_and_sends_one_event_and_room_again_one_more() {
        let mut draw = Draw::default();
        let full = draw.beat(Some(0.96), false, 1000.0);
        assert_eq!(full.events, [on()]);
        assert_eq!(full.note, Some(json!({"share": 0.96, "at": 1000.0})));
        let room = draw.beat(Some(0.61), false, 1030.0);
        assert_eq!(room.events, [off()]);
        assert_eq!(room.note, Some(json!({"share": 0.61, "at": 1030.0})));
        assert_eq!(draw.beat(Some(0.61), false, 1060.0).events, Vec::<Value>::new(), "room stays quiet");
    }

    #[test]
    fn a_full_card_draws_light_until_it_has_room_again() {
        let mut draw = Draw::default();
        assert_eq!(draw.decide(Some(0.85), false), None); // never full: nothing to say
        assert_eq!(draw.decide(Some(0.91), false), Some(on()));
        assert_eq!(draw.decide(Some(0.85), false), Some(on())); // under full but no room yet: said again
        assert_eq!(draw.decide(Some(0.79), false), Some(off())); // room: said once
        assert_eq!(draw.decide(Some(0.85), false), None); // and 85% alone does not bring it back
        assert!(!draw.light);
        assert_eq!(draw.decide(Some(0.95), false), Some(on()));
        assert_eq!(draw.decide(None, false), Some(off())); // card unknown: normal
    }

    #[test]
    fn a_window_drawn_without_the_card_always_draws_light() {
        let mut draw = Draw::default();
        assert_eq!(draw.decide(Some(0.20), true), Some(on()));
        assert_eq!(draw.decide(None, true), Some(on()));
        assert!(drawing_without_gpu("--auto-select-desktop-capture-source=creen --disable-gpu"));
        assert!(!drawing_without_gpu("--auto-select-desktop-capture-source=creen"));
        assert!(!drawing_without_gpu(""));
    }

    #[test]
    fn a_long_freeze_carries_the_last_sample_and_a_short_one_nothing() {
        let now = pc_now(Some(0.96), Some(1.25));
        let meta = freeze_meta_of("ui_stall", 900.0, &now, false);
        assert_eq!(Value::Object(meta), json!({"pc_gpu": 0.96, "pc_free_gb": 1.25}));
        assert_eq!(freeze_meta_of("ui_stall", 900.0, &now, true)["pc_soft"], json!(1.0), "drawn without the card");
        assert!(freeze_meta_of("ui_stall", FREEZE_MS - 1.0, &now, true).is_empty(), "a short one");
        assert!(freeze_meta_of("long_task", 900.0, &now, true).is_empty(), "another kind");
        assert!(freeze_meta_of("ui_stall", 900.0, &pc_now(None, None), false).is_empty(), "no sample yet");
    }

    #[test]
    fn a_window_drawn_without_the_card_hears_once_when_the_card_has_room_again() {
        let mut room = Room::default();
        assert!(!room.back(Some(0.70), true), "one sample with room is not enough");
        assert!(!room.back(Some(0.92), true), "full again: the count starts over");
        assert!(!room.back(Some(0.70), true));
        assert!(room.back(Some(0.70), true), "two in a row");
        assert!(!room.back(Some(0.10), true), "once per run");
        let mut drawn_with_it = Room::default();
        assert!(!(0..5).any(|_| drawn_with_it.back(Some(0.10), false)), "a window drawn with the card is never told");
        let mut unknown = Room::default();
        assert!(!(0..5).any(|_| unknown.back(None, true)));
        let alert = gpu_back_alert(0.42);
        assert!(alert.status.contains("Restart Ducky") && alert.detail.contains("42% full now"), "{}", alert.detail);
        assert_eq!(alert.level, "info");
    }

    #[test]
    fn an_unknown_card_writes_no_note() {
        assert_eq!(Draw::default().beat(None, false, 1000.0), Beat::default());
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn the_note_is_what_the_launcher_reads() {
        let data = std::env::temp_dir().join(format!("ducky-busy-pc-test-{}", std::process::id()));
        let note = Draw::default().beat(Some(0.96), false, 1000.0).note.expect("a note");
        write_note(&data, &note).expect("written");
        let text = std::fs::read_to_string(data.join("launcher").join("gpu.json")).expect("read back");
        std::fs::remove_dir_all(&data).expect("cleaned");
        let back: Value = serde_json::from_str(&text).expect("json");
        assert_eq!((back["share"].as_f64(), back["at"].as_f64()), (Some(0.96), Some(1000.0)));
    }

    fn proc(pid: i64, ppid: i64, name: &str) -> Proc {
        Proc { pid, ppid, name: name.into(), ..Default::default() }
    }

    #[test]
    fn only_the_windows_own_processes_are_raised() {
        let procs: Table = [
            proc(10, 1, "Ducky-Launcher.exe"),
            proc(11, 10, "msedgewebview2.exe"),
            proc(12, 11, "msedgewebview2.exe"),
            proc(20, 10, "Ducky-Backend.exe"),
            proc(21, 20, "msedgewebview2.exe"),
            proc(22, 20, "claude.exe"),
            proc(30, 1, "msedgewebview2.exe"),
        ]
        .into_iter()
        .map(|p| (p.pid, p))
        .collect();
        // Under the launcher: it, its WebView2 and the backend's browser panes; never the backend or an agent.
        let mut pids = window_processes(&procs, 20);
        pids.sort();
        assert_eq!(pids, [10, 11, 12, 21]);
    }

    #[test]
    fn a_window_and_backend_both_called_uefn_ducky_raise_the_window_and_its_webview2_only() {
        let procs: Table = [
            proc(10, 1, "UEFN-Ducky.exe"),
            proc(11, 10, "msedgewebview2.exe"),
            proc(12, 11, "msedgewebview2.exe"),
            proc(20, 10, "UEFN-Ducky.exe"),
            proc(21, 20, "msedgewebview2.exe"),
            proc(22, 20, "claude.exe"),
            proc(23, 22, "UEFN-Ducky.exe"),
            proc(30, 1, "msedgewebview2.exe"),
        ]
        .into_iter()
        .map(|p| (p.pid, p))
        .collect();
        let mut pids = window_processes(&procs, 20);
        pids.sort();
        assert_eq!(pids, [10, 11, 12, 21], "never the backend (20), an agent (22) or a tool under it (23)");
        let mut os = Fake(pids.iter().map(|pid| (*pid, NORMAL)).chain([(20, NORMAL), (22, NORMAL)]).collect());
        assert_eq!(raise(&pids, &mut os), 4);
        assert_eq!((os.0[&20], os.0[&22]), (NORMAL, NORMAL));
        assert_eq!(window_processes(&procs, 30), Vec::<i64>::new(), "no window above: nothing raised");
    }

    /// Windows faked: Normal, Idle (a hidden page), already Above Normal; 14 is gone.
    struct Fake(HashMap<i64, u32>);

    impl Priorities for Fake {
        fn class(&mut self, pid: i64) -> Option<u32> {
            self.0.get(&pid).copied()
        }
        fn set(&mut self, pid: i64, class: u32) -> bool {
            self.0.insert(pid, class).is_some()
        }
    }

    #[test]
    fn only_a_normal_priority_window_process_is_raised() {
        let mut os = Fake(HashMap::from([(11, NORMAL), (12, 0x40), (13, ABOVE_NORMAL)]));
        assert_eq!(raise(&[11, 12, 13, 14], &mut os), 1);
        assert_eq!(os.0, HashMap::from([(11, ABOVE_NORMAL), (12, 0x40), (13, ABOVE_NORMAL)]));
        assert_eq!(raise(&[11, 12, 13, 14], &mut os), 0);
    }

    #[cfg(windows)]
    #[test]
    fn the_real_windows_calls_reach_a_real_process() {
        // Read only: the test run's own priority stays as it is.
        let mut os = Os;
        assert!(os.class(i64::from(std::process::id())).is_some());
        assert_eq!(os.class(-1), None, "no such process");
    }
}
