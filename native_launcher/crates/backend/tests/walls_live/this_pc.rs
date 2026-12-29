//! What this PC changes for the newer live cases (`next_*`, `round_two`): how long they wait, and
//! the key store they save into. Shared by `walls_live` and `desktop_cases`.

use std::path::Path;

/// How many times longer the newer cases wait here. A Mac on GitHub gives Ducky's VM one
/// processor. Linux on ARM there has no virtualization at all: its VM is the slow one, in
/// software. A wait ends when its thing happens, so a quick Mac loses nothing.
pub const SLOWER: u64 = if cfg!(target_os = "macos") {
    3
} else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
    8
} else {
    1
};

/// The keychain of a test run on a throwaway Mac (macos-tests.yml makes it and names it here).
pub const KEYCHAIN: &str = "WALLS_LIVE_KEYCHAIN";

/// Makes [`KEYCHAIN`] the default one of a test Ducky with `home` as its home. macOS looks for
/// the default keychain in the home folder, and a made-up home has none: nothing can be saved
/// there. Every case gets the same one, as the row's cases share one data folder. Without the
/// variable nothing is touched: never a person's own keychain.
pub fn keychain(home: &Path) {
    let Some(keychain) = std::env::var_os(KEYCHAIN).filter(|_| cfg!(target_os = "macos")) else { return };
    let _ = std::fs::create_dir_all(home.join("Library").join("Preferences"));
    for verb in ["list-keychains", "default-keychain"] {
        let set = std::process::Command::new("/usr/bin/security").args([verb, "-d", "user", "-s"]).arg(&keychain).env("HOME", home).stdin(std::process::Stdio::null()).output();
        if !set.as_ref().is_ok_and(|ran| ran.status.success()) {
            eprintln!("walls-live: security {verb} did not take the run's keychain: {set:?}");
        }
    }
}
