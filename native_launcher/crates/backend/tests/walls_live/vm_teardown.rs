//! A live case's own Linux VM goes with the case. Each case without `WALLS_LIVE_DATA` runs its
//! backend in its own data folder, and the first VM call there makes a Podman machine whose WSL
//! distro (`podman-uefn-ducky-<id>`) outlived the folder: one PC kept 12 of them. The VM of a
//! shared `WALLS_LIVE_DATA` folder, and the person's own, are never touched.
// ponytail: Windows only (the machine is a WSL distro); macOS's Lima VM and the cluster's
// `-k8s` machine when a live case leaves those behind too.

use std::path::Path;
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
