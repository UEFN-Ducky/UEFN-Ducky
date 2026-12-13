//! The containers and clusters budgets as numbers for this PC (S6.13).
//!
//! Settings keeps 0 as automatic (`settings.rs`); here automatic becomes a quarter of the
//! PC's memory (2 to 8 GB) and half its threads for containers, 4 GB and 2 cores for a cluster.

use super::contracts::Budget;
use crate::sandbox::settings::Budget as Setting;

const AUTO_MIN_MB: u64 = 2048;
const AUTO_MAX_MB: u64 = 8192;
const CLUSTER_MB: u64 = 4096;
const CLUSTER_CPUS: u32 = 2;

/// This PC's threads (1 when the OS won't say).
pub fn pc_threads() -> u32 {
    std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1)
}

/// The containers budget: the person's row, or automatic for a PC with `total_mb` and `threads`.
pub fn containers(row: Setting, total_mb: u64, threads: u32) -> Budget {
    resolve(row, (total_mb / 4).clamp(AUTO_MIN_MB, AUTO_MAX_MB), (threads / 2).max(1))
}

/// The clusters budget: the person's row, or 4 GB and 2 cores.
pub fn clusters(row: Setting) -> Budget {
    resolve(row, CLUSTER_MB, CLUSTER_CPUS)
}

fn resolve(row: Setting, auto_mb: u64, auto_cpus: u32) -> Budget {
    Budget {
        memory_mb: if row.memory_gb > 0.0 { (row.memory_gb * 1024.0) as u64 } else { auto_mb },
        cpus: if row.cores > 0 { row.cores } else { auto_cpus },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTO: Setting = Setting { memory_gb: 0.0, cores: 0 };

    #[test]
    fn automatic_is_a_quarter_of_memory_and_half_the_threads() {
        assert_eq!(containers(AUTO, 16 * 1024, 12), Budget { memory_mb: 4096, cpus: 6 });
        assert_eq!(containers(AUTO, 8 * 1024, 1), Budget { memory_mb: 2048, cpus: 1 });
        assert_eq!(containers(AUTO, 64 * 1024, 32).memory_mb, 8192);
    }

    #[test]
    fn a_set_row_wins_per_field() {
        let row = Setting { memory_gb: 6.0, cores: 0 };
        assert_eq!(containers(row, 16 * 1024, 8), Budget { memory_mb: 6144, cpus: 4 });
        assert_eq!(clusters(AUTO), Budget { memory_mb: 4096, cpus: 2 });
        assert_eq!(clusters(Setting { memory_gb: 0.0, cores: 3 }), Budget { memory_mb: 4096, cpus: 3 });
    }
}
