//! When Ducky's VM machine may stop: holds keep it up (every box terminal, app, MCP
//! session, git, image, stack or cluster command takes one while it runs), and the idle time
//! from Settings with none stops it unless a container is working. Closing the app leaves it
//! on (`teardown::shutdown` says why); a machine an earlier run left up gets the same timer. A
//! lease is a hold with an end: it runs out by itself, so a holder that went away can't keep
//! the machine up.
//! The clock is passed in, so tests never sleep minutes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::contracts::{EngineState, Health};
use super::engine::{self, Driver, PodmanDriver, VmEngine};

/// The idle time until Settings is read (`sandbox_idle_stop_minutes`' default).
pub const IDLE_AFTER: Duration = Duration::from_secs(10 * 60);
/// How often the watch looks.
pub const LOOK_EVERY: Duration = Duration::from_secs(30);
/// The shortest wait between two looks, so a stop that can't happen yet (a job in flight) is
/// never asked in a busy loop.
pub const LOOK_AT_LEAST: Duration = Duration::from_secs(1);
/// How long after start-up a machine left running is looked for.
pub const LEFT_RUNNING_AFTER: Duration = Duration::from_secs(60);

struct Clock {
    holds: usize,
    last_used: Instant,
    /// This run started or used the machine and has not stopped it since.
    used: bool,
    after: Duration,
    /// Leases by id, each with the time it runs out.
    leases: HashMap<u64, Instant>,
}

impl Clock {
    /// Drop the leases that ran out by `now`; each counts as a use until its own end.
    fn expire(&mut self, now: Instant) {
        let Clock { leases, last_used, .. } = self;
        leases.retain(|_, until| {
            let live = *until > now;
            if !live {
                *last_used = (*last_used).max(*until);
            }
            live
        });
    }
}

pub struct Idle {
    clock: Mutex<Clock>,
}

impl Idle {
    pub fn new(after: Duration) -> Idle {
        Idle { clock: Mutex::new(Clock { holds: 0, last_used: Instant::now(), used: false, after, leases: HashMap::new() }) }
    }

    pub fn set_after(&self, after: Duration) {
        self.with(|c| c.after = after);
    }

    fn with<T>(&self, f: impl FnOnce(&mut Clock) -> T) -> T {
        f(&mut self.clock.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// The machine was used (ready, started) at `now`.
    pub fn touch(&self, now: Instant) {
        self.with(|c| {
            c.used = true;
            c.last_used = c.last_used.max(now);
        });
    }

    /// Start the idle time at `now` for a machine this run has not used. False, and nothing
    /// changed, when it has: a use while the machine was looked at counts from itself.
    pub fn adopt(&self, now: Instant) -> bool {
        self.with(|c| {
            let left_over = !c.used;
            if left_over {
                c.used = true;
                c.last_used = c.last_used.max(now);
            }
            left_over
        })
    }

    pub fn hold(self: &Arc<Self>) -> Hold {
        self.with(|c| c.holds += 1);
        Hold(Arc::clone(self))
    }

    /// Keep the machine up until `until` or [`Idle::end_lease`], whichever comes first.
    pub fn lease(&self, id: u64, until: Instant) {
        self.with(|c| c.leases.insert(id, until));
    }

    /// Give lease `id` back at `now`: idle counts from here. False when it had run out.
    pub fn end_lease(&self, id: u64, now: Instant) -> bool {
        self.with(|c| {
            c.expire(now);
            let live = c.leases.remove(&id).is_some();
            if live {
                c.last_used = c.last_used.max(now);
            }
            live
        })
    }

    pub fn holds(&self) -> usize {
        self.with(|c| c.holds + c.leases.len())
    }

    pub fn used(&self) -> bool {
        self.with(|c| c.used)
    }

    /// Nobody holds a machine this run used (no hold, no lease still running), and the last
    /// use is `after` old.
    pub fn due(&self, now: Instant) -> bool {
        self.with(|c| {
            c.expire(now);
            c.used && c.holds == 0 && c.leases.is_empty() && now.saturating_duration_since(c.last_used) >= c.after
        })
    }

    pub fn mark_stopped(&self) {
        self.with(|c| c.used = false);
    }

    /// How long the watch waits before its next look: [`LOOK_EVERY`], or only until the idle
    /// time runs out when that is sooner. A plain 30 s look asked the stop up to 30 s after the
    /// idle time (walls vm-soak-idle: the VM gone 685 s after the last stop, 660 s allowed).
    pub fn next_look(&self, now: Instant) -> Duration {
        self.with(|c| {
            c.expire(now);
            if !c.used || c.holds > 0 || !c.leases.is_empty() {
                return LOOK_EVERY;
            }
            c.after.saturating_sub(now.saturating_duration_since(c.last_used)).clamp(LOOK_AT_LEAST, LOOK_EVERY)
        })
    }
}

/// Keeps the machine running while it lives; its drop counts as the last use.
#[must_use = "the machine may stop as soon as the hold is dropped"]
pub struct Hold(Arc<Idle>);

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.with(|c| {
            c.holds = c.holds.saturating_sub(1);
            c.last_used = c.last_used.max(Instant::now());
        });
    }
}

/// Look at most every 30 s, and when the idle time runs out, and stop `engine`'s machine once
/// it has been idle long enough ([`Idle::next_look`]).
#[allow(clippy::disallowed_methods)] // the sleep is on its own thread
pub fn watch(engine: Arc<VmEngine>) {
    let _ = std::thread::Builder::new().name("sandbox-vm-idle".into()).spawn(move || loop {
        std::thread::sleep(engine.next_idle_look(Instant::now()));
        engine.stop_if_idle(Instant::now());
    });
}

/// How many idle times were applied, and the last one.
type Slot = Mutex<(u64, Option<Duration>)>;

static SETTING: Slot = Mutex::new((0, None));

/// The idle time Settings named last (`IDLE_AFTER` until it is read).
pub fn setting() -> Duration {
    SETTING.lock().ok().and_then(|s| s.1).unwrap_or(IDLE_AFTER)
}

/// How many idle times were applied so far: taken before a settings read that runs on its own
/// task, for [`apply_setting_since`].
pub fn applied() -> u64 {
    SETTING.lock().map_or(0, |s| s.0)
}

/// Use Settings' idle time (`sandbox::settings::take_effect`): after each save. An engine made
/// later reads it through [`setting`]; a running one changes now.
pub fn apply_setting(after: Duration) {
    apply_to(&SETTING, engine::started().map(|e| &**e), after, None);
}

/// [`apply_setting`] for start-up's settings read, begun after `since` applies ([`applied`]).
/// It runs on its own task, so an idle time applied while it read (a save, the walls review's
/// 20 s) is newer and stays: the read's older value used to land on it (walls vm-guests
/// `review_a_stack_keeps_the_vm_up`: `idle_due` false with nothing held, two minutes after
/// `down`). False when it was left.
pub fn apply_setting_since(since: u64, after: Duration) -> bool {
    apply_to(&SETTING, engine::started().map(|e| &**e), after, Some(since))
}

fn apply_to(slot: &Slot, engine: Option<&VmEngine>, after: Duration, since: Option<u64>) -> bool {
    // One lock over the check and the engine's change, so two applies land in their order.
    let mut s = slot.lock().unwrap_or_else(|p| p.into_inner());
    if since.is_some_and(|since| since != s.0) {
        return false;
    }
    *s = (s.0 + 1, Some(after));
    if let Some(engine) = engine {
        engine.set_idle_time(after);
    }
    true
}

/// At start-up: 60 s later, if Ducky's Podman or Lima folder exists, a machine an earlier
/// run left running gets the idle timer (Linux's Lima VM too). A PC that never used the VM
/// runs no program.
#[allow(clippy::disallowed_methods)] // the sleep is on its own thread
pub fn check_left_running_soon() {
    let _ = std::thread::Builder::new().name("sandbox-vm-left-running".into()).spawn(|| {
        std::thread::sleep(LEFT_RUNNING_AFTER);
        if PodmanDriver::for_this_ducky().set_up_before() {
            engine::global().check_left_running(Instant::now());
        }
    });
}

fn state_name(state: &EngineState) -> &'static str {
    match state {
        EngineState::Absent => "not_set_up",
        EngineState::Starting => "starting",
        EngineState::Ready => "ready",
        EngineState::Sleeping => "stopped",
        EngineState::Stale => "stale",
        EngineState::Refused { .. } => "cannot",
        EngineState::Stopping => "stopping",
    }
}

/// `sandbox_vm` for `ducky_health_snapshot` and the VM status: `{state, containers,
/// progress, engine_update}` (`engine_update`: why a new engine client waits). Starts
/// nothing; on a PC that never set the VM up it runs no program at all. Linux has nothing to
/// set up: with `podman` on PATH the state is its own (`podman --version`, `podman info`).
pub fn health_snapshot() -> Value {
    let engine = engine::started().or_else(|| PodmanDriver::for_this_ducky().set_up_before().then(engine::global));
    let Some(engine) = engine else {
        return json!({"state": "not_set_up", "containers": 0, "progress": "", "engine_update": ""});
    };
    snapshot_of(engine)
}

fn snapshot_of(engine: &VmEngine) -> Value {
    // Jobs read a machine on its way down as asleep; here it is gone only once it is.
    let state = if engine.stopping() { EngineState::Stopping } else { engine.state() };
    let containers = if state == EngineState::Ready { engine.working_containers() } else { 0 };
    json!({"state": state_name(&state), "containers": containers, "progress": engine.progress(), "engine_update": engine.engine_update()})
}

/// The app is closing: stop the machine if this run used it and nothing still works on it
/// ([`VmEngine::stop_at_close`]). Never creates the engine. Blocks for the stop.
pub fn at_shutdown() -> bool {
    engine::started().is_some_and(|engine| engine.stop_at_close())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_counts_from_the_last_hold() {
        let idle = Arc::new(Idle::new(Duration::from_secs(600)));
        let t0 = Instant::now();
        assert!(!idle.due(t0 + Duration::from_secs(3600)), "never used");
        idle.touch(t0);
        let a = idle.hold();
        let b = idle.hold();
        assert_eq!(idle.holds(), 2);
        drop(a);
        assert!(!idle.due(t0 + Duration::from_secs(3600)), "one hold left");
        drop(b);
        let dropped = Instant::now();
        assert!(!idle.due(dropped + Duration::from_secs(599)));
        assert!(idle.due(dropped + Duration::from_secs(600)));
        idle.mark_stopped();
        assert!(!idle.due(dropped + Duration::from_secs(6000)));
    }

    #[test]
    fn a_lease_runs_out_by_itself_and_idle_counts_from_its_end() {
        let idle = Arc::new(Idle::new(Duration::from_secs(600)));
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        idle.touch(t0);
        // Abandoned: nobody gives it back. It holds for its 30 s, then idle counts from there.
        idle.lease(1, at(30));
        assert!(!idle.due(at(29)), "an active lease keeps the machine");
        assert_eq!(idle.holds(), 1);
        assert!(!idle.due(at(30 + 599)), "idle counts from the lease's end, not its start");
        assert!(idle.due(at(30 + 600)));
        assert_eq!(idle.holds(), 0);
        assert!(!idle.end_lease(1, at(700)), "it had run out");
        // Given back early: idle counts from the release.
        idle.lease(2, at(5000));
        assert!(!idle.due(at(4000)));
        assert!(idle.end_lease(2, at(4000)));
        assert!(!idle.due(at(4000 + 599)));
        assert!(idle.due(at(4000 + 600)));
        // A longer lease outlasts a shorter one.
        idle.lease(3, at(6000));
        idle.lease(4, at(9000));
        assert!(!idle.due(at(6000 + 600)), "the other lease still runs");
        assert!(idle.due(at(9000 + 600)));
    }

    #[test]
    fn only_a_machine_this_run_has_not_used_is_adopted() {
        let idle = Arc::new(Idle::new(Duration::from_secs(600)));
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        assert!(idle.adopt(at(60)), "left running by an earlier run");
        assert!(!idle.due(at(659)) && idle.due(at(660)));
        assert!(!idle.adopt(at(100)), "now it is this run's");
        assert!(idle.due(at(660)), "its idle time did not start again");
    }

    /// walls vm-soak-idle (Linux, three runs at 685-688 s): a fixed 30 s look asked the stop up
    /// to 30 s after the idle time. The look after the last use lands on the idle time itself.
    #[test]
    fn the_watch_looks_when_the_idle_time_runs_out_not_up_to_30_s_later() {
        let idle = Arc::new(Idle::new(Duration::from_secs(600)));
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        assert_eq!(idle.next_look(at(0)), LOOK_EVERY, "never used: the usual look");
        idle.touch(t0);
        assert_eq!(idle.next_look(at(0)), LOOK_EVERY, "far from the idle time: the usual look");
        assert_eq!(idle.next_look(at(585)), Duration::from_secs(15), "15 s left: it looks then");
        assert!(!idle.due(at(585)) && idle.due(at(585) + idle.next_look(at(585))), "and then it is due");
        // Every look from the last use lands at most a second past the idle time.
        let mut t = at(0);
        while !idle.due(t) {
            t += idle.next_look(t);
        }
        assert!(t.saturating_duration_since(at(600)) <= LOOK_AT_LEAST, "due at {:?}", t - t0);
        // Due but not stopped yet (a job in flight): never a busy loop.
        assert_eq!(idle.next_look(at(700)), LOOK_AT_LEAST);
        // Held, or a lease running: the usual look.
        let hold = idle.hold();
        assert_eq!(idle.next_look(at(700)), LOOK_EVERY);
        drop(hold);
        idle.lease(9, at(5000));
        assert_eq!(idle.next_look(at(4000)), LOOK_EVERY);
        // The watch sleeps for this look, not for a fixed 30 s.
        let source = include_str!("idle.rs");
        let watch = &source[source.find("pub fn watch(").unwrap()..source.find("static SETTING").unwrap()];
        assert!(watch.contains("std::thread::sleep(engine.next_idle_look(Instant::now()))"), "{watch}");
    }

    #[test]
    fn a_snapshot_reads_without_starting() {
        let (e, fake) = engine::tests::engine(Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = (true, false);
        assert_eq!(snapshot_of(&e), json!({"state": "stopped", "containers": 0, "progress": "", "engine_update": ""}));
        assert_eq!(fake.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        *fake.state.lock().unwrap() = (true, true);
        *fake.ps.lock().unwrap() = r#"[{"Names":["db"],"State":"running"}]"#.into();
        assert_eq!(snapshot_of(&e)["containers"], 1);
    }

    #[test]
    fn saving_30_minutes_changes_the_running_engines_idle_time() {
        let slot = Mutex::new((0, None));
        let (e, fake) = engine::tests::engine(Duration::ZERO, Duration::from_secs(10));
        assert!(apply_to(&slot, Some(&e), Duration::from_secs(30 * 60), None));
        assert_eq!(slot.lock().unwrap().1, Some(Duration::from_secs(30 * 60)), "an engine made later reads it");
        assert_eq!(e.ensure_ready(), Ok(()));
        let t0 = Instant::now();
        assert!(!e.stop_if_idle(t0 + Duration::from_secs(11 * 60)), "ten minutes is no longer the idle time");
        assert!(e.stop_if_idle(t0 + Duration::from_secs(31 * 60)));
        assert_eq!(fake.stops.load(std::sync::atomic::Ordering::SeqCst), 1);
        // No engine yet: only the slot changes.
        assert!(apply_to(&slot, None, Duration::from_secs(60), None));
        assert_eq!(slot.lock().unwrap().1, Some(Duration::from_secs(60)));
    }

    #[test]
    fn start_ups_settings_read_never_lands_on_an_idle_time_set_while_it_read() {
        let slot = Mutex::new((0, None));
        let (e, fake) = engine::tests::engine(Duration::ZERO, Duration::from_secs(10));
        // Start-up counts, then reads the settings on its own task; meanwhile 20 s is applied.
        let since = slot.lock().unwrap().0;
        assert!(apply_to(&slot, Some(&e), Duration::from_secs(20), None));
        // The read ends with the saved 10 minutes: older than the 20 s, so it is left.
        assert!(!apply_to(&slot, Some(&e), IDLE_AFTER, Some(since)), "the read began before the 20 s");
        assert_eq!(slot.lock().unwrap().1, Some(Duration::from_secs(20)));
        assert_eq!(e.ensure_ready(), Ok(()));
        assert!(e.stop_if_idle(Instant::now() + Duration::from_secs(21)), "the engine still stops after 20 s");
        assert_eq!(fake.stops.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Nothing applied while it read: start-up's value counts.
        let since = slot.lock().unwrap().0;
        assert!(apply_to(&slot, None, IDLE_AFTER, Some(since)));
        assert_eq!(slot.lock().unwrap().1, Some(IDLE_AFTER));
    }

    #[test]
    fn shutdown_without_an_engine_does_nothing() {
        // Tests never make the global engine, so this must not create or stop one.
        if super::super::engine::started().is_none() {
            assert!(!at_shutdown());
            assert!(super::super::engine::started().is_none());
        }
        // The close keeps the idle stop's rule (a working container, a job, another Ducky).
        let source = include_str!("idle.rs");
        let body = &source[source.find("pub fn at_shutdown(").unwrap()..source.find("#[cfg(test)]").unwrap()];
        assert!(body.contains("engine.stop_at_close()"), "{body}");
    }
}
