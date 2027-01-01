//! `panel.pid`: the panel's process id as plain text (`frozen_process.claim_panel_process`
//! writes `str(os.getpid())`). The launcher claims it for itself once its backend said hello.

use std::path::Path;

/// Claim `panel.pid` for `pid`: later launches hand off to that process.
pub fn write_panel_pid(path: &Path, pid: u32) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, pid.to_string())
}

/// Clear `panel.pid` when it still names `pid` (a newer Ducky's claim stays).
pub fn clear_panel_pid(path: &Path, pid: u32) {
    if read_panel_pid(path) == Some(pid) {
        let _ = std::fs::remove_file(path);
    }
}

/// `panel.port`, `<pid> <port>`: where the Ducky `pid` really serves its page. Its usual port may
/// have been taken when it started. Not in `panel.pid`: older versions read a plain number there.
pub fn write_panel_port(path: &Path, pid: u32, port: u16) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, format!("{pid} {port}"))
}

/// The port `panel.port` names for `pid`; None when it is another Ducky's, or not there.
pub fn read_panel_port(path: &Path, pid: u32) -> Option<u16> {
    let text = std::fs::read_to_string(path).ok()?;
    let (owner, port) = text.trim().split_once(' ')?;
    (owner.parse() == Ok(pid)).then(|| port.trim().parse().ok()).flatten().filter(|port| *port > 0)
}

/// Clear `panel.port` when it still names `pid`.
pub fn clear_panel_port(path: &Path, pid: u32) {
    if read_panel_port(path, pid).is_some() {
        let _ = std::fs::remove_file(path);
    }
}

/// The pid in `panel.pid`, or None when it is missing, unreadable or not a positive number
/// (`int(text.strip())`, as `open_files.read_living_panel_pid` reads it).
pub fn read_panel_pid(path: &Path) -> Option<u32> {
    parse_panel_pid(&std::fs::read_to_string(path).ok()?)
}

pub fn parse_panel_pid(text: &str) -> Option<u32> {
    let t = text.trim().trim_start_matches('\u{feff}');
    let t = t.strip_prefix('+').unwrap_or(t);
    t.parse::<u32>().ok().filter(|pid| *pid > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_format_plain_numbers() {
        assert_eq!(parse_panel_pid("4242"), Some(4242));
        assert_eq!(parse_panel_pid("4242\n"), Some(4242));
        assert_eq!(parse_panel_pid(" 4242\r\n"), Some(4242));
        assert_eq!(parse_panel_pid("+4242"), Some(4242));
    }

    #[test]
    fn junk_and_non_positive_are_none() {
        for bad in ["", "abc", "0", "-5", "42 43", "{\"pid\": 1}"] {
            assert_eq!(parse_panel_pid(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_port_is_its_own_duckys_only() {
        let dir = std::env::temp_dir().join(format!("ducky-panel-port-{}", std::process::id()));
        let path = dir.join("panel.port");
        write_panel_port(&path, 4242, 51000).unwrap();
        assert_eq!((read_panel_port(&path, 4242), read_panel_port(&path, 42)), (Some(51000), None));
        clear_panel_port(&path, 42);
        assert!(path.is_file(), "a newer Ducky's stays");
        clear_panel_port(&path, 4242);
        assert!(!path.exists());
        for bad in ["", "4242", "4242 0", "4242 99999", "x 4199"] {
            std::fs::write(&path, bad).unwrap();
            assert_eq!(read_panel_port(&path, 4242), None, "{bad:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_file_is_none() {
        assert_eq!(read_panel_pid(Path::new("Z:/no/such/dir/panel.pid")), None);
    }
}
