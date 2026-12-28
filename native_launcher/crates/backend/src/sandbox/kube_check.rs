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

use std::collections::BTreeSet;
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

/// Every image `node` makes the cluster fetch: of containers, the ones before them included, and
/// of image volumes, at any depth (a Deployment's or CronJob's template, a List's items).
fn add_images(node: &Value, out: &mut BTreeSet<String>) {
    match node {
        Value::Array(items) => items.iter().for_each(|item| add_images(item, out)),
        Value::Object(map) => {
            for list in ["containers", "initContainers", "ephemeralContainers"] {
                out.extend(map.get(list).and_then(Value::as_array).into_iter().flatten().filter_map(|container| container["image"].as_str()).map(String::from));
            }
            out.extend(map.get("volumes").and_then(Value::as_array).into_iter().flatten().filter_map(|volume| volume["image"]["reference"].as_str()).map(String::from));
            map.values().for_each(|child| add_images(child, out));
        }
        _ => {}
    }
}

/// The images in what `kubectl … -o json` printed: one JSON object after the other.
pub fn images_of_objects(printed: &str) -> Result<BTreeSet<String>, String> {
    let mut out = BTreeSet::new();
    for object in serde_json::Deserializer::from_str(printed).into_iter::<Value>() {
        add_images(&object.map_err(|error| format!("kubectl's answer could not be read: {error}"))?, &mut out);
    }
    Ok(out)
}

/// Kinds whose deletion destroys kept data; a namespace takes the claims in it along.
const KEPT_KINDS: [&str; 3] = ["PersistentVolumeClaim", "PersistentVolume", "Namespace"];

/// What `kubectl … -o json` printed: one JSON object after the other.
pub fn objects(printed: &str) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    for object in serde_json::Deserializer::from_str(printed).into_iter::<Value>() {
        out.push(object.map_err(|error| format!("kubectl's answer could not be read: {error}"))?);
    }
    Ok(out)
}

/// What in `objects` would make Kubernetes itself delete kept data later, each with its line: a
/// StatefulSet that takes its claims along, and kept data that goes with the object it belongs to.
pub fn deletes_later(mut objects: Vec<Value>) -> Vec<String> {
    let mut out = Vec::new();
    objects.reverse();
    while let Some(mut object) = objects.pop() {
        let kind = object["kind"].as_str().unwrap_or_default().to_string();
        if let (true, Some(Value::Array(items))) = (kind.ends_with("List"), object.get_mut("items")) {
            objects.extend(std::mem::take(items).into_iter().rev());
            continue;
        }
        let name = object["metadata"]["name"].as_str().unwrap_or_default();
        if kind == "StatefulSet" {
            for when in ["whenDeleted", "whenScaled"] {
                if object["spec"]["persistentVolumeClaimRetentionPolicy"][when] == "Delete" {
                    out.push(format!("{kind} {name}: persistentVolumeClaimRetentionPolicy.{when}: Delete"));
                }
            }
        } else if KEPT_KINDS.contains(&kind.as_str()) && object["metadata"]["ownerReferences"].as_array().is_some_and(|owners| !owners.is_empty()) {
            out.push(format!("{kind} {name}: metadata.ownerReferences"));
        }
    }
    out
}

/// The objects `kubectl … -o json` printed that a delete may take, and the names of those it has
/// to leave (`PersistentVolumeClaim shop/data`).
pub fn without_kept(printed: &str) -> Result<(Vec<Value>, Vec<String>), String> {
    let (mut goes, mut kept) = (Vec::new(), Vec::new());
    let mut waiting = objects(printed)?;
    waiting.reverse();
    while let Some(mut object) = waiting.pop() {
        let kind = object["kind"].as_str().unwrap_or_default().to_string();
        if let (true, Some(Value::Array(items))) = (kind.ends_with("List"), object.get_mut("items")) {
            waiting.extend(std::mem::take(items).into_iter().rev());
        } else if KEPT_KINDS.contains(&kind.as_str()) {
            let name = object["metadata"]["name"].as_str().unwrap_or_default();
            kept.push(object["metadata"]["namespace"].as_str().map_or_else(|| format!("{kind} {name}"), |space| format!("{kind} {space}/{name}")));
        } else {
            goes.push(object);
        }
    }
    Ok((goes, kept))
}

/// The kept data a chart's manifest names (`PersistentVolumeClaim shop/data`); an object without a
/// namespace is in the release's own, `space`. `spare` leaves out what the chart tells helm to
/// keep on an uninstall.
pub fn kept_in_manifest(text: &str, space: &str, spare: bool) -> Result<BTreeSet<String>, String> {
    let mut out = BTreeSet::new();
    let mut waiting = documents(text)?;
    while let Some(mut object) = waiting.pop() {
        let kind = object["kind"].as_str().unwrap_or_default().to_string();
        if let (true, Some(Value::Array(items))) = (kind.ends_with("List"), object.get_mut("items")) {
            waiting.append(items);
        } else if KEPT_KINDS.contains(&kind.as_str()) && !(spare && object["metadata"]["annotations"]["helm.sh/resource-policy"] == "keep") {
            let name = object["metadata"]["name"].as_str().unwrap_or_default();
            out.insert(if kind == "PersistentVolumeClaim" { format!("{kind} {}/{name}", object["metadata"]["namespace"].as_str().unwrap_or(space)) } else { format!("{kind} {name}") });
        }
    }
    Ok(out)
}

/// The kept data among a chart's hooks that run on one of `events`: helm deletes a hook's object
/// before it makes it again.
pub fn kept_in_hooks(text: &str, space: &str, events: &[&str]) -> Result<BTreeSet<String>, String> {
    let mut out = BTreeSet::new();
    for doc in documents(text)? {
        let on = doc["metadata"]["annotations"]["helm.sh/hook"].as_str().unwrap_or_default();
        if on.split(',').any(|event| events.contains(&event.trim())) {
            out.extend(kept_in_manifest(&doc.to_string(), space, false)?);
        }
    }
    Ok(out)
}

/// What `helm install|upgrade -o json` of a dry run says would be there afterwards.
pub struct NextRelease {
    pub name: String,
    pub space: String,
    /// The kept data it still holds.
    pub kept: BTreeSet<String>,
    /// The kept data its upgrade hooks would delete and make again.
    pub remade: BTreeSet<String>,
    /// The same of its install hooks: what has such a name already is deleted first.
    pub made: BTreeSet<String>,
    /// [`deletes_later`] of the manifest and the hooks.
    pub later: Vec<String>,
}

/// `printed` without the two lines helm writes before the JSON when it pulls an `oci://` chart:
/// `Pulled: <ref>` and `Digest: sha256:<64 hex digits>`. Only both together, once, at the very
/// start; anything else stays and is refused as unreadable.
fn after_oci_notice(printed: &str) -> &str {
    let past = || {
        let (pulled, rest) = printed.strip_prefix("Pulled: ")?.split_once('\n')?;
        let (digest, rest) = rest.strip_prefix("Digest: sha256:")?.split_once('\n')?;
        let known = !pulled.is_empty() && !pulled.contains(char::is_whitespace) && digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit());
        known.then_some(rest)
    };
    past().unwrap_or(printed)
}

pub fn next_release(printed: &str) -> Result<NextRelease, String> {
    let release: Value = serde_json::from_str(after_oci_notice(printed)).map_err(|error| format!("helm's answer could not be read: {error}"))?;
    let text = |key: &str| release[key].as_str().map(String::from).ok_or_else(|| format!("helm's answer holds no {key}"));
    let (name, space) = (text("name")?, text("namespace")?);
    let manifest = text("manifest")?;
    let (mut remade, mut made, mut later) = (BTreeSet::new(), BTreeSet::new(), deletes_later(documents(&manifest)?));
    for hook in release["hooks"].as_array().into_iter().flatten() {
        let hook = hook["manifest"].as_str().unwrap_or_default();
        remade.extend(kept_in_hooks(hook, &space, &["pre-upgrade", "post-upgrade"])?);
        made.extend(kept_in_hooks(hook, &space, &["pre-install", "post-install"])?);
        later.extend(deletes_later(documents(hook)?));
    }
    Ok(NextRelease { kept: kept_in_manifest(&manifest, &space, false)?, remade, made, later, name, space })
}

/// The images in what `helm install|upgrade -o json` printed: the release's manifest and its
/// hooks, without those that only run for `helm test`.
pub fn images_of_release(printed: &str) -> Result<BTreeSet<String>, String> {
    let release: Value = serde_json::from_str(after_oci_notice(printed)).map_err(|error| format!("helm's answer could not be read: {error}"))?;
    let manifest = release["manifest"].as_str().ok_or("helm's answer holds no manifest")?;
    let only_tests = |hook: &Value| hook["events"].as_array().is_some_and(|events| !events.is_empty() && events.iter().all(|event| event.as_str().is_some_and(|event| event.starts_with("test"))));
    let hooks = release["hooks"].as_array().into_iter().flatten().filter(|hook| !only_tests(hook)).filter_map(|hook| hook["manifest"].as_str());
    let mut out = BTreeSet::new();
    for text in std::iter::once(manifest).chain(hooks) {
        documents(text)?.iter().for_each(|doc| add_images(doc, &mut out));
    }
    Ok(out)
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
    fn every_image_a_cluster_would_fetch_is_found() {
        let found = |printed: &str| images_of_objects(printed).unwrap().into_iter().collect::<Vec<_>>();
        let deployment = r#"{"kind": "Deployment", "spec": {"template": {"spec": {"initContainers": [{"image": "busybox"}], "containers": [{"image": "nginx:1.27"}, {"image": "nginx:1.27"}], "volumes": [{"image": {"reference": "ghcr.io/org/model:1"}}, {"emptyDir": {}}]}}}}"#;
        let cron = r#"{"kind": "CronJob", "spec": {"jobTemplate": {"spec": {"template": {"spec": {"containers": [{"image": "alpine"}]}}}}}}"#;
        // kubectl prints one object after the other, without a comma or a list around them.
        assert_eq!(found(&format!("{deployment}\n{cron}\n")), ["alpine", "busybox", "ghcr.io/org/model:1", "nginx:1.27"]);
        assert_eq!(found(&format!(r#"{{"kind": "List", "items": [{cron}]}}"#)), ["alpine"]);
        assert!(found(r#"{"kind": "ConfigMap", "data": {"image": "nginx"}}"#).is_empty() && found("").is_empty());
        assert!(images_of_objects("deployment.apps/web created").is_err(), "unread is never none");
        assert!(images_of_release("{}").is_err() && images_of_release("NAME: web").is_err());
    }

    #[test]
    fn kept_data_is_told_from_what_may_go() {
        let claim = r#"{"kind": "PersistentVolumeClaim", "metadata": {"name": "data", "namespace": "shop"}}"#;
        let (goes, kept) = without_kept(&format!(r#"{{"kind": "Deployment", "metadata": {{"name": "web"}}}} {{"kind": "List", "items": [{claim}, {{"kind": "Service"}}]}} {{"kind": "Namespace", "metadata": {{"name": "shop"}}}}"#)).unwrap();
        assert_eq!(goes.iter().map(|object| object["kind"].as_str().unwrap()).collect::<Vec<_>>(), ["Deployment", "Service"]);
        assert_eq!(kept, ["PersistentVolumeClaim shop/data", "Namespace shop"]);
        assert!(without_kept("service/web created").is_err());
    }

    #[test]
    fn what_kubernetes_would_delete_later_is_named_with_its_line() {
        let set = |policy: &str| format!(r#"{{"kind": "StatefulSet", "metadata": {{"name": "db"}}, "spec": {{"replicas": 1{policy}}}}}"#);
        let policy = |deleted: &str, scaled: &str| set(&format!(r#", "persistentVolumeClaimRetentionPolicy": {{"whenDeleted": "{deleted}", "whenScaled": "{scaled}"}}"#));
        let claim = |owners: &str| format!(r#"{{"kind": "PersistentVolumeClaim", "metadata": {{"name": "data", "ownerReferences": {owners}}}}}"#);
        let owner = r#"[{"kind": "ConfigMap", "name": "boss"}]"#;
        let found = |printed: &str| deletes_later(objects(printed).unwrap());
        assert_eq!(found(&policy("Delete", "Retain")), ["StatefulSet db: persistentVolumeClaimRetentionPolicy.whenDeleted: Delete"]);
        assert_eq!(found(&policy("Retain", "Delete")), ["StatefulSet db: persistentVolumeClaimRetentionPolicy.whenScaled: Delete"]);
        assert_eq!(found(&format!(r#"{{"kind": "List", "items": [{}, {}]}}"#, claim(owner), policy("Delete", "Delete"))).len(), 3);
        assert_eq!(found(&claim(owner)), ["PersistentVolumeClaim data: metadata.ownerReferences"]);
        for fine in [set(""), policy("Retain", "Retain"), claim("[]"), claim("null"), format!(r#"{{"kind": "Pod", "metadata": {{"name": "web", "ownerReferences": {owner}}}}}"#), String::new()] {
            assert!(found(&fine).is_empty(), "{fine}");
        }
        assert!(objects("statefulset.apps/db created").is_err(), "unread is never none");
    }

    #[test]
    fn a_charts_kept_data_is_found() {
        let claim = "kind: PersistentVolumeClaim\nmetadata:\n  name: data\n";
        let text = format!("# Source: web\nkind: Deployment\nmetadata:\n  name: web\n---\n{claim}---\nkind: List\nitems:\n- kind: Namespace\n  metadata:\n    name: shop\n");
        let found = |text: &str, spare| kept_in_manifest(text, "web", spare).unwrap().into_iter().collect::<Vec<_>>();
        assert_eq!(found(&text, false), ["Namespace shop", "PersistentVolumeClaim web/data"]);
        assert_eq!(found(&format!("{claim}  namespace: web\n"), false), ["PersistentVolumeClaim web/data"], "written out or not, it is the same one");
        let spared = format!("{claim}  annotations:\n    helm.sh/resource-policy: keep\n");
        assert!(found(&spared, true).is_empty() && found(&spared, false).len() == 1);
        let hook = format!("{claim}  annotations:\n    helm.sh/hook: pre-install, pre-upgrade\n");
        assert_eq!(kept_in_hooks(&hook, "web", &["pre-upgrade"]).unwrap().len(), 1);
        assert!(kept_in_hooks(&hook, "web", &["pre-delete"]).unwrap().is_empty());
        assert!(next_release("{}").is_err() && next_release("NAME: web").is_err(), "unread is never none");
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

    /// Helm 4.3.3's real stdout prefix for an `oci://` pull, captured live from
    /// `helm install x oci://ghcr.io/stefanprodan/charts/podinfo --dry-run=client -o json`.
    const OCI_NOTICE: &str = "Pulled: ghcr.io/stefanprodan/charts/podinfo:7.1.0\nDigest: sha256:e8484a4d948b3136f3fdc51dedb2de76cd8dfa6d76b72d24d8bb13fa2722317c\n";

    #[test]
    fn helms_oci_pull_notice_is_read_past_for_install_and_upgrade() {
        // install and upgrade both pull the chart first, so both carry the notice before the JSON.
        let release = r#"{"name": "pi6", "namespace": "default", "manifest": "kind: Deployment\nmetadata:\n  name: pi6\n", "hooks": []}"#;
        let printed = format!("{OCI_NOTICE}{release}");
        let next = next_release(&printed).expect("the oci notice is read past");
        assert_eq!((next.name.as_str(), next.space.as_str()), ("pi6", "default"));
        assert!(images_of_release(&printed).is_ok(), "the image check reads past it too");
        // A clean release (no oci pull, no notice) is untouched.
        assert_eq!(next_release(release).unwrap().name, "pi6");
    }

    #[test]
    fn only_the_known_oci_notice_lines_are_skipped() {
        let release = r#"{"name": "web", "namespace": "default", "manifest": ""}"#;
        // Any other leading text stays unreadable.
        assert!(next_release(&format!("Saving 1 charts\n{release}")).is_err());
        // The notice without its newline is not a whole line to skip: refused.
        assert!(next_release("Pulled: ghcr.io/x").is_err());
        // A second release after the first is not one JSON value: refused.
        assert!(next_release(&format!("{OCI_NOTICE}{release}{release}")).is_err());
        // One line alone, the wrong order, a digest that is none, or the notice twice: refused.
        let (pulled, digest) = OCI_NOTICE.split_once('\n').unwrap();
        for start in [format!("{pulled}\n"), digest.to_string(), format!("{digest}{pulled}\n"), format!("{pulled}\nDigest: sha256:abc\n"), format!("{OCI_NOTICE}{OCI_NOTICE}"), format!("{OCI_NOTICE}hello\n"), format!("hello\n{OCI_NOTICE}")] {
            assert!(next_release(&format!("{start}{release}")).is_err(), "{start}");
            assert!(images_of_release(&format!("{start}{release}")).is_err(), "{start}");
        }
        // Text after the JSON too, also when it is the notice again.
        assert!(next_release(&format!("{OCI_NOTICE}{release}\nhello")).is_err());
        assert!(next_release(&format!("{OCI_NOTICE}{release}{OCI_NOTICE}{release}")).is_err());
        // A cut-off JSON: refused.
        assert!(next_release(&format!("{OCI_NOTICE}{}", &release[..release.len() - 5])).is_err());
        // A chart whose own manifest text imitates the two lines does not throw the parser off.
        let sneaky = r#"{"name": "web", "namespace": "default", "manifest": "Pulled: x\nDigest: sha256:y\nkind: Service\n"}"#;
        assert_eq!(next_release(&format!("{OCI_NOTICE}{sneaky}")).unwrap().name, "web");
    }
}
