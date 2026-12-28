// Ducky's icon and version info for a Windows EXE, shared by the launcher's and the
// backend's build scripts (`include!`d). Every Ducky process carries the same company,
// description and icon, so Explorer and Task Manager name each one "UEFN Ducky".

/// `DUCKY_APP_VERSION` when the release build sets it, else `__version__` from
/// `ducky_app/frontend/__init__.py`.
fn ducky_app_version(init: &std::path::Path) -> String {
    println!("cargo:rerun-if-env-changed=DUCKY_APP_VERSION");
    println!("cargo:rerun-if-changed={}", init.display());
    let from_python = |text: String| {
        text.lines().find_map(|line| {
            let rest = line.trim().strip_prefix("__version__")?.trim_start().strip_prefix('=')?.trim();
            let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
            let inner = &rest[1..];
            Some(inner[..inner.find(quote)?].to_string())
        })
    };
    std::env::var("DUCKY_APP_VERSION")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::fs::read_to_string(init).ok().and_then(from_python))
        .unwrap_or_else(|| "0.0.0".to_string())
        .trim()
        .to_string()
}

/// The resource script: Ducky's icon (the one PyInstaller puts in UEFN-Ducky.exe) and a
/// version block whose FileDescription Windows shows as the app's name. The manifest (24) asks
/// for Windows' segment heap: the old one breaks up under many small texts and keeps the pages.
fn resource_script(icon: &std::path::Path, version: &str, exe: &str) -> String {
    let mut parts: Vec<u32> = version.split('.').map(|p| p.trim().parse().unwrap_or(0)).collect();
    parts.resize(4, 0);
    let nums = parts.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
    let icon = icon.to_string_lossy().replace('\\', "/");
    format!(
        r#"1 ICON "{icon}"
1 24
BEGIN
  "<assembly xmlns='urn:schemas-microsoft-com:asm.v1' manifestVersion='1.0'>"
  "<application xmlns='urn:schemas-microsoft-com:asm.v3'><windowsSettings>"
  "<heapType xmlns='http://schemas.microsoft.com/SMI/2020/WindowsSettings'>SegmentHeap</heapType>"
  "</windowsSettings></application></assembly>"
END
1 VERSIONINFO
FILEVERSION {nums}
PRODUCTVERSION {nums}
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "UEFN Ducky"
      VALUE "FileDescription", "UEFN Ducky"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "{exe}"
      VALUE "LegalCopyright", "(c) UEFN Ducky. All rights reserved."
      VALUE "OriginalFilename", "{exe}.exe"
      VALUE "ProductName", "UEFN Ducky"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    )
}

/// Explorer, Task Manager and the taskbar read the EXE's own icon and FileDescription.
/// Without them the window showed a blank icon named "Ducky-Launcher", and the backend
/// a blank-publisher "Ducky-Backend" row of its own. windres (MinGW; `WINDRES` overrides)
/// compiles the script; a release build (`DUCKY_APP_VERSION` set) fails without it.
fn embed_resources(icon: std::path::PathBuf, version: &str, exe: &str) {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-env-changed=WINDRES");
    println!("cargo:rerun-if-changed={}", icon.display());
    let icon = icon.canonicalize().unwrap_or(icon);
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let rc = out.join("ducky.rc");
    // windres's COFF object is always x64 (LNK1112 on arm64); MSVC's link.exe takes a .res
    // for any machine, so arm64 links that instead.
    let arm64 = std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64");
    let (format, obj) = if arm64 { ("res", out.join("ducky.res")) } else { ("coff", out.join("ducky_res.o")) };
    std::fs::write(&rc, resource_script(&icon, version, exe)).expect("write ducky.rc");
    let windres = std::env::var("WINDRES").unwrap_or_else(|_| "windres".to_string());
    let built = std::process::Command::new(&windres)
        .args(["-O", format, "-i"])
        .arg(&rc)
        .arg("-o")
        .arg(&obj)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if built {
        println!("cargo:rustc-link-arg-bins={}", obj.display());
        return;
    }
    let why = format!("{windres} could not compile {} (icon {})", rc.display(), icon.display());
    if std::env::var("DUCKY_APP_VERSION").is_ok_and(|v| !v.trim().is_empty()) {
        panic!("{why}: install MinGW windres (scoop install mingw) or set WINDRES");
    }
    println!("cargo:warning={why}: this dev build has no icon or version info");
}
