//! Every EXE's resource script names it "UEFN Ducky", so Task Manager shows one app.
#![allow(dead_code)]

include!("../../win_resources.rs");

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
