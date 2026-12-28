//! `Ducky-Backend --ensure-panel <dist>`: the launcher serves the folder it prints.
#![allow(clippy::disallowed_methods)] // blocking setup in a test process is fine

use std::path::{Path, PathBuf};
use std::process::Command;

include!("../../../exe_manifest_test.rs");

#[cfg(windows)]
#[test]
fn the_backend_asks_for_the_segment_heap() {
    asks_for_the_segment_heap_once(env!("CARGO_BIN_EXE_Ducky-Backend"));
}

fn ensure(dist: &Path) -> (bool, PathBuf) {
    let out = Command::new(env!("CARGO_BIN_EXE_Ducky-Backend")).arg("--ensure-panel").arg(dist).output().unwrap();
    (out.status.success(), PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

#[test]
fn a_damaged_install_is_served_from_its_archive() {
    let base = std::env::temp_dir().join(format!("ducky-ensure-panel-{}", std::process::id()));
    let dist = base.join("web").join("dist");
    std::fs::create_dir_all(dist.join("assets")).unwrap();
    std::fs::write(dist.join("index.html"), r#"<script src="./assets/app.js"></script>"#).unwrap();
    std::fs::write(dist.join("assets").join("app.js"), "console.log(1)").unwrap();
    backend::api::app_info::panel::create_panel_archive(&dist, &base.join("panel-dist.zip")).unwrap();

    let (ok, whole) = ensure(&dist);
    assert!(ok);
    assert_eq!(whole, std::path::absolute(&dist).unwrap());

    std::fs::remove_file(dist.join("assets").join("app.js")).unwrap();
    let (ok, copy) = ensure(&dist);
    assert!(ok && copy != whole, "{copy:?}");
    assert_eq!(std::fs::read_to_string(copy.join("assets").join("app.js")).unwrap(), "console.log(1)");

    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&copy);
}
