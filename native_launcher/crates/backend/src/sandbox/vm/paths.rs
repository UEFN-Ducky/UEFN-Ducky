//! Host folder paths the way Ducky's Linux machine sees them (S7.12).

/// Where the Windows machine mounts Ducky's one folder (the sandboxes root): a neutral place,
/// so no name from the PC's path (`Users`, the account's name) shows inside the machine.
pub const MACHINE_ROOT: &str = "/ducky/data";

/// A Windows path under Ducky's sandboxes root -> its place under [`MACHINE_ROOT`]
/// (`…\sandboxes\chat\work` -> `/ducky/data/chat/work`). Any other drive path -> `/mnt/c/a/b`,
/// which is not there in a machine whose drives are hidden. A macOS or Linux path comes
/// back unchanged. A UNC path, a `\\?\` path or a Windows path without a drive letter
/// (`C:rel`, `a\b`) has none.
pub fn machine_path(host: &str) -> Option<String> {
    let root = crate::sandbox::paths::root();
    // Callers pass a path as given or resolved (links followed, one case): try both roots.
    machine_path_from(host, &root.to_string_lossy()).filter(|path| path.starts_with(MACHINE_ROOT)).or_else(|| machine_path_from(host, &crate::sandbox::paths::norm(&root).to_string_lossy()))
}

/// A file Podman's CLIENT opens itself and sends to the engine (`kube play <file>`,
/// `kube down <file>`, a build's context and Containerfile): the path where the client runs.
/// That is the PC on Windows (`podman.exe`) and Linux, so the PC's own path, never
/// [`machine_path`]: `podman.exe` answered "open /mnt/c/…: The system cannot find the path
/// specified". On macOS the client runs inside the Lima machine (`limactl shell … podman`),
/// where a Mac path is spelled the same. None for a path [`machine_path`] has none for.
pub fn client_path(host: &str) -> Option<String> {
    machine_path_from(host, "").map(|_| host.to_string())
}

/// [`machine_path`] with the sandboxes root passed in.
pub fn machine_path_from(host: &str, root: &str) -> Option<String> {
    if host.starts_with('/') {
        // `//server/share` is UNC written with forward slashes.
        return (!host.starts_with("//")).then(|| host.to_string());
    }
    let bytes = host.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if !drive || !(bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/') {
        return None;
    }
    let turned = |path: &str| path.replace('\\', "/").trim_end_matches('/').to_string();
    let (host, root) = (turned(host), turned(root));
    // Windows names compare without case; the part after the root keeps its own.
    let under = !root.is_empty() && host.is_char_boundary(root.len()) && host.len() >= root.len() && host[..root.len()].eq_ignore_ascii_case(&root);
    match host.get(root.len()..).filter(|rest| under && (rest.is_empty() || rest.starts_with('/'))) {
        Some(rest) => Some(format!("{MACHINE_ROOT}{rest}")),
        None => Some(format!("/mnt/{}{}", bytes[0].to_ascii_lowercase() as char, &host[2..])),
    }
}

#[cfg(test)]
mod tests {
    use super::{client_path, machine_path, machine_path_from, MACHINE_ROOT};

    #[test]
    fn a_file_the_client_opens_keeps_the_path_of_where_the_client_runs() {
        // Windows: podman.exe on the PC. Never a path of the machine, inside Ducky's folder or not.
        for pc in [r"C:\Users\Ada\AppData\Local\UEFN-Ducky\kube-checked\ab12-00.yaml", &format!(r"{ROOT}\chat-1\work\app")] {
            assert_eq!(client_path(pc).as_deref(), Some(pc));
        }
        // Linux: the PC's own podman. macOS: podman in the Lima machine, same spelling (only
        // the sandboxes folder is mounted there, so the copy lives in it: kube_play::runtime_dir).
        for unix in ["/home/me/.local/share/UEFN-Ducky/kube-checked/a.yaml", "/Users/me/Library/Application Support/UEFN-Ducky/sandboxes/.ducky-kube-checked/a.yaml"] {
            assert_eq!(client_path(unix).as_deref(), Some(unix));
        }
        for none in [r"\\server\share\x", "//server/share", "C:rel", ""] {
            assert_eq!(client_path(none), None, "{none}");
        }
    }

    const ROOT: &str = r"C:\Users\Ada Lovelace\AppData\Local\UEFN-Ducky\sandboxes";

    #[test]
    fn duckys_folder_has_a_neutral_place_in_the_machine() {
        let at = |host: &str| machine_path_from(host, ROOT).unwrap();
        assert_eq!(at(ROOT), "/ducky/data");
        assert_eq!(at(&format!(r"{ROOT}\chat-1\work\a b")), "/ducky/data/chat-1/work/a b");
        // As `paths::norm` writes it: one case, either slash.
        assert_eq!(at("c:/users/ada lovelace/appdata/local/uefn-ducky/sandboxes/Chat-1/"), "/ducky/data/Chat-1");
        for path in [at(ROOT), at(&format!(r"{ROOT}\chat-1\home"))] {
            assert!(path.starts_with(MACHINE_ROOT) && !path.contains("Users") && !path.to_lowercase().contains("ada") && !path.contains("/mnt/"), "{path}");
        }
        // A folder that only starts with the root's name is not in it.
        assert_eq!(at(&format!("{ROOT}-old\\x")), "/mnt/c/Users/Ada Lovelace/AppData/Local/UEFN-Ducky/sandboxes-old/x");
        // This PC's own root, through the public call.
        let mine = crate::sandbox::paths::root().join("chat-1").join("work");
        if cfg!(windows) {
            assert_eq!(machine_path(&mine.to_string_lossy()).as_deref(), Some("/ducky/data/chat-1/work"));
            assert_eq!(machine_path(&crate::sandbox::paths::norm(&mine).to_string_lossy()).as_deref(), Some("/ducky/data/chat-1/work"));
        }
    }

    #[test]
    fn a_windows_path_outside_duckys_folder_keeps_its_mnt_path() {
        assert_eq!(machine_path_from(r"C:\a\b", ROOT).as_deref(), Some("/mnt/c/a/b"));
        assert_eq!(machine_path_from("D:/Work/x y/", ROOT).as_deref(), Some("/mnt/d/Work/x y"));
        assert_eq!(machine_path_from(r"C:\", ROOT).as_deref(), Some("/mnt/c"));
        assert_eq!(machine_path_from(r"C:\a\b", "").as_deref(), Some("/mnt/c/a/b"));
    }

    #[test]
    fn mac_and_linux_paths_are_unchanged() {
        assert_eq!(machine_path("/Users/me/work").as_deref(), Some("/Users/me/work"));
        assert_eq!(machine_path("/home/me/a b").as_deref(), Some("/home/me/a b"));
    }

    #[test]
    fn a_unc_path_has_no_machine_path() {
        for path in [r"\\server\share\x", "//server/share", r"\\?\C:\a", "C:rel", r"a\b", ""] {
            assert_eq!(machine_path(path), None, "{path}");
        }
    }
}
