//! Which OS and CPU a plugin build is for (`uefn_plugins/manifest_platform.py`), and the
//! one Store file per platform of a plugin version (`store/plugin_artifacts.py`).
//!
//! A compiled build names its target in `python_abi`: `cp313-win_amd64` (Windows x64, the
//! only target before Linux builds), `cp313-win_arm64`, `cpython-313-x86_64-linux-gnu`,
//! `cpython-313-aarch64-linux-gnu`, `cpython-313-darwin-arm64` or `cpython-313-darwin-x86_64`.
//! A compiled build with no `python_abi` is an old Windows build; a source plugin runs
//! anywhere.
//!
//! A version record keeps its Windows zip in the top-level fields (`sha256`, `size`,
//! `file`), so apps from before Linux builds keep installing Windows. Every build is also
//! listed in `artifacts`: `{"os", "arch", "file", "sha256", "size"}`; a source plugin's one
//! artifact is `os`/`arch` `"any"`.

use serde_json::{json, Map, Value};

use crate::store::pyjson::{pystr, truthy};

pub const WINDOWS: &str = "windows";
pub const LINUX: &str = "linux";
pub const MACOS: &str = "macos";
pub const X86_64: &str = "x86_64";
pub const AARCH64: &str = "aarch64";
pub const ANY: &str = "any";
const FILE_FIELDS: [&str; 3] = ["file", "sha256", "size"];
/// The error code of a download that is not this PC's build (`refuse_other_build`).
pub const NO_PLATFORM_BUILD: &str = "no_platform_build";

/// `str(value or "")`.
fn text(value: Option<&Value>) -> String {
    value.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

pub fn norm_arch(raw: &str) -> String {
    let raw = raw.trim().to_lowercase();
    match raw.as_str() {
        "amd64" | "x86_64" | "x64" => X86_64.into(),
        "arm64" | "aarch64" => AARCH64.into(),
        _ => raw,
    }
}

/// `_OS_LABELS.get(os, os)`.
pub fn os_label(os: &str) -> String {
    match os {
        WINDOWS => "Windows".into(),
        LINUX => "Linux".into(),
        MACOS => "macOS".into(),
        other => other.into(),
    }
}

/// The CPU as people on that OS call it: 'arm64' on a Mac, else the normalized arch.
pub fn arch_label(os: &str, arch: &str) -> String {
    let arch = norm_arch(arch);
    if os == MACOS && arch == AARCH64 { "arm64".into() } else { arch }
}

pub fn host_os() -> String {
    std::env::consts::OS.to_string()
}

pub fn host_arch() -> String {
    norm_arch(std::env::consts::ARCH)
}

/// The ABI tag a compiled module for this target carries in its file name.
pub fn python_abi(os: &str, arch: &str, (major, minor): (u32, u32)) -> Result<String, String> {
    let arch = norm_arch(arch);
    match (os, arch.as_str()) {
        (WINDOWS, AARCH64) => Ok(format!("cp{major}{minor}-win_arm64")),
        (WINDOWS, _) => Ok(format!("cp{major}{minor}-win_amd64")),
        (LINUX, X86_64 | AARCH64) => Ok(format!("cpython-{major}{minor}-{arch}-linux-gnu")),
        (MACOS, X86_64 | AARCH64) => Ok(format!("cpython-{major}{minor}-darwin-{}", arch_label(MACOS, &arch))),
        _ => Err(format!("no compiled plugin builds for {os} {arch}")),
    }
}

/// The tag in the compiled module's file name (macOS drops the arch, as CPython does).
pub fn module_abi(os: &str, arch: &str, version: (u32, u32)) -> Result<String, String> {
    let abi = python_abi(os, arch, version)?;
    Ok(if os == MACOS { abi.rsplit_once('-').map(|(head, _)| head.to_string()).unwrap_or(abi) } else { abi })
}

pub fn module_suffix(os: &str) -> &'static str {
    if os == WINDOWS { ".pyd" } else { ".so" }
}

/// (os, arch) of an ABI tag; none when it names no target we know.
pub fn abi_target(abi: &str) -> Option<(String, String)> {
    let abi = abi.trim().to_lowercase();
    let known = [
        ("-win_amd64", WINDOWS, X86_64),
        ("-win_arm64", WINDOWS, AARCH64),
        ("-x86_64-linux-gnu", LINUX, X86_64),
        ("-aarch64-linux-gnu", LINUX, AARCH64),
        ("-darwin-x86_64", MACOS, X86_64),
        ("-darwin-arm64", MACOS, AARCH64),
    ];
    known.iter().find(|(tail, ..)| abi.ends_with(tail)).map(|(_, os, arch)| (os.to_string(), arch.to_string()))
}

fn is_compiled(manifest: &Value) -> bool {
    let backend = manifest.get("backend").filter(|b| b.is_object());
    truthy(&manifest["compiled"]) || !text(manifest.get("python_abi")).trim().is_empty() || !text(backend.and_then(|b| b.get("compiled"))).trim().is_empty()
}

/// (os, arch) a plugin build is for; none for a source plugin. An ABI nobody knows is
/// `("", "")`.
pub fn manifest_target(manifest: &Value) -> Option<(String, String)> {
    if !is_compiled(manifest) {
        return None;
    }
    let abi = text(manifest.get("python_abi")).trim().to_string();
    if abi.is_empty() {
        return Some((WINDOWS.into(), X86_64.into())); // compiled builds before python_abi were all Windows
    }
    Some(abi_target(&abi).unwrap_or_default())
}

/// 'Windows only' / 'Linux x86_64 only' for a compiled build, '' for source.
pub fn platform_label(manifest: &Value) -> String {
    let Some((os, arch)) = manifest_target(manifest) else { return String::new() };
    if os == WINDOWS && arch == X86_64 {
        return "Windows only".into();
    }
    let name = if os.is_empty() { "Unknown".to_string() } else { os_label(&os) };
    format!("{name} {} only", arch_label(&os, &arch)).trim().to_string()
}

/// Why this build can't load on `want` (this machine when none), '' when it can.
pub fn platform_problem(manifest: &Value, want: Option<(&str, &str)>) -> String {
    let Some(target) = manifest_target(manifest) else { return String::new() };
    let (os, arch) = wanted(want);
    if target == (os.clone(), arch.clone()) {
        return String::new();
    }
    let label = os_label(&os);
    if target.0 == os { format!("This plugin has no {label} {} build yet", arch_label(&os, &arch)) } else { format!("This plugin has no {label} build yet") }
}

fn wanted(want: Option<(&str, &str)>) -> (String, String) {
    match want {
        Some((os, arch)) => {
            let host = host_arch();
            (if os.is_empty() { host_os() } else { os.to_string() }, norm_arch(if arch.is_empty() { &host } else { arch }))
        }
        None => (host_os(), host_arch()),
    }
}

// --------------------------------------------------------------------------- artifacts

pub fn artifact_file_name(plugin_id: &str, os: &str, arch: &str) -> String {
    if os == ANY { format!("{plugin_id}.zip") } else { format!("{plugin_id}-{os}-{}.zip", norm_arch(arch)) }
}

/// The artifact entry for one built zip, its target read from the zip's plugin.json.
pub fn artifact_for_build(plugin_id: &str, manifest: &Value, sha256: &str, size: i64) -> Result<Value, String> {
    let (os, arch) = manifest_target(manifest).unwrap_or_else(|| (ANY.into(), ANY.into()));
    if os.is_empty() {
        return Err(format!("unknown build target {}", crate::store::pyjson::repr(manifest.get("python_abi").unwrap_or(&Value::Null))));
    }
    Ok(json!({"os": os, "arch": arch, "file": artifact_file_name(plugin_id, &os, &arch), "sha256": sha256, "size": size}))
}

fn file_fields(record: &Map<String, Value>) -> Map<String, Value> {
    FILE_FIELDS.iter().filter_map(|k| record.get(*k).map(|v| (k.to_string(), v.clone()))).collect()
}

/// Every file of a version. A record from before `artifacts` is one file: Windows when compiled.
pub fn record_artifacts(record: &Map<String, Value>) -> Vec<Map<String, Value>> {
    if let Some(listed) = record.get("artifacts").and_then(Value::as_array).filter(|l| !l.is_empty()) {
        return listed.iter().filter_map(|a| a.as_object().cloned()).collect();
    }
    let (os, arch) = if record.get("compiled").is_some_and(truthy) { (WINDOWS, X86_64) } else { (ANY, ANY) };
    let mut one = Map::from_iter([("os".to_string(), json!(os)), ("arch".to_string(), json!(arch))]);
    one.extend(file_fields(record));
    vec![one]
}

fn arch_of(a: &Map<String, Value>) -> String {
    norm_arch(&text(a.get("arch")))
}

/// The file `want` (this machine when none) installs: its own OS and CPU, else a source
/// build, else none.
pub fn pick_artifact(record: &Map<String, Value>, want: Option<(&str, &str)>) -> Option<Map<String, Value>> {
    let (os, arch) = wanted(want);
    let files = record_artifacts(record);
    if let Some(found) = files.iter().find(|a| a.get("os") == Some(&json!(os)) && arch_of(a) == arch) {
        return Some(found.clone());
    }
    files.into_iter().find(|a| a.get("os") == Some(&json!(ANY)))
}

/// Why a Store download response is not `want`'s build, '' when it is. The response
/// names its file on top (`sha256`) and may list them all in `artifacts`; `compiled` rides
/// the signed record when not on top.
pub fn download_problem(payload: &Map<String, Value>, want: Option<(&str, &str)>) -> String {
    let mut rec = payload.clone();
    if !rec.contains_key("compiled") {
        if let Some(sig) = payload.get("signature").and_then(Value::as_object) {
            rec.insert("compiled".into(), sig.get("compiled").cloned().unwrap_or(Value::Null));
        }
    }
    let (os, arch) = wanted(want);
    let label = os_label(&os);
    let cpu = arch_label(&os, &arch);
    let Some(art) = pick_artifact(&rec, Some((&os, &arch))) else {
        let same_os = record_artifacts(&rec).iter().any(|a| a.get("os") == Some(&json!(os)));
        return if same_os { format!("This plugin has no {label} {cpu} build yet") } else { format!("This plugin has no {label} build yet") };
    };
    if text(art.get("sha256")).to_lowercase() != text(payload.get("sha256")).to_lowercase() {
        return format!("The Store sent a build for another platform, not {label} {cpu}. Try again later.");
    }
    String::new()
}

/// Off Windows x64, name this OS/CPU in a Store download request; Windows x64 asks as it
/// always has (the Store's top-level file is its build). `host` is this machine.
pub fn ask_for_this_platform(body: &mut Map<String, Value>, (os, arch): (&str, &str)) -> bool {
    if os == WINDOWS && arch == X86_64 {
        return false;
    }
    body.insert("os".into(), json!(os));
    body.insert("arch".into(), json!(arch));
    true
}

/// The reason to refuse a download that is not this PC's build (code
/// [`NO_PLATFORM_BUILD`]), before anything is fetched. A refused response (no sha256)
/// keeps its own reason.
pub fn refuse_other_build(payload: &Map<String, Value>, other_os: bool) -> Option<String> {
    if !other_os || !payload.get("sha256").is_some_and(truthy) {
        return None;
    }
    Some(download_problem(payload, None)).filter(|problem| !problem.is_empty())
}

/// The record with `artifact` added in place of the one for its platform. Windows x64 (or a
/// source build) also fills the top-level fields old apps read.
pub fn put_artifact(record: &Map<String, Value>, artifact: &Map<String, Value>) -> Map<String, Value> {
    let mut out = record.clone();
    let key = (text(artifact.get("os")), arch_of(artifact));
    let mut files: Vec<Value> = record_artifacts(record)
        .into_iter()
        .filter(|a| (text(a.get("os")), arch_of(a)) != key && a.get("sha256").is_some_and(truthy))
        .map(Value::Object)
        .collect();
    files.push(Value::Object(artifact.clone()));
    out.insert("artifacts".into(), Value::Array(files));
    if key == (WINDOWS.to_string(), X86_64.to_string()) || key.0 == ANY {
        out.extend(file_fields(artifact));
    }
    out
}

/// What an app from before Linux builds is served: the Windows file only, no `artifacts`;
/// empty when there is no Windows file.
pub fn legacy_view(record: &Map<String, Value>) -> Map<String, Value> {
    let Some(win) = pick_artifact(record, Some((WINDOWS, X86_64))) else { return Map::new() };
    let mut out: Map<String, Value> = record.iter().filter(|(k, _)| k.as_str() != "artifacts").map(|(k, v)| (k.clone(), v.clone())).collect();
    out.extend(file_fields(&win));
    out
}

/// For the parity tests (`/__rs/plugins/platform/{function}`). `want` is `[os, arch]`.
pub fn probe(function: &str, body: &Value) -> Value {
    let obj = |name: &str| body[name].as_object().cloned().unwrap_or_default();
    let want: Option<(String, String)> = body["want"].as_array().map(|w| (text(w.first()), text(w.get(1))));
    let want = want.as_ref().map(|(os, arch)| (os.as_str(), arch.as_str()));
    let s = |name: &str| text(body.get(name));
    let answer: Result<Value, String> = match function {
        "manifest_target" => Ok(json!(manifest_target(&body["manifest"]))),
        "platform_label" => Ok(json!(platform_label(&body["manifest"]))),
        "platform_problem" => Ok(json!(platform_problem(&body["manifest"], want))),
        "python_abi" => python_abi(&s("os"), &s("arch"), (3, 13)).map(Value::from),
        "module_abi" => module_abi(&s("os"), &s("arch"), (3, 13)).map(Value::from),
        "artifact_for_build" => artifact_for_build(&s("plugin_id"), &body["manifest"], &s("sha256"), body["size"].as_i64().unwrap_or(0)),
        "record_artifacts" => Ok(json!(record_artifacts(&obj("record")))),
        "pick_artifact" => Ok(json!(pick_artifact(&obj("record"), want))),
        "download_problem" => Ok(json!(download_problem(&obj("payload"), want))),
        "put_artifact" => Ok(Value::Object(put_artifact(&obj("record"), &obj("artifact")))),
        "legacy_view" => Ok(Value::Object(legacy_view(&obj("record")))),
        "ask_for_this_platform" => {
            let mut asked = obj("body");
            let (os, arch) = want.unwrap_or((WINDOWS, X86_64));
            let named = ask_for_this_platform(&mut asked, (os, arch));
            Ok(json!({"named": named, "body": asked}))
        }
        _ => Err(format!("unknown function: {function}")),
    };
    match answer {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn targets_and_tags_are_pythons() {
        assert_eq!(manifest_target(&json!({})), None);
        assert_eq!(manifest_target(&json!({"compiled": true})), Some(("windows".into(), "x86_64".into())));
        assert_eq!(manifest_target(&json!({"python_abi": "cpython-313-darwin-arm64"})), Some(("macos".into(), "aarch64".into())));
        assert_eq!(manifest_target(&json!({"python_abi": "cp313-weird"})), Some((String::new(), String::new())));
        assert_eq!(python_abi("macos", "arm64", (3, 13)).unwrap(), "cpython-313-darwin-arm64");
        assert_eq!(module_abi("macos", "arm64", (3, 13)).unwrap(), "cpython-313-darwin");
        assert!(python_abi("linux", "riscv", (3, 13)).is_err());
        assert_eq!(platform_label(&json!({"python_abi": "cpython-313-aarch64-linux-gnu"})), "Linux aarch64 only");
        assert_eq!(platform_problem(&json!({"compiled": true}), Some(("linux", "x86_64"))), "This plugin has no Linux build yet");
    }

    #[test]
    fn a_download_is_this_machines_build_or_says_why() {
        let record = map(json!({"sha256": "W", "compiled": true, "artifacts": [
            {"os": "windows", "arch": "x86_64", "sha256": "W"}, {"os": "linux", "arch": "x86_64", "sha256": "L"}]}));
        assert_eq!(download_problem(&record, Some(("windows", "amd64"))), "");
        assert_eq!(download_problem(&record, Some(("linux", "x86_64"))), "The Store sent a build for another platform, not Linux x86_64. Try again later.");
        assert_eq!(download_problem(&record, Some(("linux", "arm64"))), "This plugin has no Linux aarch64 build yet");
        assert_eq!(download_problem(&record, Some(("macos", "arm64"))), "This plugin has no macOS build yet");
        let mut body = Map::new();
        assert!(!ask_for_this_platform(&mut body, ("windows", "x86_64")) && body.is_empty());
        assert!(ask_for_this_platform(&mut body, ("linux", "aarch64")) && body["os"] == "linux");
    }

    #[test]
    fn a_new_artifact_replaces_its_platforms_and_fills_the_top_for_windows() {
        let record = map(json!({"file": "old.zip", "sha256": "A", "size": 1, "compiled": true}));
        let win = map(json!({"os": "windows", "arch": "amd64", "file": "p-windows-x86_64.zip", "sha256": "B", "size": 2}));
        let out = put_artifact(&record, &win);
        assert_eq!(out["artifacts"], json!([win]));
        assert_eq!((&out["file"], &out["sha256"]), (&json!("p-windows-x86_64.zip"), &json!("B")));
        let linux = map(json!({"os": "linux", "arch": "x86_64", "file": "l.zip", "sha256": "C", "size": 3}));
        let both = put_artifact(&out, &linux);
        assert_eq!(both["sha256"], "B");
        assert_eq!(legacy_view(&both).get("artifacts"), None);
        assert!(legacy_view(&map(json!({"artifacts": [linux]}))).is_empty());
    }
}
