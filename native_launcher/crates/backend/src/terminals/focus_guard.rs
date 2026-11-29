//! While an agent's terminal command runs, no window it opens takes the person's focus
//! (`frontend/ui_web/terminal/focus_guard.py`).
//!
//! A program started from Ducky's terminals inherits Ducky's right to come to the front, so
//! Ducky locks the foreground (`LockSetForegroundWindow`) for the command's run. Windows
//! lifts the lock itself the moment the person presses Alt or clicks another window, so it
//! never traps them.
//!
//! ponytail: guards commands the agent waits for; a background command's later windows are
//! the hard rule's job ("No windows on the person's screen").

use std::sync::Mutex;

static HOLDERS: Mutex<usize> = Mutex::new(0);

#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn LockSetForegroundWindow(code: u32) -> i32;
}

/// Succeeds only when Ducky is the foreground process; otherwise the person is in another
/// app, and a new window can't take the focus from there anyway.
fn set_locked(on: bool) -> bool {
    #[cfg(windows)]
    {
        // SAFETY: a plain call with LSFW_LOCK (1) or LSFW_UNLOCK (2).
        unsafe { LockSetForegroundWindow(if on { 1 } else { 2 }) != 0 }
    }
    #[cfg(not(windows))]
    {
        let _ = on;
        false
    }
}

/// Nested and concurrent runs share one lock; the last one out unlocks.
pub struct NoFocusSteal(());

impl NoFocusSteal {
    pub fn hold() -> Self {
        Self::hold_with(set_locked)
    }

    fn hold_with(lock: fn(bool) -> bool) -> Self {
        let mut holders = HOLDERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *holders += 1;
        if *holders == 1 {
            lock(true);
        }
        NoFocusSteal(())
    }
}

impl Drop for NoFocusSteal {
    fn drop(&mut self) {
        let mut holders = HOLDERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *holders = holders.saturating_sub(1);
        if *holders == 0 {
            set_locked(false);
        }
    }
}

/// How many runs hold the lock now.
pub fn holders() -> usize {
    *HOLDERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_runs_share_one_lock_and_the_last_one_out_lets_go() {
        let before = holders();
        let outer = NoFocusSteal::hold_with(|_| false);
        {
            let _inner = NoFocusSteal::hold_with(|_| false);
            assert_eq!(holders(), before + 2);
        }
        assert_eq!(holders(), before + 1);
        drop(outer);
        assert_eq!(holders(), before);
    }
}
