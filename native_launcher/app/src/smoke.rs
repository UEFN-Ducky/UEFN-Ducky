//! `UEFN-Ducky.exe --runtime-smoke <out.json>`: the smoke is the Python app's own
//! (`frontend/runtime_smoke.py`), and that app lives in `host/` since the launcher took its
//! name. Installers and CI that still name this EXE get the same answer, never a window.

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

pub const FLAG: &str = "--runtime-smoke";

// ponytail: one fixed limit, above the smoke's own 120 s plugin load; an env knob if a slow PC ever needs more.
const LIMIT: Duration = Duration::from_secs(240);

/// Run the plugin host's smoke with `args` (the report path first) and give its exit code.
pub fn run(args: &[OsString]) -> u8 {
    let report = args.first().map(Path::new);
    let host = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join(backend::HOST_DIR).join(exe.file_name()?)));
    let Some(host) = host.filter(|host| host.is_file()) else {
        return failed(report, "find the plugin host", format!("no {} folder with the app beside this EXE", backend::HOST_DIR));
    };
    let mut command = Command::new(host);
    command.arg(FLAG).args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    wait(command, report, LIMIT)
}

/// The host's exit code, or 1 with the report written when it does not start or answer in `limit`.
fn wait(mut host: Command, report: Option<&Path>, limit: Duration) -> u8 {
    let mut child = match host.spawn() {
        Ok(child) => child,
        Err(error) => return failed(report, "start the plugin host", format!("{}: {error}", host.get_program().to_string_lossy())),
    };
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code().and_then(|code| u8::try_from(code).ok()).unwrap_or(1),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return failed(report, "wait for the plugin host", format!("no answer in {} s", limit.as_secs_f32()));
            }
            Err(error) => return failed(report, "wait for the plugin host", error.to_string()),
        }
    }
}

fn failed(report: Option<&Path>, stage: &str, why: String) -> u8 {
    let line = format!("runtime smoke failed at \"{stage}\": {why}");
    if let Some(path) = report {
        let _ = std::fs::write(path, serde_json::json!({"ok": false, "stage": stage, "error": line}).to_string());
    }
    crate::console::print_line(&line);
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    /// A program that runs about `seconds`, then exits 0.
    fn runs_for(seconds: u32) -> Command {
        let mut command = if cfg!(windows) { Command::new("ping") } else { Command::new("sleep") };
        if cfg!(windows) {
            command.args(["-n", &(seconds + 1).to_string(), "127.0.0.1"]);
        } else {
            command.arg(seconds.to_string());
        }
        command.stdout(Stdio::null());
        command
    }

    fn report(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ducky-smoke-{name}-{}.json", std::process::id()))
    }

    fn read(path: &Path) -> serde_json::Value {
        let doc = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let _ = std::fs::remove_file(path);
        doc
    }

    #[test]
    fn a_host_that_never_answers_is_stopped_at_the_limit() {
        let out = report("limit");
        let started = Instant::now();
        assert_eq!(wait(runs_for(60), Some(&out), Duration::from_millis(300)), 1);
        assert!(started.elapsed() < Duration::from_secs(20), "the limit did not hold: {:?}", started.elapsed());
        let doc = read(&out);
        assert_eq!(doc["ok"], false);
        assert_eq!(doc["stage"], "wait for the plugin host");
        assert!(doc["error"].as_str().unwrap().contains("no answer in 0.3 s"), "{doc}");
    }

    #[test]
    fn a_host_that_answers_gives_its_own_exit_code_and_report() {
        let out = report("answers");
        assert_eq!(wait(runs_for(0), Some(&out), Duration::from_secs(60)), 0);
        assert!(!out.exists(), "the launcher wrote over the host's report");
    }

    #[test]
    fn a_host_that_cannot_start_names_the_stage() {
        let out = report("missing");
        assert_eq!(wait(Command::new(out.with_extension("exe")), Some(&out), Duration::from_secs(1)), 1);
        assert_eq!(read(&out)["stage"], "start the plugin host");
    }
}
