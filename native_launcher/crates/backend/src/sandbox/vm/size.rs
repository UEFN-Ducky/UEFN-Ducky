//! How big Ducky's Linux VM is and how much one box in it may hold (S6.12).
//!
//! The machine is sized from the PC (`machine_memory_mb`); each box's `--memory` is the
//! smallest of the per-box default, the containers budget (`budget.rs`) and what the guest
//! can spare (`container_cap_mb`). The cluster's machine (S7.9) is sized on its own.

use super::contracts::EngineState;

/// A box's default memory cap (S6.4).
const BOX_DEFAULT_MB: u64 = 4096;
/// The smallest and largest machine Ducky makes.
const MACHINE_MIN_MB: u64 = 2048;
const MACHINE_MAX_MB: u64 = 8192;
/// Left to the guest's own kernel and podman.
const GUEST_RESERVE_MB: u64 = 512;
/// Under this the PC can't spare the smallest machine.
const PC_MIN_MB: u64 = 4096;

/// This PC's memory in MB (0 when the OS won't say).
pub fn pc_total_mb() -> u64 {
    crate::proc::memory().0 / (1024 * 1024)
}

/// The machine's memory: half the PC's, 2 to 8 GB.
pub fn machine_memory_mb(total_mb: u64) -> u64 {
    (total_mb / 2).clamp(MACHINE_MIN_MB, MACHINE_MAX_MB)
}

/// One box's `--memory` in MB: never over the default, the budget, or the guest less its reserve.
pub fn container_cap_mb(machine_mb: u64, budget_mb: u64) -> u64 {
    BOX_DEFAULT_MB.min(budget_mb).min(machine_mb.saturating_sub(GUEST_RESERVE_MB)).max(1)
}

/// The machine to make on a PC with `total_mb`, or the S6.1 refusal when it's too small.
/// `total_mb == 0` (unknown) is not refused: the machine gets the minimum.
pub fn machine_for(total_mb: u64) -> Result<u64, EngineState> {
    if total_mb != 0 && total_mb < PC_MIN_MB {
        return Err(EngineState::Refused {
            reason: "This PC has too little memory for the sandbox VM (4 GB needed).".into(),
            fix: "Use a PC with at least 4 GB of memory.".into(),
        });
    }
    Ok(machine_memory_mb(total_mb))
}

/// The machine's real memory once it runs (S1.9 step 8): WSL may ignore `--memory`, so the
/// guest's own total from `podman info --format json` (`host.memTotal`, bytes) wins over
/// what was asked. Unreadable output keeps `asked_mb`.
pub fn real_machine_mb(asked_mb: u64, podman_info_json: &str) -> u64 {
    serde_json::from_str::<serde_json::Value>(podman_info_json)
        .ok()
        .and_then(|info| info["host"]["memTotal"].as_u64())
        .map(|bytes| bytes / (1024 * 1024))
        .filter(|mb| *mb > 0)
        .unwrap_or(asked_mb)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1024;

    #[test]
    fn a_16_gb_pc_gets_an_8_gb_machine() {
        assert_eq!(machine_memory_mb(16 * GB), 8 * GB);
        assert_eq!(machine_memory_mb(32 * GB), 8 * GB);
    }

    #[test]
    fn an_8_gb_pc_gets_4() {
        assert_eq!(machine_memory_mb(8 * GB), 4 * GB);
    }

    #[test]
    fn a_4_gb_pc_gets_2() {
        assert_eq!(machine_for(4 * GB), Ok(2 * GB));
    }

    #[test]
    fn the_cap_stays_below_the_machines_memory() {
        // 32 GB PC: 8 GB machine, 8 GB budget, box capped at its 4 GB default.
        assert_eq!(container_cap_mb(machine_memory_mb(32 * GB), 8 * GB), 4 * GB);
        // 8 GB laptop: 4 GB guest, 2 GB workload budget.
        assert_eq!(container_cap_mb(machine_memory_mb(8 * GB), 2 * GB), 2 * GB);
        // A big budget on a small guest still leaves the guest its reserve.
        assert_eq!(container_cap_mb(2 * GB, 8 * GB), 2 * GB - GUEST_RESERVE_MB);
        for machine in [2 * GB, 3 * GB, 4 * GB, 8 * GB] {
            assert!(container_cap_mb(machine, u64::MAX) < machine);
        }
    }

    #[test]
    fn a_pc_under_4_gb_is_refused_with_the_reason() {
        match machine_for(3 * GB) {
            Err(EngineState::Refused { reason, .. }) => {
                assert_eq!(reason, "This PC has too little memory for the sandbox VM (4 GB needed).")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn the_real_total_wins_when_wsl_ignores_the_flag() {
        let info = r#"{"host":{"memTotal":3221225472,"cpus":4}}"#; // 3 GB
        let real = real_machine_mb(8 * GB, info);
        assert_eq!(real, 3 * GB);
        assert_eq!(container_cap_mb(real, 8 * GB), 3 * GB - GUEST_RESERVE_MB);
        assert_eq!(real_machine_mb(4 * GB, "not json"), 4 * GB);
        assert_eq!(real_machine_mb(4 * GB, r#"{"host":{}}"#), 4 * GB);
    }
}
