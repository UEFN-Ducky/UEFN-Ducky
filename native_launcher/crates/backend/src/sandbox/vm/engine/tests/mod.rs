#[test]
fn every_engine_program_starts_without_a_console_window() {
    for (file, source) in [("engine.rs", SOURCE), ("windows.rs", include_str!("../../windows.rs"))] {
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        let lines: Vec<&str> = code.lines().collect();
        for (i, line) in lines.iter().enumerate().filter(|(_, l)| l.contains("Command::new(") && !l.trim_start().starts_with("//")) {
            let near = lines[i..(i + 8).min(lines.len())].join("\n");
            assert!(near.contains("no_window("), "{file}:{}: a program started without no_window: {line}", i + 1);
        }
    }
    // `EngineCmd::command` (every podman.exe and limactl, `image_archive`'s runner too) and
    // `run_limited`'s `run_with_code` (whatever it is handed) both apply it.
    let body = SOURCE;
    let command = &body[body.find("pub fn command<S").unwrap()..];
    assert!(command[..command.find("\n    }\n").unwrap()].contains("no_window(&mut cmd)"));
    let run = &body[body.find("pub fn run_with_code(").unwrap()..];
    assert!(run[..run.find("\n}\n").unwrap()].contains("no_window(&mut cmd)"));
}

use super::*;
use std::sync::atomic::{AtomicU32, Ordering};

/// A look that began with the machine up and ended after a stop finished is not the state:
/// the next read waits for a look of this round and answers Stopped, never the old Ready.
/// The probe runs only when the test opens it (no timing: a slow runner can't reorder it).
#[test]
fn a_look_from_before_a_stop_is_never_the_state_after_it() {
    use std::sync::atomic::{AtomicBool, AtomicU64};
    static LOOK: super::super::pod_stats::Look<(u64, MachineState)> = super::super::pod_stats::Look::new();
    static ROUND: AtomicU64 = AtomicU64::new(0);
    static UP: AtomicBool = AtomicBool::new(true);
    static OPEN: AtomicBool = AtomicBool::new(false);
    static BEGUN: AtomicU32 = AtomicU32::new(0);
    let round = || ROUND.load(Ordering::SeqCst);
    // Reads the machine when it begins, answers once the test opens it (a slow engine).
    let probe = || {
        let up = UP.load(Ordering::SeqCst);
        BEGUN.fetch_add(1, Ordering::SeqCst);
        let began = std::time::Instant::now();
        while !OPEN.load(Ordering::SeqCst) {
            assert!(began.elapsed() < Duration::from_secs(30), "nobody let the look go in 30 s");
            std::thread::sleep(Duration::from_millis(1));
        }
        if up { MachineState::Ready } else { MachineState::Stopped }
    };
    let wait = |done: &dyn Fn() -> bool| {
        let end = std::time::Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(std::time::Instant::now() < end, "the look never got there");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let short = Duration::from_millis(20);
    assert_eq!(look_this_round(&LOOK, [short, short], round, probe), None, "no look has ended yet");
    // That look has read the machine up (and its round) before the stop below.
    wait(&|| BEGUN.load(Ordering::SeqCst) == 1);
    // The stop ends while that look still runs: its Ready is from the round before.
    UP.store(false, Ordering::SeqCst);
    ROUND.fetch_add(1, Ordering::SeqCst);
    OPEN.store(true, Ordering::SeqCst);
    wait(&|| !LOOK.in_flight());
    assert_eq!(look_this_round(&LOOK, [short, Duration::from_secs(10)], round, probe), Some(MachineState::Stopped));
    // A look of this round stands as the last look while the next one is slow.
    OPEN.store(false, Ordering::SeqCst);
    assert_eq!(look_this_round(&LOOK, [short, short], round, probe), Some(MachineState::Stopped));
    OPEN.store(true, Ordering::SeqCst);
    wait(&|| !LOOK.in_flight());
}

#[test]
fn the_ready_threads_wait_needs_no_runtime() {
    // As the `sandbox-vm-ready` thread runs it: a plain thread, no Tokio runtime entered.
    let done = std::thread::spawn(|| {
        assert!(tokio::runtime::Handle::try_current().is_err(), "this thread has no runtime");
        block_limited(Duration::from_secs(5), async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            7
        })
    })
    .join()
    .expect("the wait panicked on a thread with no runtime");
    assert_eq!(done.ok(), Some(7));
    let late = std::thread::spawn(|| block_limited(Duration::from_millis(20), std::future::pending::<()>())).join().expect("no panic");
    assert!(matches!(late, Err(VmError::TimedOut { after }) if after == Duration::from_millis(20)), "a wait past its limit is TimedOut");
    assert!(SOURCE.contains("let answer = block_limited(SETUP_LIMIT, super::super::windows::at(self.paths.options(), super::super::windows::ensure_ready()))?;"), "windows_ready waits through block_limited");
}

fn paths() -> Paths {
    Paths { tools_root: PathBuf::from("/d/tools/sandbox"), app_data: PathBuf::from("/d/data"), lima_home: PathBuf::from("/u/.ducky-lima") }
}

#[test]
fn a_lima_pc_file_goes_into_the_guest_over_stdin_never_argv() {
    let dir = std::env::temp_dir().join(format!("ducky-guest-file-{}", crate::api::uuid4()));
    std::fs::create_dir_all(&dir).unwrap();
    let host = dir.join("auth.json");
    std::fs::write(&host, "{\"auths\":{\"r\":{\"auth\":\"c2VjcmV0\"}}}").unwrap();
    let args: Vec<String> = ["pull", "--authfile", &host.to_string_lossy(), "busybox"].map(String::from).to_vec();
    for os in [Os::Linux, Os::MacOs] {
        let (cmd, out, stdin) = podman_with_host_file(os, &paths(), "ducky-x", &args, "--authfile").unwrap();
        assert_eq!(cmd.first_args, ["shell", "ducky-x"], "{os:?}: limactl shell runs the script, not podman");
        assert_eq!(&out[..4], ["sh", "-c", GUEST_FILE_SCRIPT, "ducky"], "{os:?}");
        assert_eq!(&out[4..], ["pull", "--authfile", GUEST_FILE, "busybox"], "{os:?}");
        assert!(!out.iter().any(|a| a.contains(&*host.to_string_lossy()) || a.contains("c2VjcmV0")), "{os:?}: {out:?}");
        assert_eq!(stdin.unwrap(), std::fs::read(&host).unwrap(), "{os:?}");
        // A call that names no file (inspect) is plain podman.
        let plain: Vec<String> = ["image", "inspect", "busybox"].map(String::from).to_vec();
        assert_eq!(podman_with_host_file(os, &paths(), "ducky-x", &plain, "--authfile").unwrap().1, plain, "{os:?}");
    }
    assert!(GUEST_FILE_SCRIPT.contains(&format!("= {GUEST_FILE} ]")));
    // Windows' remote client reads the PC's file: unchanged.
    let (cmd, out, stdin) = podman_with_host_file(Os::Windows, &paths(), "ducky-x", &args, "--authfile").unwrap();
    assert_eq!((cmd, out, stdin), (podman(Os::Windows, &paths(), "ducky-x"), args.clone(), None));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The guest script, run here with a fake `podman`: the file is there, private, while
/// Podman runs, carries the bytes from stdin, and is gone after success and failure.
#[cfg(unix)]
#[test]
fn the_guest_copy_is_private_while_podman_runs_and_gone_after_success_and_failure() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    let dir = std::env::temp_dir().join(format!("ducky-guest-run-{}", crate::api::uuid4()));
    let (bin, run) = (dir.join("bin"), dir.join("run"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let fake = bin.join("podman");
    let seen = dir.join("seen");
    // The mode as GNU `stat` (Linux) prints it, else as BSD `stat` (macOS) does.
    let mode = "{ stat -c %a \"$f\" 2>/dev/null || stat -f %Lp \"$f\"; }";
    std::fs::write(&fake, format!("#!/bin/sh\nf=$2\n{mode} > '{0}'\ncat \"$f\" >> '{0}'\n[ \"$1\" = ok ]\n", seen.display())).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    for (verb, succeeds) in [("ok", true), ("fail", false)] {
        let mut child = std::process::Command::new("sh")
            .args(["-c", GUEST_FILE_SCRIPT, "ducky", verb, GUEST_FILE])
            .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
            .env("XDG_RUNTIME_DIR", &run)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"secret-bytes").unwrap();
        assert_eq!(child.wait().unwrap().success(), succeeds, "{verb}: podman's own status");
        assert_eq!(std::fs::read_to_string(&seen).unwrap(), "600\nsecret-bytes", "{verb}");
        assert_eq!(std::fs::read_dir(&run).unwrap().count(), 0, "{verb}: the guest copy is removed");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn podman_is_called_the_right_way_per_os() {
    let p = paths();
    let win = podman(Os::Windows, &p, "uefn-ducky-1a2b3c4d");
    assert_eq!(win.program, p.tools_root.join("podman").join("podman.exe"), "no saved podman-exe: the tools folder's");
    assert!(win.first_args.is_empty());
    let home = path_str(&windows_data(&p).join("home"));
    assert!(win.env.contains(&("USERPROFILE".into(), home)));
    assert!(!win.env.iter().any(|(k, _)| k == "XDG_CONFIG_HOME"), "Podman ignores it on Windows");
    assert!(win.env.contains(&("CONTAINER_CONNECTION".into(), "uefn-ducky-1a2b3c4d".into())));

    // Linux: inside Ducky's Lima VM, as on the Mac; never the PC's own `podman`.
    assert_eq!(podman(Os::Linux, &p, "ducky-1"), podman(Os::MacOs, &p, "ducky-1"));
    assert_eq!(machine_tool(Os::Linux, &p), limactl(&p));

    let mac = podman(Os::MacOs, &p, "ducky-1");
    assert_eq!(mac.program, p.tools_root.join(format!("lima-{}", super::super::macos::LIMA_VERSION)).join("bin").join("limactl"), "the folder the pinned download unpacks into");
    assert_eq!(mac.first_args, ["shell", "ducky-1", "podman"]);
    assert_eq!(mac.env, [("LIMA_HOME".to_string(), "/u/.ducky-lima".to_string())]);

    let cmd = mac.command(&["ps", "--all"]);
    let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert_eq!(args, ["shell", "ducky-1", "podman", "ps", "--all"]);
    // `podman machine ...` must not name a connection.
    assert!(!machine_tool(Os::Windows, &p).env.iter().any(|(k, _)| k == "CONTAINER_CONNECTION"));
}

#[test]
fn podman_never_gets_a_sandbox_environment() {
    let p = paths();
    // Windows: the moved profile `windows::machine_env` builds (PATH is Ducky's own plus
    // Podman, OpenSSH and System32).
    // `PODMAN_COMPOSE_PROVIDER`: Ducky's pinned compose in its tools folder, never the PC's.
    let allowed = ["USERPROFILE", "HOME", "APPDATA", "XDG_DATA_HOME", "TEMP", "TMP", "PATH", "CONTAINER_CONNECTION", "LIMA_HOME", "PODMAN_COMPOSE_PROVIDER"];
    for os in [Os::Windows, Os::Linux, Os::MacOs] {
        let cmd = podman(os, &p, "ducky-1").command(&["info"]);
        for (k, v) in cmd.get_envs() {
            let k = k.to_string_lossy();
            assert!(allowed.contains(&k.as_ref()), "{os:?} sets {k}");
            let v = v.map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
            if k != "PATH" && k != "PODMAN_COMPOSE_PROVIDER" {
                assert!(!v.contains("sandboxes"), "{os:?} {k} points into a sandbox: {v}");
            }
        }
        assert!(cmd.get_current_dir().is_none());
    }
}

#[test]
fn a_test_ducky_gets_its_own_machine_name() {
    let person = machine_name(Path::new("C:/Users/a/AppData/Local/UEFN-Ducky"));
    let test = machine_name(Path::new("C:/Temp/ducky-tests-1234"));
    assert_ne!(person, test);
    assert!(person.starts_with("ducky-") && person.len() == "ducky-".len() + 12);
    assert_eq!(person, machine_name(Path::new("C:/Users/a/AppData/Local/UEFN-Ducky/")));
    assert_eq!(person, machine_name(Path::new("C:\\Users\\a\\AppData\\Local\\UEFN-Ducky")));
}

#[test]
fn on_windows_the_engine_uses_the_machine_windows_rs_made() {
    let root = std::env::temp_dir().join(format!("ducky-engine-win-{}", crate::api::uuid4()));
    let p = Paths { tools_root: root.join("tools"), app_data: root.join("data"), lima_home: root.join("lima") };
    let data = windows_data(&p);
    // windows.rs names the machine once per install and saves where its podman.exe is.
    let name = super::super::windows::machine_name(&data);
    let exe = root.join("zip").join("usr").join("bin").join("podman.exe");
    std::fs::write(data.join("podman-exe"), exe.to_string_lossy().as_bytes()).unwrap();

    let driver = PodmanDriver::new(Os::Windows, p.clone());
    assert_eq!(driver.machine, name);
    assert!(name.starts_with("uefn-ducky-"));
    let bin = exe.parent().unwrap();
    let tool = machine_tool(Os::Windows, &p);
    assert_eq!(tool.program, exe);
    assert_eq!(tool.env, super::super::windows::machine_env(&data, bin));
    let run = podman(Os::Windows, &p, &driver.machine);
    assert_eq!(run.program, exe);
    let args = vec!["ps".to_string()];
    assert_eq!(run.env, super::super::windows::call_env(&super::super::windows::machine_env(&data, bin), &name, &args));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_chats_own_machine_has_its_own_name_folder_and_locks_and_the_shared_one_keeps_its_own() {
    let shared = Paths::this_ducky();
    // The shared one: exactly the names and folders of a Ducky without own machines.
    assert_eq!(Paths::of(&Machine::Shared), shared);
    assert_eq!(shared.app_data, crate::app_data_dir());
    assert_eq!(shared.options(), MachineOptions::this_ducky());
    let one = |chat: &str| Machine::own(chat).unwrap();
    let (a, b) = (Paths::of(&one("chat-a")), Paths::of(&one("chat-b")));
    assert_eq!(a.app_data, shared.app_data.join("machines").join("chat-a"));
    assert_eq!((&a.tools_root, &a.lima_home), (&shared.tools_root, &shared.lima_home), "one download, one Lima home");
    for os in [Os::Linux, Os::MacOs] {
        let names: HashSet<String> = [&shared, &a, &b].map(|paths| machine_for(os, paths)).into();
        assert_eq!(names.len(), 3, "{names:?}");
        assert!(names.contains(&machine_name(&crate::app_data_dir())));
        assert!(names.iter().all(|name| super::super::uninstall::is_duckys_machine(name)), "a removal knows them: {names:?}");
        let locks: HashSet<PathBuf> = [&shared, &a, &b].map(|paths| PodmanDriver::new(os, paths.clone()).bring_up_dir()).into();
        assert_eq!(locks.len(), 3, "{locks:?}");
    }
    // An id names a folder: never one outside `machines`.
    for bad in ["", "..", "a/b", r"a\b", "a.b", "C:", "a b", &"x".repeat(65)] {
        assert_eq!(Machine::own(bad), None, "{bad:?}");
    }
    assert_eq!((Machine::Shared.chat(), one("chat-a").chat()), (None, Some("chat-a")));
}

#[test]
#[allow(clippy::disallowed_methods)] // the test's own temp folder
fn own_machines_are_found_again_by_their_folders() {
    let data = lock_dir("kept");
    assert!(own_machines_in(&data).is_empty());
    for dir in ["chat-b", "chat-a", "not a chat"] {
        std::fs::create_dir_all(data.join("machines").join(dir)).unwrap();
    }
    std::fs::write(data.join("machines").join("file"), "").unwrap();
    assert_eq!(own_machines_in(&data), [Machine::Own("chat-a".into()), Machine::Own("chat-b".into())]);
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
#[allow(clippy::disallowed_methods)] // the test's own temp folder
fn one_machine_stops_while_the_other_runs() {
    let ((a, first), (b, second)) = (engine(Duration::ZERO, Duration::from_secs(10)), engine(Duration::ZERO, Duration::from_secs(10)));
    no_inventory(&a);
    no_inventory(&b);
    assert_eq!((a.ensure_ready(), b.ensure_ready()), (Ok(()), Ok(())));
    let _busy = b.hold();
    let later = Instant::now() + Duration::from_secs(3600);
    assert!(a.stop_if_idle(later) && !b.stop_if_idle(later), "each has its own idle time and holds");
    assert_eq!((first.stops.load(Ordering::SeqCst), second.stops.load(Ordering::SeqCst)), (1, 0));
    assert_eq!((a.machine_state(), b.machine_state()), (MachineState::Stopped, MachineState::Ready));
    // The share of the machine that says who uses it is per machine too.
    let (one, two) = (lock_dir("one"), lock_dir("two"));
    note_user_in(&here(one.clone()).user, &one);
    assert!(here(one.clone()).user.lock().unwrap().is_some() && here(two).user.lock().unwrap().is_none());
    drop(here(one.clone()).user.lock().unwrap().take());
    let _ = std::fs::remove_dir_all(&one);
}

#[test]
fn a_pc_without_room_starts_no_further_machine_and_keeps_the_one_that_runs() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    no_inventory(&e);
    fake.no_room.store(true, Ordering::SeqCst);
    for made in [false, true] {
        *fake.state.lock().unwrap() = (made, false);
        assert!(matches!(e.ensure_ready(), Err(VmError::Refused { reason, .. }) if reason == "too little memory"), "{made}");
    }
    assert_eq!((fake.set_up.load(Ordering::SeqCst), fake.starts.load(Ordering::SeqCst)), (0, 0));
    // One that runs is used as it is; with room again the next try starts it.
    *fake.state.lock().unwrap() = (true, true);
    assert_eq!(e.ensure_ready(), Ok(()));
    *fake.state.lock().unwrap() = (true, false);
    fake.no_room.store(false, Ordering::SeqCst);
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
    // The shared machine is never asked.
    assert_eq!(PodmanDriver::for_this_ducky().room(), Ok(()));
}

#[test]
fn a_read_from_before_another_machines_stop_is_looked_at_again() {
    let (e, _fake) = engine(Duration::ZERO, Duration::from_secs(10));
    no_inventory(&e);
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(e.ensure_ready(), Ok(()));
    assert!(e.ready_lately());
    e.look_again();
    assert!(!e.ready_lately());
}

#[test]
fn windows_ready_records_the_safety_flags() {
    let source = SOURCE;
    let start = source.find("fn windows_ready(&self)").expect("windows_ready");
    let body = &source[start..start + source[start..].find("\n    }\n").expect("end of windows_ready")];
    let recorded = body.find("super::record_safety_of(&self.which, &answer)").expect("the answer is recorded");
    assert!(recorded > body.find("super::windows::ensure_ready()").expect("Windows' ensure_ready"));
    assert!(recorded < body.find("match answer").expect("the match on the answer"), "before ok and refusal split");
    assert_eq!(body.matches("ensure_ready()").count(), 1, "no extra start");
}

#[test]
fn linux_and_macos_were_set_up_when_their_lima_vm_folder_is_there() {
    let dir = std::env::temp_dir().join(format!("ducky-engine-lima-{}", crate::api::uuid4()));
    let mut p = paths();
    p.lima_home = dir.join("lima");
    for os in [Os::Linux, Os::MacOs] {
        // A Podman on PATH is no engine: only Ducky's own Lima VM folder counts.
        let driver = PodmanDriver::new(os, p.clone());
        assert!(!driver.set_up_before(), "{os:?}");
        std::fs::create_dir_all(p.lima_home.join(&driver.machine)).unwrap();
        assert!(driver.set_up_before(), "{os:?}");
        let _ = std::fs::remove_dir_all(&p.lima_home);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn linux_set_up_checks_kvm_and_qemu_before_anything_is_downloaded() {
    let source = SOURCE;
    let body = &source[source.find("fn lima_ready(&self)").unwrap()..];
    let body = &body[..body.find("\n    }\n").unwrap()];
    let check = body.find("state_from(self.os, &self.machine, &self.probe())").expect("the KVM and QEMU check");
    assert!(check < body.find("setup_lima").unwrap(), "checked before Lima is downloaded");
    // The probe looks at KVM and QEMU before any limactl call.
    let probe = &source[source.find("impl Driver for PodmanDriver").unwrap()..];
    let linux = &probe[probe.find("Os::Linux => {").unwrap()..probe.find("Os::MacOs => {").unwrap()];
    assert!(linux.find("kvm::kvm()").unwrap() < linux.find("run_tool").unwrap());
}

#[test]
fn linux_and_macos_names_are_unchanged() {
    let p = paths();
    for os in [Os::Linux, Os::MacOs] {
        let driver = PodmanDriver::new(os, p.clone());
        assert_eq!(driver.machine, machine_name(&p.app_data));
        assert!(driver.machine.starts_with("ducky-"));
    }
}

fn win(machines: &str, info_ok: bool) -> Probes {
    Probes { tool: true, machines: Some(machines.into()), info_ok, wsl: Some(Wsl::Ready), distro_word: Some(DistroWord::Stopped), ..Probes::default() }
}

fn said(ok: bool, stdout: &str, stderr: &str) -> VmResult<Ran> {
    Ok(Ran { ok, stdout: stdout.into(), stderr: stderr.into() })
}

fn late() -> VmResult<Ran> {
    Err(VmError::TimedOut { after: CALL_LIMIT })
}

#[test]
fn only_wsls_own_word_says_that_the_distro_is_stopped() {
    use DistroWord::{Running, Stopped, Unread};
    let word = |list: VmResult<Ran>| distro_word("podman-ducky-1", &list);
    let head = "  NAME              STATE           VERSION\n";
    assert_eq!(word(said(true, &format!("{head}* Ubuntu            Stopped         2\n  podman-ducky-1    Running         2\n"), "")), Some(Running));
    assert_eq!(word(said(true, &format!("{head}* podman-ducky-1    Stopped         2\n"), "")), Some(Stopped));
    assert_eq!(word(said(true, &format!("{head}* podman-ducky-10   Running         2\n  podman-ducky-1    Stopped         2\n"), "")), Some(Stopped), "another Ducky's name");
    // As WSL writes it: UTF-16.
    let utf16: Vec<u8> = format!("{head}* podman-ducky-1    Stopped         2\r\n").encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert_eq!(word(said(true, &text_of(&utf16), "")), Some(Stopped));
    // No answer, a late one, a cut-off one, an error.
    for unread in [
        said(true, "", ""),
        late(),
        said(true, &format!("{head}* podman-ducky-1    Stop"), ""),
        said(true, &format!("{head}* podman-ducky-1"), ""),
        said(true, &format!("{head}* Ubu"), ""),
        said(true, head, ""),
        said(false, "", "Not enough memory resources are available.\nError code: Wsl/Service/0x8007000e"),
        said(true, &format!("{head}* podman-ducky-1    Installing      2\n"), ""),
    ] {
        assert_eq!(word(unread.clone()), Some(Unread), "{unread:?}");
    }
    // A distro that is really gone is noticed.
    assert_eq!(word(said(true, &format!("{head}* Ubuntu            Running         2\n"), "")), Some(Stopped));
    assert_eq!(word(said(false, "", "Error code: Wsl/WSL_E_DEFAULT_DISTRO_NOT_FOUND")), Some(Stopped));
    // A PC in another language: the state isn't read there, the names of the running ones are.
    assert_eq!(word(said(true, "  NAME            STATUS         VERSION\n* podman-ducky-1  Wird\u{a0}beendet  2\n", "")), None);
    let running = |list: VmResult<Ran>| running_word("podman-ducky-1", &list);
    assert_eq!(running(said(true, "Ubuntu\npodman-ducky-1\n", "")), Running);
    assert_eq!(running(said(true, "Ubuntu\n", "")), Stopped);
    assert_eq!(running(said(false, "Es werden keine Distributionen ausgef\u{fc}hrt.", "")), Stopped);
    for unread in [said(true, "", ""), said(false, "", ""), late(), said(false, "", "Fehlercode: Wsl/Service/0x8007274c")] {
        assert_eq!(running(unread.clone()), Unread, "{unread:?}");
    }
}

#[test]
fn a_wsl_that_gives_no_answer_is_not_a_missing_one() {
    assert_eq!(wsl_from(&said(true, "Default Version: 2", ""), true), Some(Wsl::Ready));
    assert_eq!(wsl_from(&late(), true), Some(Wsl::NoAnswer));
    assert_eq!(wsl_from(&said(false, "", ""), true), None);
    assert_eq!(wsl_from(&said(false, "", "Error code: Wsl/Service/0x8007000e"), true), Some(Wsl::NoAnswer));
    assert_eq!(wsl_from(&said(false, "Klasse nicht registriert (0x80040154)", ""), true), Some(Wsl::NoAnswer));
    let no_start = Err(VmError::Refused { reason: "wsl.exe did not start".into(), fix: "f".into() });
    assert_eq!((wsl_from(&no_start, true), wsl_from(&no_start, false)), (Some(Wsl::NoAnswer), Some(Wsl::Missing)));
    for no_wsl in wsl::tests::NO_WSL {
        assert_eq!(wsl_from(&said(false, no_wsl, ""), true), Some(Wsl::Missing), "{no_wsl}");
    }
    assert_eq!(wsl_from(&said(false, "The service is stopping.", ""), true), None);
    assert_eq!(wsl_from(&said(false, "Please enable the Virtual Machine Platform", ""), true), Some(Wsl::VirtualizationOff));
}

#[test]
fn one_unclear_answer_of_wsl_is_not_a_missing_wsl() {
    // What each ask hears (the last one again and again): the word and how often it asked.
    let heard = |answers: &[VmResult<Ran>]| {
        let mut asked = 0;
        let word = wsl_asked(
            |limit| {
                assert!(limit <= CALL_LIMIT && limit > CALL_LIMIT / 2, "{limit:?}");
                asked += 1;
                answers[(asked - 1).min(answers.len() - 1)].clone().map(|ran| (ran, Some(1)))
            },
            true,
            Duration::ZERO,
        );
        (word, asked)
    };
    let odd = said(false, "The service is stopping.", "");
    let fine = said(true, "Default Version: 2", "");
    assert_eq!(heard(std::slice::from_ref(&fine)), (Wsl::Ready, 1), "a clear answer is asked for once");
    assert_eq!(heard(&[odd.clone(), fine.clone()]), (Wsl::Ready, 2));
    assert_eq!(heard(&[odd.clone(), odd.clone(), fine]), (Wsl::Ready, 3));
    assert_eq!(heard(std::slice::from_ref(&odd)), (Wsl::Missing, 3), "a WSL that doesn't know --status");
    assert_eq!(heard(&[said(false, "", "")]), (Wsl::NoAnswer, 3));
    assert_eq!(heard(&[odd.clone(), late()]), (Wsl::NoAnswer, 2));
    assert_eq!(heard(&[odd, said(false, "", "Fehlercode: Wsl/Service/0x8007000e")]), (Wsl::NoAnswer, 2));
    assert_eq!(heard(&[said(false, wsl::tests::NO_WSL[1], "")]), (Wsl::Missing, 1));
}

#[test]
fn an_unclear_answer_is_unknown_never_stopped_or_not_set_up() {
    let up = r#"[{"Name":"ducky-1","Running":true,"VMType":"wsl"}]"#;
    let down = r#"[{"Name":"ducky-1","Running":false,"VMType":"wsl"}]"#;
    let state = |probes: Probes| state_from(Os::Windows, "ducky-1", &probes);
    assert_eq!(state(Probes { machines: None, ..win("", false) }), MachineState::Unknown, "the list never came");
    for cut in ["", r#"[{"Name":"ducky-1","Runn"#, "Error: something", r#"[{"Name":"ducky-1","VMType":"wsl"}]"#] {
        assert_eq!(state(win(cut, false)), MachineState::Unknown, "{cut}");
    }
    assert_eq!(state(Probes { wsl: Some(Wsl::NoAnswer), ..Probes::default() }), MachineState::Unknown);
    assert_eq!(state(win("[]", false)), MachineState::NotSetUp, "a list without it is clear");
    // Podman says off: only WSL's word counts.
    assert_eq!(state(win(down, false)), MachineState::Stopped);
    for word in [Some(DistroWord::Unread), None] {
        assert_eq!(state(Probes { distro_word: word, ..win(down, false) }), MachineState::Unknown);
    }
    assert_eq!(state(Probes { distro_word: Some(DistroWord::Running), ..win(down, false) }), MachineState::EngineDown);
    // On: an engine that says nothing is not one that refuses.
    assert_eq!(state(win(up, false)), MachineState::Unknown);
    assert_eq!(state(Probes { info_refused: true, ..win(up, false) }), MachineState::EngineDown);
    // Lima prints one object a line, and nothing at all when it has no machine.
    let mac = |list: Option<&str>| state_from(Os::MacOs, "ducky-1", &Probes { macos_major: Some(14), tool: true, machines: list.map(String::from), ..Probes::default() });
    assert_eq!(mac(Some("")), MachineState::NotSetUp);
    for cut in [None, Some("{\"name\":\"default\",\"status\":\"Running\"}\n{\"name\":\"duc"), Some(r#"{"name":"ducky-1","status":""}"#)] {
        assert_eq!(mac(cut), MachineState::Unknown, "{cut:?}");
    }
    assert!(matches!(MachineState::Unknown.engine_state(), EngineState::Refused { reason, .. } if reason == NOT_ANSWERING));
}

#[test]
fn no_answer_starts_nothing_stops_nothing_and_keeps_the_last_state() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_millis(100));
    no_inventory(&e);
    let touched = || (fake.set_up.load(Ordering::SeqCst), fake.starts.load(Ordering::SeqCst), fake.stops.load(Ordering::SeqCst));
    let silent = |on: bool| fake.silent.store(on, Ordering::SeqCst);
    *fake.state.lock().unwrap() = (true, true);
    // Never seen before: the tools say so.
    silent(true);
    assert!(matches!(e.state(), EngineState::Refused { reason, .. } if reason == NOT_ANSWERING));
    match e.ensure_ready() {
        Err(VmError::Refused { reason, fix }) => assert!(reason.starts_with(NOT_ANSWERING) && fix == TRY_AGAIN, "{reason} {fix}"),
        other => panic!("{other:?}"),
    }
    assert!(fake.probes.load(Ordering::SeqCst) > 2, "asked again before it gave up");
    // Another process stops or brings it up meanwhile (a close's stop): on its way, not refused.
    *fake.elsewhere.lock().unwrap() = 1;
    assert_eq!(e.state(), EngineState::Sleeping, "a stop under way elsewhere is no refusal");
    assert!(matches!(e.state(), EngineState::Refused { reason, .. } if reason == NOT_ANSWERING), "once it ended, silence is not answering again");
    // Seen running, then silent: it stays running.
    silent(false);
    assert_eq!(e.ensure_ready(), Ok(()));
    silent(true);
    e.work.lock().unwrap().ready_at = None;
    assert_eq!((e.state(), e.machine_state(), e.known_state()), (EngineState::Ready, MachineState::Unknown, MachineState::Ready));
    assert!(e.migrate_held("1", "2").unwrap_err().contains(NOT_ANSWERING));
    // The idle stop: what runs in it can't be read.
    *fake.ps.lock().unwrap() = r#"[{"Names":["db"],"Sta"#.into();
    assert!(!e.stop_if_idle(later(3600)));
    assert_eq!(touched(), (0, 0, 0));
    // A job waits for the clear answer.
    let asker = {
        let e = Arc::clone(&e);
        std::thread::spawn(move || e.ensure_ready_for_job(Duration::from_secs(20), &|| true))
    };
    std::thread::sleep(Duration::from_millis(100));
    silent(false);
    assert_eq!(asker.join().unwrap(), Ok(()));
    assert_eq!(touched(), (0, 0, 0));
    // Really gone: the next clear answer says it, and the stop needs no list then.
    fake.state.lock().unwrap().1 = false;
    e.work.lock().unwrap().ready_at = None;
    assert_eq!(e.state(), EngineState::Sleeping);
    silent(true);
    assert_eq!(e.state(), EngineState::Sleeping, "and stays the last sure one");
    silent(false);
    assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()));
    assert_eq!(touched(), (0, 1, 0), "a clear Stopped starts it, once");
}

#[test]
fn an_engine_that_goes_on_refusing_is_repaired_by_one_start() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_millis(100));
    no_inventory(&e);
    *fake.state.lock().unwrap() = (true, true);
    assert_eq!(e.ensure_ready(), Ok(()));
    fake.refuses.store(true, Ordering::SeqCst);
    e.work.lock().unwrap().ready_at = None;
    assert_eq!(e.state(), EngineState::Ready, "one refusal is a busy PC");
    assert!(matches!(e.ensure_ready(), Err(VmError::Refused { fix, .. }) if fix == TRY_AGAIN));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
    // The fake's start brings the engine back.
    assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()));
    assert_eq!((fake.starts.load(Ordering::SeqCst), fake.stops.load(Ordering::SeqCst)), (1, 0));
    assert_eq!(e.state(), EngineState::Ready);
}

#[test]
fn state_reads_ready_stopped_not_set_up_and_cannot() {
    let up = r#"[{"Name":"ducky-1","Running":true,"VMType":"wsl"}]"#;
    let down = r#"[{"Name":"ducky-1","Running":false,"VMType":"wsl"}]"#;
    let other = r#"[{"Name":"podman-machine-default","Running":true,"VMType":"wsl"},{"Name":"ducky-10","Running":true}]"#;
    assert_eq!(state_from(Os::Windows, "ducky-1", &win(up, true)), MachineState::Ready);
    assert_eq!(state_from(Os::Windows, "ducky-1", &win(up, false)), MachineState::Unknown);
    assert_eq!(state_from(Os::Windows, "ducky-1", &win(down, false)), MachineState::Stopped);
    assert_eq!(state_from(Os::Windows, "ducky-1", &win(other, true)), MachineState::NotSetUp);
    assert_eq!(state_from(Os::Windows, "ducky-1", &Probes { wsl: Some(Wsl::Ready), ..Probes::default() }), MachineState::NotSetUp);
    let hyperv = r#"[{"Name":"ducky-1","Running":true,"VMType":"hyperv"}]"#;
    assert!(matches!(state_from(Os::Windows, "ducky-1", &win(hyperv, true)), MachineState::Cannot { .. }));

    // Not the BIOS each time: what Windows says comes first.
    let feature = Probes { wsl: Some(Wsl::VirtualizationOff), no_vm: Some(("the feature is missing".into(), "Turn it on".into())), ..Probes::default() };
    assert_eq!(state_from(Os::Windows, "ducky-1", &feature), cannot("the feature is missing", "Turn it on"));

    let no_wsl = Probes { wsl: Some(Wsl::Missing), ..Probes::default() };
    match state_from(Os::Windows, "ducky-1", &no_wsl) {
        MachineState::Cannot { reason, fix } => {
            assert!(reason.contains("WSL 2"));
            assert!(fix.contains("wsl --install"));
        }
        other => panic!("{other:?}"),
    }
    let no_virt = Probes { wsl: Some(Wsl::VirtualizationOff), ..Probes::default() };
    assert!(matches!(state_from(Os::Windows, "ducky-1", &no_virt), MachineState::Cannot { fix, .. } if fix.contains("BIOS")));

    // Linux: KVM first, then QEMU, then Ducky's Lima VM as on the Mac.
    use super::super::kvm::{self, Kvm};
    let no_kvm = MachineState::Cannot { reason: kvm::KVM_MISSING.into(), fix: kvm::KVM_MISSING_FIX.into() };
    // A Podman on the PC changes nothing: no KVM is no VM, whatever else is there.
    for probes in [Probes::default(), Probes { kvm: Some(Kvm::Missing), tool: true, info_ok: true, ..Probes::default() }] {
        assert_eq!(state_from(Os::Linux, "x", &probes), no_kvm, "{probes:?}");
    }
    assert!(matches!(no_kvm.engine_state(), EngineState::Refused { .. }), "what a PC that can't use the VM reports");
    let closed = Probes { kvm: Some(Kvm::NoAccess), ..Probes::default() };
    assert!(matches!(state_from(Os::Linux, "x", &closed), MachineState::Cannot { fix, .. } if fix.contains("usermod -aG kvm")));
    let no_qemu = Probes { kvm: Some(Kvm::Ready), qemu_missing: vec!["qemu-system-x86_64".into()], distro: Some("ubuntu debian".into()), ..Probes::default() };
    assert_eq!(
        state_from(Os::Linux, "x", &no_qemu),
        MachineState::Cannot { reason: kvm::qemu_reason(&no_qemu.qemu_missing), fix: kvm::install_qemu_fix(Some("ubuntu debian"), false) }
    );
    let ready = |machines: Option<&str>, info_ok| Probes { kvm: Some(Kvm::Ready), tool: true, machines: machines.map(String::from), info_ok, ..Probes::default() };
    assert_eq!(state_from(Os::Linux, "ducky-1", &Probes { kvm: Some(Kvm::Ready), ..Probes::default() }), MachineState::NotSetUp, "no Lima yet");
    assert_eq!(state_from(Os::Linux, "ducky-1", &ready(Some("{\"name\":\"ducky-1\",\"status\":\"Stopped\"}\n"), false)), MachineState::Stopped);
    assert_eq!(state_from(Os::Linux, "ducky-1", &ready(Some("[{\"name\":\"ducky-1\",\"status\":\"Running\"}]"), true)), MachineState::Ready);
    assert_eq!(state_from(Os::Linux, "ducky-1", &ready(Some("[{\"name\":\"other\",\"status\":\"Running\"}]"), true)), MachineState::NotSetUp);

    // macOS: below 13 cannot; limactl prints one object per line.
    let old = Probes { macos_major: Some(12), tool: true, ..Probes::default() };
    assert!(matches!(state_from(Os::MacOs, "ducky-1", &old), MachineState::Cannot { fix, .. } if fix.contains("macOS 13")));
    let lima = "{\"name\":\"default\",\"status\":\"Running\"}\n{\"name\":\"ducky-1\",\"status\":\"Stopped\"}\n";
    let mac = Probes { macos_major: Some(14), tool: true, machines: Some(lima.into()), ..Probes::default() };
    assert_eq!(state_from(Os::MacOs, "ducky-1", &mac), MachineState::Stopped);
    let lima_up = "[{\"name\":\"ducky-1\",\"status\":\"Running\"}]";
    let mac_up = Probes { macos_major: Some(14), tool: true, machines: Some(lima_up.into()), info_ok: true, ..Probes::default() };
    assert_eq!(state_from(Os::MacOs, "ducky-1", &mac_up), MachineState::Ready);
    assert_eq!(state_from(Os::MacOs, "ducky-1", &Probes { macos_major: Some(14), ..Probes::default() }), MachineState::NotSetUp);

    assert_eq!(MachineState::Stopped.engine_state(), EngineState::Sleeping);
    assert_eq!(MachineState::NotSetUp.engine_state(), EngineState::Absent);
}

#[test]
fn where_the_engine_has_no_machine_nothing_is_stopped() {
    // Every real OS has a machine now: Linux's is its Lima VM.
    for os in [Os::Linux, Os::Windows, Os::MacOs] {
        assert!(PodmanDriver { which: Machine::Shared, os, paths: Paths::this_ducky(), machine: "x".into() }.has_machine(), "{os:?}");
    }
    let (e, fake) = tests::engine(Duration::ZERO, Duration::from_secs(10));
    *fake.state.lock().unwrap() = (true, true);
    fake.no_machine.store(true, Ordering::SeqCst);
    assert_eq!(e.ensure_ready(), Ok(()));
    assert!(!e.has_machine());
    let much_later = Instant::now() + Duration::from_secs(7200);
    assert!(!e.stop_if_idle(much_later), "idle for two hours: still nothing to stop");
    assert!(!e.stop_now(), "nor at app shutdown");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
    assert_eq!(e.state(), EngineState::Ready, "the state is Podman's own, never asleep");
    // A machine is stopped as before.
    fake.no_machine.store(false, Ordering::SeqCst);
    assert!(e.has_machine() && e.stop_if_idle(Instant::now() + Duration::from_secs(7200)));
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
}

#[test]
fn wsl_text_is_read_as_utf16() {
    let bytes: Vec<u8> = "Default Version: 2".encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert_eq!(text_of(&bytes), "Default Version: 2");
    assert_eq!(text_of(b"plain"), "plain");
}

/// A Windows machine in memory: set up, running, counted.
#[derive(Default)]
pub(crate) struct FakeDriver {
    /// `mounted_here` answers false once (another data root's mount), then true.
    pub unmounted: std::sync::atomic::AtomicBool,
    /// Another process uses the machine ([`Driver::others_use`]).
    pub others: std::sync::atomic::AtomicBool,
    /// This process holds its share ([`Driver::note_user`]).
    pub share: std::sync::atomic::AtomicBool,
    /// Another process holds the start lock ([`Driver::bringing_up_elsewhere`]) for this
    /// many more asks.
    pub elsewhere: Mutex<u32>,
    pub set_up: AtomicU32,
    pub starts: AtomicU32,
    pub stops: AtomicU32,
    pub probes: AtomicU32,
    pub ps_asked: AtomicU32,
    pub slow: Duration,
    /// How long a start and a stop take.
    pub slow_power: Mutex<Duration>,
    /// A start that fails with this reason.
    pub start_fails: Mutex<Option<String>>,
    pub state: Mutex<(bool, bool)>, // (exists, running)
    /// `podman ps --format json` answer.
    pub ps: Mutex<String>,
    /// Ducky's Podman folder exists.
    pub folder: std::sync::atomic::AtomicBool,
    /// Linux: the engine is the PC's own Podman, no machine.
    pub no_machine: std::sync::atomic::AtomicBool,
    /// The pinned client's version, and the folder holding `podman/engine.json`.
    pub pin: Mutex<Option<(String, PathBuf)>>,
    pub up_busy: std::sync::atomic::AtomicBool,
    pub up_volumes: std::sync::atomic::AtomicBool,
    pub up_bad: Mutex<Vec<String>>,
    pub up_log: Mutex<Vec<String>>,
    pub switches: AtomicU32,
    /// Set-up succeeds but the machine it made is not the one probed (the old stale name).
    pub set_up_elsewhere: std::sync::atomic::AtomicBool,
    /// What `note_volumes` kept and nothing dropped yet: did the machine still run then?
    pub note: Mutex<Option<bool>>,
    pub stop_fails: std::sync::atomic::AtomicBool,
    /// The machine list doesn't come (a busy PC).
    pub silent: std::sync::atomic::AtomicBool,
    /// The machine is on and its engine refuses, until a start.
    pub refuses: std::sync::atomic::AtomicBool,
    /// The PC has too little memory for this machine.
    pub no_room: std::sync::atomic::AtomicBool,
}

/// The fake machine as `upgrade::switch` drives it.
struct FakeUp<'a>(&'a FakeDriver);

impl upgrade::Machine for FakeUp<'_> {
    fn busy(&self) -> bool {
        self.0.up_busy.load(Ordering::SeqCst)
    }
    fn recovery_verified(&self) -> bool {
        recovery_ok(None, || Some(if self.0.up_volumes.load(Ordering::SeqCst) { vec!["ducky-vol-a".into()] } else { Vec::new() }))
    }
    fn stop(&mut self) -> Result<(), String> {
        self.0.up_log.lock().unwrap().push("stop".into());
        Ok(())
    }
    fn start_with(&mut self, c: &upgrade::Client) -> Result<(), String> {
        self.0.up_log.lock().unwrap().push(format!("start {}", c.version));
        if self.0.up_bad.lock().unwrap().contains(&c.version) { Err("exit 125".into()) } else { Ok(()) }
    }
    fn info_ok(&mut self, c: &upgrade::Client) -> bool {
        self.0.up_log.lock().unwrap().push(format!("info {}", c.version));
        true
    }
}

impl Driver for FakeDriver {
    fn probe(&self) -> Probes {
        self.probes.fetch_add(1, Ordering::SeqCst);
        let (exists, running) = *self.state.lock().unwrap();
        let json = if exists { format!(r#"[{{"Name":"ducky-1","Running":{running},"VMType":"wsl"}}]"#) } else { "[]".into() };
        let refused = running && self.refuses.load(Ordering::SeqCst);
        let probes = Probes { info_refused: refused, ..win(&json, running && !refused) };
        if self.silent.load(Ordering::SeqCst) { Probes { machines: None, ..probes } } else { probes }
    }
    fn set_up(&self, progress: &dyn Fn(&str)) -> VmResult<()> {
        progress("downloading Podman");
        std::thread::sleep(self.slow);
        self.set_up.fetch_add(1, Ordering::SeqCst);
        // Set-up leaves the machine running (or, `set_up_elsewhere`, makes one under another name).
        if !self.set_up_elsewhere.load(Ordering::SeqCst) {
            *self.state.lock().unwrap() = (true, true);
        }
        Ok(())
    }
    fn start(&self) -> VmResult<()> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        let slow = *self.slow_power.lock().unwrap();
        std::thread::sleep(slow);
        if let Some(reason) = self.start_fails.lock().unwrap().clone() {
            return Err(VmError::Refused { reason, fix: "f".into() });
        }
        self.state.lock().unwrap().1 = true;
        self.refuses.store(false, Ordering::SeqCst);
        Ok(())
    }
    fn stop(&self) -> VmResult<()> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        let slow = *self.slow_power.lock().unwrap();
        std::thread::sleep(slow);
        if self.stop_fails.load(Ordering::SeqCst) {
            return Err(VmError::Refused { reason: "busy".into(), fix: "f".into() });
        }
        self.state.lock().unwrap().1 = false;
        Ok(())
    }
    fn note_volumes(&self) {
        *self.note.lock().unwrap() = Some(self.state.lock().unwrap().1);
    }
    fn forget_volumes(&self) {
        *self.note.lock().unwrap() = None;
    }
    fn containers(&self) -> VmResult<String> {
        self.ps_asked.fetch_add(1, Ordering::SeqCst);
        Ok(self.ps.lock().unwrap().clone())
    }
    fn has_machine(&self) -> bool {
        !self.no_machine.load(Ordering::SeqCst)
    }
    fn set_up_before(&self) -> bool {
        self.folder.load(Ordering::SeqCst)
    }
    fn upgrade_target(&self) -> Option<Upgrade<'_>> {
        let (version, dir) = self.pin.lock().unwrap().clone()?;
        Some(Upgrade {
            pinned: upgrade::Client { dir: dir.join(format!("podman-{version}")), version },
            record: upgrade::record_path(&dir),
            machine: Box::new(FakeUp(self)),
        })
    }
    fn switched(&self, _record: &upgrade::Record) {
        self.switches.fetch_add(1, Ordering::SeqCst);
    }
}

/// The fake's counters stay reachable after the engine owns it.
pub(crate) struct Shared(pub Arc<FakeDriver>);
impl Driver for Shared {
    fn probe(&self) -> Probes {
        self.0.probe()
    }
    fn set_up(&self, progress: &dyn Fn(&str)) -> VmResult<()> {
        self.0.set_up(progress)
    }
    fn start(&self) -> VmResult<()> {
        self.0.start()
    }
    fn stop(&self) -> VmResult<()> {
        self.0.stop()
    }
    fn note_volumes(&self) {
        self.0.note_volumes()
    }
    fn forget_volumes(&self) {
        self.0.forget_volumes()
    }
    fn containers(&self) -> VmResult<String> {
        self.0.containers()
    }
    fn set_up_before(&self) -> bool {
        self.0.set_up_before()
    }
    fn has_machine(&self) -> bool {
        self.0.has_machine()
    }
    fn room(&self) -> VmResult<()> {
        if self.0.no_room.load(Ordering::SeqCst) { Err(VmError::Refused { reason: "too little memory".into(), fix: "f".into() }) } else { Ok(()) }
    }
    fn mounted_here(&self) -> bool {
        !self.0.unmounted.swap(false, Ordering::SeqCst)
    }
    fn bringing_up_elsewhere(&self) -> bool {
        let mut left = self.0.elsewhere.lock().unwrap();
        let held = *left > 0;
        *left = left.saturating_sub(1);
        held
    }
    fn note_user(&self) {
        self.0.share.store(true, Ordering::SeqCst);
    }
    fn let_go(&self) {
        self.0.share.store(false, Ordering::SeqCst);
    }
    fn others_use(&self) -> bool {
        self.0.others.load(Ordering::SeqCst)
    }
    fn upgrade_target(&self) -> Option<Upgrade<'_>> {
        self.0.upgrade_target()
    }
    fn switched(&self, record: &upgrade::Record) {
        self.0.switched(record)
    }
}

/// A timing test's engine never reaches this PC's real inventory: on a PC where Ducky's
/// VM was set up, building it the first time costs more than the test's margin.
fn no_inventory(e: &VmEngine) {
    assert!(e.inventory_source.set(Box::new(|| None)).is_ok());
}

pub(crate) fn engine(slow: Duration, patience: Duration) -> (Arc<VmEngine>, Arc<FakeDriver>) {
    let fake = Arc::new(FakeDriver { slow, ps: Mutex::new("[]".into()), ..FakeDriver::default() });
    let e = VmEngine::new(Os::Windows, "ducky-1", Box::new(Shared(Arc::clone(&fake))), patience, Duration::from_secs(600));
    (e, fake)
}

/// A running machine started by client 5.4.0, with 5.5.1 newly pinned.
pub(crate) fn pinned_engine(tag: &str) -> (Arc<VmEngine>, Arc<FakeDriver>, PathBuf) {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    let dir = std::env::temp_dir().join(format!("ducky-engine-pin-{tag}-{}", crate::api::uuid4()));
    let old = upgrade::Client { version: "5.4.0".into(), dir: dir.join("podman-5.4.0") };
    upgrade::write_record(&upgrade::record_path(&dir), &upgrade::Record { current: old, rollback: None }).unwrap();
    *fake.state.lock().unwrap() = (true, true);
    *fake.pin.lock().unwrap() = Some(("5.5.1".into(), dir.clone()));
    (e, fake, dir)
}

fn recorded(dir: &Path) -> String {
    upgrade::read_record(&upgrade::record_path(dir)).unwrap().current.version
}

/// Every caller waits until the job in flight ends (the tab polling `sandbox_vm_start`).
fn poll(e: &Arc<VmEngine>) -> VmResult<()> {
    let began = std::time::Instant::now();
    loop {
        match e.ensure_ready() {
            Err(VmError::Refused { fix, .. }) if fix == TRY_AGAIN => std::thread::sleep(Duration::from_millis(5)),
            done => return done,
        }
        assert!(began.elapsed() < Duration::from_secs(30), "the VM was still on its way after 30 s");
    }
}

#[test]
fn a_start_that_never_returns_ends_at_its_limit_and_the_next_call_starts_it_again() {
    let (e, fake) = engine(Duration::ZERO, Duration::ZERO);
    no_inventory(&e);
    *fake.state.lock().unwrap() = (true, false);
    // The CI Mac: a start that doesn't come back (here 3 s, far past its 300 ms limit).
    *fake.slow_power.lock().unwrap() = Duration::from_secs(3);
    e.work.lock().unwrap().start_limit = Duration::from_millis(300);
    let asked = Instant::now();
    let behind = {
        let e = Arc::clone(&e);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            e.ensure_ready_for_job(Duration::from_secs(30), &|| true)
        })
    };
    let err = e.ensure_ready_for_job(Duration::from_secs(30), &|| true).unwrap_err();
    assert!(asked.elapsed() < Duration::from_secs(2), "the wake ends at its limit, not the start's end: {:?}", asked.elapsed());
    assert!(err.to_string().contains("did not start within 0 s") && err.to_string().contains("stopped"), "{err}");
    assert_eq!(behind.join().unwrap(), Err(err.clone()), "a call waiting behind the wake hears the same error at once");
    assert!(asked.elapsed() < Duration::from_secs(2));
    // A plain call meanwhile (`sandbox_open`'s look) answers at once: the stop is under way.
    *fake.slow_power.lock().unwrap() = Duration::ZERO;
    let looked = Instant::now();
    let busy = e.ensure_ready();
    assert!(looked.elapsed() < Duration::from_secs(1), "{:?}", looked.elapsed());
    assert!(matches!(&busy, Err(VmError::Refused { fix, .. }) if fix == TRY_AGAIN), "busy (stopping, or already starting again), never stuck: {busy:?}");
    // The next wake starts the machine fresh, after the half-started one was stopped.
    assert_eq!(e.ensure_ready_for_job(Duration::from_secs(30), &|| true), Ok(()));
    assert_eq!((fake.starts.load(Ordering::SeqCst), fake.stops.load(Ordering::SeqCst)), (2, 1));
    // The stuck start's own late end changes nothing.
    std::thread::sleep(Duration::from_millis(3200).saturating_sub(asked.elapsed()));
    assert!(e.work.lock().unwrap().job.is_none());
    assert_eq!(e.ensure_ready(), Ok(()));
}

/// A machine this process stopped is no longer its machine to use: a start called over kept
/// the share, and another Ducky's idle stop then waited on it for as long as this one ran.
#[test]
fn a_machine_stopped_here_leaves_no_share_and_the_next_use_takes_it_again() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(5));
    no_inventory(&e);
    let share = || fake.share.load(Ordering::SeqCst);
    let settled = || {
        let until = Instant::now() + Duration::from_secs(5);
        while e.work.lock().unwrap().job.is_some() {
            assert!(Instant::now() < until, "the job never ended");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    *fake.state.lock().unwrap() = (true, false);
    *fake.slow_power.lock().unwrap() = Duration::from_millis(600);
    e.work.lock().unwrap().start_limit = Duration::from_millis(100);
    assert!(e.ensure_ready_for_job(Duration::from_secs(5), &|| true).is_err(), "the start is called over");
    // A caller that comes while the machine is being stopped waits, then uses it.
    *fake.slow_power.lock().unwrap() = Duration::ZERO;
    e.work.lock().unwrap().start_limit = Duration::from_secs(5);
    settled();
    assert!(!share(), "the overdue start's stop lets the share go");
    assert_eq!(e.ensure_ready_for_job(Duration::from_secs(5), &|| true), Ok(()));
    assert!(share(), "used again");
    assert_eq!(e.stop_for_person(), Ok(true));
    assert!(!share(), "the person's stop too");

    // One that asks during the stop holds the share once it runs.
    assert_eq!(e.ensure_ready_for_job(Duration::from_secs(5), &|| true), Ok(()));
    *fake.slow_power.lock().unwrap() = Duration::from_millis(300);
    let stopping = {
        let e = Arc::clone(&e);
        std::thread::spawn(move || e.stop_for_person())
    };
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(e.ensure_ready_for_job(Duration::from_secs(5), &|| true), Ok(()));
    assert_eq!(stopping.join().unwrap(), Ok(true));
    assert!(share(), "the caller that waited the stop out uses the machine");
}

#[test]
fn a_lima_start_gets_twice_the_time_a_slow_mac_needs() {
    assert_eq!(start_limit(Os::Windows), START_LIMIT);
    for os in [Os::MacOs, Os::Linux] {
        assert_eq!(start_limit(os), LIMA_START_LIMIT);
    }
    // A job waits the start out: told "still starting" before the start's own end, it would
    // never hear why a start failed.
    assert!(LIMA_START_LIMIT >= Duration::from_secs(2 * 170) && crate::sandbox::vm::JOB_WAKE_WAIT > LIMA_START_LIMIT);
}

#[cfg(unix)]
#[test]
fn a_program_that_leaves_its_pipes_open_still_answers_within_its_limit() {
    // `limactl shell` making a new ssh ControlPersist master: the program ends, its pipes don't.
    let mut cmd = Command::new("sh");
    no_window(&mut cmd).args(["-c", "sleep 20 & echo started"]);
    let asked = Instant::now();
    let ran = run_limited(cmd, Duration::from_secs(2)).unwrap();
    assert!(asked.elapsed() < Duration::from_secs(5), "{:?}", asked.elapsed());
    assert!(ran.ok);
    assert_eq!(ran.stdout.trim(), "started");
}

#[test]
fn a_machine_removed_outside_is_set_up_again_by_the_running_engine() {
    let (e, fake) = engine(Duration::from_millis(30), Duration::ZERO);
    no_inventory(&e);
    *fake.state.lock().unwrap() = (true, true);
    assert_eq!(e.ensure_ready(), Ok(()), "the machine this run remembers");
    // Another process removed it: the next look finds nothing and sets it up from scratch.
    *fake.state.lock().unwrap() = (false, false);
    assert_eq!(poll(&e), Ok(()));
    assert_eq!(fake.set_up.load(Ordering::SeqCst), 1, "one set-up, then Ready");
    assert_eq!(e.machine_state(), MachineState::Ready);
}

#[test]
fn a_set_up_the_engine_cannot_see_refuses_instead_of_setting_up_forever() {
    let (e, fake) = engine(Duration::from_millis(30), Duration::ZERO);
    no_inventory(&e);
    // The F17 loop: each set-up made a machine under a new name, the probe looked for the old one.
    fake.set_up_elsewhere.store(true, Ordering::SeqCst);
    let err = poll(&e).unwrap_err();
    assert!(err.to_string().contains("did not come up"), "{err}");
    assert_eq!(fake.set_up.load(Ordering::SeqCst), 1, "never a second set-up behind the caller's back");
    // The refusal is one answer, not a lock: the next try sets up again.
    fake.set_up_elsewhere.store(false, Ordering::SeqCst);
    assert_eq!(poll(&e), Ok(()));
    assert_eq!(fake.set_up.load(Ordering::SeqCst), 2);
}

#[test]
fn a_machine_stopped_right_after_its_set_up_is_started_not_refused() {
    let (e, fake) = engine(Duration::from_millis(30), Duration::ZERO);
    no_inventory(&e);
    assert!(e.ensure_ready().is_err(), "busy: the set-up runs on");
    let began = std::time::Instant::now();
    while fake.set_up.load(Ordering::SeqCst) == 0 || e.work.lock().unwrap().job.is_some() {
        assert!(began.elapsed() < Duration::from_secs(30), "the set-up did not end in 30 s");
        std::thread::sleep(Duration::from_millis(5));
    }
    // Stopped (idle stop, or `podman info` not answering yet) before anyone looked.
    fake.state.lock().unwrap().1 = false;
    assert_eq!(poll(&e), Ok(()));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "started, as before the guard");
}

#[test]
fn every_windows_set_up_keeps_the_engines_machine_name() {
    let source = SOURCE;
    let ready = &source[source.find("fn windows_ready(&self)").unwrap()..];
    let ready = &ready[..ready.find("\n    }\n").unwrap()];
    let keep = ready.find("super::windows::keep_name(&windows_data(&self.paths), &self.machine);").expect("keep_name in windows_ready");
    assert!(keep < ready.find("super::windows::ensure_ready()").unwrap(), "the name is kept before set-up runs");
}

fn lock_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("ducky-bring-up-{tag}-{}", crate::api::uuid4()))
}

#[test]
#[allow(clippy::disallowed_methods)] // the test's own temp folder
fn the_start_lock_makes_a_second_holder_wait_and_says_so() {
    let dir = lock_dir("lock");
    let (first, waited) = hold_start_lock(&dir, Duration::ZERO).expect("a free lock is taken");
    assert!(!waited);
    let started = Instant::now();
    assert!(hold_start_lock(&dir, Duration::from_millis(500)).is_none(), "held by another: given up at the limit");
    assert!(started.elapsed() >= Duration::from_millis(400));
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(first);
    });
    let (second, waited) = hold_start_lock(&dir, Duration::from_secs(10)).expect("taken once the first lets go");
    assert!(waited, "it waited for the first");
    release.join().unwrap();
    drop(second);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two processes (here two threads, each with its own lock handle) find the VM down at the
/// same moment, as the live tests' backends do on WSL and on Lima: one brings it up, the
/// other waits and finds it up.
#[test]
#[allow(clippy::disallowed_methods)] // the test's own temp folder
fn two_callers_at_once_make_one_bring_up() {
    let dir = lock_dir("two");
    let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ran = Arc::new(AtomicU32::new(0));
    let both = Arc::new(std::sync::Barrier::new(2));
    let callers: Vec<_> = (0..2)
        .map(|_| {
            let (dir, up, ran, both) = (dir.clone(), up.clone(), ran.clone(), both.clone());
            std::thread::spawn(move || {
                both.wait();
                one_bring_up(&dir, Duration::from_secs(10), &|| up.load(Ordering::SeqCst), &|| {
                    ran.fetch_add(1, Ordering::SeqCst);
                    // Long enough that the other caller is already waiting on the lock.
                    std::thread::sleep(Duration::from_millis(500));
                    up.store(true, Ordering::SeqCst);
                    Ok(())
                })
            })
        })
        .collect();
    let reused: Vec<bool> = callers.into_iter().map(|c| c.join().unwrap().unwrap()).collect();
    assert_eq!(ran.load(Ordering::SeqCst), 1, "one bring-up for both");
    assert_eq!(reused.iter().filter(|r| **r).count(), 1, "the second found it up: {reused:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[allow(clippy::disallowed_methods)] // the test's own temp folder
fn after_taking_the_lock_the_machine_is_looked_at_again() {
    let dir = lock_dir("again");
    let ran = AtomicU32::new(0);
    let bring_up = || {
        ran.fetch_add(1, Ordering::SeqCst);
        Ok(())
    };
    // Already up for this folder (another process mounted it): nothing is redone.
    assert_eq!(one_bring_up(&dir, Duration::ZERO, &|| true, &bring_up), Ok(true));
    assert_eq!(ran.load(Ordering::SeqCst), 0);
    // Down, or another folder mounted: one bring-up, and its failure is the answer.
    assert_eq!(one_bring_up(&dir, Duration::ZERO, &|| false, &bring_up), Ok(false));
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    let failed = || Err(VmError::Refused { reason: "no".into(), fix: "again".into() });
    assert!(one_bring_up(&dir, Duration::ZERO, &|| false, &failed).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// vm-fallback-x64: a caller after the machine stopped again must bring it up, whatever an
/// earlier bring-up saved beside the lock; the saved answer gives safety flags only.
#[test]
#[allow(clippy::disallowed_methods)] // the test's own temp folder
fn a_saved_bring_up_never_stands_for_a_machine_that_is_down_now() {
    let dir = lock_dir("saved");
    save_bring_up(&dir, &serde_json::json!({"ok": true, "drives_hidden": true}));
    let ran = AtomicU32::new(0);
    let bring_up = || {
        ran.fetch_add(1, Ordering::SeqCst);
        Ok(())
    };
    assert_eq!(one_bring_up(&dir, Duration::ZERO, &|| false, &bring_up), Ok(false), "down now: brought up");
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    // `up_here` asks the machine first; the saved answer is read only once it is up.
    let source = SOURCE;
    let body = &source[source.find("fn up_here(&self)").unwrap()..];
    let body = &body[..body.find("\n    }\n").unwrap()];
    let asked = body.find("self.probe()").expect("asks the machine");
    let saved = body.find("saved_bring_up(").expect("reads the saved flags");
    assert!(asked < saved && body[asked..saved].contains("if up {"), "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// vm-fallback-x64: reading a stopped machine's state starts nothing, sets nothing up and
/// never asks inside it for the mount.
#[test]
fn a_state_read_on_a_stopped_machine_runs_nothing_in_it() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    no_inventory(&e);
    *fake.state.lock().unwrap() = (true, false);
    fake.unmounted.store(true, Ordering::SeqCst);
    for _ in 0..5 {
        assert_eq!(e.state(), EngineState::Sleeping);
    }
    assert_eq!((fake.starts.load(Ordering::SeqCst), fake.set_up.load(Ordering::SeqCst)), (0, 0));
    assert!(fake.unmounted.load(Ordering::SeqCst), "the mount was never asked about");
}

#[test]
fn every_os_brings_its_machine_up_through_the_one_lock() {
    let source = SOURCE;
    let driver = &source[source.find("impl Driver for PodmanDriver").unwrap()..];
    for name in ["fn set_up(&self", "fn start(&self"] {
        let body = &driver[driver.find(name).unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        assert!(body.contains("one_bring_up(&self.bring_up_dir(), patience(BRING_UP_WAIT), &|| self.up_here(), &bring_up)"), "{name}: {body}");
        assert!(body.contains("self.windows_ready()") && (body.contains("self.lima_ready()") || body.contains("limactl start")), "{name} covers Windows and Lima");
    }
}

#[test]
fn every_start_path_asks_the_disk_first() {
    let code = SOURCE;
    let body = |from: &str, name: &str| {
        let at = &code[code.find(from).unwrap()..];
        let at = &at[at.find(name).unwrap_or_else(|| panic!("{name}"))..];
        &at[..at.find("\n    }\n").unwrap()]
    };
    // Set-up and start (the engine's worker and Migrate), and the update's own two calls.
    for (from, name, does) in [
        ("impl Driver for PodmanDriver", "fn set_up(&self", "SET_UP_HOOK"),
        ("impl Driver for PodmanDriver", "fn start(&self", "one_bring_up("),
        ("impl upgrade::Machine for WinMachine", "fn stop(&mut self", "self.driver.stop()"),
        ("impl upgrade::Machine for WinMachine", "fn start_with(&mut self", "run_limited("),
    ] {
        let body = body(from, name);
        assert!(body.find("may_start()").unwrap_or_else(|| panic!("{name} never asks")) < body.find(does).unwrap(), "{name}");
    }
    // Nothing else in here starts the machine.
    assert_eq!(code.matches("windows::start_args(").count(), 1);
    assert_eq!(code.matches("macos::start_args(").count(), 1);
    assert_eq!((code.matches("windows::ensure_ready()").count(), code.matches("macos::setup_lima(&").count()), (1, 1), "windows_ready and lima_ready");
    // The start after a WSL update is windows.rs' own.
    let windows = include_str!("../../windows.rs");
    let update = &windows[windows.find("pub async fn update_wsl").unwrap()..];
    assert!(update.find("engine::may_start").unwrap() < update.find("podman.start_again()").unwrap());
}

#[test]
fn no_start_while_the_disk_is_being_changed() {
    let changing = "The Linux VM's disk is being changed; it starts again by itself in a few minutes.";
    let said = |out: VmResult<()>| match out {
        Err(VmError::Refused { reason, fix }) => {
            assert_ne!(fix, TRY_AGAIN, "nobody polls for hours");
            reason
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(said(start_gate(None, false, || Err(changing.into()))), changing, "its own words");
    assert!(said(start_gate(None, true, || Ok(()))).contains("being moved"));
    // The drive is away: no repair is tried on a disk that is not there.
    assert_eq!(said(start_gate(Some("D: is not connected.".into()), false, || panic!("asked"))), "D: is not connected.");
    assert_eq!(start_gate(None, false, || Ok(())), Ok(()));
    // The person sees that text, and the machine is not started.
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    *fake.state.lock().unwrap() = (true, false);
    *fake.start_fails.lock().unwrap() = Some(changing.into());
    assert_eq!(said(e.ensure_ready()), changing);
    assert!(!fake.state.lock().unwrap().1);
}

#[test]
fn a_changed_option_never_recreates_a_machine() {
    // Lima: a machine that exists is started by its name; the new template is not named.
    let (name, yaml) = ("ducky-1", Path::new("/home/a/.ducky-lima/ducky-1.yaml"));
    let again = super::super::macos::start_args(name, None);
    assert_eq!(again.last().map(String::as_str), Some(name));
    assert!(!again.iter().any(|arg| arg.contains("yaml") || arg.starts_with("--disk") || arg.starts_with("--name")), "{again:?}");
    assert!(super::super::macos::start_args(name, Some(yaml)).contains(&"--name=ducky-1".to_string()));
    // Windows: `machine init`, the one call that takes the options, only without a machine.
    let windows = include_str!("../../windows.rs");
    let code = &windows[..windows.find("\nmod tests {").unwrap()];
    let flat = code.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("let up = if made { podman.start().await } else { let init = init_run(podman.run(&init_args("));
    assert_eq!(code.matches("&init_args(").count(), 1);
    // Its name comes from the data root, which no option moves.
    assert_eq!(MachineOptions::this_ducky().data_dir, MachineOptions::default().data_dir);
    // The engine: a stopped machine is started, never set up.
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    *fake.state.lock().unwrap() = (true, false);
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!((fake.set_up.load(Ordering::SeqCst), fake.starts.load(Ordering::SeqCst)), (0, 1));
}

#[test]
fn no_kvm_with_the_slow_vm_on_is_startable() {
    use super::super::kvm::{allowed, Kvm};
    let machines = Some(r#"{"name":"ducky-1","status":"Stopped"}"#.to_string());
    let state = |kvm: Kvm, on: bool| state_from(Os::Linux, "ducky-1", &Probes { tool: true, machines: machines.clone(), kvm: Some(allowed(kvm, on)), ..Default::default() });
    assert_eq!(state(Kvm::Missing, true), MachineState::Stopped, "the slow VM starts");
    assert!(matches!(state(Kvm::Missing, false), MachineState::Cannot { .. }), "never without the person's word");
    assert!(matches!(state(Kvm::NoAccess, true), MachineState::Cannot { .. }), "a closed /dev/kvm has its own fix");
    let source = SOURCE;
    let probe = &source[source.find("impl Driver for PodmanDriver").unwrap()..];
    assert!(probe[..probe.find("\n    }\n").unwrap()].contains("kvm::allowed(super::super::kvm::kvm(), slow_vm::on())"));
    // Its limits are longer; with KVM they are what they were.
    if slow_vm::accelerated() {
        assert_eq!(patience(LIMA_START_LIMIT), LIMA_START_LIMIT);
    }
}

/// Two processes (two handles here: a lock on two handles conflicts inside one process
/// too) share one machine, as the live tests' backends do.
#[test]
#[allow(clippy::disallowed_methods)] // the test's own temp folder
fn a_process_sees_another_that_uses_the_machine() {
    let dir = lock_dir("users");
    let (a, b) = (Mutex::new(None), Mutex::new(None));
    // A program another test starts holds a copy of a lock's file until it runs. So a look that
    // must find nobody, and a share that must be free, are asked again: 20 times at most.
    let soon = |look: &dyn Fn() -> bool| {
        (0..20).any(|_| look() || {
            std::thread::sleep(Duration::from_millis(50));
            false
        })
    };
    let alone = |slot: &Mutex<Option<std::fs::File>>| soon(&|| !others_use_in(slot, &dir));
    let uses = |slot: &Mutex<Option<std::fs::File>>| {
        let shared = soon(&|| {
            note_user_in(slot, &dir);
            slot.lock().unwrap().is_some()
        });
        assert!(shared, "nobody holds it alone, so a user gets its share");
    };
    uses(&a);
    assert!(alone(&a), "alone: nobody else");
    assert!(a.lock().unwrap().is_none(), "alone: it let its share go before its stop");
    uses(&a);
    note_user_in(&a, &dir);
    uses(&b);
    assert!(others_use_in(&a, &dir), "b uses it");
    assert!(a.lock().unwrap().is_none(), "a is idle: it holds no share for b to wait on");
    // Both idle in turn: the second one's stop finds nobody and stops the machine.
    assert!(alone(&b), "a let go: b is alone");
    // A use takes a share again.
    uses(&a);
    uses(&b);
    assert!(others_use_in(&b, &dir), "a used it again: an owner alive holds the machine");
    // A killed process's handle is closed by the OS, and its share with it.
    drop(a.lock().unwrap().take());
    assert!(alone(&b), "an owner that is gone holds nothing");
    let c = Mutex::new(None);
    assert!(alone(&c), "one that never used it asks too");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A backend that quits (or goes idle) while another backend's boxes and stacks run in the
/// machine leaves it up: its stop ended every case's box (`can only create exec sessions
/// on running containers`, "box isn't running yet"). Alone, it stops it as before.
#[test]
fn the_idle_and_shutdown_stops_leave_a_machine_another_process_uses() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    no_inventory(&e);
    *fake.state.lock().unwrap() = (true, true);
    assert_eq!(e.ensure_ready(), Ok(()));
    fake.others.store(true, Ordering::SeqCst);
    assert!(!e.stop_now(), "another process uses it: the shutdown stop leaves it up");
    assert!(!e.stop_if_idle(Instant::now() + Duration::from_secs(3600)), "nor the idle stop");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
    assert!(fake.state.lock().unwrap().1, "still running");
    assert_eq!(e.stop_for_person(), Ok(true), "the person's stop is theirs to make");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    *fake.state.lock().unwrap() = (true, true);
    assert_eq!(e.ensure_ready(), Ok(()));
    fake.others.store(false, Ordering::SeqCst);
    assert!(e.stop_now(), "alone: the shutdown stop stops it");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 2);
}

/// fixtures-x64: a backend whose check read the machine Ready while another backend was
/// still bringing it up made its box before the folder was mounted again (`statfs
/// /ducky/data/<sandbox>/logs: no such file`). It waits at the start lock instead.
#[test]
fn a_ready_read_during_another_process_s_bring_up_waits_for_it() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    no_inventory(&e);
    *fake.state.lock().unwrap() = (true, true);
    *fake.elsewhere.lock().unwrap() = 1;
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "through the start, which waits at the lock");
    // A job's fast path (a Ready read a moment ago) asks too.
    assert_eq!(e.ensure_ready_for_job(Duration::ZERO, &|| true), Ok(()));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "no bring-up elsewhere: the fresh read stands");
    // Held for both asks: the fast path's and the check's.
    *fake.elsewhere.lock().unwrap() = 2;
    assert_eq!(e.ensure_ready_for_job(Duration::ZERO, &|| true), Ok(()));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 2, "a bring-up elsewhere beats the fresh read");
}

#[test]
#[allow(clippy::disallowed_methods)] // the test's own temp folder
fn only_a_running_bring_up_reads_as_one_in_flight() {
    use std::sync::atomic::AtomicBool;
    let dir = lock_dir("running");
    assert!(!bring_up_running(&dir), "no lock file yet: nobody is bringing it up");
    let (held, _) = hold_start_lock(&dir, Duration::ZERO).expect("a free lock is taken");
    assert!(!bring_up_running(&dir), "a start-lock holder that only looks is no bring-up");
    drop(held);
    let (looking, running) = (AtomicBool::new(true), AtomicBool::new(false));
    // The look under the lock (found up): never a bring-up for the others.
    let reused = one_bring_up(&dir, Duration::ZERO, &|| {
        looking.store(bring_up_running(&dir), Ordering::SeqCst);
        true
    }, &|| unreachable!("up: nothing to bring up"));
    assert_eq!(reused, Ok(true));
    assert!(!looking.load(Ordering::SeqCst), "looking is not bringing up");
    // The bring-up itself is seen from another handle, and let go after.
    let fresh = one_bring_up(&dir, Duration::ZERO, &|| false, &|| {
        running.store(bring_up_running(&dir), Ordering::SeqCst);
        Ok(())
    });
    assert_eq!(fresh, Ok(false));
    assert!(running.load(Ordering::SeqCst), "a running bring-up is seen");
    assert!(!bring_up_running(&dir), "let go once it ended");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A stopped machine is never started to look what it holds, so each own stop lists that
/// first; once the machine runs again the list says nothing any more.
#[test]
fn every_stop_notes_the_volumes_first_and_every_use_drops_the_note() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    no_inventory(&e);
    let note = || *fake.note.lock().unwrap();
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(note(), None);
    assert!(e.stop_now());
    assert_eq!(note(), Some(true), "listed while it still ran");
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(note(), None, "started again");
    assert!(e.stop_if_idle(Instant::now() + Duration::from_secs(3600)));
    assert_eq!(note(), Some(true), "the idle stop");
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(e.stop_for_person(), Ok(true));
    assert_eq!(note(), Some(true), "the person's stop");
    // Up without a start from here (another Ducky's): this use drops it as well.
    fake.state.lock().unwrap().1 = true;
    assert_eq!(e.ensure_ready_for_job(Duration::from_secs(1), &|| true), Ok(()));
    assert_eq!(note(), None);
    // A failed stop leaves a machine that may still run and get new volumes.
    fake.stop_fails.store(true, Ordering::SeqCst);
    assert!(!e.stop_now());
    assert_eq!(note(), None);
}

#[test]
fn a_start_or_a_failed_list_leaves_no_note_of_the_real_machine() {
    let dir = std::env::temp_dir().join(format!("ducky-engine-note-{}", crate::api::uuid4()));
    // A folder with no Lima in it: nothing can start or answer, on any OS this runs on.
    let driver = PodmanDriver::new(Os::MacOs, Paths { tools_root: dir.join("tools"), app_data: dir.join("data"), lima_home: dir.join("lima") });
    let file = super::super::at_stop::file(&driver.paths.app_data, &driver.machine);
    let note = || super::super::at_stop::write(&driver.paths.app_data, &driver.machine, &[]).unwrap();
    note();
    assert!(driver.start().is_err() && !file.exists(), "dropped before the start is tried");
    note();
    driver.note_volumes();
    assert!(!file.exists(), "no list, no note: the removal then refuses");
    let _ = std::fs::remove_dir_all(&dir);
}

/// What the close reads from memory; the helper asks the rest (`at_close`'s tests).
#[test]
fn a_close_hands_over_a_machine_this_run_used_and_asks_nobody() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    no_inventory(&e);
    assert!(!e.free_at_close(), "never used by this run");
    assert_eq!(e.ensure_ready(), Ok(()));
    let asked = fake.probes.load(Ordering::SeqCst);
    let hold = e.hold();
    assert!(e.free_at_close(), "a hold ends with this process");
    drop(hold);
    e.work.lock().unwrap().job = Some(Job::Checking);
    assert!(!e.free_at_close(), "a job runs");
    e.work.lock().unwrap().job = None;
    fake.no_machine.store(true, Ordering::SeqCst);
    assert!(!e.free_at_close(), "no machine of Ducky's to stop");
    fake.no_machine.store(false, Ordering::SeqCst);
    assert_eq!((fake.probes.load(Ordering::SeqCst), fake.ps_asked.load(Ordering::SeqCst)), (asked, 0), "a close waits for no program");
    assert!(e.stop_now());
    assert!(!e.free_at_close(), "stopped already");
}

/// The idle stop keeps the machine for a container of this run, and once it is gone stops it.
#[test]
fn an_idle_stop_leaves_a_machine_with_a_container_of_this_run() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    no_inventory(&e);
    assert_eq!(e.ensure_ready(), Ok(()));
    *fake.ps.lock().unwrap() = format!(r#"[{{"Id":"c1","Names":["ducky-chat-1-run-1"],"State":"running","StartedAt":{},"Labels":{{"ducky.run":"{}"}}}}]"#, born() + 5, run_id());
    assert!(!e.stop_if_idle(Instant::now() + Duration::from_secs(3600)));
    assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
    *fake.ps.lock().unwrap() = "[]".into();
    assert!(e.stop_if_idle(Instant::now() + Duration::from_secs(3 * 3600)));
}

#[test]
fn a_running_machine_without_this_folder_mounted_is_started_once() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    no_inventory(&e);
    // Running and answering, started by another process with its own data root.
    *fake.state.lock().unwrap() = (true, true);
    fake.unmounted.store(true, Ordering::SeqCst);
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "one start mounts this folder");
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "mounted: a ready machine is used as it is");
}

#[test]
fn the_persons_stop_runs_even_when_this_run_never_used_the_machine() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_millis(300));
    no_inventory(&e);
    *fake.state.lock().unwrap() = (true, true);
    assert!(!e.stop_now(), "the app's shutdown stop keeps its used-only rule");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
    assert_eq!(e.stop_for_person(), Ok(true), "a click stops it");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    assert!(!fake.state.lock().unwrap().1, "the machine is down");
    assert_eq!(e.machine_state(), MachineState::Stopped);
    let no_machine = Arc::new(FakeDriver { no_machine: std::sync::atomic::AtomicBool::new(true), ..FakeDriver::default() });
    let none = VmEngine::new(Os::Windows, "ducky-1", Box::new(Shared(no_machine)), Duration::ZERO, Duration::from_secs(600));
    assert_eq!(none.stop_for_person(), Ok(false), "no machine: nothing stopped");
}

#[test]
fn the_persons_stop_waits_out_a_check_and_answers_a_long_start_busy() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_millis(200));
    no_inventory(&e);
    *fake.state.lock().unwrap() = (true, false);
    *fake.slow_power.lock().unwrap() = Duration::from_millis(1500);
    let starter = Arc::clone(&e);
    let start = std::thread::spawn(move || starter.ensure_ready());
    let began = std::time::Instant::now();
    while e.work.lock().unwrap().job != Some(Job::Starting) {
        assert!(began.elapsed() < Duration::from_secs(30), "the start did not begin in 30 s");
        std::thread::sleep(Duration::from_millis(5));
    }
    let asked = Instant::now();
    let busy = e.stop_for_person().unwrap_err();
    assert!(asked.elapsed() < Duration::from_millis(1000), "answered within the patience");
    assert!(busy.to_string().contains(STARTING), "{busy}");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
    let _ = start.join();
    *fake.slow_power.lock().unwrap() = Duration::ZERO;
    let began = std::time::Instant::now();
    while e.work.lock().unwrap().job.is_some() {
        assert!(began.elapsed() < Duration::from_secs(30), "the job did not end in 30 s");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(e.stop_for_person(), Ok(true));
}

/// WSL boots a stopped distro for `podman machine list`'s own command in it.
#[test]
fn a_look_and_a_stop_of_the_windows_machine_never_overlap() {
    let source = SOURCE.replace("\r\n", "\n");
    let driver = &source[source.find("impl Driver for PodmanDriver {").unwrap()..];
    for (lock, call) in [("looking.read()", r#"&["machine", "list""#), ("looking.write()", r#"&["machine", "stop""#)] {
        let at = driver.find(lock).unwrap_or_else(|| panic!("{lock}"));
        let held = &driver[at..];
        // No block ends between the two, so the lock is still held at the call.
        assert!(held.find(call).is_some_and(|called| !held[..called].contains('}')), "{lock} is held for {call}");
    }
    // The lock itself: a stop waits for the look in flight, the next look for the stop.
    let (one, two) = (here(lock_dir("looking")), here(lock_dir("looking")));
    let look = one.looking.read().unwrap_or_else(|p| p.into_inner());
    assert!(one.looking.try_write().is_err(), "a stop waits for a look in flight");
    assert!(two.looking.try_write().is_ok(), "another machine's stop does not");
    drop(look);
}

/// A snapshot failed on it: the VM ran again while its disk was copied, and Ducky had not
/// started it.
#[test]
fn a_distro_that_is_back_right_after_its_stop_is_ended_again() {
    // What each look finds, and how often the distro is ended for it.
    for (looks, ends) in [(&[false, false][..], 0), (&[true, false, false], 1), (&[false, true, false, false], 1), (&[true, true, false, false], 2)] {
        let (at, ended) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let back = || {
            at.set(at.get() + 1);
            looks[at.get() - 1]
        };
        let end = || {
            ended.set(ended.get() + 1);
            true
        };
        assert_eq!(end_while_back(&back, &end, Duration::ZERO), ends > 0, "{looks:?}");
        assert_eq!((at.get(), ended.get()), (looks.len(), ends), "{looks:?}");
    }
    // One that comes back every time has an end too.
    let ended = std::cell::Cell::new(0);
    assert!(end_while_back(&|| true, &|| { ended.set(ended.get() + 1); false }, Duration::ZERO));
    assert_eq!(ended.get(), 10);
    // The Windows stop asks for it, and leaves a machine alone that another Ducky brings up.
    let source = SOURCE.replace("\r\n", "\n");
    let stop = &source[source.find("    fn stop(&self) -> VmResult<()> {\n        match self.os").unwrap()..];
    let stop = &stop[..stop.find("Os::MacOs | Os::Linux").unwrap()];
    assert!(stop.contains("end_while_back(") && stop.contains("!self.bringing_up_elsewhere() &&"), "{stop}");
}

/// After its idle stop another program booted the VM: it read Ready, and Ducky took it for
/// the one it had mounted its folder in.
#[test]
fn a_machine_that_was_off_is_asked_for_its_mount_again() {
    let source = SOURCE.replace("\r\n", "\n");
    let driver = &source[source.find("impl Driver for PodmanDriver {").unwrap()..];
    let again = "mount_asked.store(false";
    for (from, to) in [("Some(false) if self.os == Os::Windows", "self.distro_word()"), ("looking.write()", "\"machine\", \"stop\"")] {
        let part = &driver[driver.find(from).unwrap()..];
        assert!(part[..part.find(to).unwrap()].contains(again), "{from}");
    }
    // A Ready machine that isn't mounted gets one start, which keeps it on (`windows::started`).
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    *fake.state.lock().unwrap() = (true, true);
    fake.unmounted.store(true, Ordering::SeqCst);
    assert_eq!((e.ensure_ready(), e.ensure_ready()), (Ok(()), Ok(())));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
}

#[test]
fn the_stop_fallback_ends_only_duckys_own_distro() {
    assert_eq!(own_distro_end_args("uefn-ducky-1a2b"), ["--terminate".to_string(), "podman-uefn-ducky-1a2b".to_string()]);
    let source = SOURCE;
    let stop = &source[source.find("    fn stop(&self) -> VmResult<()> {\n        match self.os").unwrap()..];
    let stop = &stop[..stop.find("\n    }\n").unwrap()];
    assert!(stop.contains("own_distro_end_args(&self.machine)"), "{stop}");
    assert!(!["shutdown", "--unregister"].iter().any(|bad| stop.contains(bad)), "{stop}");
}

#[test]
fn a_new_pin_switches_an_idle_machine_once() {
    let (e, fake, dir) = pinned_engine("idle");
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(*fake.up_log.lock().unwrap(), ["stop", "start 5.5.1", "info 5.5.1"]);
    assert_eq!(recorded(&dir), "5.5.1");
    assert_eq!(fake.switches.load(Ordering::SeqCst), 1, "the new client is used from now on");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "one full start: the folder and the firewall are back");
    assert_eq!(e.engine_update(), "");
    // Already on the pin: the next call moves nothing.
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(fake.up_log.lock().unwrap().len(), 3);
    assert_eq!(fake.switches.load(Ordering::SeqCst), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_busy_machine_keeps_its_client_and_says_why() {
    let (e, fake, dir) = pinned_engine("busy");
    fake.up_busy.store(true, Ordering::SeqCst);
    assert_eq!(e.ensure_ready(), Ok(()), "never an error that blocks work");
    assert!(fake.up_log.lock().unwrap().is_empty(), "the machine is not touched");
    assert_eq!(recorded(&dir), "5.4.0");
    assert!(e.engine_update().contains("Sandbox work is running"), "{}", e.engine_update());
    let shown = e.upgrade().expect("the tab hears of it");
    assert_eq!((shown["state"].as_str(), shown["from_version"].as_str(), shown["to_version"].as_str()), (Some("waiting"), Some("5.4.0"), Some("5.5.1")));
    *fake.ps.lock().unwrap() = r#"[{"Id":"a","Names":["web"],"State":"running"},{"Id":"b","Names":["db"],"State":"running"}]"#.into();
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(e.upgrade().unwrap()["detail"], "2 containers run");
    // Once idle, the next call moves it and the note clears.
    fake.up_busy.store(false, Ordering::SeqCst);
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(recorded(&dir), "5.5.1");
    assert_eq!(e.engine_update(), "");
    assert_eq!(e.upgrade(), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_switch_goes_on_with_the_old_client() {
    let (e, fake, dir) = pinned_engine("failed");
    fake.up_bad.lock().unwrap().push("5.5.1".into());
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(fake.up_log.lock().unwrap().last().unwrap(), "start 5.4.0", "back on the old client");
    assert_eq!(recorded(&dir), "5.4.0");
    assert_eq!(fake.switches.load(Ordering::SeqCst), 0);
    let note = e.engine_update();
    assert!(note.contains("5.5.1") && note.contains("kept engine 5.4.0"), "{note}");
    // The next checks leave the machine alone: a client that failed is not tried again.
    let tried = fake.up_log.lock().unwrap().len();
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(fake.up_log.lock().unwrap().len(), tried);
    assert_eq!(e.engine_update(), note, "and still say why");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unconnected_recovery_waits_when_volumes_exist() {
    let one = || Some(vec!["ducky-vol-a".to_string()]);
    assert!(!recovery_ok(None, one));
    assert!(recovery_ok(None, || Some(Vec::new())));
    assert!(recovery_ok(Some(|names| names == ["ducky-vol-a"]), one), "a connected check decides, for these very volumes");
    assert!(!recovery_ok(Some(|_| false), one));
    assert!(recovery_ok(Some(|_| false), || Some(Vec::new())), "no data, nothing to risk");
    assert!(!recovery_ok(Some(|_| true), || None), "nobody could list them: the update waits");
    assert_eq!(ducky_volumes(r#"[{"Name":"ducky-vol-chat-a-db"},{"Name":"other"}]"#), Some(vec!["ducky-vol-chat-a-db".to_string()]));
    assert_eq!((ducky_volumes(r#"[{"Name":"other"}]"#), ducky_volumes(""), ducky_volumes("oops")), (Some(Vec::new()), Some(Vec::new()), None));

    let (e, fake, dir) = pinned_engine("volumes");
    fake.up_volumes.store(true, Ordering::SeqCst);
    assert_eq!(e.ensure_ready(), Ok(()));
    assert!(fake.up_log.lock().unwrap().is_empty());
    assert_eq!(recorded(&dir), "5.4.0");
    assert!(e.engine_update().contains("no verified recovery copy"), "{}", e.engine_update());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_engine_tells_the_inventory_on_start_and_stop() {
    let code = SOURCE;
    let between = |from: &str, to: &str| {
        let at = code.find(from).unwrap_or_else(|| panic!("{from}"));
        &code[at..at + code[at..].find(to).unwrap_or_else(|| panic!("{to} after {from}"))]
    };
    assert_eq!(code.matches("inv.restart()").count(), 1, "one restart call");
    assert_eq!(code.matches("inv.set_engine(EngineState::Sleeping)").count(), 1, "one sleeping call");
    // The start path: the ready worker, after a good set-up or start.
    let ready = between("pub fn ensure_ready", "pub fn stop_if_idle");
    let good = ready.find("if out.is_ok()").expect("a good start");
    assert!(ready[good..].find("me.inventory_restarted()").is_some(), "restart after the machine started");
    // Both stops go through stop_if, which marks the rows saved only after a real stop.
    let stop_if = between("fn stop_if(", "impl Health for VmEngine");
    let stopped = stop_if.find("let out = self.driver.stop();").expect("the stop");
    assert!(stop_if.find("self.inventory_sleeping()").is_some_and(|at| at > stopped));
    assert!(between("pub fn stop_if_idle", "pub fn check_left_running").contains("self.stop_if("));
    assert!(between("pub fn stop_now", "fn stop_if(").contains("self.stop_if("));
    // Never builds an engine or probes: only `shared()` and the two short calls.
    assert!(between("fn inventory(&self)", "fn inventory_restarted").contains("inventory::shared()"));
}

#[test]
fn a_start_or_a_running_machine_shows_the_rows_awake() {
    let (e, _fake) = engine(Duration::ZERO, Duration::from_secs(10));
    let (inv, _probe, _t) = crate::sandbox::inventory::tests::setup(EngineState::Ready, 2);
    let shared = Arc::clone(&inv);
    assert!(e.inventory_source.set(Box::new(move || Some(Arc::clone(&shared)))).is_ok());
    // A new inventory knows nothing yet: sleeping, as the tab saw it after sandbox_vm_start.
    assert_eq!(inv.engine(), EngineState::Sleeping);
    // First set-up and start (the worker thread).
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(inv.engine(), EngineState::Ready, "the start told the rows");
    // Already running (another Ducky or an earlier run started it): said too.
    inv.set_engine(EngineState::Sleeping);
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(inv.engine(), EngineState::Ready, "a running machine told the rows");
}

#[test]
fn a_stop_marks_the_rows_saved() {
    let (e, _fake) = engine(Duration::ZERO, Duration::from_secs(10));
    let (inv, _probe, _t) = crate::sandbox::inventory::tests::setup(EngineState::Ready, 2);
    inv.set_engine(EngineState::Ready);
    let shared = Arc::clone(&inv);
    assert!(e.inventory_source.set(Box::new(move || Some(Arc::clone(&shared)))).is_ok());
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(inv.engine(), EngineState::Ready);
    // The tab's stop (shutdown path).
    assert!(e.stop_now());
    assert_eq!(inv.engine(), EngineState::Sleeping, "rows show as saved");
    // Started again, then the idle stop.
    inv.set_engine(EngineState::Ready);
    assert_eq!(e.ensure_ready(), Ok(()));
    assert!(e.stop_if_idle(later(601)));
    assert_eq!(inv.engine(), EngineState::Sleeping);
    // A stop that did not happen (still held) leaves the state alone.
    inv.set_engine(EngineState::Ready);
    assert_eq!(e.ensure_ready(), Ok(()));
    let _hold = e.hold();
    assert!(!e.stop_if_idle(later(3600)));
    assert_eq!(inv.engine(), EngineState::Ready);
}

fn later(secs: u64) -> Instant {
    Instant::now() + Duration::from_secs(secs)
}

const STACK: &str = r#"[{"Names":["web-1"],"State":"running","Labels":{"com.docker.compose.project":"shop"}}]"#;
const BOXES: &str = r#"[{"Names":["ducky-box-chat-a"],"State":"running","Labels":{"ducky.box":"1"}},
                           {"Names":["other"],"State":"running","Labels":{"ducky.box":"1"}},
                           {"Names":["ducky-box-b"],"State":"running","Labels":null}]"#;

#[test]
fn two_callers_set_up_once() {
    let (e, fake) = engine(Duration::from_millis(200), Duration::from_secs(10));
    let callers: Vec<_> = (0..2)
        .map(|_| {
            let e = Arc::clone(&e);
            std::thread::spawn(move || e.ensure_ready())
        })
        .collect();
    for c in callers {
        assert_eq!(c.join().unwrap(), Ok(()));
    }
    assert_eq!(fake.set_up.load(Ordering::SeqCst), 1);
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0, "set-up already started it");
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(fake.set_up.load(Ordering::SeqCst), 1);
}

/// A stopped machine whose start and stop take `power`; callers have 30 ms of patience.
fn slow_power(power: Duration) -> (Arc<VmEngine>, Arc<FakeDriver>) {
    let (e, fake) = engine(Duration::ZERO, Duration::from_millis(30));
    no_inventory(&e);
    *fake.state.lock().unwrap() = (true, false);
    *fake.slow_power.lock().unwrap() = power;
    (e, fake)
}

#[test]
fn a_job_waits_for_the_wake_and_a_plain_caller_is_still_told_to_come_back() {
    let (e, fake) = slow_power(Duration::from_millis(400));
    // A plain caller (the Sandbox tab) keeps its short answer.
    assert!(matches!(e.ensure_ready(), Err(VmError::Refused { reason, .. }) if reason == STARTING));
    // A job joins that same start and runs when it ends.
    assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "one start for both callers");
    // The wait is bounded: past it the job hears the same come-back answer.
    let (e, _fake) = slow_power(Duration::from_millis(600));
    assert!(matches!(e.ensure_ready_for_job(Duration::from_millis(100), &|| true), Err(VmError::Refused { reason, fix }) if reason == STARTING && fix == TRY_AGAIN));
    // A cancelled job stops waiting within a slice, long before the start ends.
    let (e, _fake) = slow_power(Duration::from_secs(3));
    let asked = Instant::now();
    assert!(matches!(e.ensure_ready_for_job(Duration::from_secs(20), &|| asked.elapsed() < Duration::from_millis(100)), Err(VmError::Refused { .. })));
    assert!(asked.elapsed() < Duration::from_secs(2), "{:?}", asked.elapsed());
}

#[test]
fn only_the_job_that_makes_its_own_machine_waits_for_the_set_up() {
    let slow = || engine(Duration::from_millis(400), Duration::from_millis(30));
    let (shared, _fake) = slow();
    assert!(matches!(shared.ensure_ready_for_job(Duration::from_secs(20), &|| true), Err(VmError::Refused { fix, .. }) if fix == TRY_AGAIN));
    let (own, fake) = slow();
    assert_eq!(own.ensure_made_for_job(Duration::from_secs(20), &|| true), Ok(()));
    assert_eq!((fake.set_up.load(Ordering::SeqCst), own.state()), (1, EngineState::Ready));
    // Bounded, and over with the job.
    let (own, _fake) = slow();
    assert!(matches!(own.ensure_made_for_job(Duration::from_millis(100), &|| true), Err(VmError::Refused { fix, .. }) if fix == TRY_AGAIN));
    let (own, _fake) = slow();
    assert!(matches!(own.ensure_made_for_job(Duration::from_secs(20), &|| false), Err(VmError::Refused { .. })));
}

#[test]
fn a_job_hears_why_the_wake_failed() {
    let (e, fake) = slow_power(Duration::from_millis(200));
    *fake.start_fails.lock().unwrap() = Some("WSL would not start".into());
    match e.ensure_ready_for_job(Duration::from_secs(20), &|| true) {
        Err(VmError::Refused { reason, .. }) => assert_eq!(reason, "WSL would not start"),
        other => panic!("{other:?}"),
    }
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "a failed start is not tried again by the same job");
}

#[test]
fn back_to_back_jobs_probe_a_ready_machine_once_and_a_stop_makes_the_next_look_again() {
    let (e, fake) = slow_power(Duration::ZERO);
    *fake.state.lock().unwrap() = (true, true);
    for _ in 0..4 {
        assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()));
    }
    assert_eq!(e.state(), EngineState::Ready);
    assert_eq!(fake.probes.load(Ordering::SeqCst), 1, "a Ready read moments ago stands");
    assert!(e.stop_now());
    let probed = fake.probes.load(Ordering::SeqCst);
    assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()));
    assert!(fake.probes.load(Ordering::SeqCst) > probed, "after a stop the machine is looked at again");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "and started");
}

/// The open Sandbox tab over a stopped VM ran `podman machine list` about once a second.
#[test]
fn a_machine_seen_off_moments_ago_is_not_looked_at_again_and_a_job_still_starts_it() {
    let (e, fake) = slow_power(Duration::ZERO);
    for _ in 0..5 {
        assert_eq!((e.state(), e.known_state()), (EngineState::Sleeping, MachineState::Stopped));
    }
    assert_eq!(fake.probes.load(Ordering::SeqCst), 1, "one look for all of them");
    // Older than that: looked at again.
    e.work.lock().unwrap().off_at = Instant::now().checked_sub(OFF_FRESH);
    assert_eq!(e.state(), EngineState::Sleeping);
    assert_eq!(fake.probes.load(Ordering::SeqCst), 2);
    // A job never takes that word for it, and a start ends it at once.
    assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()));
    assert_eq!((fake.starts.load(Ordering::SeqCst), e.state()), (1, EngineState::Ready));
    // A stop too: the machine is looked at, not remembered.
    assert!(e.stop_now());
    let looks = fake.probes.load(Ordering::SeqCst);
    assert_eq!(e.state(), EngineState::Sleeping);
    assert!(fake.probes.load(Ordering::SeqCst) > looks);
}

#[test]
fn a_job_sent_during_a_stop_waits_for_it_and_wakes_the_machine() {
    let (e, fake) = slow_power(Duration::from_millis(300));
    *fake.state.lock().unwrap() = (true, true);
    assert_eq!(e.ensure_ready(), Ok(()));
    let stopper = {
        let e = Arc::clone(&e);
        std::thread::spawn(move || e.stop_now())
    };
    // Wait until the stop holds the engine.
    let asked = Instant::now();
    while e.work.lock().unwrap().job != Some(Job::Stopping) {
        assert!(asked.elapsed() < Duration::from_secs(5), "the stop never began");
        std::thread::sleep(Duration::from_millis(5));
    }
    let looks = fake.probes.load(Ordering::SeqCst);
    assert!(e.stopping() && e.state() == EngineState::Sleeping);
    assert_eq!(fake.probes.load(Ordering::SeqCst), looks, "a look during the stop can boot the machine again");
    assert!(matches!(e.ensure_ready(), Err(VmError::Refused { reason, .. }) if reason == STOPPING), "a plain caller comes back");
    assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()), "never 'did not come up' after a stop");
    assert!(stopper.join().unwrap(), "the stop itself finished");
    assert_eq!((fake.stops.load(Ordering::SeqCst), fake.starts.load(Ordering::SeqCst)), (1, 1));
    assert_eq!(e.state(), EngineState::Ready);
}

#[test]
fn a_caller_past_its_patience_is_told_to_come_back() {
    let (e, fake) = engine(Duration::from_millis(400), Duration::from_millis(50));
    no_inventory(&e);
    match e.ensure_ready() {
        Err(VmError::Refused { reason, .. }) => assert!(reason.starts_with(SETTING_UP), "{reason}"),
        other => panic!("{other:?}"),
    }
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!(fake.set_up.load(Ordering::SeqCst), 1);
}

#[test]
fn progress_names_the_setup_step() {
    let (e, _fake) = engine(Duration::from_millis(400), Duration::from_millis(50));
    no_inventory(&e);
    assert_eq!(e.progress(), "");
    match e.ensure_ready() {
        Err(VmError::Refused { reason, .. }) => assert_eq!(reason, format!("{SETTING_UP} Now: downloading Podman.")),
        other => panic!("{other:?}"),
    }
    assert_eq!(e.progress(), "downloading Podman");
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(e.progress(), "", "cleared when setup ends");
}

#[test]
fn a_stopped_machine_is_started_not_set_up() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    *fake.state.lock().unwrap() = (true, false);
    assert_eq!(e.state(), EngineState::Sleeping);
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0, "reading the state starts nothing");
    assert_eq!(e.ensure_ready(), Ok(()));
    assert_eq!((fake.set_up.load(Ordering::SeqCst), fake.starts.load(Ordering::SeqCst)), (0, 1));
}

#[test]
fn a_hold_through_the_engine_port_keeps_the_machine_up() {
    let (e, _fake) = engine(Duration::ZERO, Duration::from_secs(10));
    let held = Commands::hold(&e);
    assert_eq!(e.idle.holds(), 1, "Arc<VmEngine>'s port hold is a real idle hold");
    drop(held);
    assert_eq!(e.idle.holds(), 0);
}

#[test]
fn a_held_machine_is_not_stopped_and_an_idle_one_is() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    assert!(!e.stop_now(), "never used: nothing to stop");
    assert_eq!(e.ensure_ready(), Ok(()));
    let hold = e.hold();
    assert!(!e.stop_if_idle(later(3600)), "held");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
    drop(hold);
    assert!(!e.stop_if_idle(later(60)), "only a minute idle");
    assert!(e.stop_if_idle(later(601)));
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    assert!(!e.stop_if_idle(later(1200)), "already stopped");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    // Used again, then the app closes: shutdown stops it even while held.
    assert_eq!(e.ensure_ready(), Ok(()));
    let _held = e.hold();
    assert!(e.stop_now());
    assert_eq!(fake.stops.load(Ordering::SeqCst), 2);
}

#[test]
fn a_running_stack_keeps_the_machine_up() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    assert_eq!(e.ensure_ready(), Ok(()));
    *fake.ps.lock().unwrap() = STACK.into();
    assert!(!e.stop_if_idle(later(60)), "not idle yet");
    assert_eq!(fake.ps_asked.load(Ordering::SeqCst), 0, "ps is only asked once idle");
    assert!(!e.stop_if_idle(later(601)));
    assert_eq!(fake.ps_asked.load(Ordering::SeqCst), 1);
    assert!(!e.stop_if_idle(later(900)), "asked again only one idle time later");
    assert_eq!(fake.ps_asked.load(Ordering::SeqCst), 1);
    // The stack ends: the next idle time stops the machine.
    *fake.ps.lock().unwrap() = "[]".into();
    assert!(e.stop_if_idle(later(1202)));
    assert_eq!((fake.ps_asked.load(Ordering::SeqCst), fake.stops.load(Ordering::SeqCst)), (2, 1));
}

#[test]
fn a_stack_call_holds_the_machine_while_its_containers_stop() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    assert_eq!(e.ensure_ready(), Ok(()));
    // `down` in progress: the stack's container is stopping, so it no longer holds.
    *fake.ps.lock().unwrap() = r#"[{"Names":["web-1"],"State":"stopping","Labels":{"com.docker.compose.project":"shop"}}]"#.into();
    let call = e.hold();
    assert!(!e.stop_if_idle(later(3600)), "the stack call holds the machine");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
    drop(call);
    assert!(e.stop_if_idle(later(3600) + Duration::from_secs(601)), "an idle time after the call it stops");
    // Every stack tool goes through `stack_call` (and its `stack_call_with`), and its runner has
    // the hold (stacks.rs `the_vm_stays_up_while_compose_is_on_its_way_into_it`) until it returns.
    let tools = include_str!("../../../tools.rs");
    let call = &tools[tools.find("fn stack_call_with(").unwrap()..tools.find("async fn stack_tool(").unwrap()];
    assert!(call.find("stacks::live_runner(&me.chat)").unwrap() < call.find("f(&ctx").unwrap() && call.contains("runner: &runner"));
}

#[test]
fn held_by_reads_each_container_kind() {
    let none = HashSet::new();
    let (born, run) = (1000, "77-live");
    let held = |ps: &str| held_by(ps, born, run, &none);
    // A chat's box exactly as `guest::run_args` makes it (the CI row that held the VM).
    let real_box = r#"[{"Id":"b1","Names":["ducky-walls-live-chat"],"State":"running","StartedAt":2000,"Labels":{"ducky.chat":"walls-live-chat","ducky.image":"ducky-box:d66450a12fa0","ducky.mounts":"ae14","ducky.caps":"a320"}}]"#;
    assert!(held(real_box).is_empty(), "an idle box never holds the VM");
    let labelled_box = r#"[{"Id":"b2","Names":["ducky-chat"],"State":"running","StartedAt":2000,"Labels":{"ducky.box":"1"}}]"#;
    assert!(held(labelled_box).is_empty());
    // Work in an image built on the box has its label too, and still holds.
    for work in [r#""ducky.run":"77-live""#, r#""com.docker.compose.project":"shop""#, r#""ducky.container":"web""#] {
        let row = format!(r#"[{{"Id":"w","Names":["web-1"],"State":"running","StartedAt":2000,"Labels":{{"ducky.box":"1",{work}}}}}]"#);
        assert_eq!(held(&row).len(), 1, "{work}");
    }
    // A person's container whose name only starts like Ducky's is no box.
    assert_eq!(held(r#"[{"Id":"p","Names":["ducky-boxer"],"State":"running","StartedAt":2000}]"#).len(), 1);
    // This run's image run holds; a gone backend's does not.
    let run_row = |owner: &str| format!(r#"[{{"Id":"r1","Names":["ducky-chat-run-1"],"State":"running","StartedAt":2000,"Labels":{{"ducky.chat":"chat","ducky.run":"{owner}"}}}}]"#);
    assert_eq!(held(&run_row(run)).len(), 1);
    assert!(held(&run_row("9-gone")).is_empty());
    // A saved container or a stack service (no run label): by its start time.
    let saved = |started: u64| format!(r#"[{{"Id":"s1","Names":["ducky-chat-web"],"State":"running","StartedAt":{started},"Labels":{{"ducky.chat":"chat","ducky.container":"web"}}}}]"#);
    assert_eq!(held(&saved(2000)).len(), 1, "this run's");
    assert!(held(&saved(500)).is_empty(), "an earlier run's");
    // Stopped containers never hold.
    assert!(held(r#"[{"Id":"x","Names":["ducky-chat-run-2"],"State":"exited","StartedAt":2000}]"#).is_empty());
}

#[test]
fn a_crashed_backends_labelled_run_is_an_orphan_whatever_its_start_time() {
    let row = |run: &str, started: u64| format!(r#"[{{"Id":"c1","Names":["ducky-chat-1-run-1"],"State":"running","StartedAt":{started},"Labels":{{"ducky.run":"{run}"}}}}]"#);
    let none = HashSet::new();
    // Started after this process reached for the VM (walls_live's long-lived process), by
    // another backend that was killed: an orphan, so the idle stop ends it with the machine.
    assert!(held_by(&row("4242-dead", 2000), 1000, "77-live", &none).is_empty());
    // This run's own image run holds, started before or after `born`.
    assert_eq!(held_by(&row("77-live", 2000), 1000, "77-live", &none), [("ducky-chat-1-run-1".to_string(), "started by this run")]);
    assert_eq!(held_by(&row("77-live", 10), 1000, "77-live", &none).len(), 1);
    // Adopted on purpose (Recovery): held even with another run's label.
    assert_eq!(held_by(&row("4242-dead", 10), 1000, "77-live", &HashSet::from(["c1".to_string()])).len(), 1);
    // Unlabelled (saved containers, stacks): the start-time rule as before.
    let plain = r#"[{"Id":"c2","Names":["ducky-x"],"State":"running","StartedAt":2000}]"#;
    assert_eq!(held_by(plain, 1000, "77-live", &none).len(), 1);
    assert!(held_by(plain, 3000, "77-live", &none).is_empty());
    assert!(run_id().starts_with(&format!("{}-", std::process::id())));

    // The engine: another run's container no longer keeps the machine up.
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    assert_eq!(e.ensure_ready(), Ok(()));
    *fake.ps.lock().unwrap() = row("4242-dead", born() + 5);
    assert!(e.stop_if_idle(later(601)), "a gone backend's run: the idle stop ends it");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    assert_eq!(e.ensure_ready(), Ok(()));
    *fake.ps.lock().unwrap() = row(run_id(), born() + 5);
    assert!(!e.stop_if_idle(later(601)), "this run's own keeps it up");
    assert_eq!(e.idle_report()["held"][0][1], "started by this run");
}

#[test]
fn podmans_started_at_is_read_in_each_of_its_forms() {
    let t = 1_797_500_000u64; // 2026-12-17T09:33:20Z
    assert_eq!(started_at(&serde_json::json!(t)), Some(t));
    assert_eq!(started_at(&serde_json::json!(t * 1_000_000_000)), Some(t), "nanoseconds");
    assert_eq!(started_at(&serde_json::json!(t.to_string())), Some(t));
    assert_eq!(started_at(&serde_json::json!("2026-12-17T09:33:20Z")), Some(t));
    assert_eq!(started_at(&serde_json::json!("2026-12-17T09:33:20.123456789Z")), Some(t));
    assert_eq!(started_at(&serde_json::json!("2026-12-17T10:33:20+01:00")), Some(t));
    assert_eq!(started_at(&serde_json::json!("2026-12-17 09:33:20.5 +0000 UTC")), Some(t), "Go's time.String");
    assert_eq!(started_at(&serde_json::json!("1970-01-01T00:00:00Z")), Some(0));
    for unread in [serde_json::json!(null), serde_json::json!("soon"), serde_json::json!("2026-12-17T08:53:20 CET")] {
        assert_eq!(started_at(&unread), None, "{unread}");
    }
    // A date string from before `born` no longer reads as unknown (held forever).
    let row = |started: &str| format!(r#"[{{"Id":"c1","Names":["ducky-chat-1-run-1"],"State":"running","StartedAt":"{started}"}}]"#);
    let none = HashSet::new();
    assert_eq!(holding_containers(&row("2026-12-17T09:33:20Z"), t + 60, &none), 0, "an earlier run's");
    assert_eq!(holding_containers(&row("2026-12-17T09:33:20Z"), t - 60, &none), 1, "this run's");
    assert_eq!(holding_containers(&row("whenever"), t + 60, &none), 1, "unknown is still held");
}

#[test]
fn a_container_an_earlier_run_left_behind_does_not_keep_the_machine_up() {
    // A killed backend's `sleep 3600` image run, and the same started by this run.
    let row = |started: u64| format!(r#"[{{"Id":"c1","Names":["ducky-chat-1-run-1"],"State":"running","StartedAt":{started},"Labels":{{"ducky.chat":"chat-1"}}}}]"#);
    let (left, live, none) = (row(999), row(1000), HashSet::new());
    assert_eq!((working_containers(&left), holding_containers(&left, 1000, &none)), (1, 0), "running, but nobody's");
    assert_eq!(holding_containers(&live, 1000, &none), 1);
    assert_eq!(holding_containers(STACK, 1000, &none), 1, "no start time: unknown is not orphaned");
    assert_eq!(holding_containers(&left, 1000, &HashSet::from(["c1".to_string()])), 1, "adopted by a chat of this run");
    assert_eq!(holding_containers(BOXES, 0, &none), 0);

    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    assert_eq!(e.ensure_ready(), Ok(()));
    *fake.ps.lock().unwrap() = row(born() + 5);
    assert!(!e.stop_if_idle(later(601)), "a live owner's container keeps the machine up");
    *fake.ps.lock().unwrap() = row(born() - 60);
    assert!(e.stop_if_idle(later(1202)), "an earlier run's does not: the idle stop ends it");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
}

#[test]
fn idle_boxes_do_not() {
    assert_eq!(working_containers(BOXES), 0);
    assert_eq!(working_containers(STACK), 1);
    assert_eq!(working_containers(r#"[{"Names":["web"],"State":"exited"}]"#), 0);
    assert_eq!(working_containers("not json"), 0);
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    assert_eq!(e.ensure_ready(), Ok(()));
    *fake.ps.lock().unwrap() = BOXES.into();
    assert!(e.stop_if_idle(later(601)));
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
}

#[test]
fn a_guard_restarts_the_idle_time() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    e.set_idle_time(Duration::from_millis(300));
    assert_eq!(e.ensure_ready(), Ok(()));
    // Two thirds idle, then a hold: the idle time counts again from its drop.
    std::thread::sleep(Duration::from_millis(200));
    drop(e.hold());
    let dropped = Instant::now();
    // Past the first use's idle time, inside the hold's.
    assert!(!e.stop_if_idle(dropped + Duration::from_millis(200)));
    assert!(e.stop_if_idle(dropped + Duration::from_millis(301)));
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
}

#[test]
fn the_idle_time_comes_from_the_setting() {
    // `sandbox_idle_stop_minutes: 30`, as `settings::load(...).idle_stop` gives it.
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    e.set_idle_time(Duration::from_secs(30 * 60));
    assert_eq!(e.ensure_ready(), Ok(()));
    assert!(!e.stop_if_idle(later(11 * 60)), "ten minutes is not the setting");
    assert!(e.stop_if_idle(later(31 * 60)));
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
}

#[test]
fn a_machine_left_running_gets_the_idle_timer() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    fake.folder.store(true, Ordering::SeqCst);
    *fake.state.lock().unwrap() = (true, true); // an earlier run left it up
    assert!(!e.stop_if_idle(later(3600)), "unknown to this run until checked");
    let t = later(0);
    assert!(e.check_left_running(t));
    assert!(!e.stop_if_idle(t + Duration::from_secs(300)));
    assert!(e.stop_if_idle(t + Duration::from_secs(601)));
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
}

/// walls vm-soak-idle-24.04: used 11 s after start-up, looked at 60 s after it, gone 666 s
/// after the last use (660 s allowed): the look had started its idle time again.
#[test]
fn a_machine_this_run_uses_is_not_a_left_running_one() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    fake.folder.store(true, Ordering::SeqCst);
    assert_eq!(e.ensure_ready(), Ok(()));
    let used = Instant::now();
    let probes = fake.probes.load(Ordering::SeqCst);
    assert!(!e.check_left_running(used + Duration::from_secs(50)), "this run's own machine");
    assert_eq!(fake.probes.load(Ordering::SeqCst), probes, "and not looked at");
    assert!(e.stop_if_idle(used + Duration::from_secs(600)), "idle counts from the last use");
    // Stopped by this run, then up again without it: left running, as at start-up.
    *fake.state.lock().unwrap() = (true, true);
    assert!(e.check_left_running(used + Duration::from_secs(700)));
    assert!(!e.stop_if_idle(used + Duration::from_secs(1299)));
    assert!(e.stop_if_idle(used + Duration::from_secs(1300)));
}

#[test]
fn nothing_is_asked_when_podman_was_never_set_up() {
    let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
    assert!(!e.check_left_running(Instant::now()));
    assert_eq!(fake.probes.load(Ordering::SeqCst), 0, "no state probe without Ducky's Podman folder");
    assert!(!e.stop_if_idle(later(3600)));
    assert_eq!((fake.ps_asked.load(Ordering::SeqCst), fake.stops.load(Ordering::SeqCst)), (0, 0));
}
