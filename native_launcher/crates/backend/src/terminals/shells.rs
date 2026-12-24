//! Which shell a terminal runs (`frontend/ui_web/terminal/shells.py`): Git Bash or
//! PowerShell on Windows; bash, zsh, fish or pwsh on Linux and macOS.
//!
//! Each lookup stats a few files: callers run it inside `spawn_blocking`.

use std::path::{Path, PathBuf};

const BASH_CANDIDATES: [&str; 2] = [r"C:\Program Files\Git\bin\bash.exe", r"C:\Program Files (x86)\Git\bin\bash.exe"];
/// An agent's PowerShell: no profile and no PSReadLine (~93 MB against ~35 MB, Nov 5 2026).
/// The two modules nearly every command needs are imported by name, not left to autoload:
/// walled Windows PowerShell on ARM64 found no `Write-Output` through autoload, and a failed
/// import prints its real reason on the first screen instead of "not recognized" later.
const PS_AGENT_ARGS: [&str; 3] = [
    "-NoProfile",
    "-Command",
    "Remove-Module PSReadLine -ErrorAction SilentlyContinue; Import-Module Microsoft.PowerShell.Utility, Microsoft.PowerShell.Management",
];
const POSIX_SHELLS: [&str; 3] = ["bash", "zsh", "fish"];

fn posix() -> bool {
    !cfg!(windows)
}

/// `shutil.which(name)`.
pub fn which(name: &str) -> Option<PathBuf> {
    which_in(name, &std::env::var_os("PATH")?)
}

/// `shutil.which(name, path=path)`.
pub fn which_in(name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    let exts: Vec<String> = if cfg!(windows) && Path::new(name).extension().is_none() {
        std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into()).split(';').filter(|e| !e.is_empty()).map(str::to_string).collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(path).find_map(|dir| exts.iter().map(|ext| dir.join(format!("{name}{ext}"))).find(|candidate| candidate.is_file()))
}

fn posix_exe(label: &str) -> Option<PathBuf> {
    if label == "powershell" {
        return which("pwsh").or_else(|| which("powershell"));
    }
    which(label).or_else(|| {
        let fixed = PathBuf::from(format!("/bin/{label}"));
        (matches!(label, "bash" | "zsh") && fixed.is_file()).then_some(fixed)
    })
}

/// Git for Windows' bash; never WSL's `System32\bash.exe` stand-in under `usr\bin`.
pub fn git_bash() -> Option<PathBuf> {
    if let Some(found) = BASH_CANDIDATES.iter().map(PathBuf::from).find(|candidate| candidate.is_file()) {
        return Some(found);
    }
    which("bash").filter(|found| !found.to_string_lossy().replace('/', "\\").to_lowercase().contains("usr\\bin\\bash"))
}

/// `program` is Git for Windows' `Git\bin\bash.exe`: it only starts `Git\usr\bin\bash.exe`,
/// the real shell, and waits for it.
pub fn is_launcher(program: &str) -> bool {
    let bin = Path::new(program).parent().filter(|dir| dir.file_name().is_some_and(|name| name.eq_ignore_ascii_case("bin")));
    cfg!(windows) && bin.and_then(Path::parent).is_some_and(|git| git.join(r"usr\bin\bash.exe").is_file())
}

/// The person's login shell when it is one we drive, else zsh on macOS, else bash.
pub fn default_posix_shell() -> String {
    let name = std::env::var("SHELL").ok().and_then(|shell| Path::new(&shell).file_name().map(|n| n.to_string_lossy().to_lowercase())).unwrap_or_default();
    if POSIX_SHELLS.contains(&name.as_str()) && posix_exe(&name).is_some() {
        return name;
    }
    if cfg!(target_os = "macos") && posix_exe("zsh").is_some() { "zsh".into() } else { "bash".into() }
}

pub fn shell_label(shell: &str) -> String {
    if posix() {
        let name = Path::new(shell.trim()).file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        if matches!(name.as_str(), "pwsh" | "powershell" | "ps") {
            return "powershell".into();
        }
        return if POSIX_SHELLS.contains(&name.as_str()) { name } else { default_posix_shell() };
    }
    let name = if shell.trim().is_empty() { "bash".to_string() } else { shell.trim().to_lowercase() };
    if matches!(name.as_str(), "pwsh" | "powershell" | "ps") { "powershell".into() } else { "bash".into() }
}

/// The shell an agent's terminal gets: bash where Git Bash is installed, else PowerShell.
pub fn agent_shell(shell: &str) -> String {
    let label = shell_label(shell);
    if posix() {
        if label == "zsh" && cfg!(target_os = "macos") && posix_exe("zsh").is_some() {
            return "zsh".into();
        }
        return if label == "powershell" && posix_exe("powershell").is_some() { "powershell".into() } else { "bash".into() };
    }
    if label == "bash" && git_bash().is_none() {
        return "powershell".into();
    }
    label
}

/// Shell labels a new terminal can offer on this PC (bash first).
pub fn available_shells() -> Vec<String> {
    if !posix() {
        return if git_bash().is_some() { vec!["bash".into(), "powershell".into()] } else { vec!["powershell".into()] };
    }
    std::iter::once("bash".to_string()).chain(["zsh", "fish", "powershell"].into_iter().filter(|s| posix_exe(s).is_some()).map(str::to_string)).collect()
}

/// The argv a terminal starts on its pty. `agent`: start it light.
pub fn resolve_shell(shell: &str, agent: bool) -> Result<Vec<String>, String> {
    let text = |path: PathBuf| path.to_string_lossy().into_owned();
    let label = shell_label(shell);
    if label == "powershell" {
        let exe = if posix() {
            posix_exe("powershell")
        } else {
            which("powershell").or_else(|| which("pwsh")).or_else(|| {
                let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
                Some(Path::new(&root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe")).filter(|p| p.is_file())
            })
        };
        let exe = exe.ok_or_else(|| if posix() { "pwsh not found on PATH".to_string() } else { "PowerShell not found on PATH".to_string() })?;
        // -NoExit keeps the interactive shell alive under ConPTY.
        let mut argv = vec![text(exe), "-NoLogo".into(), "-NoExit".into()];
        if agent {
            argv.extend(PS_AGENT_ARGS.iter().map(|s| s.to_string()));
        }
        return Ok(argv);
    }
    if posix() {
        let exe = posix_exe(&label).ok_or_else(|| format!("{label} not found on PATH"))?;
        let light: &[&str] = match (agent, label.as_str()) {
            (true, "bash") => &["--noprofile", "--norc"],
            (true, "zsh") => &["-f"],
            (true, "fish") => &["--no-config"],
            _ => &[],
        };
        return Ok(std::iter::once(text(exe)).chain(light.iter().map(|s| s.to_string())).collect());
    }
    let exe = git_bash().ok_or("Git Bash not found. Install Git for Windows or add bash.exe to PATH.")?;
    // A login shell: plain -i can exit at once under some ConPTY attach sequences. An agent's
    // skips the profiles: Git's bash.exe wrapper sets PATH (usr/bin, mingw64) itself.
    let light: &[&str] = if agent { &["--login", "--noprofile", "--norc"] } else { &["--login"] };
    Ok(std::iter::once(text(exe)).chain(light.iter().map(|s| s.to_string())).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_bash_or_powershell_on_windows_and_the_posix_shells_elsewhere() {
        for ps in ["pwsh", "PowerShell", " ps "] {
            assert_eq!(shell_label(ps), "powershell");
        }
        if cfg!(windows) {
            assert_eq!((shell_label(""), shell_label("zsh"), shell_label("BASH")), ("bash".into(), "bash".into(), "bash".into()));
            assert_eq!(available_shells().last().map(String::as_str), Some("powershell"));
        } else {
            assert_eq!(shell_label("/usr/bin/fish"), "fish");
            assert_eq!(available_shells()[0], "bash");
        }
        // An agent never gets an error for a missing Git Bash: PowerShell instead.
        assert!(["bash", "powershell", "zsh"].contains(&agent_shell("bash").as_str()));
    }

    #[test]
    fn an_agents_powershell_loads_its_core_modules_by_name() {
        let start = PS_AGENT_ARGS[2];
        assert!(start.starts_with("Remove-Module PSReadLine") && start.contains("Import-Module Microsoft.PowerShell.Utility, Microsoft.PowerShell.Management"));
    }

    #[test]
    fn which_finds_a_program_on_path_and_not_a_made_up_one() {
        assert!(which("ducky-no-such-program-xyz").is_none());
        let program = if cfg!(windows) { "cmd" } else { "sh" };
        assert!(which(program).is_some());
    }
}
