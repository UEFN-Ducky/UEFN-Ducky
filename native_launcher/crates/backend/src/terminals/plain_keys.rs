//! A key typed into Git Bash while a command runs there must not fill the PC's memory.
//!
//! A Windows program can switch on "win32 input mode" in its console (`ESC[?9001h`; any raw
//! terminal log has it). Git Bash's runtime only notices that code from its own tools. Its
//! console thread (msys2 3.5.7 to 3.6.12, `cons_master_thread`) then reads the waiting keys,
//! writes them back, finds them changed and starts over, each time with 20 times as many: one
//! key took conhost and bash to 42 GB (Dec 22 and 24 2026). So the mode goes off right before
//! keys do (`Session::plain_keys_first`).
//!
//! Nothing typed can switch it off: the code has to be printed in the terminal's own console,
//! where the backend isn't. A short program there does it, `Ducky-Sandbox-Exec plain-keys`.
//! Never `cmd /c`: cmd sets the console back to whole lines with echo, for the program running
//! there too, and an editor or an agent's CLI then gets no key before Enter.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, SlavePty};

use super::session::{non_console_children, real_shell_pid};

/// Switches win32 input mode off, printed after `ESC`.
pub const OFF: &str = "[?9001l";
/// Keys this soon after a switch-off share it: a person's typing starts no helper per key.
pub const SHARED_FOR: Duration = Duration::from_millis(250);
/// The backend's command that runs [`print`].
pub const COMMAND: &str = "plain-keys";
/// A helper that takes longer is ended, and the keys go in without it.
const HELPER_LIMIT: Duration = Duration::from_secs(1);

/// The pty's inner end, kept to start the helper in its console. None off Windows, and once
/// the shell ended.
pub type Slave = Arc<Mutex<Option<Box<dyn SlavePty + Send>>>>;

/// Whether a command runs in a Git Bash at or under the terminal's first process `root`: a
/// shell of its own at its prompt is none.
pub fn git_bash_runs(procs: &crate::proc::Table, root: i64) -> bool {
    let shell = real_shell_pid(procs, root);
    let bash = |pid: &i64| procs.get(pid).is_some_and(|proc| ["bash.exe", "sh.exe"].iter().any(|name| proc.name.eq_ignore_ascii_case(name)));
    crate::proc::tree(procs, shell).iter().any(|pid| bash(pid) && (*pid != shell || !non_console_children(procs, shell).is_empty()))
}

/// The console program beside this one, and its words; in a test this very test program.
fn helper() -> Option<(PathBuf, Vec<&'static str>)> {
    let own = std::env::current_exe().ok()?;
    if cfg!(test) {
        return Some((own, vec!["--exact", "terminals::plain_keys::tests::as_the_helper"]));
    }
    let helper = own.with_file_name(crate::sandbox::walls::CONSOLE_HELPER);
    helper.is_file().then(|| (helper, vec![COMMAND]))
}

/// Switch win32 input mode off in the terminal of `slave`. Blocking, some 20 ms.
#[allow(clippy::disallowed_methods)] // on a blocking thread
pub fn switch_off(slave: &Slave) {
    let slave = slave.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (Some(slave), Some((program, words))) = (slave.as_ref(), helper()) else { return };
    let mut command = CommandBuilder::new(program);
    command.args(words);
    let Ok(mut child) = slave.spawn_command(command) else { return };
    let until = Instant::now() + HELPER_LIMIT;
    while matches!(child.try_wait(), Ok(None)) {
        if Instant::now() > until {
            let _ = child.kill();
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The helper's whole work: print the code in the console it was started in. The screen's mode
/// changes only where it takes no codes, and goes back at once; the keys' mode never does.
#[cfg(windows)]
pub fn print() -> bool {
    use std::io::Write;
    use windows_sys::Win32::System::Console::{ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING};
    let Ok(mut screen) = std::fs::OpenOptions::new().read(true).write(true).open("CONOUT$") else { return false };
    let Some(before) = mode(&screen) else { return false };
    let codes = before | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
    if codes != before && !set_mode(&screen, codes) {
        return false;
    }
    let printed = screen.write_all(format!("\x1b{OFF}").as_bytes()).is_ok();
    if codes != before {
        set_mode(&screen, before);
    }
    printed
}

#[cfg(not(windows))]
pub fn print() -> bool {
    false
}

#[cfg(windows)]
fn mode(console: &std::fs::File) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    let mut mode = 0;
    // SAFETY: `console` keeps the handle open for the call; `mode` is a u32 to write to.
    let read = unsafe { windows_sys::Win32::System::Console::GetConsoleMode(console.as_raw_handle(), &mut mode) };
    (read != 0).then_some(mode)
}

#[cfg(windows)]
fn set_mode(console: &std::fs::File, mode: u32) -> bool {
    use std::os::windows::io::AsRawHandle;
    // SAFETY: `console` keeps the handle open for the call.
    unsafe { windows_sys::Win32::System::Console::SetConsoleMode(console.as_raw_handle(), mode) != 0 }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// [`READS_KEYS`] set: this test is a program that reads its own keys.
    #[cfg(windows)]
    pub const READS_KEYS: &str = "DUCKY_TEST_READS_KEYS";

    /// What a session test's helper runs ([`helper`]). In a plain test run it only prints the code.
    #[test]
    fn as_the_helper() {
        print();
    }

    /// As an editor or an agent's CLI does: every key at once, no echo, and the console stays as
    /// this program set it. Run in a terminal by the session's test; does nothing by itself.
    #[cfg(windows)]
    #[test]
    fn as_a_program_that_reads_its_own_keys() {
        use std::io::Read;
        if std::env::var_os(READS_KEYS).is_none() {
            return;
        }
        let open = |name: &str| std::fs::OpenOptions::new().read(true).write(true).open(name).unwrap();
        let (keys, screen) = (open("CONIN$"), open("CONOUT$"));
        // VT input and window events; codes on, no wrap, a line feed alone goes straight down.
        assert!(set_mode(&keys, 0x208) && set_mode(&screen, 0xd));
        let before = (mode(&keys), mode(&screen));
        println!("reads keys");
        let mut key = [0];
        while key != *b"a" {
            (&keys).read_exact(&mut key).unwrap();
        }
        assert_eq!((mode(&keys), mode(&screen)), before);
    }

    #[test]
    fn a_command_in_git_bash_is_told_from_its_prompt() {
        let runs = |rows: &[(i64, i64, &str)]| {
            let procs = rows.iter().map(|&(pid, ppid, name)| (pid, crate::proc::Proc { pid, ppid, name: name.into(), started: 1.0, ..Default::default() })).collect();
            git_bash_runs(&procs, 10)
        };
        let prompt = [(10, 1, "bash.exe"), (11, 10, "bash.exe"), (12, 10, "conhost.exe")];
        assert!(!runs(&prompt), "Git Bash at its prompt, behind its launcher");
        assert!(runs(&[&prompt[..], &[(13, 11, "cargo.exe")]].concat()));
        assert!(!runs(&[(10, 1, "powershell.exe"), (11, 10, "cargo.exe")]), "no Git Bash in it");
        assert!(runs(&[(10, 1, "powershell.exe"), (11, 10, "bash.exe")]), "a script from PowerShell");
    }
}
