//! Turns argv into the one command line MXC runs (S2.6).
//!
//! Windows: each argument quoted by the `CommandLineToArgvW` rules; a `.cmd` / `.bat` target
//! runs through `cmd.exe /d /s /c "<line>"` and refuses arguments cmd would reinterpret.
//! macOS and Linux: each argument single-quoted for `sh`.

use crate::terminals::session::sh_quote;

/// Why an argv can't become a command line; the text is shown to the person as is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteError(pub String);

impl std::fmt::Display for QuoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for QuoteError {}

/// Characters cmd.exe expands or splits on even inside quotes (or that end the line).
pub const BATCH_REFUSED: &[char] = &['"', '%', '!', '^', '&', '|', '<', '>', '\n', '\r'];

/// The command line for `argv` on this OS.
pub fn command_line(argv: &[String]) -> Result<String, QuoteError> {
    command_line_for(argv, cfg!(windows))
}

/// The command line for `argv`, Windows rules when `windows` (tests cover both on any host).
pub fn command_line_for(argv: &[String], windows: bool) -> Result<String, QuoteError> {
    let Some(program) = argv.first() else {
        return Err(QuoteError("There is no program to run.".into()));
    };
    if !windows {
        return Ok(argv.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" "));
    }
    let line = argv.iter().map(|a| win_quote(a)).collect::<Vec<_>>().join(" ");
    if !is_batch(program) {
        return Ok(line);
    }
    if let Some(bad) = argv.iter().find(|a| a.contains(BATCH_REFUSED)) {
        return Err(QuoteError(format!("This argument can't be passed safely to a .cmd file: {bad}")));
    }
    // /s: cmd strips only the outer quotes and runs the rest verbatim; /d: no AutoRun.
    Ok(format!("cmd.exe /d /s /c \"{line}\""))
}

/// A `.cmd` or `.bat` program, any case.
fn is_batch(program: &str) -> bool {
    let p = program.to_ascii_lowercase();
    p.ends_with(".cmd") || p.ends_with(".bat")
}

/// One argument quoted so `CommandLineToArgvW` gives it back unchanged.
pub fn win_quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut slashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                // Backslashes before a quote double, and the quote itself is escaped.
                out.extend(std::iter::repeat('\\').take(slashes * 2 + 1));
                out.push('"');
                slashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat('\\').take(slashes));
                out.push(c);
                slashes = 0;
            }
        }
    }
    // Backslashes before the closing quote double too.
    out.extend(std::iter::repeat('\\').take(slashes * 2));
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn plain_arguments_join_with_spaces() {
        assert_eq!(command_line_for(&argv(&["git", "status", "-s"]), true).unwrap(), "git status -s");
        assert_eq!(
            command_line_for(&argv(&["python", "-c", "print('a b')"]), true).unwrap(),
            "python -c \"print('a b')\""
        );
    }

    #[test]
    fn quoting_follows_the_backslash_rules() {
        assert_eq!(win_quote(""), "\"\"");
        assert_eq!(win_quote("a\\b"), "a\\b");
        assert_eq!(win_quote("a\"b"), "\"a\\\"b\"");
        assert_eq!(win_quote("a\\\\\"b"), "\"a\\\\\\\\\\\"b\"");
        assert_eq!(win_quote("C:\\dir with space\\"), "\"C:\\dir with space\\\\\"");
    }

    #[cfg(windows)]
    fn parse_back(line: &str) -> Vec<String> {
        #[link(name = "shell32")]
        extern "system" {
            fn CommandLineToArgvW(cmd: *const u16, argc: *mut i32) -> *mut *mut u16;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn LocalFree(mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        }
        let wide: Vec<u16> = line.encode_utf16().chain(Some(0)).collect();
        let mut argc = 0i32;
        // SAFETY: `wide` is NUL-terminated; the returned block is read within argc and freed once.
        unsafe {
            let list = CommandLineToArgvW(wide.as_ptr(), &mut argc);
            assert!(!list.is_null());
            let out = (0..argc as usize)
                .map(|i| {
                    let p = *list.add(i);
                    let len = (0..).take_while(|&n| *p.add(n) != 0).count();
                    String::from_utf16(std::slice::from_raw_parts(p, len)).unwrap()
                })
                .collect();
            LocalFree(list.cast());
            out
        }
    }

    #[cfg(windows)]
    #[test]
    fn spaces_quotes_and_trailing_backslashes_round_trip() {
        // The program stays plain: CommandLineToArgvW reads argv[0] by simpler rules.
        let cases: [&[&str]; 12] = [
            &["prog", ""],
            &["prog", "a b"],
            &["prog", "a\"b"],
            &["prog", "a\\"],
            &["prog", "a\\\\\"b"],
            &["prog", "C:\\dir with space\\"],
            &["prog", "a\tb"],
            &["prog", "héllo wörld ✓ 日本"],
            &["prog", "\"\"", "\\\\"],
            &["prog", "a\\\\ b\\\\"],
            &["prog", "", "", "x"],
            &["prog", "--flag=\"quoted value\"", "C:\\path\\"],
        ];
        for case in cases {
            let line = command_line_for(&argv(case), true).unwrap();
            assert_eq!(parse_back(&line), argv(case), "line: {line}");
        }
    }

    #[test]
    fn a_cmd_file_runs_through_cmd_exe() {
        assert_eq!(
            command_line_for(&argv(&["build.CMD", "one", "two words"]), true).unwrap(),
            "cmd.exe /d /s /c \"build.CMD one \"two words\"\""
        );
        assert!(command_line_for(&argv(&["setup.bat"]), true).unwrap().starts_with("cmd.exe /d /s /c "));
    }

    #[test]
    fn npm_cmd_with_plain_arguments_passes() {
        assert_eq!(
            command_line_for(&argv(&["npm.cmd", "run", "dev", "--", "--port", "5173"]), true).unwrap(),
            "cmd.exe /d /s /c \"npm.cmd run dev -- --port 5173\""
        );
    }

    #[test]
    fn a_cmd_file_argument_with_an_ampersand_is_refused() {
        let err = command_line_for(&argv(&["npm.cmd", "run", "x & calc"]), true).unwrap_err();
        assert_eq!(err.0, "This argument can't be passed safely to a .cmd file: x & calc");
    }

    #[test]
    fn every_refused_character_is_refused_for_a_cmd_file() {
        for c in BATCH_REFUSED {
            let bad = format!("a{c}b");
            assert!(command_line_for(&argv(&["npx.cmd", &bad]), true).is_err(), "{c:?} passed");
            // The same argument to a real exe is just quoted.
            assert!(command_line_for(&argv(&["node.exe", &bad]), true).is_ok());
        }
    }

    #[test]
    fn posix_arguments_are_single_quoted() {
        assert_eq!(
            command_line_for(&argv(&["python3", "-c", "print('a b')", ""]), false).unwrap(),
            "python3 -c 'print('\"'\"'a b'\"'\"')' ''"
        );
        assert_eq!(command_line_for(&argv(&["ls", "-la"]), false).unwrap(), "ls -la");
    }

    #[test]
    fn an_empty_argv_is_refused() {
        assert!(command_line_for(&[], true).is_err());
    }
}
