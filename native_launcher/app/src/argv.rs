//! Command line: `--version`; `--backend` (and the backend's own commands, `mcp` …) run the
//! backend in this binary; else every argument passes through to the backend unchanged.
//! `sandbox-*` words and `--remove-sandbox-vm` are backend commands too: decided here, before
//! any window or app start. `--runtime-smoke` is the plugin host's (`smoke.rs`);
//! `--write-crash-dump` is how a crashed Ducky gets its dump (`crash_dump.rs`).

use std::ffi::OsString;

pub const VERSION_FLAG: &str = "--version";
pub const BACKEND_FLAG: &str = "--backend";

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// Print the app version, open no window.
    Version,
    /// A normal launch: the user's arguments, argv[0] removed, order kept.
    Launch(Vec<OsString>),
    /// The backend in this binary (`backend::cli::run`): its arguments, `--backend` removed.
    /// One image name for the window and its backend keeps Ducky in one Task Manager row.
    Backend(Vec<String>),
    /// The plugin host's smoke (`smoke::run`): its arguments, `--runtime-smoke` removed.
    Smoke(Vec<OsString>),
    /// The dump of a Ducky process that just crashed (`crash_dump::write_for`): its arguments.
    CrashDump(Vec<OsString>),
}

/// Read the full argv (argv[0] first, as `std::env::args_os` gives it).
/// `--version` counts only as the first argument, so a file or link is never taken for it.
pub fn parse<I: IntoIterator<Item = OsString>>(argv: I) -> Command {
    let rest: Vec<OsString> = argv.into_iter().skip(1).collect();
    let first = rest.first().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    let words = |from: usize| -> Vec<String> { rest[from..].iter().map(|a| a.to_string_lossy().into_owned()).collect() };
    if first == VERSION_FLAG {
        Command::Version
    } else if first == BACKEND_FLAG {
        Command::Backend(words(1))
    } else if backend::cli::is_command(&first) {
        Command::Backend(words(0))
    } else if first == crate::smoke::FLAG {
        // Taken for a launch (before Dec 13 2026) this opened the app and never returned.
        Command::Smoke(rest[1..].to_vec())
    } else if first == crate::crash_dump::WRITE_FLAG {
        Command::CrashDump(rest[1..].to_vec())
    } else {
        Command::Launch(rest)
    }
}

/// The backend's arguments: `--backend` then the user's arguments in their order, untouched
/// (non-UTF-8 included).
pub fn backend_argv(args: &[OsString]) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len() + 1);
    out.push(OsString::from(BACKEND_FLAG));
    out.extend(args.iter().cloned());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn launch_keeps_every_argument_in_order() {
        let argv = os(&["Ducky-Launcher.exe", "--port", "4200", "C:/a b/x.verse", "--background", "uefn-ducky://store/x"]);
        let Command::Launch(args) = parse(argv) else { panic!("expected a launch") };
        assert_eq!(args, os(&["--port", "4200", "C:/a b/x.verse", "--background", "uefn-ducky://store/x"]));
        assert_eq!(
            backend_argv(&args),
            os(&["--backend", "--port", "4200", "C:/a b/x.verse", "--background", "uefn-ducky://store/x"])
        );
    }

    #[test]
    fn the_backend_runs_in_this_binary() {
        let words = |v: &[&str]| v.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(parse(os(&["Ducky-Launcher.exe", "--backend"])), Command::Backend(vec![]));
        assert_eq!(parse(os(&["Ducky-Launcher.exe", "--backend", "--port", "4200"])), Command::Backend(words(&["--port", "4200"])));
        assert_eq!(parse(os(&["Ducky-Launcher.exe", "mcp"])), Command::Backend(words(&["mcp"])));
        // IDE configs that still run `UEFN-Ducky.exe bridge`: that name is this binary now.
        assert_eq!(parse(os(&["UEFN-Ducky.exe", "bridge", "--port", "8765"])), Command::Backend(words(&["bridge", "--port", "8765"])));
        assert_eq!(parse(os(&["Ducky-Launcher.exe", "--browser-relock", "42"])), Command::Backend(words(&["--browser-relock", "42"])));
        assert_eq!(parse(os(&["x.exe", "C:/a.verse", "--backend"])), Command::Launch(os(&["C:/a.verse", "--backend"])), "only as the first argument");
    }

    #[test]
    fn sandbox_roles_run_the_backend_never_a_window() {
        let words = |v: &[&str]| v.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse(os(&["x.exe", "sandbox-exec", "--", "C:/a b/py.exe", "-c", "print(\"x y\")", ""])),
            Command::Backend(words(&["sandbox-exec", "--", "C:/a b/py.exe", "-c", "print(\"x y\")", ""])),
            "the walled program's words reach the helper as given"
        );
        // Incomplete or unknown: still the backend, which prints usage and exits.
        assert_eq!(parse(os(&["x.exe", "sandbox-exec"])), Command::Backend(words(&["sandbox-exec"])));
        assert_eq!(parse(os(&["x.exe", "sandbox-nope", "--x"])), Command::Backend(words(&["sandbox-nope", "--x"])));
        for role in ["sandbox-relay", "sandbox-check", "sandbox-close", "--remove-sandbox-vm"] {
            assert_eq!(parse(os(&["x.exe", role])), Command::Backend(words(&[role])));
        }
        assert_eq!(parse(os(&["x.exe", "--backend", "sandbox-check"])), Command::Backend(words(&["sandbox-check"])));
        assert_eq!(parse(os(&["x.exe", "C:/f.txt", "sandbox-check"])), Command::Launch(os(&["C:/f.txt", "sandbox-check"])), "only as the first argument");
    }

    #[test]
    fn the_runtime_smoke_never_opens_the_app() {
        assert_eq!(parse(os(&["UEFN-Ducky.exe", "--runtime-smoke", "C:/t/smoke.json"])), Command::Smoke(os(&["C:/t/smoke.json"])));
        assert_eq!(parse(os(&["UEFN-Ducky.exe", "--runtime-smoke"])), Command::Smoke(vec![]));
        assert_eq!(parse(os(&["x.exe", "C:/f.txt", "--runtime-smoke"])), Command::Launch(os(&["C:/f.txt", "--runtime-smoke"])), "only as the first argument");
    }

    #[test]
    fn a_crashed_duckys_second_process_never_opens_the_app() {
        let dump = ["42", "7", "0", "C:/a b/ducky-window-1.dmp"];
        assert_eq!(parse(os(&[&["UEFN-Ducky.exe", "--write-crash-dump"][..], &dump].concat())), Command::CrashDump(os(&dump)));
        assert_eq!(parse(os(&["x.exe", "C:/f.txt", "--write-crash-dump"])), Command::Launch(os(&["C:/f.txt", "--write-crash-dump"])), "only as the first argument");
    }

    #[test]
    fn no_arguments_is_a_plain_launch() {
        assert_eq!(parse(os(&["Ducky-Launcher.exe"])), Command::Launch(vec![]));
        assert_eq!(parse(Vec::<OsString>::new()), Command::Launch(vec![]));
        assert_eq!(backend_argv(&[]), os(&["--backend"]));
    }

    #[test]
    fn version_only_as_first_argument() {
        assert_eq!(parse(os(&["x.exe", "--version"])), Command::Version);
        assert_eq!(parse(os(&["x.exe", "--version", "extra"])), Command::Version);
        assert_eq!(
            parse(os(&["x.exe", "C:/file.txt", "--version"])),
            Command::Launch(os(&["C:/file.txt", "--version"]))
        );
    }

    #[cfg(windows)]
    #[test]
    fn non_utf8_arguments_round_trip() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let lone_surrogate = OsString::from_wide(&[0x0043, 0xD800, 0x0044]);
        let argv = vec![OsString::from("x.exe"), lone_surrogate.clone()];
        let Command::Launch(args) = parse(argv) else { panic!("expected a launch") };
        let back = backend_argv(&args);
        assert_eq!(back[1].encode_wide().collect::<Vec<_>>(), lone_surrogate.encode_wide().collect::<Vec<_>>());
    }
}
