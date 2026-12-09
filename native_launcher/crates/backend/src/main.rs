//! `Ducky-Backend [command]`: the backend's command line ([`backend::cli`] has each one).
//! The launcher runs the same backend in its own binary (`Ducky-Launcher.exe --backend`);
//! this EXE stays for IDE configs (`Ducky-Backend.exe mcp`), the update rollback and the
//! installer's checks.
//!
//! No console on Windows: agent CLIs start `Ducky-Backend mcp` without hiding it, and a
//! console EXE opens a window for every chat. Its pipes still carry stdin/stdout; the
//! console programs it starts pass CREATE_NO_WINDOW themselves.
#![cfg_attr(not(test), windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    backend::cli::run(std::env::args().skip(1).collect())
}
