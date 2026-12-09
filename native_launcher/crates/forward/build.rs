//! The forwarder's icon and version info (`win_resources.rs`): FileDescription "UEFN Ducky",
//! so it groups with the app in Task Manager and is not a bare EXE to Defender.

use std::path::PathBuf;

include!("../../win_resources.rs");

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let version = ducky_app_version(&root.join("ducky_app/frontend/__init__.py"));
    embed_resources(root.join("build/app_icon.ico"), &version, "Ducky-Forward");
}
