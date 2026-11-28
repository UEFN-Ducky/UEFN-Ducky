//! What the macOS and Linux window code asks of the system: the helper programs Python
//! drives (`wmctrl`, `xprop`, `xdotool`, `grim`, `import`, `xclip`, `wl-paste`, `pbpaste`),
//! the environment and `/proc`. [`System`] is the real one; tests hand the same code a
//! [`Recorder`] that answers from a script and keeps every command line it was given.
//! Every call blocks: callers run inside `spawn_blocking`.
#![cfg_attr(windows, allow(dead_code))]
#![allow(clippy::disallowed_methods)]

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
#[cfg(test)]
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A helper's exit code and what it wrote to stdout.
pub struct Output {
    pub code: i32,
    pub stdout: Vec<u8>,
}

/// One process: its pid, `/proc/<pid>/comm` and its argv[0], as read.
pub struct Proc {
    pub pid: u32,
    pub comm: String,
    pub argv0: String,
}

pub trait Host: Sync {
    /// Run `argv` (stdin closed), at most `HELPER_TIMEOUT`; None when it can't start or ran over.
    fn run(&self, argv: &[&str]) -> Option<Output>;
    /// The program is on PATH (`shutil.which`).
    fn has(&self, exe: &str) -> bool;
    fn env(&self, key: &str) -> Option<String>;
    fn procs(&self) -> Vec<Proc>;
    fn sleep(&self, seconds: f64);
}

/// Python's `subprocess.run(..., timeout=5)` for every helper.
const HELPER_TIMEOUT: Duration = Duration::from_secs(5);

pub struct System;

impl Host for System {
    fn run(&self, argv: &[&str]) -> Option<Output> {
        let (exe, rest) = argv.split_first()?;
        let mut child = Command::new(exe).args(rest).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
        let mut out = child.stdout.take()?;
        // A capture's pixels outgrow the pipe: read while the helper writes.
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = out.read_to_end(&mut bytes);
            bytes
        });
        let deadline = Instant::now() + HELPER_TIMEOUT;
        let code = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code().unwrap_or(-1),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        };
        Some(Output { code, stdout: reader.join().unwrap_or_default() })
    }

    fn has(&self, exe: &str) -> bool {
        let Some(path) = std::env::var_os("PATH") else { return false };
        std::env::split_paths(&path).any(|dir| dir.join(exe).is_file())
    }

    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn procs(&self) -> Vec<Proc> {
        let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
        let mut out = Vec::new();
        for entry in dir.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
            let base = Path::new("/proc").join(pid.to_string());
            let comm = std::fs::read_to_string(base.join("comm")).unwrap_or_default();
            let Ok(cmdline) = std::fs::read(base.join("cmdline")) else { continue };
            let argv0 = String::from_utf8_lossy(cmdline.split(|b| *b == 0).next().unwrap_or_default()).into_owned();
            out.push(Proc { pid, comm: comm.trim().to_string(), argv0 });
        }
        out
    }

    fn sleep(&self, seconds: f64) {
        std::thread::sleep(Duration::from_secs_f64(seconds.max(0.0)));
    }
}

/// A stand-in system for tests: scripted answers by command-line prefix, every call kept.
#[cfg(test)]
#[derive(Default)]
pub struct Recorder {
    pub answers: Vec<(String, i32, Vec<u8>)>,
    pub programs: Vec<String>,
    pub vars: Vec<(String, String)>,
    pub processes: Vec<(u32, String, String)>,
    pub calls: Mutex<Vec<String>>,
}

#[cfg(test)]
impl Recorder {
    /// Answer a command line starting with `prefix` with `stdout` and exit code 0.
    pub fn answer(mut self, prefix: &str, stdout: impl Into<Vec<u8>>) -> Recorder {
        self.answers.push((prefix.to_string(), 0, stdout.into()));
        self
    }
    pub fn program(mut self, exe: &str) -> Recorder {
        self.programs.push(exe.to_string());
        self
    }
    pub fn var(mut self, key: &str, value: &str) -> Recorder {
        self.vars.push((key.to_string(), value.to_string()));
        self
    }
    pub fn process(mut self, pid: u32, comm: &str, argv0: &str) -> Recorder {
        self.processes.push((pid, comm.to_string(), argv0.to_string()));
        self
    }
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
impl Host for Recorder {
    fn run(&self, argv: &[&str]) -> Option<Output> {
        let line = argv.join(" ");
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(line.clone());
        }
        if !self.has(argv.first()?) {
            return None;
        }
        // The longest matching prefix: "xdotool getactivewindow" before "xdotool".
        let hit = self.answers.iter().filter(|(prefix, _, _)| line.starts_with(prefix.as_str())).max_by_key(|(prefix, _, _)| prefix.len());
        Some(hit.map_or(Output { code: 0, stdout: Vec::new() }, |(_, code, out)| Output { code: *code, stdout: out.clone() }))
    }

    fn has(&self, exe: &str) -> bool {
        self.programs.iter().any(|p| p == exe)
    }

    fn env(&self, key: &str) -> Option<String> {
        self.vars.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    fn procs(&self) -> Vec<Proc> {
        self.processes.iter().map(|(pid, comm, argv0)| Proc { pid: *pid, comm: comm.clone(), argv0: argv0.clone() }).collect()
    }

    fn sleep(&self, _seconds: f64) {}
}
