//! The app's one sandbox job service (S6.18 wiring). The tab, the agent tools and
//! [`super::project_lifecycle`] start every change through [`operations`], so a retry after a
//! lost reply gets the first job and the journal has one writer.
//!
//! Opened on first use with the VM's engine, a [`FileJournal`] in Ducky's app data and
//! `max_heavy` from the containers budget ([`set_containers_budget`] at app start; automatic
//! otherwise). A journal that can't be opened refuses every job instead of running unjournaled.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use super::operations::{FileJournal, Journal, MemJournal, Operations};
use super::settings::Budget as Row;
use super::tools::agent_actions;
use super::vm::{budget, engine, Engine};

static OPS: OnceLock<Arc<Operations>> = OnceLock::new();
static CONTAINERS: OnceLock<Row> = OnceLock::new();

/// The job journal. Outside every chat's sandbox folder, so a clear or prune never drops it.
pub fn journal_path() -> PathBuf {
    crate::app_data_dir().join("sandbox-operations.jsonl")
}

/// Heavy job slots: the containers budget's cores (automatic: half the PC's threads, at least 2).
pub fn max_heavy(row: Row) -> usize {
    budget::budget(row, 0, budget::pc_threads()).budget.cpus.max(1) as usize
}

/// App start, once settings are loaded: the containers row [`operations`] opens with.
// ponytail: the slot count is fixed for the run; a budget change applies after a restart.
pub fn set_containers_budget(row: Row) {
    let _ = CONTAINERS.set(row);
}

/// The one [`Operations`] for the whole app. The agent tools get the same one.
pub fn operations() -> &'static Operations {
    install(|| {
        let row = CONTAINERS.get().copied().unwrap_or(Row { memory_gb: 0.0, cores: 0 });
        let engine: Arc<dyn Engine> = engine::global().clone();
        let journal: Arc<dyn Journal> = match FileJournal::new(journal_path()) {
            Ok(journal) => Arc::new(journal),
            Err(e) => {
                eprintln!("[sandbox] job journal {} unavailable ({e}); sandbox changes are refused", journal_path().display());
                let refuse = MemJournal::default();
                refuse.set_full(true);
                Arc::new(refuse)
            }
        };
        Operations::open(engine, journal, max_heavy(row))
    })
}

fn install(make: impl FnOnce() -> Operations) -> &'static Operations {
    OPS.get_or_init(|| {
        let ops = Arc::new(make());
        agent_actions::connect_operations(Arc::clone(&ops));
        ops
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::vm::{Capacity, Commands, EngineState, Health, Installer, Recovery, Services, Storage};

    struct Idle;
    impl Commands for Idle {}
    impl Storage for Idle {}
    impl Capacity for Idle {}
    impl Services for Idle {}
    impl Recovery for Idle {}
    impl Installer for Idle {}
    impl Health for Idle {
        fn state(&self) -> EngineState {
            EngineState::Sleeping
        }
    }

    #[test]
    fn the_tab_and_the_tools_share_one_operations() {
        let tab = install(|| Operations::open(Arc::new(Idle), Arc::new(MemJournal::default()), 1));
        let tools = agent_actions::operations().expect("the tools were handed the operations");
        assert!(std::ptr::eq(tab, &*tools));
        assert!(std::ptr::eq(tab, operations()), "a second call must not open another");
    }

    #[test]
    fn heavy_slots_follow_the_containers_budget() {
        assert_eq!(max_heavy(Row { memory_gb: 0.0, cores: 3 }), 3);
        assert!(max_heavy(Row { memory_gb: 0.0, cores: 0 }) >= 2, "automatic is at least 2");
    }
}
