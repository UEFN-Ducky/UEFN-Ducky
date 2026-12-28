//! A command that needs no shell: one program and plain arguments. Inside Windows' native walls
//! `sandbox_run` starts it directly on the terminal's pty, without the 38 MB PowerShell that
//! would only wait for it.
//!
//! Quoting is the trap: an argument must arrive exactly as PowerShell would hand it over. So
//! [`words`] takes only what it is sure of and answers None for everything else (a pipe, a
//! variable, `;`, a quote inside an argument, an empty argument, `-a.b`, which PowerShell 5
//! splits in two): the shell runs that, as before.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Programs called by bare name. Any other bare name may be PowerShell's own (`sort`, `curl`,
/// `where` are aliases there). Git is left out: its guards look at the terminal it runs in.
const KNOWN: [&str; 23] = [
    "python", "python3", "py", "node", "deno", "bun", "uv", "cargo", "rustc", "go", "java", "javac", "dotnet", "php", "ffmpeg", "ffprobe", "blender", "ninja", "cmake", "make", "gcc", "clang", "pytest",
];

/// `command`'s program and arguments, or None when a shell has to read it.
pub fn words(command: &str) -> Option<Vec<String>> {
    let command = command.trim();
    let mut out = Vec::new();
    let mut rest = command;
    while !rest.is_empty() {
        let quote = rest.chars().next().filter(|c| matches!(*c, '\'' | '"'));
        let (word, after) = match quote {
            Some(quote) => {
                let inside = &rest[1..];
                let end = inside.find(quote)?;
                let word = &inside[..end];
                // A quoted first word is a text to PowerShell, not a program.
                if out.is_empty() || !quoted_is_plain(word, quote) {
                    return None;
                }
                (word, &inside[end + 1..])
            }
            None => {
                let end = rest.find(' ').unwrap_or(rest.len());
                if !bare_is_plain(&rest[..end]) {
                    return None;
                }
                (&rest[..end], &rest[end..])
            }
        };
        // `'a'b` is one argument in some shells and two in others.
        if !after.is_empty() && !after.starts_with(' ') {
            return None;
        }
        out.push(word.to_string());
        rest = after.trim_start_matches(' ');
    }
    (!out.is_empty()).then_some(out)
}

fn quoted_is_plain(word: &str, quote: char) -> bool {
    let special = |c: char| c.is_control() || is_quote(c) || (quote == '"' && matches!(c, '$' | '`'));
    // PowerShell 5 drops an empty argument, and a backslash at the end would escape its quote.
    !word.is_empty() && !word.ends_with('\\') && !word.contains(special)
}

/// PowerShell takes the curly quotes for quotes too.
fn is_quote(c: char) -> bool {
    matches!(c, '\'' | '"' | '\u{2018}'..='\u{201f}')
}

fn bare_is_plain(word: &str) -> bool {
    if !word.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | '\\' | '.' | ':' | '=' | '+')) {
        return false;
    }
    match word.chars().next() {
        // `-a.b` and `-a:b` are split or bound by PowerShell; `--` and `-5` are read by it too.
        Some('-') => word.trim_start_matches('-').starts_with(|c: char| c.is_ascii_alphabetic()) && !word.contains(['.', ':']),
        // `1e5`, `10kb`, `1.0`, `007` are numbers to it.
        Some(c) if c.is_ascii_digit() => word.len() <= 9 && word.bytes().all(|b| b.is_ascii_digit()) && (word == "0" || c != '0'),
        Some(c) => c != '+' && c != '=',
        None => false,
    }
}

/// The program (its whole path) and arguments to start without a shell from the folder `work`,
/// or None: the shell runs it. A console `.exe` only, since PowerShell doesn't wait for a window's
/// program and a `.cmd` needs a shell itself. Blocks (a few stats and one small read).
pub fn program(command: &str, work: &Path, path: &OsStr) -> Option<Vec<String>> {
    let mut argv = words(command)?;
    let name = argv[0].clone();
    let exe = if name.contains(['/', '\\']) {
        // Joined, an absolute one stays as it is.
        work.join(&name)
    } else {
        let stem = name.to_ascii_lowercase();
        if !KNOWN.contains(&stem.strip_suffix(".exe").unwrap_or(&stem)) {
            return None;
        }
        super::shells::which_in(&name, path)?
    };
    let is_exe = exe.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    if !is_exe || !is_console(&exe) {
        return None;
    }
    argv[0] = exe.to_string_lossy().into_owned();
    Some(argv)
}

/// Its header says it is a console program.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn is_console(exe: &PathBuf) -> bool {
    use std::io::Read;
    let mut head = Vec::new();
    let read = std::fs::File::open(exe).and_then(|file| file.take(4096).read_to_end(&mut head));
    read.is_ok() && console_header(&head)
}

fn console_header(head: &[u8]) -> bool {
    const CONSOLE: u16 = 3;
    let at = |from: usize, n: usize| head.get(from..from + n);
    let Some(pe) = at(0x3c, 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize).filter(|pe| *pe < 4096) else { return false };
    // The signature (4), the file header (20), then the subsystem 68 bytes into the next part.
    at(0, 2) == Some(b"MZ".as_slice()) && at(pe, 4) == Some(b"PE\0\0".as_slice()) && at(pe + 92, 2).is_some_and(|b| u16::from_le_bytes([b[0], b[1]]) == CONSOLE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(command: &str) -> Vec<String> {
        words(command).unwrap_or_else(|| panic!("{command} needs no shell"))
    }

    #[test]
    fn a_program_and_plain_arguments_need_no_shell() {
        assert_eq!(split("python build.py --out dist"), ["python", "build.py", "--out", "dist"]);
        assert_eq!(split("  cargo   test -p backend "), ["cargo", "test", "-p", "backend"]);
        assert_eq!(split("node app.js 'two words' \"and more\""), ["node", "app.js", "two words", "and more"]);
        assert_eq!(split("python größe.py 'ä 100%'"), ["python", "größe.py", "ä 100%"]);
        assert_eq!(split(r"C:\tools\a.exe --name=x 12 0 sub/dir\file"), [r"C:\tools\a.exe", "--name=x", "12", "0", r"sub/dir\file"]);
    }

    #[test]
    fn anything_a_shell_reads_goes_to_the_shell() {
        for needs in [
            "", "python a.py | more", "python a.py; python b.py", "python a.py && x", "python $file", "python a.py > out.txt", "python (1)", "python a,b", "python *.py", "python @args",
            "python a.py # note", "python a`nb", "python \"$x\"", "python \"a`tb\"", "python 'say \"hi\"'", "python \"it's\"", "python 'it''s'", "python ''", "python 'a\\'", "python 'a'b",
            "python 'open", "python -a.b", "python -a:b", "python --", "python -5", "python 1e5", "python 007", "python 1.0", "python %PATH%", "python ‘a’", "'python' a.py", "& python a.py", "python a.py\npython b.py",
            "python ~/x", "python {a}",
        ] {
            assert_eq!(words(needs), None, "{needs}");
        }
    }

    fn header(subsystem: u16) -> Vec<u8> {
        let mut head = vec![0u8; 512];
        head[..2].copy_from_slice(b"MZ");
        head[0x3c] = 0x80;
        head[0x80..0x84].copy_from_slice(b"PE\0\0");
        head[0x80 + 92..0x80 + 94].copy_from_slice(&subsystem.to_le_bytes());
        head
    }

    #[test]
    fn only_a_console_program_is_started_directly() {
        assert!(console_header(&header(3)));
        assert!(!console_header(&header(2)), "a window's program: PowerShell doesn't wait for it");
        assert!(!console_header(b"MZ") && !console_header(b"") && !console_header(&[0; 512]));
        let dir = std::env::temp_dir().join(format!("ducky-simple-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        for (name, subsystem) in [("node.exe", 3), ("tool.exe", 3), ("sort.exe", 3), ("window.exe", 2)] {
            std::fs::write(dir.join(name), header(subsystem)).unwrap();
        }
        std::fs::write(dir.join("npm.cmd"), "@echo off").unwrap();
        let path = dir.clone().into_os_string();
        let started = |command: &str| program(command, &dir, &path);
        assert_eq!(started("node.exe a.js").unwrap(), [dir.join("node.exe").to_string_lossy().into_owned(), "a.js".into()]);
        assert!(started("./tool.exe a").is_some(), "a path names its program");
        for shell in ["sort.exe a", "tool.exe a", "npm install", "./window.exe", "./npm.cmd", "./missing.exe", "echo hi"] {
            assert_eq!(started(shell), None, "{shell}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
