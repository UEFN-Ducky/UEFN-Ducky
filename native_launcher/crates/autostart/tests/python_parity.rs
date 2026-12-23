//! The constants and entry texts must equal `ducky_app/frontend/autostart.py` and
//! `open_files.py`; the crate writes the registry in one place only, and only behind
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
fn constants_equal_python() {
    let src = read("../../../ducky_app/frontend/autostart.py");
    assert!(src.contains(&format!("BACKGROUND_FLAG = \"{}\"", autostart::BACKGROUND_FLAG)));
    assert!(src.contains(&format!("START_HIDDEN_ENV = \"{}\"", autostart::START_HIDDEN_ENV)));
    assert!(src.contains(&format!("VALUE_NAME = \"{}\"", autostart::VALUE_NAME)));
    assert!(src.contains(&format!("RUN_KEY = r\"{}\"", autostart::RUN_KEY)));
    assert!(src.contains(&format!("MAC_LABEL = \"{}\"", autostart::MAC_LABEL)));
    assert!(src.contains("\"Icon=uefn-ducky\\nTerminal=false\\nX-GNOME-Autostart-enabled=true\\n\""), "the Linux autostart entry's tail");
}

#[test]
fn link_equals_python() {
    let src = read("../../../ducky_app/frontend/open_files.py");
    assert!(src.contains(&format!("proto_key = r\"{}\"", autostart::URL_KEY)));
    assert!(src.contains(&format!("SCHEME_MIME = \"{}\"", autostart::SCHEME_MIME)));
    assert!(src.contains("\"URL:UEFN Ducky\"") && src.contains("\"URL Protocol\""));
    // `{exec}` needs no quoting, so this is DESKTOP_ENTRY word for word.
    assert!(src.contains(&format!("DESKTOP_ENTRY = \"\"\"{}\"\"\"", autostart::linux_menu_text("{exec}"))), "the Linux menu entry");
    for file in autostart::PACKAGED_DESKTOP_FILES {
        assert!(src.contains(&format!("\"{file}\"")), "{file}");
    }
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
}

#[test]
fn every_write_needs_the_install() {
    let src = crate_source();
    // Only `Installed::find` makes one; nothing outside the crate can.
    assert!(src.contains("pub struct Installed(Target);"));
    assert_eq!(src.matches("Some(Installed(").count(), 1);
    assert!(src.contains("pub fn apply_sign_in(installed: &Installed,") && src.contains("pub fn register_link(installed: &Installed,"));
    for inner in ["fn apply_run(", "fn register_url_protocol(", "fn put_file(", "fn link("] {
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
