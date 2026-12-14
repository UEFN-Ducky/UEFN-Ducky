//! `Ducky-Sandbox-Exec [command]`: the same command line as `Ducky-Backend`, as a console
//! program. A sandbox terminal starts its walls helper (`sandbox-exec -- <shell>`) on a
//! pseudo console, and Windows connects only a console program to one: the windowless
//! `Ducky-Backend` gets no stdin or stdout there, so the walled shell could not start.
//! Used only when it sits beside the backend (`walls::terminal_wrap`).

fn main() -> std::process::ExitCode {
    backend::cli::run(std::env::args().skip(1).collect())
}
