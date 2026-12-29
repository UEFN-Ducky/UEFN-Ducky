//! One sentence for a feature that comes later on a Mac or on Windows on ARM.
//!
//! New sandbox features come to Windows (x64) and Linux first. A feature asks [`later_here`]
//! with its file's name before it does anything; the tab hides a card that gets this answer
//! (code `unsupported`, `later: true`) and shows [`settings_line`] once, on the Settings page.

use serde_json::Value;

use super::panel::refusal;

/// (a feature's file name, what people call it). Only features without their Mac and ARM part:
/// one that has it leaves the list, and one that can never work there says why itself (`gpu`,
/// `own_distro`).
const LATER: &[(&str, &str)] = &[
    ("all_logs", "One view of all logs"),
    ("bake", "Building from a bake file"),
    ("base_update", "The notice about a newer base image"),
    ("build_cache", "Sharing a build cache through a registry"),
    ("build_checks", "The Dockerfile check"),
    ("build_insight", "Build timing"),
    ("build_secrets", "Using a saved secret in a build"),
    ("build_ssh", "Using an SSH key in a build"),
    ("compose_kube", "Turning a stack into Kubernetes files"),
    ("compose_watch", "Watch mode"),
    ("devcontainer", "Opening a Dev Container"),
    ("emulation", "Building for other processors"),
    ("helm_view", "The Helm list"),
    ("hub_search", "Docker Hub search"),
    ("image_detail", "The image detail page"),
    ("init_project", "Making starter files"),
    ("kit", "The sandbox file of a repo"),
    ("mirrors", "Using a registry mirror"),
    ("models", "Running local AI models"),
    ("names", "Using names instead of port numbers"),
    ("net_log", "The connection log"),
    ("net_rules", "The network rule of a project"),
    ("networks", "Making and changing networks"),
    ("publish", "Opening a port of a running service"),
    ("revisions", "The list of saved revisions"),
    ("run_line", "Pasting a docker run line"),
    ("run_options", "The set of extra options in the run form"),
    ("sbom", "The package list of an image"),
    ("scale", "Running copies of a service"),
    ("scan", "The vulnerability scan"),
    ("signatures", "The signature check"),
    ("stack_jobs", "Running a job in a stack"),
    ("templates", "Sandbox templates"),
];

/// Templates are the one plural name in the list.
fn verb(title: &str) -> &'static str {
    if title.ends_with("templates") { "come" } else { "comes" }
}

/// How the sentence names a system the new features come to later; None = they work there.
fn later_system(os: &str, arm: bool) -> Option<&'static str> {
    match os {
        "macos" => Some("Mac"),
        "windows" if arm => Some("Windows on ARM"),
        _ => None,
    }
}

fn notice(feature: &str, os: &str, arm: bool) -> Option<Value> {
    let system = later_system(os, arm)?;
    let (_, title) = LATER.iter().find(|(id, _)| *id == feature)?;
    let mut out = refusal("unsupported", format!("{title} {} later for {system}. Nothing ran.", verb(title)), Some("Everything else in the Sandbox tab works here as before."));
    out["unavailable"] = true.into();
    out["later"] = true.into();
    Some(out)
}

fn line(os: &str, arm: bool) -> Option<String> {
    LATER.first()?;
    later_system(os, arm).map(|system| format!("New sandbox features come to Windows and Linux first, and later for {system}. What worked here before still works."))
}

/// The PC's own CPU is ARM, also when this x64 build runs emulated on it.
pub fn arm_pc() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};
        let (mut process, mut native) = (0u16, 0u16);
        // SAFETY: both out values are whole u16s of this frame.
        if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } != 0 {
            return native == 0xAA64;
        }
    }
    cfg!(target_arch = "aarch64")
}

/// The refusal to answer with on such a PC; None = the feature works here.
pub fn later_here(feature: &str) -> Option<Value> {
    notice(feature, std::env::consts::OS, arm_pc())
}

/// The one line for the Settings page on such a PC; None = there is nothing to say.
pub fn settings_line() -> Option<String> {
    line(std::env::consts::OS, arm_pc())
}

/// For the features' own tests, which run on a Mac and on Windows on ARM too. There a feature must
/// answer with its refusal; where it works, all of this is None, false or as strict as before.
#[cfg(test)]
pub mod on_this_pc {
    use super::*;

    /// The refusal's sentence.
    pub fn sentence(feature: &str) -> Option<String> {
        later_here(feature).map(|later| later["error"].as_str().unwrap().to_string())
    }

    /// Whether `feature` comes later here; `out` is then checked to be its refusal.
    pub fn refused(feature: &str, out: &Value) -> bool {
        let Some(later) = later_here(feature) else { return false };
        assert_eq!(*out, later, "{feature}");
        true
    }

    /// Whether a connected call answered for itself: with its own answer, or "comes later" here.
    pub fn answered(out: &Value) -> bool {
        out["ok"].is_boolean() && (out["unavailable"] != true || (settings_line().is_some() && out["later"] == true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_x64_and_linux_get_no_notice() {
        for (os, arm) in [("windows", false), ("linux", false), ("linux", true)] {
            assert!(LATER.iter().all(|(id, _)| notice(id, os, arm).is_none()), "{os} arm={arm}");
            assert!(line(os, arm).is_none(), "{os} arm={arm}");
        }
    }

    #[test]
    fn a_mac_and_windows_on_arm_get_one_sentence() {
        assert_eq!((verb("Watch mode"), verb("Sandbox templates")), ("comes", "come"));
        for (id, title) in LATER {
            let mac = notice(id, "macos", true).unwrap();
            assert_eq!(mac["error"], format!("{title} {} later for Mac. Nothing ran.", verb(title)));
            assert_eq!((mac["ok"].clone(), mac["code"].clone(), mac["later"].clone()), (false.into(), "unsupported".into(), true.into()));
            assert_eq!(notice(id, "macos", false).unwrap(), mac, "an Intel Mac reads the same");
            assert!(notice(id, "windows", true).unwrap()["error"].as_str().unwrap().contains("later for Windows on ARM"), "{id}");
        }
        assert_eq!(line("macos", true).is_some(), !LATER.is_empty(), "nothing is said once nothing is left");
    }

    #[test]
    fn what_works_on_a_mac_today_is_not_listed() {
        // The machine's, files' and data features, and the ones that were never here.
        for works in [
            "autostart", "certs", "cleanup_schedule", "cli", "cluster_options", "container_life", "copy_in", "debug_shell", "devices", "engine_door", "env_store",
            "extra_folders", "file_edit", "file_sync", "git_identity", "gpu", "health_watch", "key_gate", "new_volume", "notices", "own_distro", "place", "proxy",
            "reset", "restore", "run_files", "runtimes", "slow_vm", "snapshot", "ssh_door", "vm_disk", "vm_move", "volume_tools",
        ] {
            assert!(notice(works, "macos", true).is_none() && notice(works, "windows", true).is_none(), "{works}");
        }
        for works in ["containers", "stacks", "compose_preview", "image_archive", "builds", "registry", "cluster", "kube_check", "volumes", "backup", "logs", "stats", "inspect", "services", "storage", "cleanup"] {
            assert!(notice(works, "macos", true).is_none(), "{works} works on a Mac today");
        }
    }

    #[test]
    fn each_feature_is_listed_once() {
        for (i, (id, title)) in LATER.iter().enumerate() {
            assert!(!title.is_empty() && LATER[i + 1..].iter().all(|(other, _)| other != id), "{id}");
        }
    }

    /// An id nobody listed would answer None on a Mac and run there untested.
    #[test]
    fn every_id_a_feature_asks_with_is_listed() {
        fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    rust_files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("platform_notice.rs") {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        rust_files(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            for asked in text.split("later_here(\"").skip(1) {
                let id = asked.split('"').next().unwrap();
                assert!(LATER.iter().any(|(known, _)| *known == id), "{}: '{id}' is not in LATER", file.display());
            }
        }
    }
}
