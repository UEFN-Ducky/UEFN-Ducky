//! Registry access for Ducky's Podman (S7.11 step 4). Linux runs Podman with no machine, so
//! Ducky's Podman environment (S6.1) points `CONTAINERS_REGISTRIES_CONF` at Ducky's own copy
//! of the registries file. The person's `/etc/containers` and `~/.config/containers` are
//! never written.

use std::path::{Path, PathBuf};

use super::vm::names::REGISTRIES_CONF;

pub const ENV: &str = "CONTAINERS_REGISTRIES_CONF";
const FILE: &str = "registries.conf";

/// Write `<dir>/registries.conf` (only when it differs) and return the env pair for
/// Ducky's Podman jobs.
pub fn linux_env(dir: &Path) -> std::io::Result<(String, PathBuf)> {
    let path = dir.join(FILE);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(REGISTRIES_CONF) {
        std::fs::create_dir_all(dir)?;
        std::fs::write(&path, REGISTRIES_CONF)?;
    }
    Ok((ENV.to_string(), path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_podman_gets_duckys_own_registries_file() {
        let dir = std::env::temp_dir().join(format!("ducky-registry-{}", std::process::id()));
        let (key, path) = linux_env(&dir).unwrap();
        assert_eq!(key, "CONTAINERS_REGISTRIES_CONF");
        assert!(path.starts_with(&dir));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), REGISTRIES_CONF);
        assert_eq!(linux_env(&dir).unwrap().1, path, "a second call reuses the file");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
