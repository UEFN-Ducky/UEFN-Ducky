//! Which project may use which device (off until turned on).
//!
//! A short fixed list, never a path: no block device, no `/dev/mem`, no engine socket. The yes
//! belongs to the chat that owns the project's sandbox (`chat_id`, what every run knows; the
//! `project` a run names is a folder, a stack or empty). Only the person gives it, in the tab.
//! Kept in one file under `app_data_dir()`, which the walls deny to every sandbox.

#![allow(clippy::disallowed_methods)] // disk work is sync code only: `tab` wraps it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use super::panel::refusal;
use super::vm::engine::Os;
use crate::api::Api;

type Fields = Map<String, Value>;
/// Chat id to the ids of its allowed devices.
type Allowed = BTreeMap<String, BTreeSet<String>>;

struct Device {
    id: &'static str,
    path: &'static str,
    use_for: &'static str,
    /// What a program could then do, for the person's confirm.
    means: &'static str,
}

static DEVICES: [Device; 3] = [
    Device {
        id: "fuse",
        path: "/dev/fuse",
        use_for: "mount disk images inside the container",
        means: "Programs in this project's containers could talk to the file system part of the Linux VM's kernel, to show a disk image as a folder.",
    },
    Device {
        id: "kvm",
        path: "/dev/kvm",
        use_for: "run virtual machines and emulators inside the container",
        means: "Programs in this project's containers could start virtual machines of their own, with direct use of the processor's virtualization. They could also use a lot of processor time and memory.",
    },
    Device {
        id: "tun",
        path: "/dev/net/tun",
        use_for: "make a VPN tunnel inside the container",
        means: "Programs in this project's containers could make network tunnels of their own, such as a VPN.",
    },
];

/// What an agent's call gets.
pub const ONLY_YOU: &str = "Only the person can allow a device for this project; nothing was changed.";
const WHERE: &str = "Ask the person to open the Sandbox tab, this project's Details, Devices.";
/// The Lima VM enforces SELinux, and a container's label may open no device at all: `--device`
/// alone gave "Permission denied" on `/dev/net/tun`, as root too. So a container that gets a
/// device there runs without that label. Its other walls stay (user namespace, no added right,
/// seccomp, no-new-privileges), and no other container changes. Ducky's Windows machine
/// enforces no labels and gets no such flag.
pub const NO_LABEL: [&str; 2] = ["--security-opt", "label=disable"];
const LABEL_MEANS: &str = " The Linux VM's extra label check (SELinux) is off for these containers, or no device opens in them.";
const REMAKE: &str = "Containers that already exist stay as they are. Make them again to use the change.";

/// One writer at a time: read, change, replace.
static LOCK: Mutex<()> = Mutex::new(());

fn file() -> PathBuf {
    crate::app_data_dir().join("sandbox-devices.json")
}

/// Why Ducky's VM on this PC has no such device, or None. `--device` of a missing one would keep
/// the project's containers from starting at all. fuse and tun are the Linux kernel's own.
fn missing(id: &str, os: Os, arm: bool) -> Option<&'static str> {
    match (id, os) {
        ("kvm", Os::MacOs) => Some("Ducky's Linux VM on a Mac has no /dev/kvm: it can't run another virtual machine inside itself. Nothing was changed."),
        ("kvm", Os::Windows) if arm => Some("WSL on an ARM PC has no /dev/kvm: it can't run another virtual machine inside itself. Nothing was changed."),
        _ => None,
    }
}

fn missing_here(id: &str) -> Option<&'static str> {
    missing(id, Os::current(), super::platform_notice::arm_pc())
}

/// The devices Ducky's VM on this PC has.
fn devices() -> impl Iterator<Item = &'static Device> {
    DEVICES.iter().filter(|d| missing_here(d.id).is_none())
}

/// The saved yeses; a missing or damaged file is none, so damage never opens anything.
fn read(path: &Path) -> Allowed {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let ids = |v: &Value| -> BTreeSet<String> { v.as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect() };
    value["allowed"].as_object().into_iter().flatten().map(|(chat, v)| (chat.clone(), ids(v))).collect()
}

/// Replace `path` with `allowed`: a temp file beside it, then a rename.
fn write(path: &Path, allowed: &Allowed) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("The device choice could not be saved: {e}");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json!({"v": 1, "allowed": allowed}).to_string()).map_err(failed)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        failed(e)
    })
}

fn set_at(path: &Path, chat: &str, id: &str, on: bool) -> Result<(), String> {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut allowed = read(path);
    let mine = allowed.entry(chat.to_string()).or_default();
    if on {
        mine.insert(id.to_string());
    } else {
        mine.remove(id);
    }
    allowed.retain(|_, ids| !ids.is_empty());
    write(path, &allowed)
}

fn list_at(path: &Path, chat: &str) -> Value {
    let mine = read(path).remove(chat).unwrap_or_default();
    // Said before the yes: it is part of what the person allows there.
    let more = if Os::current().lima() { LABEL_MEANS } else { "" };
    let devices: Vec<Value> = devices().map(|d| json!({"id": d.id, "use_for": d.use_for, "means": format!("{}{more}", d.means), "allowed": mine.contains(d.id)})).collect();
    json!({"ok": true, "devices": devices})
}

/// `sandbox_devices(action, device, chat_id)`: `list`, `allow` or `take_back`; each answers the list.
fn answer(path: &Path, args: &Fields) -> Value {
    let said = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim();
    let (action, id, chat) = (said("action"), said("device"), said("chat_id"));
    if chat.is_empty() {
        return refusal("invalid", "Name the project's chat (chat_id); nothing was changed.".into(), None);
    }
    let on = match action {
        "list" => return list_at(path, chat),
        "allow" => true,
        "take_back" => false,
        _ => return refusal("invalid", format!("'{action}' is not list, allow or take_back; nothing was changed."), None),
    };
    // A yes from before can always be taken back. Not `unsupported`: the tab hides its card then.
    if let Some(why) = missing_here(id).filter(|_| on) {
        return refusal("refused", why.into(), None);
    }
    if !DEVICES.iter().any(|d| d.id == id) {
        let known: Vec<&str> = devices().map(|d| d.id).collect();
        return refusal("invalid", format!("'{id}' is not a device Ducky can allow; nothing was changed."), Some(&format!("Choose one of: {}.", known.join(", "))));
    }
    if let Err(why) = set_at(path, chat, id, on) {
        return refusal("unknown", why, None);
    }
    let mut out = list_at(path, chat);
    out["note"] = REMAKE.into();
    out
}

/// The tab's calls: the person's own clicks.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    tokio::task::spawn_blocking(move || answer(&file(), &args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// An agent's call: never a switch and never an Allow card, so "Allow everything" can't answer it.
pub async fn agent(_args: Value, _who: Value) -> Value {
    refusal("forbidden", ONLY_YOU.into(), Some(WHERE))
}

/// The run flags the person allowed for this project; empty = nothing allowed. Reads one small
/// file: call from sync code.
pub fn flags(chat: &str, _project: &str) -> Result<Vec<String>, String> {
    Ok(labelled(flags_at(&file(), chat), Os::current().lima()))
}

/// `flags` with [`NO_LABEL`] where a device needs it; no device, no flag.
fn labelled(mut flags: Vec<String>, enforced: bool) -> Vec<String> {
    if enforced && !flags.is_empty() {
        flags.extend(NO_LABEL.map(String::from));
    }
    flags
}

/// Only devices on the list, whatever the file says.
fn flags_at(path: &Path, chat: &str) -> Vec<String> {
    if chat.is_empty() {
        return Vec::new();
    }
    let mine = read(path).remove(chat).unwrap_or_default();
    devices().filter(|d| mine.contains(d.id)).flat_map(|d| ["--device".to_string(), d.path.to_string()]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-devices-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("sandbox-devices.json")
    }

    fn ask(path: &Path, action: &str, id: &str, chat: &str) -> Value {
        answer(path, json!({"action": action, "device": id, "chat_id": chat}).as_object().unwrap())
    }

    fn on(out: &Value) -> Vec<&str> {
        out["devices"].as_array().unwrap().iter().filter(|d| d["allowed"] == true).filter_map(|d| d["id"].as_str()).collect()
    }

    #[test]
    fn one_project_gets_one_device_and_the_others_none() {
        let path = scratch("one");
        assert!(on(&ask(&path, "list", "", "build")).is_empty(), "off at first");
        assert!(!path.exists(), "a look writes nothing");
        let out = ask(&path, "allow", "fuse", "build");
        assert_eq!((on(&out), out["note"].as_str()), (vec!["fuse"], Some(REMAKE)));
        assert_eq!(flags_at(&path, "build"), ["--device", "/dev/fuse"]);
        assert!(flags_at(&path, "blog").is_empty() && flags_at(&path, "").is_empty());
        assert!(on(&ask(&path, "take_back", "fuse", "build")).is_empty());
        assert!(flags_at(&path, "build").is_empty() && read(&path).is_empty());
    }

    #[test]
    fn an_allowed_device_opens_and_nothing_else_loses_its_label() {
        let path = scratch("label");
        ask(&path, "allow", "tun", "vpn");
        // Linux: SELinux keeps a labelled container off every device.
        assert_eq!(labelled(flags_at(&path, "vpn"), true), ["--device", "/dev/net/tun", "--security-opt", "label=disable"]);
        assert_eq!(labelled(flags_at(&path, "vpn"), false), ["--device", "/dev/net/tun"], "no labels there, nothing to switch off");
        // A project without a yes, and one whose yes was taken back, keep the label.
        assert!(labelled(flags_at(&path, "blog"), true).is_empty());
        ask(&path, "take_back", "tun", "vpn");
        assert!(labelled(flags_at(&path, "vpn"), true).is_empty());
    }

    #[test]
    fn a_device_off_the_list_is_refused() {
        let path = scratch("list");
        for id in ["", "mem", "/dev/mem", "/dev/sda", "/dev/fuse", "/var/run/docker.sock", "fuse:/dev/x", "../fuse"] {
            let out = ask(&path, "allow", id, "build");
            assert_eq!((out["ok"].clone(), out["code"].clone()), (json!(false), json!("invalid")), "{id}");
        }
        assert_eq!(ask(&path, "allow", "fuse", "")["code"], "invalid", "no chat");
        assert_eq!(ask(&path, "open", "fuse", "build")["code"], "invalid");
        assert!(!path.exists(), "nothing written");
        // A file changed by hand brings no other device either, and a damaged one brings none.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, json!({"v": 1, "allowed": {"build": ["/dev/mem", "kvm"]}}).to_string()).unwrap();
        let kvm: &[&str] = if missing_here("kvm").is_none() { &["--device", "/dev/kvm"] } else { &[] };
        assert_eq!(flags_at(&path, "build"), kvm, "and none the VM here doesn't have");
        std::fs::write(&path, "{\"allowed\": {\"build\": [\"kvm\"").unwrap();
        assert!(flags_at(&path, "build").is_empty());
    }

    #[test]
    fn a_device_the_vm_lacks_is_refused_with_the_reason() {
        for id in ["fuse", "tun"] {
            assert!([Os::Windows, Os::Linux, Os::MacOs].iter().all(|os| missing(id, *os, true).is_none() && missing(id, *os, false).is_none()), "{id}");
        }
        assert!(missing("kvm", Os::Windows, false).is_none() && missing("kvm", Os::Linux, true).is_none());
        for (os, arm) in [(Os::MacOs, true), (Os::MacOs, false), (Os::Windows, true)] {
            assert!(missing("kvm", os, arm).unwrap().contains("/dev/kvm"), "{os:?}");
        }
        let path = scratch("lacks");
        let out = ask(&path, "allow", "kvm", "build");
        assert_eq!(out["ok"], missing_here("kvm").is_none(), "{out}");
        assert_eq!(ask(&path, "take_back", "kvm", "build")["ok"], true);
        assert_eq!(ask(&path, "list", "", "build")["devices"].as_array().unwrap().len(), devices().count());
    }

    #[test]
    fn the_file_is_outside_the_sandbox() {
        assert_eq!(file().parent(), Some(crate::app_data_dir().as_path()), "the folder the walls deny");
        assert!(!file().starts_with(crate::sandbox::paths::root()));
    }

    #[tokio::test]
    async fn an_agent_cannot_allow() {
        let out = agent(json!({"action": "allow", "device": "fuse", "chat_id": "agents-own-chat"}), json!({"conv_id": "agents-own-chat"})).await;
        assert_eq!((out["ok"].clone(), out["code"].clone()), (json!(false), json!("forbidden")));
        assert!(out["fix"].as_str().unwrap().contains("Sandbox tab"), "says where to click");
        assert!(flags("agents-own-chat", "").unwrap().is_empty());
    }
}
