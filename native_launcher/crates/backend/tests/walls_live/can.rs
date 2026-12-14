//! What this machine can run: native walls, Ducky's Linux VM in their place, or neither.
//!
//! Always read from the product (its native probe and its VM's state, joined by its own
//! `walls::select`), never from the OS name. A case whose subject cannot exist here ends as
//! "unsupported here": printed with the product's reason and counted, never a silent pass, and
//! never where native walls are required (`WALLS_LIVE_REQUIRE_NATIVE=1`).

use super::support::DataRoot;
use backend::sandbox::vm;
use backend::sandbox::walls::Level;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Can {
    /// This OS's own walls hold.
    Native,
    /// No native walls; Ducky's Linux VM is set up and stands in.
    Vm,
    /// No walls at all, with the product's reason and fix.
    Neither(String),
}

/// The product's level as what can run.
pub fn of(level: &Level) -> Can {
    match level {
        Level::Native => Can::Native,
        Level::Vm => Can::Vm,
        Level::Missing(why) => Can::Neither(why.clone()),
        Level::Off => Can::Neither("the sandbox walls are switched off (DUCKY_SANDBOX_WALLS=off)".into()),
    }
}

/// What this machine can run: the product's native probe (in `root`) and the state of the VM
/// this process's Ducky data holds, read without waking it.
// ponytail: the VM is the one in this process's own data folder. A run whose `WALLS_LIVE_DATA`
// is another folder answers Neither here; read that folder's VM when such a run exists.
pub fn here(root: &DataRoot) -> Can {
    let vm = match vm::production() {
        Some(engine) => super::guests::vm_req(engine.as_ref()),
        None => vm::req_from(None),
    };
    of(&super::guests::level_with(vm, root, false))
}

/// `WALLS_LIVE_REQUIRE_NATIVE=1`: this host must hold native walls.
pub fn require_native() -> bool {
    std::env::var("WALLS_LIVE_REQUIRE_NATIVE").is_ok_and(|v| v == "1")
}

/// The data folder whose VM was set up for this run (`WALLS_LIVE_DATA`): Ducky's data is
/// `UEFN-Ducky` in it. Never guessed: without it no case touches a VM outside its own root.
pub fn vm_data() -> Option<PathBuf> {
    std::env::var_os("WALLS_LIVE_DATA").map(PathBuf::from).filter(|p| p.is_absolute() && p.is_dir())
}

/// Where a case whose subject is the VM runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// In the case's own data root, as on a PC with native walls.
    Own,
    /// Against the VM that was set up, in this data folder.
    Shared(PathBuf),
    /// Its subject cannot exist here: the reason.
    Nowhere(String),
}

pub fn place(can: Can, vm_data: Option<PathBuf>) -> Place {
    match (can, vm_data) {
        (Can::Native, _) => Place::Own,
        (Can::Vm, Some(data)) => Place::Shared(data),
        (Can::Vm, None) => Place::Nowhere("no native walls here, and WALLS_LIVE_DATA does not name the data folder whose Linux VM was set up".into()),
        (Can::Neither(why), _) => Place::Nowhere(why),
    }
}

/// Cases that ended "unsupported here" in this process.
static UNSUPPORTED: AtomicUsize = AtomicUsize::new(0);

/// Every "unsupported here" line holds this, so a log's lines can be counted.
pub const UNSUPPORTED_HERE: &str = "unsupported here:";

/// `case` cannot run here for `why` (a reason that is not about the walls: no desktop, …):
/// printed and counted.
pub fn unsupported(case: &str, why: &str) {
    let n = UNSUPPORTED.fetch_add(1, Ordering::SeqCst) + 1;
    eprintln!("walls-live: {case} ... {UNSUPPORTED_HERE} {why} ({n} unsupported in this run so far)");
}

/// Every line of a container case that ended on Linux holds this (the CI job reads it).
pub const NOT_ON_LINUX: &str = "not in this version on Linux";

/// Why a container case ends on Linux, in the product's own sentence; `None` on another OS.
pub fn no_containers(linux: bool) -> Option<String> {
    linux.then(|| format!("{NOT_ON_LINUX}: {}", vm::NO_CONTAINERS_ON_LINUX))
}

/// `false`: `case` needs containers and this is Linux, where this version has none. It ended
/// "unsupported here" before it started anything. An engine that would start one fails it.
pub fn containers_here(case: &str) -> bool {
    let Some(why) = no_containers(cfg!(target_os = "linux")) else { return true };
    if let Some(engine) = vm::production() {
        let state = engine.state();
        assert!(matches!(&state, vm::EngineState::Refused { reason, .. } if reason == vm::NO_CONTAINERS_ON_LINUX), "walls-live: {case}: Linux has no containers in this version, yet the engine is {state:?}");
    }
    unsupported(case, &why);
    false
}

/// The line for a case that has no walls to run in, or the failure where native walls are
/// required: required native walls never turn into "unsupported".
pub fn without_walls(required: bool, why: &str) -> Result<String, String> {
    if required {
        return Err(format!("native walls are required on this host (WALLS_LIVE_REQUIRE_NATIVE=1): {why}"));
    }
    Ok(why.to_string())
}

/// [`unsupported`] for a case with no walls to run in; a failure where native walls are required.
pub fn unsupported_without_walls(case: &str, why: &str) {
    match without_walls(require_native(), why) {
        Ok(why) => unsupported(case, &why),
        Err(failure) => panic!("walls-live: {case}: {failure}"),
    }
}

/// Where the VM-subject case `case` runs on this machine: `Some(None)` in its own root,
/// `Some(Some(data))` against the VM set up in `data`, `None` when it ended unsupported.
pub fn place_vm_case(case: &str, root: &DataRoot) -> Option<Option<PathBuf>> {
    match place(here(root), vm_data()) {
        Place::Own => Some(None),
        Place::Shared(data) => {
            eprintln!("walls-live: {case}: no native walls here; running against the Linux VM set up in {}", data.display());
            Some(Some(data))
        }
        Place::Nowhere(why) => {
            unsupported_without_walls(case, &why);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_products_level_gives_one_of_three_answers() {
        assert_eq!(of(&Level::Native), Can::Native);
        assert_eq!(of(&Level::Vm), Can::Vm);
        let fix = "This Windows can't start the walls: PSEC is not enabled. Turn on WSL to use Ducky's Linux VM instead.";
        assert_eq!(of(&Level::Missing(fix.into())), Can::Neither(fix.into()), "the product's own reason, word for word");
        assert!(matches!(of(&Level::Off), Can::Neither(why) if why.contains("switched off")));
    }

    #[test]
    fn a_vm_case_runs_in_its_own_root_on_the_set_up_vm_or_nowhere() {
        let data = PathBuf::from("/data");
        assert_eq!(place(Can::Native, Some(data.clone())), Place::Own, "native walls: as before, whatever else is set");
        assert_eq!(place(Can::Native, None), Place::Own);
        assert_eq!(place(Can::Vm, Some(data.clone())), Place::Shared(data.clone()));
        assert!(matches!(place(Can::Vm, None), Place::Nowhere(why) if why.contains("WALLS_LIVE_DATA")), "never a guessed data folder");
        assert_eq!(place(Can::Neither("no walls: turn on WSL".into()), Some(data)), Place::Nowhere("no walls: turn on WSL".into()));
    }

    #[test]
    fn a_container_case_ends_on_linux_only_with_the_products_sentence() {
        let why = no_containers(true).expect("Linux has no containers in this version");
        assert!(why.starts_with(NOT_ON_LINUX) && why.contains(vm::NO_CONTAINERS_ON_LINUX), "{why}");
        assert_eq!(no_containers(false), None, "Windows and macOS run their container cases");
        assert_eq!(containers_here("can::plain"), !cfg!(target_os = "linux"));
        // The product's sentence never holds the CI marker itself: a refusal that is shown is not a skip.
        assert!(!vm::NO_CONTAINERS_ON_LINUX.contains(NOT_ON_LINUX));
    }

    #[test]
    fn required_native_walls_never_turn_into_unsupported() {
        let failure = without_walls(true, "PSEC is not enabled").unwrap_err();
        assert!(failure.contains("WALLS_LIVE_REQUIRE_NATIVE=1") && failure.contains("PSEC is not enabled"), "{failure}");
        assert_eq!(without_walls(false, "PSEC is not enabled").unwrap(), "PSEC is not enabled");
        assert!(UNSUPPORTED_HERE.starts_with("unsupported here"));
    }
}
