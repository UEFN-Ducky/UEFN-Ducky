//! When Ducky's VM machine may stop: holds keep it up, ten minutes with none stop it, and
//! the app's shutdown stops it too. The clock is passed in, so tests never sleep minutes.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::engine::VmEngine;

/// No hold for this long and the machine stops.
pub const IDLE_AFTER: Duration = Duration::from_secs(10 * 60);
/// How often the watch looks.
pub const LOOK_EVERY: Duration = Duration::from_secs(30);

struct Clock {
    holds: usize,
    last_used: Instant,
    /// This run started or used the machine and has not stopped it since.
    used: bool,
}

pub struct Idle {
    clock: Mutex<Clock>,
    after: Duration,
}

impl Idle {
    pub fn new(after: Duration) -> Idle {
        Idle { clock: Mutex::new(Clock { holds: 0, last_used: Instant::now(), used: false }), after }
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

    pub fn hold(self: &Arc<Self>) -> Hold {
        self.with(|c| c.holds += 1);
        Hold(Arc::clone(self))
    }

    pub fn holds(&self) -> usize {
        self.with(|c| c.holds)
    }

    pub fn used(&self) -> bool {
        self.with(|c| c.used)
    }

    /// Nobody holds a machine this run used, and the last use is `after` old.
    pub fn due(&self, now: Instant) -> bool {
        self.with(|c| c.used && c.holds == 0 && now.saturating_duration_since(c.last_used) >= self.after)
    }

    pub fn mark_stopped(&self) {
        self.with(|c| c.used = false);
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

/// Look every 30 s and stop `engine`'s machine once it has been idle long enough.
pub fn watch(engine: Arc<VmEngine>) {
    let _ = std::thread::Builder::new().name("sandbox-vm-idle".into()).spawn(move || loop {
        std::thread::sleep(LOOK_EVERY);
        engine.tick(Instant::now());
    });
}

/// The app is closing: stop the machine if this run used it. Never creates the engine.
pub fn at_shutdown() -> bool {
    super::engine::started().is_some_and(|engine| engine.stop_now())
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
    fn shutdown_without_an_engine_does_nothing() {
        // Tests never make the global engine, so this must not create or stop one.
        if super::super::engine::started().is_none() {
            assert!(!at_shutdown());
            assert!(super::super::engine::started().is_none());
        }
    }
}
