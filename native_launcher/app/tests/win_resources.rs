//! The build scripts' resource script gives each EXE its own FileDescription.
#![allow(dead_code)]

include!("../../win_resources.rs");

#[test]
fn each_exe_names_itself_but_stays_one_app() {
    let rc = resource_script(std::path::Path::new("icon.ico"), "1.2.3", "Ducky-Backend", "UEFN Ducky Backend");
    assert!(rc.contains(r#"VALUE "FileDescription", "UEFN Ducky Backend""#), "{rc}");
    assert!(rc.contains(r#"VALUE "ProductName", "UEFN Ducky""#));
    assert!(rc.contains(r#"VALUE "CompanyName", "UEFN Ducky""#));
    assert!(rc.contains("FILEVERSION 1,2,3,0"));
}
