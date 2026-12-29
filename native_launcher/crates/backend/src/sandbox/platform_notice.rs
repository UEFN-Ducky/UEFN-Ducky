//! Which sandbox features work on a Mac and on Windows on ARM, and why one doesn't.
//!
//! A feature asks [`later_here`] with its file's name before it does anything. It gets an answer
//! only where it is off; the tab hides a card by that answer (code `unsupported`, `later: true`)
//! and says once, on the Settings page, what is off and why ([`settings_line`]).

use serde_json::Value;

use super::panel::refusal;
use super::{gpu, wsl};

/// One feature: None = it works on that system, else the sentence that says why it can't. Being
/// new or untried is no reason that belongs here for good.
struct Row {
    /// The feature's file name.
    id: &'static str,
    /// What people call it, inside a sentence. Only an off row is ever named.
    name: &'static str,
    mac: Option<&'static str>,
    windows_arm: Option<&'static str>,
}

const fn works(id: &'static str) -> Row {
    Row { id, name: "", mac: None, windows_arm: None }
}

const NO_KIND: &str = "It needs a cluster, and kind, which makes Ducky's clusters, has no build for Windows on ARM.";

/// Every feature that asks. What a Mac could always do (containers, stacks, images, the cluster,
/// volumes, backups, logs, stats) never asks and is not here.
static ROWS: [Row; 66] = [
    works("all_logs"),
    works("autostart"),
    works("bake"),
    works("base_update"),
    works("build_cache"),
    works("build_checks"),
    works("build_insight"),
    works("build_secrets"),
    works("build_ssh"),
    works("certs"),
    works("cleanup_schedule"),
    works("cli"),
    Row { id: "cluster_options", name: "a cluster's version, nodes and ports", mac: None, windows_arm: Some(NO_KIND) },
    works("compose_kube"),
    works("compose_watch"),
    works("container_life"),
    works("copy_in"),
    works("debug_shell"),
    works("devcontainer"),
    // `/dev/kvm` is missing on both: `devices` leaves that one out and says why.
    works("devices"),
    works("emulation"),
    works("engine_door"),
    works("env_store"),
    works("extra_folders"),
    works("file_edit"),
    works("file_sync"),
    works("git_identity"),
    Row { id: "gpu", name: "the graphics card in containers", mac: Some(gpu::ON_MAC), windows_arm: None },
    works("health_watch"),
    Row { id: "helm_view", name: "the Helm list", mac: None, windows_arm: Some(NO_KIND) },
    works("hub_search"),
    works("image_detail"),
    works("init_project"),
    works("key_gate"),
    works("kit"),
    works("mirrors"),
    works("models"),
    works("names"),
    works("net_log"),
    works("net_rules"),
    works("networks"),
    works("new_volume"),
    works("notices"),
    Row { id: "own_distro", name: "your own WSL distros", mac: Some(wsl::NOT_WINDOWS), windows_arm: None },
    works("place"),
    works("proxy"),
    works("publish"),
    works("reset"),
    works("restore"),
    works("revisions"),
    works("run_files"),
    works("run_line"),
    works("run_options"),
    works("runtimes"),
    works("sbom"),
    works("scale"),
    works("scan"),
    works("signatures"),
    works("slow_vm"),
    works("snapshot"),
    works("ssh_door"),
    works("stack_jobs"),
    works("templates"),
    works("vm_disk"),
    works("vm_move"),
    works("volume_tools"),
];

/// Why `row` is off on such a PC; None = it works there.
fn reason(row: &Row, os: &str, arm: bool) -> Option<&'static str> {
    match os {
        "macos" => row.mac,
        "windows" if arm => row.windows_arm,
        _ => None,
    }
}

fn notice(feature: &str, os: &str, arm: bool) -> Option<Value> {
    let why = reason(ROWS.iter().find(|row| row.id == feature)?, os, arm)?;
    let mut out = refusal("unsupported", format!("{why} Nothing ran."), None);
    out["unavailable"] = true.into();
    out["later"] = true.into();
    Some(out)
}

fn line(os: &str, arm: bool) -> Option<String> {
    let (mut names, mut reasons) = (Vec::new(), Vec::new());
    for row in &ROWS {
        let Some(why) = reason(row, os, arm) else { continue };
        names.push(row.name);
        if !reasons.contains(&why) {
            reasons.push(why);
        }
    }
    let system = if os == "macos" { "a Mac" } else { "Windows on ARM" };
    (!names.is_empty()).then(|| format!("Not on {system}: {}. {}", names.join(", "), reasons.join(" ")))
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

/// The refusal to answer with on a PC where `feature` is off; None = it works here.
pub fn later_here(feature: &str) -> Option<Value> {
    notice(feature, std::env::consts::OS, arm_pc())
}

/// The Settings page's one line about what is off on this PC and why; None = nothing is.
pub fn settings_line() -> Option<String> {
    line(std::env::consts::OS, arm_pc())
}

/// For the features' own tests, which run on a Mac and on Windows on ARM too. Where a feature is
/// off it must answer with its refusal; where it works, all of this is None, false or as strict
/// as before.
#[cfg(test)]
pub mod on_this_pc {
    use super::*;

    /// The refusal's sentence.
    pub fn sentence(feature: &str) -> Option<String> {
        later_here(feature).map(|later| later["error"].as_str().unwrap().to_string())
    }

    /// Whether `feature` is off here; `out` is then checked to be its refusal.
    pub fn refused(feature: &str, out: &Value) -> bool {
        let Some(later) = later_here(feature) else { return false };
        assert_eq!(*out, later, "{feature}");
        true
    }

    /// Whether a connected call answered for itself: with its own answer, or that it is off here.
    pub fn answered(out: &Value) -> bool {
        out["ok"].is_boolean() && (out["unavailable"] != true || (settings_line().is_some() && out["later"] == true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn off(os: &str, arm: bool) -> Vec<&'static str> {
        ROWS.iter().filter(|row| reason(row, os, arm).is_some()).map(|row| row.id).collect()
    }

    #[test]
    fn windows_x64_and_linux_get_no_notice() {
        for (os, arm) in [("windows", false), ("linux", false), ("linux", true)] {
            assert!(ROWS.iter().all(|row| notice(row.id, os, arm).is_none()), "{os} arm={arm}");
            assert!(line(os, arm).is_none(), "{os} arm={arm}");
        }
    }

    /// The whole list of what is off, written down: a new one is a decision, not a slip.
    #[test]
    fn only_these_are_off() {
        assert_eq!(off("macos", true), ["gpu", "own_distro"]);
        assert_eq!(off("macos", false), off("macos", true), "an Intel Mac is the same");
        assert_eq!(off("windows", true), ["cluster_options", "helm_view"]);
    }

    #[test]
    fn an_off_row_says_the_true_reason() {
        for (os, arm) in [("macos", true), ("windows", true)] {
            for row in ROWS.iter().filter(|row| reason(row, os, arm).is_some()) {
                let why = reason(row, os, arm).unwrap();
                assert!(why.ends_with('.') && !row.name.is_empty(), "{}", row.id);
                for no_reason in ["later", " yet", "soon", "not available"] {
                    assert!(!why.contains(no_reason), "{}: '{no_reason}' is no reason: {why}", row.id);
                }
                let out = notice(row.id, os, arm).unwrap();
                assert_eq!(out["error"], format!("{why} Nothing ran."));
                // The page hides a card by these.
                assert_eq!((&out["ok"], &out["code"], &out["later"], &out["unavailable"]), (&false.into(), &"unsupported".into(), &true.into(), &true.into()));
            }
        }
    }

    #[test]
    fn the_settings_line_names_what_is_off_and_says_each_reason_once() {
        let mac = line("macos", true).unwrap();
        assert!(mac.starts_with("Not on a Mac: the graphics card in containers, your own WSL distros. "), "{mac}");
        assert!(mac.contains(gpu::ON_MAC) && mac.contains(wsl::NOT_WINDOWS), "{mac}");
        let arm = line("windows", true).unwrap();
        assert!(arm.starts_with("Not on Windows on ARM: a cluster's version, nodes and ports, the Helm list. "), "{arm}");
        assert_eq!(arm.matches(NO_KIND).count(), 1, "{arm}");
    }

    #[test]
    fn each_feature_is_listed_once() {
        for (i, row) in ROWS.iter().enumerate() {
            assert!(!row.id.is_empty() && ROWS[i + 1..].iter().all(|other| other.id != row.id), "{}", row.id);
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
        let mut asked_ids = std::collections::BTreeSet::new();
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            for asked in text.split("later_here(\"").skip(1) {
                let id = asked.split('"').next().unwrap();
                assert!(ROWS.iter().any(|row| row.id == id), "{}: '{id}' is not in ROWS", file.display());
                asked_ids.insert(id.to_string());
            }
        }
        // An off row whose feature never asks would be off on the Settings page only.
        for id in off("macos", true).into_iter().chain(off("windows", true)) {
            assert!(asked_ids.contains(id), "{id} is off somewhere and never asks");
        }
    }
}
