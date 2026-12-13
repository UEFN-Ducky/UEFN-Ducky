//! Host folder paths the way Ducky's Linux machine sees them (S7.12).

/// `C:\a\b` -> `/mnt/c/a/b` (drive letter lower-cased, slashes turned). A macOS or
/// Linux path comes back unchanged. A UNC path, a `\\?\` path or a Windows path without
/// a drive letter (`C:rel`, `a\b`) has none.
pub fn machine_path(host: &str) -> Option<String> {
    if host.starts_with('/') {
        // `//server/share` is UNC written with forward slashes.
        return (!host.starts_with("//")).then(|| host.to_string());
    }
    let bytes = host.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if !drive || !(bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/') {
        return None;
    }
    let rest = host[2..].replace('\\', "/");
    Some(format!("/mnt/{}{}", bytes[0].to_ascii_lowercase() as char, rest.trim_end_matches('/')))
}

#[cfg(test)]
mod tests {
    use super::machine_path;

    #[test]
    fn a_windows_path_becomes_its_mnt_path() {
        assert_eq!(machine_path(r"C:\a\b").as_deref(), Some("/mnt/c/a/b"));
        assert_eq!(machine_path("D:/Work/x y/").as_deref(), Some("/mnt/d/Work/x y"));
        assert_eq!(machine_path(r"C:\").as_deref(), Some("/mnt/c"));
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
