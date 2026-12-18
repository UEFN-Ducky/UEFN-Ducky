//! Checks a resolved compose model (`docker-compose config --format json`) or a
//! Kubernetes document before anything runs, and returns the checked copy: the copy
//! that runs. Compose keys come from a safe list (S7.4); anything else, nested options
//! included, is refused by name. Host folders in it are written the way the Linux
//! machine sees them (S7.12); the 'stays inside the sandbox' test runs first, on the
//! real path with links resolved, never on the translated text.

use std::path::Path;

use serde_json::{Map, Value};

use super::paths::norm;
use super::vm::paths::machine_path;

const TOP: &[&str] = &["services", "volumes", "networks", "secrets", "configs", "name"];
const SERVICE: &[&str] = &[
    "image", "build", "command", "entrypoint", "environment", "ports", "volumes", "depends_on", "healthcheck",
    "working_dir", "user", "restart", "networks", "labels", "expose", "tmpfs", "init", "tty", "stdin_open",
    "stop_signal", "stop_grace_period", "hostname", "mem_limit", "cpus", "platform", "pull_policy", "profiles",
];
const BUILD: &[&str] = &["context", "dockerfile", "args", "target"];
const MOUNT: &[&str] = &["type", "source", "target", "read_only", "bind", "volume", "tmpfs"];
const MOUNT_BIND: &[&str] = &["create_host_path"];
const MOUNT_VOLUME: &[&str] = &["nocopy"];
const MOUNT_TMPFS: &[&str] = &["size"];
const PORT: &[&str] = &["mode", "target", "published", "protocol", "host_ip", "name", "app_protocol"];
const HEALTH: &[&str] = &["test", "interval", "timeout", "retries", "start_period", "start_interval", "disable"];
const DEPENDS: &[&str] = &["condition", "required", "restart"];
const SERVICE_NETWORK: &[&str] = &["aliases"];
const VOLUME_DEF: &[&str] = &["name", "labels"];
/// `ipam` only as the resolver writes it by itself, empty ([`empty_ipam`]).
const NETWORK_DEF: &[&str] = &["name", "labels", "internal", "external", "ipam"];
const FILE_DEF: &[&str] = &["name", "file"];
/// Label prefixes the engines and Ducky own.
const RESERVED_LABELS: &[&str] = &["com.docker.", "io.podman.", "io.containers.", "io.kubernetes.", "ducky."];
const MAX_SERVICES: usize = 12;
const MAX_PORTS: usize = 20;
/// Shared networks are `ducky-net-<name>` (S7.7).
const SHARED_NETWORK_PREFIX: &str = "ducky-net-";

fn keys(value: &Value, allowed: &[&str], at: &str) -> Result<(), String> {
    for key in value.as_object().map(Map::keys).into_iter().flatten() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("compose key not allowed: {at}{key}"));
        }
    }
    Ok(())
}

/// An object, or nothing (`null` / absent); a short form would skip the nested checks.
fn object_or_none(value: Option<&Value>, at: &str) -> Result<(), String> {
    match value {
        None | Some(Value::Null) | Some(Value::Object(_)) => Ok(()),
        Some(other) => Err(format!("{at} must be long-form: {other}")),
    }
}

fn labels(value: Option<&Value>, at: &str) -> Result<(), String> {
    let names: Vec<String> = match value {
        Some(Value::Object(map)) => map.keys().cloned().collect(),
        Some(Value::Array(items)) => items.iter().map(|i| i.as_str().unwrap_or_default().split('=').next().unwrap_or_default().to_string()).collect(),
        _ => Vec::new(),
    };
    match names.iter().find(|n| RESERVED_LABELS.iter().any(|p| n.starts_with(p))) {
        Some(name) => Err(format!("reserved label not allowed: {at}{name}")),
        None => Ok(()),
    }
}

/// `docker-compose config` (2.40.3) writes `"ipam": {}` into every network it defines, the
/// default one included, for a file that says nothing about addresses. Exactly that passes.
/// Anything inside it (a driver, a subnet, a gateway, options) was written by the person and
/// is refused by name: Ducky's networks get their addresses from the engine.
fn empty_ipam(def: &Value, at: &str) -> Result<(), String> {
    object_or_none(def.get("ipam"), &format!("{at}ipam"))?;
    keys(def.get("ipam").unwrap_or(&Value::Null), &[], &format!("{at}ipam."))
}

/// Only Ducky assigns physical names: a `name` is allowed only as compose's own default.
fn default_name(def: &Value, project: &str, key: &str, at: &str) -> Result<(), String> {
    match def.get("name").and_then(Value::as_str) {
        Some(name) if name != format!("{project}_{key}") => Err(format!("custom name not allowed: {at}{name}")),
        _ => Ok(()),
    }
}

#[cfg(unix)]
fn special(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(path).map(|m| {
        let t = m.file_type();
        t.is_socket() || t.is_fifo() || t.is_block_device() || t.is_char_device()
    }).unwrap_or(false)
}

// ponytail: Windows pipes are `\\.\pipe\…`, which the inside check already refuses.
#[cfg(not(unix))]
fn special(_path: &Path) -> bool {
    false
}

/// The real path of `raw` (a relative one from `root`), links resolved, if it stays in `root`
/// and is no socket, pipe or device.
fn inside(raw: &str, root: &Path, what: &str) -> Result<String, String> {
    let given = Path::new(raw);
    let full = if given.is_absolute() { given.to_path_buf() } else { root.join(given) };
    let real = norm(&full);
    if raw.is_empty() || !real.starts_with(norm(root)) {
        return Err(format!("{what} outside the sandbox: {raw}"));
    }
    if special(&real) {
        return Err(format!("{what} is a socket, pipe or device: {raw}"));
    }
    Ok(real.to_string_lossy().into_owned())
}

/// Checked first, then written as the Linux machine sees it.
fn guest(raw: &str, root: &Path, what: &str) -> Result<String, String> {
    let real = inside(raw, root, what)?;
    machine_path(&real).ok_or_else(|| format!("{what} has no path in the Linux machine: {raw}"))
}

/// The checked copy of a resolved compose model. `joined` holds the shared network names
/// (without `ducky-net-`) whose membership the caller verified for this owner (S7.7).
pub fn check_compose(model: &Value, root: &Path, joined: &[String]) -> Result<Value, String> {
    keys(model, TOP, "")?;
    let mut out = model.clone();
    let project = out.get("name").and_then(Value::as_str).unwrap_or_default().to_string();

    for (key, def) in out.get("volumes").and_then(Value::as_object).into_iter().flatten() {
        let at = format!("volumes.{key}.");
        if def.get("external").is_some_and(|e| e != false) {
            return Err(format!("external volume not allowed: {key}"));
        }
        object_or_none(Some(def), &at)?;
        keys(def, VOLUME_DEF, &at)?;
        labels(def.get("labels"), &at)?;
        default_name(def, &project, key, &at)?;
    }
    for (key, def) in out.get("networks").and_then(Value::as_object).into_iter().flatten() {
        let at = format!("networks.{key}.");
        object_or_none(Some(def), &at)?;
        keys(def, NETWORK_DEF, &at)?;
        empty_ipam(def, &at)?;
        labels(def.get("labels"), &at)?;
        if def.get("external").is_some_and(|e| e != false) {
            // A recorded membership, matched exactly: a prefix is not enough.
            let name = def.get("name").and_then(Value::as_str).unwrap_or(key);
            let ok = name.strip_prefix(SHARED_NETWORK_PREFIX).is_some_and(|n| joined.iter().any(|j| j == n));
            if !ok {
                return Err(format!("network not joined: {name}"));
            }
        } else {
            default_name(def, &project, key, &at)?;
        }
    }
    for (top, what) in [("secrets", "secret"), ("configs", "config")] {
        let Some(items) = out.get_mut(top).and_then(Value::as_object_mut) else { continue };
        for (key, item) in items.iter_mut() {
            let at = format!("{top}.{key}.");
            object_or_none(Some(&*item), &at)?;
            keys(item, FILE_DEF, &at)?;
            default_name(item, &project, key, &at)?;
            if let Some(file) = item.get("file").and_then(Value::as_str).map(str::to_string) {
                item["file"] = Value::String(guest(&file, root, what)?);
            }
        }
    }

    let Some(services) = out.get_mut("services").and_then(Value::as_object_mut) else { return Ok(out) };
    if services.len() > MAX_SERVICES {
        return Err(format!("too many services: {} (at most {MAX_SERVICES})", services.len()));
    }
    let mut ports = 0;
    for (name, service) in services.iter_mut() {
        keys(service, SERVICE, "")?;
        labels(service.get("labels"), &format!("services.{name}.labels."))?;
        if let Some(restart) = service.get("restart").and_then(Value::as_str) {
            if restart != "no" && !restart.starts_with("on-failure") {
                return Err(format!("restart policy not allowed: {restart} (use no or on-failure)"));
            }
        }
        object_or_none(service.get("build"), "build")?;
        if let Some(build) = service.get("build").filter(|b| b.is_object()) {
            keys(build, BUILD, "build.")?;
            // The compose program reads the build context on the PC: checked, kept a host path.
            let context = build.get("context").and_then(Value::as_str).unwrap_or(".");
            let context = inside(context, root, "build context")?;
            if let Some(file) = build.get("dockerfile").and_then(Value::as_str) {
                inside(&Path::new(&context).join(file).to_string_lossy(), root, "dockerfile")?;
            }
        }
        object_or_none(service.get("healthcheck"), "healthcheck")?;
        if let Some(health) = service.get("healthcheck") {
            keys(health, HEALTH, "healthcheck.")?;
        }
        if let Some(Value::Object(deps)) = service.get("depends_on") {
            for dep in deps.values() {
                keys(dep, DEPENDS, "depends_on.")?;
            }
        }
        if let Some(Value::Object(nets)) = service.get("networks") {
            for net in nets.values() {
                keys(net, SERVICE_NETWORK, "networks.")?;
            }
        }
        if let Some(list) = service.get_mut("ports").and_then(Value::as_array_mut) {
            for port in list {
                object_or_none(Some(&*port), "ports")?;
                keys(port, PORT, "ports.")?;
                // Every entry publishes (a bare target gets a random port): all on loopback only.
                port["host_ip"] = Value::String("127.0.0.1".into());
                ports += 1;
            }
        }
        if ports > MAX_PORTS {
            return Err(format!("too many published ports: {ports} (at most {MAX_PORTS})"));
        }
        let Some(volumes) = service.get_mut("volumes").and_then(Value::as_array_mut) else { continue };
        for volume in volumes {
            // `config --format json` writes every volume long-form; a short string skips this check.
            if !volume.is_object() {
                return Err(format!("volume of {name} must be long-form: {volume}"));
            }
            keys(volume, MOUNT, "volumes.")?;
            for (sub, allowed) in [("bind", MOUNT_BIND), ("volume", MOUNT_VOLUME), ("tmpfs", MOUNT_TMPFS)] {
                if let Some(options) = volume.get(sub) {
                    keys(options, allowed, &format!("volumes.{sub}."))?;
                }
            }
            match volume.get("type").and_then(Value::as_str) {
                Some("bind") => {
                    let source = volume.get("source").and_then(Value::as_str).unwrap_or_default().to_string();
                    volume["source"] = Value::String(guest(&source, root, "volume")?);
                }
                Some("volume") | Some("tmpfs") => {}
                other => return Err(format!("volume type not allowed: {}", other.unwrap_or("none"))),
            }
        }
    }
    Ok(out)
}

/// The real host path of every bind in a resolved (unchecked) compose model, each checked by
/// [`inside`]: what the confirming call checks again with [`still_inside`].
pub fn host_binds(model: &Value, root: &Path) -> Result<Vec<String>, String> {
    let services = model.get("services").and_then(Value::as_object).into_iter().flatten();
    let volumes = services.flat_map(|(_, service)| service.get("volumes").and_then(Value::as_array).into_iter().flatten());
    volumes
        .filter(|volume| volume.get("type").and_then(Value::as_str) == Some("bind"))
        .map(|volume| inside(volume.get("source").and_then(Value::as_str).unwrap_or_default(), root, "volume"))
        .collect()
}

/// The paths [`host_binds`] gave at the check, read again now: a link made there since (a
/// junction or symlink that leaves `root`) is refused, so it is never mounted.
pub fn still_inside(paths: &[String], root: &Path) -> Result<(), String> {
    paths.iter().try_for_each(|path| inside(path, root, "volume").map(drop))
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
        let checked = check_compose(&model, &root, &[]).unwrap();
        assert_eq!(checked["services"]["web"]["volumes"][0]["source"], expect(&data));
        assert_eq!(checked["services"]["web"]["volumes"][1]["source"], "orders", "named volumes untouched");
        assert_eq!(checked["secrets"]["key"]["file"], expect(&root.join("work").join("key.txt")));
        assert_eq!(checked["configs"]["conf"]["file"], expect(&root.join("work").join("app.conf")));
        if cfg!(windows) {
            assert!(checked["services"]["web"]["volumes"][0]["source"].as_str().unwrap().starts_with("/mnt/"));
        }
        let outside = json!({"services": {"web": {"volumes": [{"type": "bind", "source": std::env::temp_dir().to_string_lossy(), "target": "/x"}]}}});
        assert!(check_compose(&outside, &root, &[]).unwrap_err().starts_with("volume outside the sandbox"));
        let short = json!({"services": {"web": {"volumes": ["/etc:/etc"]}}});
        assert!(check_compose(&short, &root, &[]).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_build_context_stays_a_host_path() {
        let root = sandbox("build");
        let context = root.join("work").to_string_lossy().into_owned();
        let model = json!({"services": {"api": {"build": {"context": context, "dockerfile": "Dockerfile"}}}});
        let checked = check_compose(&model, &root, &[]).unwrap();
        assert_eq!(checked["services"]["api"]["build"]["context"], context);
        let away = json!({"services": {"api": {"build": {"context": format!("{context}/../..")}}}});
        assert!(check_compose(&away, &root, &[]).unwrap_err().starts_with("build context outside the sandbox"));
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
        assert!(check_compose(&model, &root, &[]).unwrap_err().starts_with("volume outside the sandbox"));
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

    #[test]
    fn a_bind_is_read_again_and_a_link_made_since_is_refused() {
        let root = sandbox("again");
        let away = std::env::temp_dir().join(format!("ducky-stack-away-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&away).unwrap();
        let (data, later) = (root.join("work").join("data"), root.join("work").join("later"));
        let model = json!({"services": {"web": {"volumes": [
            {"type": "bind", "source": data.to_string_lossy(), "target": "/d"},
            {"type": "bind", "source": later.to_string_lossy(), "target": "/l"},
            {"type": "volume", "source": "orders", "target": "/db"}]}}});
        let binds = host_binds(&model, &root).unwrap();
        assert_eq!(binds.len(), 2, "binds only: {binds:?}");
        assert_eq!(still_inside(&binds, &root), Ok(()), "a plain folder and a missing one stay inside");
        crate::sandbox::paths::tests::link_folder(&away, &later);
        assert!(still_inside(&binds, &root).unwrap_err().starts_with("volume outside the sandbox"));
        assert!(host_binds(&model, &root).is_err(), "and the check refuses it too");
        let _ = std::fs::remove_dir(&later);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&away);
    }

    /// A three-service project the way `docker-compose config --format json` writes it.
    fn shop(root: &Path) -> Value {
        let work = root.join("work");
        json!({
            "name": "shop",
            "services": {
                "web": {"image": "nginx:1.27", "ports": [{"mode": "ingress", "target": 80, "published": "8080", "protocol": "tcp"}],
                        "depends_on": {"api": {"condition": "service_healthy", "required": true}},
                        "networks": {"default": null}, "restart": "on-failure", "labels": {"app": "shop"}},
                "api": {"build": {"context": work.to_string_lossy(), "dockerfile": "Dockerfile"},
                        "environment": {"DB": "db"}, "healthcheck": {"test": ["CMD", "true"], "interval": "5s"},
                        "volumes": [{"type": "bind", "source": work.join("data").to_string_lossy(), "target": "/data", "bind": {"create_host_path": true}}],
                        "networks": {"default": {"aliases": ["backend"]}}},
                "db": {"image": "postgres:16", "volumes": [{"type": "volume", "source": "orders", "target": "/var/lib/postgresql/data", "volume": {}}],
                       "restart": "no"},
            },
            "volumes": {"orders": {"name": "shop_orders"}},
            "networks": {"default": {"name": "shop_default"}},
        })
    }

    /// What `docker-compose.exe` 2.40.3 (the pinned build) printed on Dec 14 2026 for
    /// `-p <name> -f compose.yaml config --format json`, byte for byte but for the spacing.
    /// `min`: one service with `image` and `command`. `net`: a named network and a volume.
    const RESOLVED_MIN: &str = r#"{"name":"min","networks":{"default":{"name":"min_default","ipam":{}}},"services":{"web":{"command":["sleep","600"],"entrypoint":null,"image":"busybox","networks":{"default":null}}}}"#;
    const RESOLVED_NET: &str = r#"{"name":"net","networks":{"back":{"name":"net_back","ipam":{}},"default":{"name":"net_default","ipam":{}}},"services":{"db":{"command":null,"entrypoint":null,"image":"busybox","networks":{"default":null},"volumes":[{"type":"volume","source":"data","target":"/data","volume":{}}]},"web":{"command":null,"entrypoint":null,"image":"busybox","networks":{"back":null}}},"volumes":{"data":{"name":"net_data"}}}"#;
    /// The same program on files the check must refuse: an `ipam` written by hand
    /// (`driver`, `subnet`, `gateway`), `network_mode: host`, `privileged: true`, and a bind
    /// of `/etc`.
    const RESOLVED_HAND_IPAM: &str = r#"{"name":"hand","networks":{"default":{"name":"hand_default","ipam":{"driver":"default","config":[{"subnet":"10.9.0.0/24","gateway":"10.9.0.1"}]}}},"services":{"web":{"command":null,"entrypoint":null,"image":"busybox","networks":{"default":null}}}}"#;
    const RESOLVED_HOST_NETWORK: &str = r#"{"name":"hostnet","services":{"web":{"command":null,"entrypoint":null,"image":"busybox","network_mode":"host"}}}"#;
    const RESOLVED_PRIVILEGED: &str = r#"{"name":"priv","networks":{"default":{"name":"priv_default","ipam":{}}},"services":{"web":{"command":null,"entrypoint":null,"image":"busybox","networks":{"default":null},"privileged":true}}}"#;
    const RESOLVED_BIND_ETC: &str = r#"{"name":"bind","networks":{"default":{"name":"bind_default","ipam":{}}},"services":{"web":{"command":null,"entrypoint":null,"image":"busybox","networks":{"default":null},"volumes":[{"type":"bind","source":"/etc","target":"/host-etc","bind":{"create_host_path":true}}]}}}"#;

    fn resolved(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn the_real_resolved_model_of_a_plain_file_passes() {
        let root = sandbox("real");
        for text in [RESOLVED_MIN, RESOLVED_NET] {
            let model = resolved(text);
            assert_eq!(check_compose(&model, &root, &[]), Ok(model.clone()), "nothing in it needs rewriting");
        }
        // `null` is how a file's own empty `ipam:` could arrive: the same nothing.
        let mut model = resolved(RESOLVED_MIN);
        model["networks"]["default"]["ipam"] = Value::Null;
        assert!(check_compose(&model, &root, &[]).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_ipam_with_anything_in_it_is_refused() {
        let root = sandbox("ipam");
        // The real model of a hand-written subnet: refused at its first key.
        let said = refused(&resolved(RESOLVED_HAND_IPAM), &root);
        assert!(said == "compose key not allowed: networks.default.ipam.config" || said == "compose key not allowed: networks.default.ipam.driver", "{said}");
        // Each thing a person can put there, alone, on the default and on a named network.
        for (net, at) in [("default", "networks.default.ipam."), ("back", "networks.back.ipam.")] {
            for (key, value) in [
                ("config", json!([{"subnet": "10.9.0.0/24"}])),
                ("config", json!([])),
                ("driver", json!("default")),
                ("driver", json!("host-local")),
                ("options", json!({"parent": "eth0"})),
                ("x-own", json!(1)),
            ] {
                let mut model = resolved(RESOLVED_NET);
                model["networks"][net]["ipam"] = json!({key: value});
                assert_eq!(refused(&model, &root), format!("compose key not allowed: {at}{key}"));
            }
            // Not an object at all.
            for odd in [json!("default"), json!([]), json!(true)] {
                let mut model = resolved(RESOLVED_NET);
                model["networks"][net]["ipam"] = odd;
                assert!(refused(&model, &root).starts_with(&at.to_string()[..at.len() - 1]), "{net}");
            }
        }
        // The other network settings stay refused as before.
        for key in ["driver", "driver_opts", "attachable", "enable_ipv6", "enable_ipv4"] {
            let mut model = resolved(RESOLVED_MIN);
            model["networks"]["default"][key] = json!("host");
            assert_eq!(refused(&model, &root), format!("compose key not allowed: networks.default.{key}"));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_real_models_of_the_bad_files_are_refused_for_their_own_reason() {
        let root = sandbox("bad");
        assert_eq!(refused(&resolved(RESOLVED_HOST_NETWORK), &root), "compose key not allowed: network_mode");
        assert_eq!(refused(&resolved(RESOLVED_PRIVILEGED), &root), "compose key not allowed: privileged");
        assert_eq!(refused(&resolved(RESOLVED_BIND_ETC), &root), "volume outside the sandbox: /etc");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn refused(model: &Value, root: &Path) -> String {
        check_compose(model, root, &["team-dev".to_string()]).unwrap_err()
    }

    #[test]
    fn a_valid_three_service_project_passes() {
        let root = sandbox("shop");
        let checked = check_compose(&shop(&root), &root, &[]).unwrap();
        assert_eq!(checked["services"].as_object().unwrap().len(), 3);
        assert_eq!(checked["volumes"]["orders"]["name"], "shop_orders");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_and_dangerous_keys_are_refused_by_name() {
        let root = sandbox("keys");
        for key in ["privileged", "cap_add", "devices", "network_mode", "pid", "env_file", "container_name", "security_opt"] {
            let mut model = shop(&root);
            model["services"]["web"][key] = json!(true);
            assert_eq!(refused(&model, &root), format!("compose key not allowed: {key}"));
        }
        let mut model = shop(&root);
        model["x-extra"] = json!({});
        assert_eq!(refused(&model, &root), "compose key not allowed: x-extra");
        let mut model = shop(&root);
        model["services"]["api"]["build"]["network"] = json!("host");
        assert_eq!(refused(&model, &root), "compose key not allowed: build.network");
        let mut model = shop(&root);
        model["services"]["api"]["volumes"][0]["bind"]["propagation"] = json!("rshared");
        assert_eq!(refused(&model, &root), "compose key not allowed: volumes.bind.propagation");
        let mut model = shop(&root);
        model["services"]["api"]["build"] = json!(".");
        assert!(refused(&model, &root).starts_with("build must be long-form"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn external_volumes_drivers_labels_and_names_are_refused() {
        let root = sandbox("defs");
        let mut model = shop(&root);
        model["volumes"]["orders"] = json!({"external": true});
        assert_eq!(refused(&model, &root), "external volume not allowed: orders");
        let mut model = shop(&root);
        model["volumes"]["orders"]["driver_opts"] = json!({"device": "/"});
        assert_eq!(refused(&model, &root), "compose key not allowed: volumes.orders.driver_opts");
        let mut model = shop(&root);
        model["networks"]["default"]["driver"] = json!("macvlan");
        assert_eq!(refused(&model, &root), "compose key not allowed: networks.default.driver");
        let mut model = shop(&root);
        model["volumes"]["orders"]["name"] = json!("someone_elses_data");
        assert!(refused(&model, &root).starts_with("custom name not allowed"));
        let mut model = shop(&root);
        model["services"]["web"]["labels"] = json!(["ducky.owner=me"]);
        assert!(refused(&model, &root).starts_with("reserved label not allowed"));
        let mut model = shop(&root);
        model["services"]["web"]["labels"] = json!({"com.docker.compose.project": "other"});
        assert!(refused(&model, &root).starts_with("reserved label not allowed"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_a_joined_shared_network_is_allowed() {
        let root = sandbox("nets");
        let mut model = shop(&root);
        model["networks"]["shared"] = json!({"external": true, "name": "ducky-net-team-dev"});
        assert!(check_compose(&model, &root, &["team-dev".to_string()]).is_ok());
        assert_eq!(check_compose(&model, &root, &[]).unwrap_err(), "network not joined: ducky-net-team-dev");
        model["networks"]["shared"]["name"] = json!("ducky-net-team-dev-2");
        assert!(refused(&model, &root).starts_with("network not joined"), "a prefix is not enough");
        model["networks"]["shared"]["name"] = json!("podman");
        assert!(refused(&model, &root).starts_with("network not joined"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn paths_must_stay_inside_with_no_roots_unc_or_links() {
        let root = sandbox("paths");
        let work = root.join("work");
        let drive_root = if cfg!(windows) { "C:\\" } else { "/" };
        let traversal = format!("{}/../../..", work.to_string_lossy());
        // Each OS's own roots, shares, pipes and sockets (elsewhere they are plain names in the sandbox).
        let own: &[&str] = if cfg!(windows) { &[r"\\server\share", r"\\.\pipe\docker_engine"] } else { &["/var/run/docker.sock"] };
        for source in [traversal.as_str(), drive_root].iter().chain(own) {
            let mut model = shop(&root);
            model["services"]["api"]["volumes"][0]["source"] = json!(source);
            let err = refused(&model, &root);
            assert!(err.starts_with("volume outside the sandbox"), "{source}: {err}");
        }
        let mut model = shop(&root);
        model["services"]["api"]["build"]["dockerfile"] = json!("../../../Dockerfile");
        assert!(refused(&model, &root).starts_with("dockerfile outside the sandbox"));
        let mut model = shop(&root);
        model["secrets"] = json!({"key": {"file": drive_root}});
        assert!(refused(&model, &root).starts_with("secret outside the sandbox"));
        let mut model = shop(&root);
        model["secrets"] = json!({"key": {"environment": "HOME"}});
        assert_eq!(refused(&model, &root), "compose key not allowed: secrets.key.environment");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn sockets_and_pipes_inside_are_refused() {
        // A short folder: a socket path holds 104 bytes on macOS, and its temp folder
        // (`/var/folders/…/T`) plus `sandbox()`'s name is longer than that.
        let root = PathBuf::from(format!("/tmp/dss-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("work").join("data")).unwrap();
        let fifo = root.join("work").join("pipe");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let sock = root.join("work").join("s.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        for path in [&fifo, &sock] {
            let mut model = shop(&root);
            model["services"]["api"]["volumes"][0]["source"] = json!(path.to_string_lossy());
            assert!(refused(&model, &root).contains("socket, pipe or device"));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_sandbox_spelled_through_a_link_is_the_same_sandbox() {
        // macOS's temp folder is such a path (`/var` links to `/private/var`): the inside
        // check compares real paths on both sides, whichever spelling each side has.
        let root = sandbox("alias");
        let alias = std::env::temp_dir().join(format!("ducky-stack-alias-link-{}", crate::api::uuid4()));
        crate::sandbox::paths::tests::link_folder(&root, &alias);
        for (source, sandbox) in [(alias.join("work").join("data"), &root), (root.join("work").join("data"), &alias)] {
            let mut model = shop(sandbox);
            model["services"]["api"]["volumes"][0]["source"] = json!(source.to_string_lossy());
            let checked = check_compose(&model, sandbox, &["team-dev".to_string()]).unwrap();
            assert_eq!(checked["services"]["api"]["volumes"][0]["source"], expect(&root.join("work").join("data")));
        }
        // The spelling does not widen it: the sandbox's parent through the link is still outside.
        let mut model = shop(&root);
        model["services"]["api"]["volumes"][0]["source"] = json!(alias.join("..").to_string_lossy());
        assert!(refused(&model, &root).starts_with("volume outside the sandbox"));
        let _ = std::fs::remove_dir(&alias);
        let _ = std::fs::remove_file(&alias);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ports_go_to_loopback_and_restart_is_no_or_on_failure() {
        let root = sandbox("ports");
        let mut model = shop(&root);
        model["services"]["web"]["ports"][0]["host_ip"] = json!("0.0.0.0");
        model["services"]["db"]["ports"] = json!([{"target": 5432}]);
        let checked = check_compose(&model, &root, &[]).unwrap();
        assert_eq!(checked["services"]["web"]["ports"][0]["host_ip"], "127.0.0.1");
        assert_eq!(checked["services"]["db"]["ports"][0]["host_ip"], "127.0.0.1", "a random port is published too");
        let mut model = shop(&root);
        model["services"]["web"]["ports"] = json!(["8080:80"]);
        assert!(refused(&model, &root).starts_with("ports must be long-form"));
        for restart in ["always", "unless-stopped"] {
            let mut model = shop(&root);
            model["services"]["web"]["restart"] = json!(restart);
            assert!(refused(&model, &root).starts_with("restart policy not allowed"));
        }
        let mut model = shop(&root);
        model["services"]["web"]["restart"] = json!("on-failure:3");
        assert!(check_compose(&model, &root, &[]).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn at_most_12_services_and_20_ports() {
        let root = sandbox("size");
        let mut model = shop(&root);
        for n in 0..10 {
            model["services"][format!("extra{n}")] = json!({"image": "alpine"});
        }
        assert_eq!(refused(&model, &root), "too many services: 13 (at most 12)");
        let mut model = shop(&root);
        model["services"]["db"]["ports"] = json!((0..20).map(|p| json!({"target": 1000 + p})).collect::<Vec<_>>());
        assert_eq!(refused(&model, &root), "too many published ports: 21 (at most 20)");
        let _ = std::fs::remove_dir_all(&root);
    }
}
