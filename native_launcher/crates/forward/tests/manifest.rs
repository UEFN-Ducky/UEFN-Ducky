//! Ducky-Forward.exe as it is linked: its manifest, and that Windows starts it.
#![cfg(windows)]

include!("../../../exe_manifest_test.rs");

#[test]
fn the_exe_asks_for_the_segment_heap_and_starts() {
    let exe = env!("CARGO_BIN_EXE_Ducky-Forward");
    asks_for_the_segment_heap_once(exe);
    // Beside no UEFN-Ducky.exe it has nothing to start and says so with its exit code.
    let ended = std::process::Command::new(exe).status().unwrap();
    assert_eq!(ended.code(), Some(1));
}
