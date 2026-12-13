//! Checks a resolved compose model (`docker-compose config --format json`) or a
//! Kubernetes document before anything runs, and returns the checked copy: the copy
//! that runs. Host folders in it are written the way the Linux machine sees them
//! (S7.12); the 'stays inside the sandbox' test runs first, on the real path with
//! links resolved, never on the translated text.
// ponytail: paths only so far; the key allowlist and port/restart rules are S7.4.

use std::path::Path;

use serde_json::Value;

use super::paths::norm;
use super::vm::paths::machine_path;

/// The real path of `raw` (a relative one from `root`), links resolved, if it stays in `root`.
fn inside(raw: &str, root: &Path, what: &str) -> Result<String, String> {
    let given = Path::new(raw);
    let full = if given.is_absolute() { given.to_path_buf() } else { root.join(given) };
    let real = norm(&full);
    if raw.is_empty() || !real.starts_with(norm(root)) {
        return Err(format!("{what} outside the sandbox: {raw}"));
    }
    Ok(real.to_string_lossy().into_owned())
}

/// Checked first, then written as the Linux machine sees it.
fn guest(raw: &str, root: &Path, what: &str) -> Result<String, String> {
    let real = inside(raw, root, what)?;
    machine_path(&real).ok_or_else(|| format!("{what} has no path in the Linux machine: {raw}"))
}

pub fn check_compose(model: &Value, root: &Path) -> Result<Value, String> {
    let mut out = model.clone();
    if let Some(services) = out.get_mut("services").and_then(Value::as_object_mut) {
        for (name, service) in services.iter_mut() {
            // The compose program reads the build context on the PC: checked, kept a host path.
            if let Some(context) = service.pointer("/build/context").and_then(Value::as_str) {
                inside(context, root, "build context")?;
            }
            let Some(volumes) = service.get_mut("volumes").and_then(Value::as_array_mut) else { continue };
            for volume in volumes {
                // `config --format json` writes every volume long-form; a short string skips this check.
                if !volume.is_object() {
                    return Err(format!("volume of {name} must be long-form: {volume}"));
                }
                if volume.get("type").and_then(Value::as_str) != Some("bind") {
                    continue;
                }
                let source = volume.get("source").and_then(Value::as_str).unwrap_or_default().to_string();
                volume["source"] = Value::String(guest(&source, root, "volume")?);
            }
        }
    }
    for (top, what) in [("secrets", "secret"), ("configs", "config")] {
        let Some(items) = out.get_mut(top).and_then(Value::as_object_mut) else { continue };
        for item in items.values_mut() {
            if let Some(file) = item.get("file").and_then(Value::as_str).map(str::to_string) {
                item["file"] = Value::String(guest(&file, root, what)?);
            }
        }
    }
    Ok(out)
}

/// Every `hostPath.path` in a Kubernetes document (or a list of them), checked and translated.
pub fn check_kube(doc: &Value, root: &Path) -> Result<Value, String> {
    fn walk(node: &mut Value, root: &Path) -> Result<(), String> {
        match node {
            Value::Object(map) => {
                if let Some(Value::Object(host)) = map.get_mut("hostPath") {
                    let path = host.get("path").and_then(Value::as_str).unwrap_or_default().to_string();
                    host.insert("path".into(), Value::String(guest(&path, root, "hostPath")?));
                }
                for (key, child) in map.iter_mut() {
                    if key != "hostPath" {
                        walk(child, root)?;
                    }
                }
            }
            Value::Array(items) => {
                for child in items {
                    walk(child, root)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    let mut out = doc.clone();
    walk(&mut out, root)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn sandbox(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ducky-stack-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(root.join("work").join("data")).unwrap();
        root
    }

    fn expect(path: &Path) -> String {
        machine_path(&norm(path).to_string_lossy()).unwrap()
    }

    #[test]
    fn a_checked_compose_bind_is_a_machine_path() {
        let root = sandbox("bind");
        let data = root.join("work").join("data");
        let model = json!({
            "services": {"web": {"image": "nginx", "volumes": [
                {"type": "bind", "source": data.to_string_lossy(), "target": "/data"},
                {"type": "volume", "source": "orders", "target": "/db"}]}},
            "secrets": {"key": {"file": root.join("work").join("key.txt").to_string_lossy()}},
            "configs": {"conf": {"file": root.join("work").join("app.conf").to_string_lossy()}},
        });
        let checked = check_compose(&model, &root).unwrap();
        assert_eq!(checked["services"]["web"]["volumes"][0]["source"], expect(&data));
        assert_eq!(checked["services"]["web"]["volumes"][1]["source"], "orders", "named volumes untouched");
        assert_eq!(checked["secrets"]["key"]["file"], expect(&root.join("work").join("key.txt")));
        assert_eq!(checked["configs"]["conf"]["file"], expect(&root.join("work").join("app.conf")));
        if cfg!(windows) {
            assert!(checked["services"]["web"]["volumes"][0]["source"].as_str().unwrap().starts_with("/mnt/"));
        }
        let outside = json!({"services": {"web": {"volumes": [{"type": "bind", "source": std::env::temp_dir().to_string_lossy(), "target": "/x"}]}}});
        assert!(check_compose(&outside, &root).unwrap_err().starts_with("volume outside the sandbox"));
        let short = json!({"services": {"web": {"volumes": ["/etc:/etc"]}}});
        assert!(check_compose(&short, &root).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_build_context_stays_a_host_path() {
        let root = sandbox("build");
        let context = root.join("work").to_string_lossy().into_owned();
        let model = json!({"services": {"api": {"build": {"context": context, "dockerfile": "Dockerfile"}}}});
        let checked = check_compose(&model, &root).unwrap();
        assert_eq!(checked["services"]["api"]["build"]["context"], context);
        let away = json!({"services": {"api": {"build": {"context": format!("{context}/../..")}}}});
        assert!(check_compose(&away, &root).unwrap_err().starts_with("build context outside the sandbox"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_kube_host_path_is_a_machine_path() {
        let root = sandbox("kube");
        let data = root.join("work").join("data");
        let doc = json!([{"kind": "Pod", "spec": {"volumes": [
            {"name": "d", "hostPath": {"path": data.to_string_lossy(), "type": "Directory"}},
            {"name": "e", "emptyDir": {}}]}}]);
        let checked = check_kube(&doc, &root).unwrap();
        assert_eq!(checked[0]["spec"]["volumes"][0]["hostPath"]["path"], expect(&data));
        assert_eq!(checked[0]["spec"]["volumes"][0]["hostPath"]["type"], "Directory");
        let bad = json!({"spec": {"volumes": [{"hostPath": {"path": "/"}}]}});
        assert!(check_kube(&bad, &root).unwrap_err().starts_with("hostPath outside the sandbox"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_inside_check_runs_before_translation() {
        // A link inside the sandbox whose text looks inside but whose real folder is not.
        let root = sandbox("link");
        let away = std::env::temp_dir().join(format!("ducky-stack-away-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&away).unwrap();
        let link = root.join("work").join("escape");
        crate::sandbox::paths::tests::link_folder(&away, &link);
        let model = json!({"services": {"web": {"volumes": [{"type": "bind", "source": link.to_string_lossy(), "target": "/x"}]}}});
        assert!(check_compose(&model, &root).unwrap_err().starts_with("volume outside the sandbox"));
        let doc = json!({"spec": {"volumes": [{"hostPath": {"path": link.to_string_lossy()}}]}});
        assert!(check_kube(&doc, &root).is_err());
        // An already-translated text is read as a host path, never trusted as checked.
        let guest_text = json!({"spec": {"volumes": [{"hostPath": {"path": "/mnt/c/Windows"}}]}});
        if cfg!(unix) {
            assert!(check_kube(&guest_text, &root).is_err());
        }
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&away);
    }
}
