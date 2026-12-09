//! Bakes Ducky's app version into the launcher (`DUCKY_APP_VERSION`) and links the EXE's
//! icon and version info (`win_resources.rs`).

use std::path::PathBuf;

include!("../win_resources.rs");

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let version = ducky_app_version(&root.join("ducky_app/frontend/__init__.py"));
    println!("cargo:rustc-env=DUCKY_APP_VERSION={version}");
    embed_resources(root.join("build/app_icon.ico"), &version, "Ducky-Launcher", "UEFN Ducky");
}
