//! A live case's own Linux VM goes with the case. Each case without `WALLS_LIVE_DATA` runs its
//! backend in its own data folder, and the first VM call there makes a Podman machine whose WSL
//! distro (`podman-uefn-ducky-<id>`) outlived the folder: one PC kept 12 of them. The VM of a
//! shared `WALLS_LIVE_DATA` folder, and the person's own, are never touched.
// ponytail: Windows only (the machine is a WSL distro); macOS's Lima VM and the cluster's
// `-k8s` machine when a live case leaves those behind too.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use backend::sandbox::vm::uninstall::{windows_data, windows_machine_env, windows_podman};

/// Whether the VM kept in `app_data` (a backend's `UEFN-Ducky` data folder) is this case's to
/// remove: not one a shared `WALLS_LIVE_DATA` folder holds, and never the person's own
/// (`person` is this test process's real `LOCALAPPDATA`; their data folder is exactly
/// `<person>/UEFN-Ducky`). A case folder under it (a target dir in a Ducky sandbox, as
/// `.../UEFN-Ducky/sandboxes/<chat>/work/target/tmp/...`) is still the case's.
pub fn owns(app_data: &Path, shared: Option<&Path>, person: Option<&Path>) -> bool {
    !shared.is_some_and(|s| app_data.starts_with(s)) && person.is_none_or(|p| app_data != p.join("UEFN-Ducky"))
}

/// Refuses a live run on a person's own Ducky. Its backends keep chat stores of their own and
/// clear sandboxes, so on Dec 24 2026 one deleted the sandboxes of the PC it ran on. `data` is
/// a folder holding `UEFN-Ducky`, `sandboxes` the folder the run keeps its sandboxes in.
/// A GitHub-hosted runner is thrown away afterwards, and there these folders are nobody's.
pub fn refuse_real(data: Option<&Path>, sandboxes: Option<&Path>) -> Result<(), String> {
    let hosted = std::env::var("GITHUB_ACTIONS").is_ok_and(|v| v == "true") && std::env::var("RUNNER_ENVIRONMENT").is_ok_and(|v| v == "github-hosted");
    let home = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|dir| dir.is_absolute());
    let homes: Vec<PathBuf> = ["USERPROFILE", "HOME"].into_iter().filter_map(home).collect();
    refuse_real_in(hosted, &homes, data, sandboxes)
}

fn refuse_real_in(hosted: bool, homes: &[PathBuf], data: Option<&Path>, sandboxes: Option<&Path>) -> Result<(), String> {
    let persons = |dir: &Path| homes.iter().any(|home| ["AppData/Local", ".local/share", "Library/Application Support"].iter().any(|sub| dir == home.join(sub)));
    let base = sandboxes.and_then(Path::parent);
    let real = data.filter(|data| persons(data)).or_else(|| base.filter(|base| backend::sandbox::paths::is_persons_base(base) || base.parent().is_some_and(persons) && base.ends_with("UEFN-Ducky")));
    match real {
        Some(real) if !hosted => Err(format!(
            "{} is an installed Ducky's own folder, and a live run clears sandboxes. Give the run a throwaway LOCALAPPDATA (Linux: XDG_DATA_HOME) and WALLS_LIVE_DATA, and on Windows DUCKY_TESTS_ISOLATED_APPDATA=1 with a throwaway DUCKY_TESTS_SANDBOX_BASE (tests/walls_row.py does)",
            real.display()
        )),
        _ => Ok(()),
    }
}

/// `WALLS_LIVE_DATA`, the data folder whose VM was set up for this run: an absolute folder that
/// exists. A person's own stops the run ([`refuse_real`]).
pub fn live_data() -> Option<PathBuf> {
    let data = std::env::var_os("WALLS_LIVE_DATA").map(PathBuf::from).filter(|p| p.is_absolute() && p.is_dir())?;
    refuse_real(Some(&data), None).unwrap_or_else(|why| panic!("WALLS_LIVE_DATA: {why}"));
    Some(data)
}

#[test]
fn a_live_run_refuses_an_installed_duckys_folders() {
    let home = std::env::temp_dir().join("walls-live-person");
    let homes = [home.clone()];
    let throwaway = home.join("ducky-rows").join("row");
    for sub in ["AppData/Local", ".local/share", "Library/Application Support"] {
        let data = home.join(sub);
        let sandboxes = data.join("UEFN-Ducky").join("sandboxes");
        assert!(refuse_real_in(false, &homes, Some(&data), None).unwrap_err().contains("clears sandboxes"), "{sub}");
        assert!(refuse_real_in(false, &homes, None, Some(&sandboxes)).is_err(), "{sub}");
        assert_eq!(refuse_real_in(true, &homes, Some(&data), Some(&sandboxes)), Ok(()), "a hosted runner is nobody's PC");
        assert_eq!(refuse_real_in(false, &homes, Some(&throwaway.join(sub)), Some(&throwaway.join("sbx").join("sandboxes"))), Ok(()));
    }
    if cfg!(windows) {
        let program_data = std::env::var_os("ProgramData").map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
        let own = program_data.join("UEFN-Ducky-S-1-5-21-1-2-3-1001").join("sandboxes");
        assert!(refuse_real_in(false, &homes, None, Some(&own)).is_err(), "the installed app's base");
        let inside = own.join("chat").join("work").join("sbx").join("sandboxes");
        assert_eq!(refuse_real_in(false, &homes, None, Some(&inside)), Ok(()), "a run inside an agent's sandbox has a base of its own");
    }
}

/// Removes the Podman machine Ducky made in `app_data` when [`owns`] says it is the case's:
/// `podman machine rm -f` with that folder's Podman, else `wsl --unregister` of its distro.
/// Call it after the backend has stopped. Nothing there (no machine was made): nothing to do.
pub fn remove_own_vm(app_data: &Path, shared: Option<&Path>) {
    let person = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from);
    if !cfg!(windows) || !owns(app_data, shared, person.as_deref()) {
        return;
    }
    let Ok(name) = std::fs::read_to_string(windows_data(app_data).join("machine-name")) else { return };
    let machine = name.trim();
    if !machine.starts_with("uefn-ducky-") {
        return;
    }
    let removed = windows_podman(app_data, Path::new("")).is_some_and(|exe| {
        let mut rm = Command::new(exe);
        rm.args(["machine", "rm", "-f", machine]).envs(windows_machine_env(app_data));
        bounded(&mut rm)
    });
    let removed = removed || bounded(Command::new("wsl.exe").args(["--unregister", &format!("podman-{machine}")]));
    eprintln!("walls-live: this case's VM {machine}: {}", if removed { "removed" } else { "could not be removed" });
}

/// Runs `cmd` quietly; true when it ends well within 2 minutes (a hung WSL never holds a case).
fn bounded(cmd: &mut Command) -> bool {
    let Ok(mut child) = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else { return false };
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

#[test]
fn a_case_removes_only_the_vm_it_made() {
    let case = Path::new("C:/temp/wl/case-1/local/UEFN-Ducky");
    let shared = Path::new("C:/work/vmdata");
    let person = Path::new("C:/Users/p/AppData/Local");
    assert!(owns(case, None, Some(person)), "its own folder's VM goes with the case");
    assert!(owns(case, Some(shared), Some(person)), "a shared folder elsewhere changes nothing");
    assert!(!owns(&shared.join("UEFN-Ducky"), Some(shared), Some(person)), "WALLS_LIVE_DATA's VM stays");
    assert!(!owns(&person.join("UEFN-Ducky"), None, Some(person)), "the person's own VM stays");
    let in_sandbox = person.join("UEFN-Ducky/sandboxes/chat/work/target/tmp/desktop-fixture/fx/ducky/local/UEFN-Ducky");
    assert!(owns(&in_sandbox, None, Some(person)), "a case folder inside a Ducky sandbox is the case's");
    // No machine made there: nothing runs, nothing is removed.
    remove_own_vm(&std::env::temp_dir().join("walls-live-no-vm-here"), None);
}
