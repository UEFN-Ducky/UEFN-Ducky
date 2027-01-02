//! The wall clock, since 1970. A PC whose clock stands before that reads 0.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn since_1970() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

/// Seconds, as Python's `time.time()` stamps rows.
pub fn now() -> f64 {
    since_1970().as_secs_f64()
}

/// Whole seconds.
pub fn now_secs() -> u64 {
    since_1970().as_secs()
}

/// Milliseconds.
pub fn now_ms() -> u64 {
    since_1970().as_millis() as u64
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_three_agree() {
        let (secs, ms, now) = (super::now_secs(), super::now_ms(), super::now());
        assert!(secs > 1_700_000_000 && ms / 1000 - secs <= 1 && (now - secs as f64) < 2.0);
    }
}
