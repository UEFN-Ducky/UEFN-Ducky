//! The registry names and entry texts every installed Ducky already has: an update must keep
//! them word for word. The crate writes the registry in one place only, and only behind
//! [`autostart::Installed`].

use std::path::{Path, PathBuf};

fn read(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display())).replace("\r\n", "\n")
}

/// `lib.rs` without its unit tests.
fn crate_source() -> String {
    let src = read("src/lib.rs");
    let end = src.find("#[cfg(test)]\nmod tests").expect("lib.rs has its tests module");
    src[..end].to_string()
}

#[test]
fn the_sign_in_names_never_change() {
    assert_eq!(autostart::BACKGROUND_FLAG, "--background");
    assert_eq!(autostart::START_HIDDEN_ENV, "UEFN_DUCKY_START_HIDDEN");
    assert_eq!(autostart::VALUE_NAME, "UEFN Ducky");
    assert_eq!(autostart::RUN_KEY, r"Software\Microsoft\Windows\CurrentVersion\Run");
    assert_eq!(autostart::MAC_LABEL, "online.uefnducky.Ducky");
}

#[test]
fn the_link_names_never_change() {
    assert_eq!(autostart::URL_KEY, r"Software\Classes\uefn-ducky");
    assert_eq!(autostart::SCHEME_MIME, "x-scheme-handler/uefn-ducky");
    // The packaged Linux menu entry is the one the app writes itself.
    assert_eq!(autostart::linux_menu_text("uefn-ducky"), read("../../../packaging/linux/uefn-ducky.desktop"));
    assert_eq!(autostart::PACKAGED_DESKTOP_FILES, ["/usr/share/applications/uefn-ducky.desktop", "/usr/local/share/applications/uefn-ducky.desktop"]);
}

#[test]
fn the_open_with_names_never_change() {
    let values = autostart::open_with_values(std::path::Path::new(r"C:\Programs\UEFN Ducky\UEFN-Ducky.exe"));
    let names: Vec<(&str, &str)> = values.iter().map(|(key, name, _)| (key.as_str(), *name)).collect();
    assert_eq!(
        names,
        [
            (r"Software\Classes\Applications\UEFN-Ducky.exe", "FriendlyAppName"),
            (r"Software\Classes\Applications\UEFN-Ducky.exe\DefaultIcon", ""),
            (r"Software\Classes\Applications\UEFN-Ducky.exe\SupportedTypes", ".*"),
            (r"Software\Classes\Applications\UEFN-Ducky.exe\shell\open\command", ""),
            (r"Software\Classes\*\OpenWithList\UEFN-Ducky.exe", ""),
        ]
    );
}

#[test]
fn the_registry_is_written_in_one_place_only() {
    let src = crate_source();
    for call in ["RegSetValueExW(", "RegDeleteKeyValueW(", "RegCreateKeyExW("] {
        assert_eq!(src.matches(call).count(), 1, "{call}");
    }
    // No reg.exe writes, and no other Windows call that changes the registry.
    for banned in ["\"add\"", "\"delete\"", "RegDeleteValueW(", "RegSetKeyValueW(", "RegDeleteTreeW("] {
        assert!(!src.contains(banned), "autostart crate contains {banned}");
    }
    // Ducky is only offered: never a file type's default program (`HKCU\Software\Classes\.ext`,
    // Explorer's `UserChoice`).
    for banned in [r"Classes\.", r"\UserChoice", "FileExts"] {
        assert!(!src.contains(banned), "autostart crate names {banned}");
    }
}

#[test]
fn every_write_needs_the_install() {
    let src = crate_source();
    // Only `Installed::find` makes one; nothing outside the crate can.
    assert!(src.contains("pub struct Installed(Target);"));
    assert_eq!(src.matches("Some(Installed(").count(), 1);
    assert!(src.contains("pub fn apply_sign_in(installed: &Installed,") && src.contains("pub fn register_link(installed: &Installed,"));
    assert!(src.contains("pub fn register_open_with(installed: &Installed,"));
    for inner in ["fn apply_run(", "fn register_url_protocol(", "fn write_values(", "fn put_file(", "fn link("] {
        assert!(src.contains(inner) && !src.contains(&format!("pub {inner}")), "{inner} must stay private");
    }
}

#[test]
fn a_test_copy_is_never_the_install() {
    let root = std::env::temp_dir().join(format!("ducky-autostart-parity-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join(autostart::APP_EXE), b"MZ").unwrap();
    let host = |sandbox| autostart::Host { os: "windows", sandbox, install_location: Some(root.as_path()), ..autostart::Host::default() };
    assert!(autostart::Installed::find(&host(None)).is_some());
    assert!(autostart::Installed::find(&host(Some("C:/sandboxes/box"))).is_none());
    assert!(autostart::Installed::find(&autostart::Host { os: "windows", ..autostart::Host::default() }).is_none());
    assert!(autostart::Installed::find(&autostart::Host { os: "linux", install_kind: Some("source"), exe: Some(Path::new("/src/target/debug/Ducky-Backend")), ..autostart::Host::default() }).is_none());
    std::fs::remove_dir_all(&root).unwrap();
}
