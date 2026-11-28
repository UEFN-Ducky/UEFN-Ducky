//! How much of the PC agents' terminals and sandbox programs may take, together
//! (`frontend/ui_web/terminal/resource_guard.py`): one budget, the commit limit less what
//! everything else holds, a reserve and room for UEFN to grow, split across the live jobs.
//!
//! ponytail: the numbers and the split are here; setting a job object's cap on Windows waits
//! for the job crate the sandbox uses (`Needs:` in R6.4's notes). Until then the caps are
//! Python's: these terminal paths stay on Python.

use std::sync::LazyLock;

use regex::Regex;

pub const CAP_SHARE: f64 = 0.30;
pub const CAP_FLOOR_MB: i64 = 4096;
pub const SHARE_FLOOR_MB: i64 = 1024;
pub const RESERVE_FLOOR_MB: i64 = 4096;
pub const RESERVE_SHARE: f64 = 0.10;
pub const UEFN_HEADROOM_FLOOR_MB: i64 = 4096;
pub const UEFN_HEADROOM_SHARE: f64 = 0.25;
const NEAR_CAP: f64 = 0.95;

/// Commands that run many workers at once; with UEFN open they run at idle priority.
static HEAVY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(pytest|vitest|build_exes|cargo|npm\s+run\s+build|pnpm\s+(run\s+)?build|yarn\s+build)\b").expect("heavy"));

pub fn is_heavy(command: &str) -> bool {
    HEAVY.is_match(command)
}

pub fn uefn_headroom_mb(uefn_mb: i64) -> i64 {
    if uefn_mb > 0 { UEFN_HEADROOM_FLOOR_MB.max((uefn_mb as f64 * UEFN_HEADROOM_SHARE) as i64) } else { 0 }
}

/// What every agent terminal and sandbox program may commit together; never below 0.
pub fn budget_mb(commit_limit_mb: i64, commit_used_mb: i64, agent_used_mb: i64, ram_mb: i64, uefn_mb: i64) -> i64 {
    let outside = (commit_used_mb - agent_used_mb).max(0);
    let reserve = RESERVE_FLOOR_MB.max((ram_mb as f64 * RESERVE_SHARE) as i64);
    (commit_limit_mb - outside - reserve - uefn_headroom_mb(uefn_mb)).max(0)
}

/// One job's share: an equal split, at least SHARE_FLOOR_MB.
pub fn split_mb(budget: i64, jobs: i64) -> i64 {
    SHARE_FLOOR_MB.max(budget.div_euclid(jobs.max(1)))
}

/// Each job's cap: what it holds plus SHARE_FLOOR_MB (smallest first, while the budget
/// lasts), then what is left split equally; at least SHARE_FLOOR_MB.
pub fn fill_mb(budget: i64, used: &[i64]) -> Vec<i64> {
    let n = used.len() as i64;
    let mut caps = vec![0i64; used.len()];
    let mut left = budget.max(0);
    let mut order: Vec<usize> = (0..used.len()).collect();
    order.sort_by_key(|&i| used[i]); // stable, as Python's sorted
    for (k, &i) in order.iter().enumerate() {
        caps[i] = (used[i].max(0) + SHARE_FLOOR_MB).min(left.div_euclid(n - k as i64));
        left -= caps[i];
    }
    caps.into_iter().map(|cap| SHARE_FLOOR_MB.max(cap + left.div_euclid(n.max(1)))).collect()
}

/// One job's cap when the budget can't be measured.
pub fn memory_cap_mb(total_mb: i64) -> i64 {
    total_mb.min(CAP_FLOOR_MB.max((total_mb as f64 * CAP_SHARE) as i64))
}

/// The terminal's peak memory rose to its cap during this command.
pub fn hit_cap(peak_before_mb: i64, peak_after_mb: i64, cap_mb: i64) -> bool {
    cap_mb > 0 && peak_after_mb > peak_before_mb && peak_after_mb as f64 >= cap_mb as f64 * NEAR_CAP
}

/// `budget_mb, jobs, uefn_mb` of the last split (0 = not measured).
#[derive(Clone, Copy, Default)]
pub struct Split {
    pub budget_mb: i64,
    pub jobs: i64,
    pub uefn_mb: i64,
}

pub fn cap_hint(peak_mb: i64, cap_mb: i64, total_mb: i64, split: Split) -> String {
    let gb = |mb: i64| mb as f64 / 1024.0;
    let mut shared = String::new();
    if split.budget_mb != 0 {
        shared = format!(" Agent runs share {:.1} GB across {} terminal(s) and sandbox program(s)", gb(split.budget_mb), split.jobs.max(1));
        shared += &if split.uefn_mb != 0 { format!(", leaving room for UEFN ({:.1} GB).", gb(split.uefn_mb)) } else { ".".to_string() };
    }
    format!(
        "This command reached Ducky's memory cap for an agent terminal ({:.1} GB of {:.1} GB; the PC has {:.0} GB), so Windows refused it more memory.{shared} \
         Do not retry it as is: run less at once (cargo -j 2, pytest -n 2 or without -n, vitest --maxWorkers=2), or test a smaller part (one crate, one test file).",
        gb(peak_mb),
        gb(cap_mb),
        gb(total_mb)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_leaves_a_reserve_and_room_for_uefn() {
        assert_eq!(budget_mb(40_000, 20_000, 5_000, 32_768, 0), 40_000 - 15_000 - 4096);
        assert_eq!(budget_mb(40_000, 20_000, 5_000, 65_536, 12_000), 40_000 - 15_000 - 6553 - 4096);
        assert_eq!(budget_mb(40_000, 20_000, 0, 32_768, 20_000), 40_000 - 20_000 - 4096 - 5000);
        assert_eq!(budget_mb(1_000, 20_000, 0, 16_384, 0), 0);
        assert_eq!(uefn_headroom_mb(0), 0);
    }

    #[test]
    fn idle_jobs_keep_little_and_a_busy_one_gets_the_rest() {
        assert_eq!(split_mb(8000, 4), 2000);
        assert_eq!(split_mb(1000, 4), SHARE_FLOOR_MB);
        assert_eq!(split_mb(8000, 0), 8000);
        // Eight idle shells and one big test run (Nov 6 2026).
        let used = [10, 10, 10, 10, 10, 10, 10, 6000];
        let caps = fill_mb(20_000, &used);
        assert!(caps[..7].iter().all(|cap| *cap < 2000), "{caps:?}");
        assert!(caps[7] > 7000 && caps.iter().sum::<i64>() <= 20_000 + 8, "{caps:?}");
        assert_eq!(fill_mb(0, &[5, 5]), [SHARE_FLOOR_MB, SHARE_FLOOR_MB]);
        assert!(fill_mb(100, &[]).is_empty());
    }

    #[test]
    fn heavy_runs_and_the_cap_are_told() {
        assert!(is_heavy("py -3 -m pytest -q") && is_heavy("CARGO build") && is_heavy("pnpm build") && !is_heavy("git status"));
        assert_eq!(memory_cap_mb(16_384), 4915);
        assert_eq!(memory_cap_mb(8_192), 4096);
        assert_eq!(memory_cap_mb(2_048), 2048);
        assert!(hit_cap(100, 3900, 4096) && !hit_cap(3900, 3900, 4096) && !hit_cap(100, 3000, 4096) && !hit_cap(0, 5000, 0));
        let hint = cap_hint(4000, 4096, 16_384, Split { budget_mb: 10_240, jobs: 3, uefn_mb: 8192 });
        assert!(hint.starts_with("This command reached Ducky's memory cap for an agent terminal (3.9 GB of 4.0 GB; the PC has 16 GB)"), "{hint}");
        assert!(hint.contains(" Agent runs share 10.0 GB across 3 terminal(s) and sandbox program(s), leaving room for UEFN (8.0 GB). Do not retry"));
        assert!(!cap_hint(1, 2, 3, Split::default()).contains("Agent runs share"));
    }
}
