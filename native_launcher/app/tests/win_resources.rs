//! Every EXE's resource script names it "UEFN Ducky", so Task Manager shows one app.
#![allow(dead_code)]

include!("../../win_resources.rs");
include!("../../exe_manifest_test.rs");

/// `after_update.rs` and `update_crash.rs` start this EXE.
#[cfg(windows)]
#[test]
fn the_launcher_asks_for_the_segment_heap() {
    asks_for_the_segment_heap_once(env!("CARGO_BIN_EXE_Ducky-Launcher"));
}

#[test]
fn every_exe_says_uefn_ducky() {
    let rc = resource_script(std::path::Path::new("icon.ico"), "1.2.3", "Ducky-Backend");
    for key in ["FileDescription", "ProductName", "CompanyName"] {
        assert!(rc.contains(&format!(r#"VALUE "{key}", "UEFN Ducky""#)), "{key}: {rc}");
    }
    assert!(rc.contains(r#"VALUE "OriginalFilename", "Ducky-Backend.exe""#));
    assert!(rc.contains("FILEVERSION 1,2,3,0"));
    assert!(rc.contains(">SegmentHeap</heapType>"));
}
