//! Checks a Kubernetes file before `podman kube play` runs it (S7.8) and returns the checked
//! documents as JSON: that copy is what runs, never the person's file.
//!
//! - Kinds: Pod, Deployment, ConfigMap, Secret and PersistentVolumeClaim only.
//! - Refused by name: `hostNetwork`, `hostPID`, `hostIPC`, `privileged` (anything but `false`),
//!   added capabilities, unconfined seccomp/AppArmor, an unmasked `/proc`, volume kinds other
//!   than hostPath/emptyDir/configMap/secret/persistentVolumeClaim, Podman's own annotations.
//! - Podman reads the documents with Go's JSON decoder, which matches field names in any case:
//!   a known field written in another case (`HostNetwork`) is refused, so the checks see what runs.
//! - Every `hostPort` is bound to `127.0.0.1`; a `hostPath` must stay in the sandbox (links
//!   resolved) and is written the way the Linux machine sees it (`stack_check::check_kube`, S7.12).
//! - Every name gets the chat's prefix `ducky-<short>-`, references to ConfigMaps, Secrets and
//!   claims too: a file can't reach another chat's secret or claim.

use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::stack_check;
use super::vm::build::short;
use super::vm::OwnerKey;

pub const KINDS: &[&str] = &["Pod", "Deployment", "ConfigMap", "Secret", "PersistentVolumeClaim"];
pub const MAX_DOCUMENTS: usize = 20;
pub const MAX_PORTS: usize = 20;
/// Refused unless written `false`: YAML 1.1 readers take `yes`/`on` as true.
const HOST_SETTINGS: &[&str] = &["hostNetwork", "hostPID", "hostIPC", "privileged"];
/// Fields whose spelling must be exact (Podman would accept any case).
const CANON: &[&str] = &[
    "kind", "metadata", "name", "spec", "template", "containers", "initContainers", "ephemeralContainers", "volumes",
    "volumeMounts", "ports", "securityContext", "capabilities", "add", "hostNetwork", "hostPID", "hostIPC",
    "privileged", "hostPath", "path", "hostPort", "hostIP", "seccompProfile", "appArmorProfile", "type", "procMount",
    "configMap", "secret", "secretName", "persistentVolumeClaim", "claimName", "configMapRef", "secretRef",
    "configMapKeyRef", "secretKeyRef", "env", "envFrom", "valueFrom", "annotations", "labels", "data", "stringData",
    "binaryData", "matchLabels", "nodeSelector",
];
const VOLUME_SOURCES: &[&str] = &["name", "hostPath", "emptyDir", "configMap", "secret", "persistentVolumeClaim"];
/// Maps whose keys are the person's own words, not fields.
const FREE_MAPS: &[&str] = &["labels", "annotations", "data", "stringData", "binaryData", "matchLabels", "nodeSelector"];
const RESERVED_ANNOTATIONS: &[&str] = &["io.podman.", "io.containers.", "io.kubernetes.", "volume.podman.io/", "ducky."];
/// (field, the name inside it) for every reference to another document of the file.
const REFS: &[(&str, &str)] = &[
    ("configMap", "name"),
    ("secret", "secretName"),
    ("persistentVolumeClaim", "claimName"),
    ("configMapRef", "name"),
    ("secretRef", "name"),
    ("configMapKeyRef", "name"),
    ("secretKeyRef", "name"),
];

/// `ducky-<short>-`: every name this chat's Kubernetes files make starts with it.
pub fn prefix(owner: &OwnerKey) -> String {
    format!("ducky-{}-", short(owner))
}

/// The documents of `yaml`, empty ones dropped.
pub fn documents(yaml: &str) -> Result<Vec<Value>, String> {
    let mut docs = Vec::new();
    for doc in serde_norway::Deserializer::from_str(yaml) {
        let value = Value::deserialize(doc).map_err(|e| format!("not a Kubernetes file: {e}"))?;
        if !value.is_null() {
            docs.push(value);
        }
    }
    Ok(docs)
}

fn unconfined(value: Option<&Value>) -> bool {
    value.and_then(|p| p.get("type")).and_then(Value::as_str).is_some_and(|t| t.eq_ignore_ascii_case("Unconfined"))
}

fn object_checks(map: &mut Map<String, Value>, at: &str, ports: &mut usize) -> Result<(), String> {
    for key in map.keys() {
        if let Some(canon) = CANON.iter().find(|c| c.eq_ignore_ascii_case(key)) {
            if key != canon {
                return Err(format!("write {at}{key} as {canon}"));
            }
        }
    }
    for setting in HOST_SETTINGS {
        if map.get(*setting).is_some_and(|v| *v != Value::Bool(false)) {
            return Err(format!("{setting} is not allowed: {at}{setting}"));
        }
    }
    if let Some(caps) = map.get("capabilities") {
        if caps.get("add").is_some_and(|a| !a.is_null() && a.as_array().is_none_or(|l| !l.is_empty())) {
            return Err(format!("added capabilities are not allowed: {at}capabilities.add"));
        }
    }
    for profile in ["seccompProfile", "appArmorProfile"] {
        if unconfined(map.get(profile)) {
            return Err(format!("an unconfined profile is not allowed: {at}{profile}"));
        }
    }
    if map.get("procMount").and_then(Value::as_str).is_some_and(|p| p.eq_ignore_ascii_case("Unmasked")) {
        return Err(format!("an unmasked /proc is not allowed: {at}procMount"));
    }
    if let Some(Value::Array(volumes)) = map.get("volumes") {
        for volume in volumes {
            for key in volume.as_object().map(Map::keys).into_iter().flatten() {
                if !VOLUME_SOURCES.iter().any(|s| s.eq_ignore_ascii_case(key)) {
                    return Err(format!("volume kind not allowed: {at}volumes.{key}"));
                }
            }
        }
    }
    if let Some(Value::Object(notes)) = map.get("annotations") {
        for key in notes.keys() {
            let low = key.to_lowercase();
            if RESERVED_ANNOTATIONS.iter().any(|p| low.starts_with(p)) || low.contains("seccomp") || low.contains("apparmor") {
                return Err(format!("annotation not allowed: {at}annotations.{key}"));
            }
        }
    }
    if map.contains_key("hostPort") {
        map.insert("hostIP".into(), Value::String("127.0.0.1".into()));
        *ports += 1;
    }
    Ok(())
}

fn walk(node: &mut Value, at: &str, ports: &mut usize) -> Result<(), String> {
    match node {
        Value::Array(items) => items.iter_mut().try_for_each(|item| walk(item, at, ports)),
        Value::Object(map) => {
            object_checks(map, at, ports)?;
            for (key, child) in map.iter_mut() {
                if !FREE_MAPS.contains(&key.as_str()) {
                    walk(child, &format!("{at}{key}."), ports)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// `prefix` + `name`, if `name` is a DNS label and the whole fits 63 characters.
fn prefixed(prefix: &str, name: &str) -> Result<String, String> {
    let ok = !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    let full = format!("{prefix}{name}");
    if !ok || full.len() > 63 {
        return Err(format!("not a usable name: {name:?} (lowercase letters, digits and '-', at most {} characters)", 63 - prefix.len()));
    }
    Ok(full)
}

fn rename_refs(node: &mut Value, prefix: &str) -> Result<(), String> {
    match node {
        Value::Array(items) => items.iter_mut().try_for_each(|item| rename_refs(item, prefix)),
        Value::Object(map) => {
            for (field, inner) in REFS {
                if let Some(Value::Object(reference)) = map.get_mut(*field) {
                    if let Some(name) = reference.get(*inner).and_then(Value::as_str) {
                        let name = prefixed(prefix, name)?;
                        reference.insert((*inner).into(), Value::String(name));
                    }
                }
            }
            for (key, child) in map.iter_mut() {
                if !FREE_MAPS.contains(&key.as_str()) && key != "metadata" {
                    rename_refs(child, prefix)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The checked documents of `yaml` as a JSON array, for `owner`'s sandbox `sandbox_dir`.
pub fn check_kube(yaml: &str, sandbox_dir: &Path, owner: &OwnerKey) -> Result<String, String> {
    let mut docs = documents(yaml)?;
    if docs.is_empty() {
        return Err("the file has no Kubernetes documents".into());
    }
    if docs.len() > MAX_DOCUMENTS {
        return Err(format!("too many documents: {} (at most {MAX_DOCUMENTS})", docs.len()));
    }
    let prefix = prefix(owner);
    let mut ports = 0;
    for (n, doc) in docs.iter_mut().enumerate() {
        let kind = doc.get("kind").and_then(Value::as_str).unwrap_or_default().to_string();
        if !KINDS.contains(&kind.as_str()) {
            return Err(format!("kind not allowed: {:?} (use {})", kind, KINDS.join(", ")));
        }
        walk(doc, &format!("{kind}#{n}."), &mut ports)?;
        rename_refs(doc, &prefix)?;
        let name = doc.pointer("/metadata/name").and_then(Value::as_str).ok_or_else(|| format!("{kind}#{n} has no metadata.name"))?;
        let name = prefixed(&prefix, name)?;
        doc["metadata"]["name"] = Value::String(name);
    }
    if ports > MAX_PORTS {
        return Err(format!("too many host ports: {ports} (at most {MAX_PORTS})"));
    }
    let checked = stack_check::check_kube(&Value::Array(docs), sandbox_dir)?;
    serde_json::to_string(&checked).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn owner() -> OwnerKey {
        OwnerKey::new("0123ABCDEF-chat", "box")
    }

    fn sandbox(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ducky-kube-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(root.join("work").join("data")).unwrap();
        root
    }

    fn pod(extra_spec: &str, extra_container: &str) -> String {
        format!(
            "apiVersion: v1\nkind: Pod\nmetadata:\n  name: web\nspec:\n{extra_spec}  containers:\n  - name: web\n    image: nginx\n{extra_container}    ports:\n    - containerPort: 80\n      hostPort: 8080\n"
        )
    }

    fn checked(yaml: &str, root: &Path) -> Result<Vec<Value>, String> {
        check_kube(yaml, root, &owner()).map(|json| serde_json::from_str::<Vec<Value>>(&json).unwrap())
    }

    #[test]
    fn kube_host_settings_are_refused_by_name() {
        let root = sandbox("host");
        assert!(checked(&pod("", ""), &root).is_ok());
        for (spec, said) in [
            ("  hostNetwork: true\n", "hostNetwork is not allowed"),
            ("  hostPID: true\n", "hostPID is not allowed"),
            ("  hostIPC: yes\n", "hostIPC is not allowed"),
            ("  HostNetwork: true\n", "write Pod#0.spec.HostNetwork as hostNetwork"),
        ] {
            let err = checked(&pod(spec, ""), &root).unwrap_err();
            assert!(err.starts_with(said), "{spec}: {err}");
        }
        assert!(checked(&pod("  hostNetwork: false\n", ""), &root).is_ok(), "false is allowed");
        for (container, said) in [
            ("    securityContext:\n      privileged: true\n", "privileged is not allowed"),
            ("    securityContext:\n      capabilities:\n        add: [SYS_ADMIN]\n", "added capabilities are not allowed"),
            ("    securityContext:\n      seccompProfile:\n        type: Unconfined\n", "an unconfined profile"),
            ("    securityContext:\n      procMount: Unmasked\n", "an unmasked /proc"),
        ] {
            let err = checked(&pod("", container), &root).unwrap_err();
            assert!(err.starts_with(said), "{container}: {err}");
        }
        let drop_only = "    securityContext:\n      capabilities:\n        drop: [ALL]\n";
        assert!(checked(&pod("", drop_only), &root).is_ok());
        let note = "apiVersion: v1\nkind: Pod\nmetadata:\n  name: x\n  annotations:\n    io.podman.annotations.privileged: \"true\"\nspec:\n  containers: []\n";
        assert!(checked(note, &root).unwrap_err().starts_with("annotation not allowed"));
        let nfs = pod("  volumes:\n  - name: n\n    nfs:\n      server: 10.0.0.1\n      path: /\n", "");
        assert!(checked(&nfs, &root).unwrap_err().starts_with("volume kind not allowed"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_host_path_must_stay_in_the_sandbox() {
        let root = sandbox("path");
        let data = root.join("work").join("data");
        let volume = |path: &str| pod(&format!("  volumes:\n  - name: d\n    hostPath:\n      path: '{path}'\n"), "");
        let docs = checked(&volume(&data.to_string_lossy()), &root).unwrap();
        let path = docs[0]["spec"]["volumes"][0]["hostPath"]["path"].as_str().unwrap().to_string();
        assert_eq!(Some(path.clone()), crate::sandbox::vm::paths::machine_path(&crate::sandbox::paths::norm(&data).to_string_lossy()));
        if cfg!(windows) {
            assert!(path.starts_with("/mnt/"), "{path}");
        }
        let outside = std::env::temp_dir().to_string_lossy().into_owned();
        // A folder beside the sandbox whose name starts with the sandbox's.
        let beside = format!("{}-2", root.to_string_lossy());
        std::fs::create_dir_all(&beside).unwrap();
        // A link inside the sandbox to a folder outside it.
        let link = root.join("work").join("escape");
        crate::sandbox::paths::tests::link_folder(Path::new(&beside), &link);
        // Three up from `work/data` leaves the sandbox (two up is the sandbox's own folder).
        let climbs = format!("{}/../../..", data.to_string_lossy());
        let through = format!("{}/../../../{}", data.to_string_lossy(), Path::new(&beside).file_name().unwrap().to_string_lossy());
        for away in ["/", "", outside.as_str(), beside.as_str(), climbs.as_str(), through.as_str(), &link.to_string_lossy()] {
            match checked(&volume(away), &root) {
                Err(said) => assert!(said.starts_with("hostPath outside the sandbox"), "{away}: {said}"),
                Ok(docs) => panic!("{away} was accepted: {}", docs[0]["spec"]["volumes"][0]),
            }
        }
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&beside);
        let miscased = pod("  volumes:\n  - name: d\n    HostPath:\n      path: /\n", "");
        assert!(checked(&miscased, &root).unwrap_err().starts_with("write "), "HostPath would skip the check");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_kube_host_port_is_bound_to_loopback() {
        let root = sandbox("port");
        let with_ip = pod("", "").replace("hostPort: 8080\n", "hostPort: 8080\n      hostIP: 0.0.0.0\n");
        for yaml in [pod("", ""), with_ip] {
            let docs = checked(&yaml, &root).unwrap();
            let port = &docs[0]["spec"]["containers"][0]["ports"][0];
            assert_eq!(port["hostIP"], "127.0.0.1");
            assert_eq!(port["hostPort"], 8080);
        }
        let many: String = (0..21).map(|n| format!("    - containerPort: {n}\n      hostPort: {}\n", 9000 + n)).collect();
        let yaml = pod("", "").replace("    ports:\n    - containerPort: 80\n      hostPort: 8080\n", &format!("    ports:\n{many}"));
        assert_eq!(checked(&yaml, &root).unwrap_err(), "too many host ports: 21 (at most 20)");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn names_get_the_chats_prefix() {
        let root = sandbox("names");
        let p = prefix(&owner());
        assert!(p.starts_with("ducky-0123") && p.ends_with('-') && p == p.to_lowercase(), "{p}");
        let yaml = "kind: ConfigMap\nmetadata:\n  name: conf\ndata:\n  name: keep-me\n---\n\
kind: Secret\nmetadata:\n  name: key\nstringData:\n  token: s3cret\n---\n\
kind: PersistentVolumeClaim\nmetadata:\n  name: orders\nspec:\n  accessModes: [ReadWriteOnce]\n---\n\
kind: Deployment\nmetadata:\n  name: api\nspec:\n  selector:\n    matchLabels:\n      app: api\n  template:\n    metadata:\n      labels:\n        app: api\n    spec:\n      containers:\n      - name: api\n        image: alpine\n        envFrom:\n        - configMapRef:\n            name: conf\n        env:\n        - name: TOKEN\n          valueFrom:\n            secretKeyRef:\n              name: key\n              key: token\n      volumes:\n      - name: db\n        persistentVolumeClaim:\n          claimName: orders\n      - name: k\n        secret:\n          secretName: key\n";
        let docs = checked(yaml, &root).unwrap();
        let names: Vec<&str> = docs.iter().map(|d| d["metadata"]["name"].as_str().unwrap()).collect();
        assert_eq!(names, [format!("{p}conf"), format!("{p}key"), format!("{p}orders"), format!("{p}api")]);
        assert_eq!(docs[0]["data"]["name"], "keep-me", "data is the person's, not a name");
        let spec = &docs[3]["spec"]["template"]["spec"];
        assert_eq!(spec["containers"][0]["envFrom"][0]["configMapRef"]["name"], format!("{p}conf"));
        assert_eq!(spec["containers"][0]["env"][0]["valueFrom"]["secretKeyRef"]["name"], format!("{p}key"));
        assert_eq!(spec["containers"][0]["name"], "api", "container names stay");
        assert_eq!(spec["volumes"][0]["persistentVolumeClaim"]["claimName"], format!("{p}orders"));
        assert_eq!(spec["volumes"][1]["secret"]["secretName"], format!("{p}key"));
        assert_eq!(docs[3]["spec"]["selector"]["matchLabels"]["app"], "api");
        assert!(checked("kind: Pod\nmetadata:\n  name: Web_1\nspec: {}\n", &root).unwrap_err().starts_with("not a usable name"));
        assert!(checked("kind: Pod\nspec: {}\n", &root).unwrap_err().contains("no metadata.name"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unknown_kind_is_refused() {
        let root = sandbox("kind");
        for kind in ["Service", "Ingress", "DaemonSet", "List", "pod"] {
            let yaml = format!("kind: {kind}\nmetadata:\n  name: x\n");
            assert!(checked(&yaml, &root).unwrap_err().starts_with("kind not allowed"), "{kind}");
        }
        assert!(checked("metadata:\n  name: x\n", &root).unwrap_err().starts_with("kind not allowed"));
        assert_eq!(checked("---\n", &root).unwrap_err(), "the file has no Kubernetes documents");
        let many = "kind: ConfigMap\nmetadata:\n  name: c\n---\n".repeat(21);
        assert!(checked(&many, &root).unwrap_err().starts_with("too many documents"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
