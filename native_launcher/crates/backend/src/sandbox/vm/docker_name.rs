//! Windows' `docker_engine` pipe is Docker Desktop's. `podman machine start` (and
//! `init --now`) looks whether that name is free and, when it is, its helper
//! (`win-sshproxy.exe`) listens there as long as it runs: Docker Desktop then crashes when it
//! starts. Podman 6.2.1 has no switch for it (`launchWinProxy`), so Ducky holds a free name
//! while its machine starts. Podman finds it taken and leaves it alone.

/// The name Docker Desktop listens on.
pub const DOCKER_PIPE: &str = "docker_engine";

/// A pipe name kept from others until this is dropped; holds nothing when another program
/// already has the name, and on an OS without such pipes.
// ponytail: Docker Desktop started in these seconds still finds the name taken; opening it
// again works. Goes away once Podman can be told to leave the name alone.
pub struct Held {
    #[cfg(windows)]
    _pipe: Option<std::os::windows::io::OwnedHandle>,
}

/// Docker's name, held for a podman call that starts a machine; None for every other call.
pub fn held_for<S: AsRef<str>>(args: &[S]) -> Option<Held> {
    starts_a_machine(args).then(|| hold(DOCKER_PIPE))
}

fn starts_a_machine<S: AsRef<str>>(args: &[S]) -> bool {
    let words: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    match words.as_slice() {
        ["machine", "start", ..] => true,
        ["machine", "init", rest @ ..] => rest.contains(&"--now"),
        _ => false,
    }
}

#[cfg(windows)]
fn hold(name: &str) -> Held {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND};
    use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS};

    let path: Vec<u16> = format!(r"\\.\pipe\{name}").encode_utf16().chain([0]).collect();
    // SAFETY: `path` ends in a zero and outlives the call; no security attributes are passed.
    let pipe = unsafe {
        CreateNamedPipeW(path.as_ptr(), PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_REJECT_REMOTE_CLIENTS, 1, 0, 0, 0, std::ptr::null())
    };
    // SAFETY: a valid handle the call just made, owned by nothing else.
    Held { _pipe: (pipe != INVALID_HANDLE_VALUE).then(|| unsafe { OwnedHandle::from_raw_handle(pipe) }) }
}

#[cfg(not(windows))]
fn hold(_name: &str) -> Held {
    Held {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::vm::engine::MachineOptions;
    use crate::sandbox::vm::{cluster, windows};

    #[test]
    fn only_a_call_that_starts_a_machine_holds_the_name() {
        assert!(starts_a_machine(&windows::start_args("m")));
        assert!(starts_a_machine(&windows::init_args("m", &MachineOptions::default())));
        assert!(starts_a_machine(&cluster::windows_init_args("m-k8s")));
        assert!(starts_a_machine(&["machine", "start", "m-k8s"]));
        for other in [&["machine", "stop", "m"][..], &["machine", "init", "m"], &["machine", "ssh", "m", "start"], &["start", "box"], &["info"], &[]] {
            assert!(!starts_a_machine(other), "{other:?}");
        }
    }

    /// Every way Ducky starts a Podman machine goes through [`held_for`].
    #[test]
    fn every_machine_start_holds_the_name() {
        for (file, source, starter) in [
            ("windows.rs", include_str!("windows.rs"), "async fn run(&self"),
            ("cluster.rs", super::super::cluster::SOURCE, "async fn podman(&self, args: Vec<String>"),
            ("engine.rs", super::super::engine::SOURCE, "fn start_with(&mut self"),
        ] {
            let body = &source[source.find(starter).unwrap_or_else(|| panic!("{file}: {starter}"))..];
            let body = &body[..body.find("\n    }\n").unwrap()];
            assert!(body.contains("let _held = ") && body.contains("docker_name::held_for("), "{file}: {starter}");
        }
    }

    /// Podman's own look (`PipeNameAvailable`): the name is free only when the file system
    /// says "not found". It looks more than once, so every look must find it taken.
    #[cfg(windows)]
    #[test]
    fn a_held_name_is_taken_until_it_is_let_go() {
        let name = format!("ducky-docker-name-{}", std::process::id());
        let free = || std::fs::metadata(format!(r"\\.\pipe\{name}")).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        assert!(free(), "free before");
        let held = hold(&name);
        assert!(held._pipe.is_some());
        assert!(!free() && !free() && !free(), "taken at every look");
        // A second holder gets nothing, and letting go of nothing leaves the first one's name.
        let second = hold(&name);
        assert!(second._pipe.is_none());
        drop(second);
        assert!(!free(), "still the first one's");
        drop(held);
        assert!(free(), "free again for Docker Desktop");
    }
}
