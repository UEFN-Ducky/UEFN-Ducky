//! Checks a resolved compose model (`docker-compose config --format json`) or a
//! Kubernetes document before anything runs, and returns the checked copy: the copy
//! that runs. Compose keys come from a safe list (S7.4); anything else, nested options
//! included, is refused by name. Host folders in it are written the way the Linux
//! machine sees them (S7.12); the 'stays inside the sandbox' test runs first, on the
//! real path with links resolved, never on the translated text.
//!
//! Each group of keys has its own file; [`check_with`] runs them in order.

use std::path::Path;

use serde_json::{Map, Value};

use super::paths::norm;
use super::vm::paths::machine_path;

pub mod build_keys;
pub mod deploy;
pub mod files;
pub mod jobs;
pub mod limits;
pub mod models;
pub mod scale;
pub mod service_keys;
pub mod volumes;
pub mod walls;

const TOP: &[&str] = &["services", "volumes", "networks", "secrets", "configs", "name"];
/// `ipam` only as the resolver writes it by itself, empty ([`empty_ipam`]).
const NETWORK_DEF: &[&str] = &["name", "labels", "internal", "external", "ipam"];
/// Label prefixes the engines and Ducky own.
const RESERVED_LABELS: &[&str] = &["com.docker.", "io.podman.", "io.containers.", "io.kubernetes.", "ducky."];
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

/// `docker-compose config` (2.40.3 and 5.8.1) writes `"ipam": {}` into every network it defines, the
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

/// What the checks know beside the file itself.
#[derive(Clone, Copy, Debug)]
pub struct Ctx<'a> {
    /// The sandbox folder every path must stay in.
    pub root: &'a Path,
    /// The shared network names (without `ducky-net-`) whose membership the caller verified
    /// for this owner (S7.7).
    pub joined: &'a [String],
    /// The chat's own saved volumes, by their engine names.
    pub volumes: &'a [String],
}

/// One file's check: it reads and may rewrite the model; each thing it changes or drops is one
/// sentence in the notes.
type Check = fn(&mut Value, &Ctx, &mut Vec<String>) -> Result<(), String>;

/// First the ones that take their own keys out or rewrite them, so the key lists judge the rest.
const REWRITES: [Check; 5] = [jobs::check, models::check, scale::check, deploy::check, tidy];
const CHECKS: [Check; 7] = [volumes::check, networks, files::check, limits::check, service_keys::check, build_keys::check, walls::check];

/// The checked copy of a resolved compose model. `joined`: see [`Ctx`].
pub fn check_compose(model: &Value, root: &Path, joined: &[String]) -> Result<Value, String> {
    check_with(model, &Ctx { root, joined, volumes: &[] }).map(|(checked, _)| checked)
}

/// [`check_compose`] with all the caller knows, and the notes for the preview.
pub fn check_with(model: &Value, ctx: &Ctx) -> Result<(Value, Vec<String>), String> {
    let (mut out, mut notes) = (model.clone(), Vec::new());
    for check in REWRITES {
        check(&mut out, ctx, &mut notes)?;
    }
    keys(&out, TOP, "")?;
    for check in CHECKS {
        check(&mut out, ctx, &mut notes)?;
    }
    Ok((out, notes))
}

/// Maps whose keys are the person's own words: an `x-` there is data.
const OWN_WORDS: &[&str] = &["environment", "labels", "annotations", "args", "sysctls", "ulimits", "options", "driver_opts", "extra_hosts", "additional_contexts"];
/// Maps of definitions under names of the person's choice.
const NAMED: &[&str] = &["services", "networks", "volumes", "secrets", "configs", "depends_on"];

/// Takes each `x-` key out: Compose itself does nothing with them.
fn drop_extensions(node: &mut Value, at: &str, dropped: &mut Vec<String>) {
    match node {
        Value::Object(map) => {
            map.retain(|key, _| {
                let extension = key.starts_with("x-");
                if extension {
                    dropped.push(format!("{at}{key}"));
                }
                !extension
            });
            for (key, child) in map.iter_mut() {
                if OWN_WORDS.contains(&key.as_str()) {
                    continue;
                }
                match child {
                    Value::Object(items) if NAMED.contains(&key.as_str()) => {
                        for (name, item) in items.iter_mut() {
                            drop_extensions(item, &format!("{at}{key}.{name}."), dropped);
                        }
                    }
                    other => drop_extensions(other, &format!("{at}{key}."), dropped),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| drop_extensions(item, at, dropped)),
        _ => {}
    }
}

/// Whether a network's setting says only what Ducky's networks are anyway.
fn network_default(key: &str, value: &Value) -> bool {
    match key {
        "driver" => value.as_str() == Some("bridge"),
        "attachable" => value.is_boolean(),
        "enable_ipv4" => value.as_bool() == Some(true),
        "enable_ipv6" => value.as_bool() == Some(false),
        _ => false,
    }
}

/// What opens nothing and changes nothing here: `x-` keys, a network's defaults, and names of
/// the file's own (Ducky names things itself). An `external` one keeps its name for its check.
fn tidy(out: &mut Value, _ctx: &Ctx, notes: &mut Vec<String>) -> Result<(), String> {
    let mut dropped = Vec::new();
    drop_extensions(out, "", &mut dropped);
    if !dropped.is_empty() {
        notes.push(format!("{} not used, as in Compose itself", dropped.join(", ")));
    }
    let project = project(out);
    for top in ["networks", "volumes", "secrets", "configs"] {
        for (key, def) in out.get_mut(top).and_then(Value::as_object_mut).into_iter().flatten() {
            let Some(def) = def.as_object_mut() else { continue };
            if def.get("external").is_some_and(|e| e != false) {
                continue;
            }
            if top == "networks" {
                let mut same = Vec::new();
                def.retain(|name, value| {
                    let default = network_default(name, value);
                    if default {
                        same.push(name.clone());
                    }
                    !default
                });
                if !same.is_empty() {
                    notes.push(format!("{} of network {key} not used: Ducky's own networks are like that", same.join(", ")));
                }
            }
            let ours = format!("{project}_{key}");
            let Some(name) = def.get("name").and_then(Value::as_str).filter(|name| *name != ours).map(str::to_string) else { continue };
            notes.push(match top {
                "volumes" => format!("Name {name} not used: Ducky calls it {ours}. That is a volume of its own, new and empty at first; data under the old name is not in it."),
                _ => format!("Name {name} not used: Ducky calls it {ours}"),
            });
            def.insert("name".into(), ours.into());
        }
    }
    Ok(())
}

fn project(model: &Value) -> String {
    model.get("name").and_then(Value::as_str).unwrap_or_default().to_string()
}

fn networks(out: &mut Value, ctx: &Ctx, _notes: &mut Vec<String>) -> Result<(), String> {
    let project = project(out);
    for (key, def) in out.get("networks").and_then(Value::as_object).into_iter().flatten() {
        let at = format!("networks.{key}.");
        object_or_none(Some(def), &at)?;
        keys(def, NETWORK_DEF, &at)?;
        empty_ipam(def, &at)?;
        labels(def.get("labels"), &at)?;
        if def.get("external").is_some_and(|e| e != false) {
            // A recorded membership, matched exactly: a prefix is not enough.
            let name = def.get("name").and_then(Value::as_str).unwrap_or(key);
            let ok = name.strip_prefix(SHARED_NETWORK_PREFIX).is_some_and(|n| ctx.joined.iter().any(|j| j == n));
            if !ok {
                return Err(format!("network not joined: {name}"));
            }
        } else {
            default_name(def, &project, key, &at)?;
        }
    }
    Ok(())
}

/// The real host path of every bind in a resolved (unchecked) compose model, and of every
/// file a secret or config is mounted from, each checked by [`inside`]: what the confirming
/// call checks again with [`still_inside`].
pub fn host_binds(model: &Value, root: &Path) -> Result<Vec<String>, String> {
    let files = ["secrets", "configs"].into_iter().flat_map(|top| model.get(top).and_then(Value::as_object).into_iter().flatten());
    let files = files.filter_map(|(_, def)| def.get("file")?.as_str()).map(|file| inside(file, root, "volume"));
    let services = model.get("services").and_then(Value::as_object).into_iter().flatten();
    let volumes = services.flat_map(|(_, service)| service.get("volumes").and_then(Value::as_array).into_iter().flatten());
    volumes
        .filter(|volume| volume.get("type").and_then(Value::as_str) == Some("bind"))
        .map(|volume| inside(volume.get("source").and_then(Value::as_str).unwrap_or_default(), root, "volume"))
        .chain(files)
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

    /// What `docker-compose.exe` 2.40.3 printed on Dec 14 2026 for
    /// `-p <name> -f compose.yaml config --format json`, byte for byte but for the spacing.
    /// 5.8.1 prints the same but for `create_host_path` ([`RESOLVED_V5`]).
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

    /// What Compose 5.8.1 (the pinned build) printed on Dec 29 2026 for a file whose binds make
    /// their folder (left out), don't (`false`) and say nothing, beside a policy that stands in
    /// `restart` too, a name kept off a network, and a pull window.
    const RESOLVED_V5: &str = r#"{"name":"five","networks":{"default":{"name":"five_default","ipam":{}}},"services":{"cache":{"command":null,"deploy":{"resources":{},"restart_policy":{"condition":"any"},"placement":{}},"entrypoint":null,"image":"redis:7","networks":{"default":null},"pull_policy":"refresh","pull_refresh_after":"24h","restart":"always"},"web":{"command":null,"entrypoint":null,"image":"nginx:1","networks":{"default":{"aliases":["front"],"use_service_name_alias":false}},"volumes":[{"type":"bind","source":"SANDBOX/work","target":"/a","bind":{}},{"type":"bind","source":"SANDBOX/work","target":"/b","bind":{"create_host_path":false}},{"type":"bind","source":"SANDBOX/work","target":"/c"}]}}}"#;

    fn five(root: &Path) -> Value {
        resolved(&RESOLVED_V5.replace("SANDBOX", &root.to_string_lossy().replace('\\', "/")))
    }

    #[test]
    fn the_real_resolved_model_of_compose_5_passes() {
        let root = sandbox("five");
        let (checked, notes) = with(&five(&root), &root);
        let web = &checked["services"]["web"];
        let made: Vec<Option<bool>> = web["volumes"].as_array().unwrap().iter().map(|v| v["bind"]["create_host_path"].as_bool()).collect();
        assert_eq!(made, [Some(true), Some(false), None], "written out, so an older Compose reads the same");
        assert_eq!(web["networks"]["default"], json!({"aliases": ["front"], "use_service_name_alias": false}));
        let cache = &checked["services"]["cache"];
        assert!(cache["restart"] == "on-failure:10" && cache.get("pull_refresh_after").is_none(), "{cache}");
        assert!(notes.iter().any(|n| n.starts_with("cache: pull_refresh_after not used")) && !notes.iter().any(|n| n.contains("its own restart")), "{notes:?}");
        // Without its folders, which are the machine's paths by now.
        let mut again = checked.clone();
        again["services"]["web"].as_object_mut().unwrap().remove("volumes");
        assert_eq!(with(&again, &root).0, again, "a second check changes nothing");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_link_to_a_service_without_its_name_gives_it_the_name() {
        let root = sandbox("five-link");
        let mut model = five(&root);
        model["services"]["cache"]["links"] = json!(["web"]);
        let (checked, _) = with(&model, &root);
        assert_eq!(checked["services"]["web"]["networks"]["default"]["aliases"], json!(["front", "web"]));
        model["services"]["web"]["networks"]["default"]["use_service_name_alias"] = json!("no");
        assert_eq!(refused(&model, &root), "networks.use_service_name_alias not allowed: only true or false");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What 2.40.3 itself refused and 5.8.1 passes on: each is stopped here, by its name.
    #[test]
    fn the_new_keys_of_compose_5_are_refused_by_name() {
        let root = sandbox("five-keys");
        let step = json!([{"command": ["sh", "-c", "true"], "entrypoint": null, "image": "x:1", "networks": {"default": null}}]);
        for (key, value, instead) in [("umask", json!(23), "set it in the command"), ("umask", json!(0), "set it in the command"), ("pre_start", step, "make the step a service"), ("use_api_socket", json!(true), "the engine itself")] {
            let said = web_refused(&root, json!({key: value}));
            assert!(said.starts_with(&format!("compose key not allowed: {key} (")) && said.contains(instead), "{said}");
        }
        // One nobody here has heard of, wherever it stands.
        assert_eq!(web_refused(&root, json!({"brand_new": 1})), "compose key not allowed: brand_new");
        assert_eq!(web_refused(&root, json!({"networks": {"default": {"brand_new": 1}}})), "compose key not allowed: networks.brand_new");
        let mut model = five(&root);
        model["services"]["web"]["volumes"][0]["bind"]["recursive"] = json!("enabled");
        assert_eq!(refused(&model, &root), "compose key not allowed: volumes.bind.recursive");
        let mut model = five(&root);
        model["networks"]["default"]["ipam"] = json!({"options": {"a": "b"}});
        assert_eq!(refused(&model, &root), "compose key not allowed: networks.default.ipam.options");
        // Jobs nobody read never pass, and a model with them is never handed on.
        let mut model = five(&root);
        model["jobs"] = json!({"backup": {"triggers": {"schedule": [{"cron": "0 3 * * *"}]}, "image": "x:1"}});
        assert_eq!(refused(&model, &root), "compose key not allowed: jobs");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn resolved(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn the_real_resolved_model_of_a_plain_file_passes() {
        let root = sandbox("real");
        for text in [RESOLVED_MIN, RESOLVED_NET] {
            let model = resolved(text);
            let mut checked = check_compose(&model, &root, &[]).unwrap();
            for service in checked["services"].as_object_mut().unwrap().values_mut() {
                let added = service.as_object_mut().unwrap().remove("security_opt");
                assert!(added.is_some_and(|o| o.to_string().contains("no-new-privileges")), "every service is held to it");
            }
            if let Some(db) = checked["services"].get_mut("db") {
                assert_eq!(db.as_object_mut().unwrap().remove("hostname"), Some(json!("db")), "it keeps data, so it keeps its name");
            }
            assert_eq!(checked, model, "nothing else in it needs rewriting");
        }
        // `null` is how a file's own empty `ipam:` could arrive: the same nothing.
        let mut model = resolved(RESOLVED_MIN);
        model["networks"]["default"]["ipam"] = Value::Null;
        assert!(check_compose(&model, &root, &[]).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A new container has a new computer name, and a browser's lock in the old data then keeps
    /// it from opening.
    #[test]
    fn a_service_that_keeps_data_keeps_its_computer_name() {
        let root = sandbox("host-name");
        let volume = json!([{"type": "volume", "source": "home", "target": "/home/me"}]);
        let named = |name: &str, service: Value| check_compose(&json!({"services": {name: service, "other": {"image": "o"}}}), &root, &[]).unwrap()["services"][name]["hostname"].clone();
        assert_eq!(named("desktop", json!({"image": "d", "volumes": volume})), "desktop");
        assert_eq!(named("My_desk.1", json!({"image": "d", "volumes": volume})), "my-desk-1");
        assert_eq!(named("desktop", json!({"image": "d", "volumes": volume, "hostname": "box"})), "box", "the file's own name stays");
        for (why, service) in [
            ("no data", json!({"image": "d"})),
            ("a volume without a name is new each time", json!({"image": "d", "volumes": [{"type": "volume", "target": "/x"}]})),
            ("copies need names of their own", json!({"image": "d", "volumes": volume, "scale": 2})),
            ("it shares another service's network", json!({"image": "d", "volumes": volume, "network_mode": "service:other"})),
        ] {
            assert!(named("desktop", service).is_null(), "{why}");
        }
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
        for key in ["privileged", "devices", "network_mode", "pid", "env_file"] {
            let mut model = shop(&root);
            model["services"]["web"][key] = json!(true);
            assert_eq!(refused(&model, &root), format!("compose key not allowed: {key}"));
        }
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
    fn ports_go_to_loopback_and_restart_ends_after_some_tries() {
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
        for (asked, runs) in [("no", "no"), ("on-failure:3", "on-failure:3"), ("on-failure", "on-failure:10"), ("on-failure:0", "on-failure:10"), ("on-failure:99", "on-failure:10")] {
            let mut model = shop(&root);
            model["services"]["web"]["restart"] = json!(asked);
            assert_eq!(check_compose(&model, &root, &[]).unwrap()["services"]["web"]["restart"], runs, "{asked}");
        }
        for bad in ["sometimes", "on-failure:x", "on-failurexyz"] {
            let mut model = shop(&root);
            model["services"]["web"]["restart"] = json!(bad);
            assert!(refused(&model, &root).starts_with("restart policy not allowed"), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn always_becomes_ten_tries_with_a_note() {
        let root = sandbox("always");
        for asked in ["always", "unless-stopped"] {
            let (web, notes) = with_web(&root, json!({"restart": asked}));
            assert_eq!(web["restart"], "on-failure:10");
            assert!(notes.iter().any(|n| n.starts_with(&format!("web: restart {asked} runs as 10 tries on failure")) && n.contains("Start with Ducky")), "{notes:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    fn with(model: &Value, root: &Path) -> (Value, Vec<String>) {
        check_with(model, &Ctx { root, joined: &[], volumes: &[] }).unwrap()
    }

    /// The shop with `extra` keys on `web`: the checked `web` and the notes. Checking the
    /// checked service again changes nothing.
    fn with_web(root: &Path, extra: Value) -> (Value, Vec<String>) {
        let (mut checked, notes) = with(&web_model(root, &extra), root);
        let web = checked["services"]["web"].take();
        let again = with(&web_model(root, &web), root).0;
        assert_eq!(again["services"]["web"], web, "a second check changes nothing");
        (web, notes)
    }

    fn web_model(root: &Path, extra: &Value) -> Value {
        let mut model = shop(root);
        for (key, value) in extra.as_object().unwrap() {
            model["services"]["web"][key] = value.clone();
        }
        model
    }

    fn web_refused(root: &Path, extra: Value) -> String {
        refused(&web_model(root, &extra), root)
    }

    #[test]
    fn each_new_key_passes_with_a_good_value() {
        let root = sandbox("good");
        // As Compose 2.40.3 writes them.
        for (key, value) in [
            ("read_only", json!(true)), ("attach", json!(false)), ("domainname", json!("example.org")),
            ("cap_drop", json!(["ALL"])), ("cap_add", json!(["CHOWN", "cap_setuid"])),
            ("security_opt", json!(["no-new-privileges:true"])), ("shm_size", json!("268435456")),
            ("ulimits", json!({"nofile": {"soft": 1024, "hard": 4096}, "nproc": 512})), ("pids_limit", json!(100)),
            ("sysctls", json!({"net.core.somaxconn": "1024", "net.ipv4.ip_local_port_range": "1024 65000"})),
            ("group_add", json!(["1000"])), ("dns", json!(["1.1.1.1"])), ("dns_search", json!(["example.org"])),
            ("dns_opt", json!(["ndots:2"])), ("annotations", json!({"com.example.a": "b"})),
            ("logging", json!({"driver": "json-file", "options": {"max-size": "10m", "max-file": "3"}})),
        ] {
            let (web, _) = with_web(&root, json!({key: value.clone()}));
            assert_eq!(web[key], value, "{key} is kept as written");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn what_ducky_decides_itself_is_dropped_or_lowered_with_a_note() {
        let root = sandbox("lowered");
        for key in ["container_name", "mem_reservation", "memswap_limit", "mem_swappiness", "cpu_shares", "cpu_quota", "cpu_period", "cpuset", "blkio_config", "oom_score_adj"] {
            let (web, notes) = with_web(&root, json!({key: "1"}));
            assert!(web.get(key).is_none(), "{key}");
            assert!(notes.iter().any(|n| n.starts_with("web: ") && n.contains(key)), "{key}: {notes:?}");
        }
        for (asked, given) in [(-1, 2048), (0, 2048), (100, 100), (6000, 6000), (99_999, 8192)] {
            let (web, notes) = with_web(&root, json!({"pids_limit": asked}));
            assert_eq!(web["pids_limit"], given, "{asked}");
            assert_eq!(notes.iter().any(|n| n.contains("pids_limit")), asked != given, "{notes:?}");
        }
        let (web, notes) = with_web(&root, json!({"ulimits": {"nofile": -1, "nproc": {"soft": 10, "hard": 1_000_000}}}));
        assert_eq!(web["ulimits"], json!({"nofile": 262_144, "nproc": {"soft": 10, "hard": 4096}}));
        assert_eq!(notes.iter().filter(|n| n.contains("ulimit")).count(), 2, "{notes:?}");
        let (web, _) = with_web(&root, json!({"logging": {"options": {"max-file": "500"}}}));
        assert_eq!(web["logging"], json!({"driver": "json-file", "options": {"max-size": "10m", "max-file": "10"}}), "never without a size");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn security_opt_unconfined_is_refused() {
        let root = sandbox("unconfined");
        for bad in ["seccomp=unconfined", "seccomp:unconfined", "apparmor=unconfined", "label=disable", "no-new-privileges:false", "systempaths=unconfined"] {
            assert!(web_refused(&root, json!({"security_opt": [bad]})).starts_with("security_opt not allowed"), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn drop_all_and_give_back_a_default_one_passes() {
        let root = sandbox("caps");
        let (web, _) = with_web(&root, json!({"cap_drop": ["ALL"], "cap_add": ["CHOWN"]}));
        assert_eq!((&web["cap_drop"], &web["cap_add"]), (&json!(["ALL"]), &json!(["CHOWN"])));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn net_admin_is_refused() {
        let root = sandbox("netadmin");
        for bad in ["NET_ADMIN", "cap_net_admin", "SYS_ADMIN", "NET_RAW", "ALL"] {
            assert!(web_refused(&root, json!({"cap_add": ["CHOWN", bad]})).starts_with(&format!("cap_add not allowed: {bad}")), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_api_socket_is_refused() {
        let root = sandbox("apisocket");
        assert!(web_refused(&root, json!({"use_api_socket": true})).starts_with("compose key not allowed: use_api_socket ("));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_dangerous_keys_stay_refused() {
        let root = sandbox("danger");
        for key in [
            "privileged", "devices", "device_cgroup_rules", "pid", "ipc", "uts", "userns_mode", "cgroup", "cgroup_parent",
            "runtime", "storage_opt", "volume_driver", "oom_kill_disable", "cpu_rt_runtime", "cpu_rt_period", "external_links",
        ] {
            assert_eq!(web_refused(&root, json!({key: "host"})), format!("compose key not allowed: {key}"));
        }
        for (extra, says) in [
            (json!({"group_add": ["keep-groups"]}), "group_add not allowed"),
            (json!({"sysctls": {"kernel.shmmax": "1"}}), "sysctls not allowed: kernel.shmmax"),
            (json!({"sysctls": {"net.core.somaxconn": "0"}}), "sysctls not allowed: net.core.somaxconn"),
            (json!({"ulimits": {"memlock": -1}}), "ulimits not allowed: memlock"),
            (json!({"shm_size": "2g"}), "shm_size not allowed"),
            (json!({"logging": {"driver": "syslog"}}), "logging not allowed"),
            (json!({"logging": {"driver": "json-file", "options": {"path": "/x"}}}), "compose key not allowed: logging.options.path"),
            (json!({"dns": ["192.168.1.1"]}), "dns not allowed"),
            (json!({"dns": ["169.254.1.1"]}), "dns not allowed"),
            (json!({"annotations": {"run.oci.keep_original_groups": "1"}}), "annotations not allowed"),
            (json!({"annotations": {"io.podman.annotations.x": "1"}}), "reserved label not allowed"),
        ] {
            let said = web_refused(&root, extra);
            assert!(said.starts_with(says), "{says}: {said}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_project_with_network_rules_loses_its_dns() {
        let mut model = json!({"services": {"web": {"dns": ["1.1.1.1"]}, "db": {}}});
        assert_eq!(service_keys::drop_dns(&mut model).len(), 1);
        assert_eq!(model, json!({"services": {"web": {}, "db": {}}}));
    }

    /// What Compose 2.40.3 printed on Dec 24 2026 for a file with these keys.
    const RESOLVED_NAMES: &str = r#"{"name":"names","networks":{"back":{"name":"my-app-net","driver":"bridge","ipam":{},"attachable":true,"enable_ipv4":true,"enable_ipv6":false}},"services":{"api":{"command":null,"entrypoint":null,"image":"busybox","network_mode":"bridge"},"db":{"command":null,"entrypoint":null,"image":"busybox","networks":{"back":null}},"alone":{"command":null,"entrypoint":null,"image":"busybox","network_mode":"none"},"side":{"command":null,"depends_on":{"db":{"condition":"service_started","restart":true,"required":true}},"entrypoint":null,"image":"busybox","network_mode":"service:db"},"web":{"command":null,"depends_on":{"db":{"condition":"service_started","restart":true,"required":true}},"entrypoint":null,"image":"busybox","labels":{"a":"b"},"links":["db:database"],"networks":{"back":{"aliases":["w"],"gw_priority":1,"interface_name":"eth7","mac_address":"02:42:ac:11:00:03","priority":100}},"volumes":[{"type":"tmpfs","target":"/c","tmpfs":{"size":"1000","mode":1023}},{"type":"volume","source":"orders","target":"/d","volume":{"nocopy":true,"subpath":"a/b"}}]}},"volumes":{"orders":{"name":"my-orders"}},"x-common":{"labels":{"a":"b"}}}"#;

    #[test]
    fn a_bridge_driver_passes() {
        let root = sandbox("bridge");
        let (checked, notes) = with(&resolved(RESOLVED_NAMES), &root);
        assert_eq!(checked["networks"]["back"], json!({"name": "names_back", "ipam": {}}));
        assert!(notes.iter().any(|n| n == "Name my-app-net not used: Ducky calls it names_back"), "{notes:?}");
        assert_eq!(checked["services"]["web"]["networks"], json!({"back": {"aliases": ["w"]}}));
        assert_eq!(checked["services"]["web"]["volumes"][1]["volume"]["subpath"], "a/b");
        assert_eq!(with(&checked, &root).0, checked, "a second check changes nothing");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn macvlan_and_host_stay_refused() {
        let root = sandbox("macvlan");
        for driver in ["macvlan", "ipvlan", "host", "overlay"] {
            let mut model = resolved(RESOLVED_NAMES);
            model["networks"]["back"]["driver"] = json!(driver);
            assert_eq!(refused(&model, &root), "compose key not allowed: networks.back.driver", "{driver}");
        }
        for (key, value) in [("driver_opts", json!({"parent": "eth0"})), ("enable_ipv6", json!(true))] {
            let mut model = resolved(RESOLVED_NAMES);
            model["networks"]["back"][key] = value;
            assert_eq!(refused(&model, &root), format!("compose key not allowed: networks.back.{key}"));
        }
        let mut model = resolved(RESOLVED_NAMES);
        model["services"]["web"]["networks"]["back"]["ipv4_address"] = json!("10.0.0.9");
        assert_eq!(refused(&model, &root), "compose key not allowed: networks.ipv4_address");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn x_keys_are_dropped() {
        let root = sandbox("xkeys");
        let mut model = resolved(RESOLVED_NAMES);
        model["services"]["web"]["x-note"] = json!("hi");
        model["services"]["web"]["healthcheck"] = json!({"test": ["CMD", "true"], "x-h": 1});
        model["services"]["web"]["environment"] = json!({"x-mine": "kept"});
        model["networks"]["back"]["x-net"] = json!(1);
        let (checked, notes) = with(&model, &root);
        assert!(checked.get("x-common").is_none() && checked["networks"]["back"].get("x-net").is_none());
        assert!(checked["services"]["web"].get("x-note").is_none() && checked["services"]["web"]["healthcheck"].get("x-h").is_none());
        assert_eq!(checked["services"]["web"]["environment"], json!({"x-mine": "kept"}), "a variable's name is no extension");
        assert!(notes.iter().any(|n| n.contains("x-common") && n.contains("services.web.x-note")), "{notes:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_custom_volume_name_is_dropped_with_a_note() {
        let root = sandbox("volname");
        let (checked, notes) = with(&resolved(RESOLVED_NAMES), &root);
        assert_eq!(checked["volumes"]["orders"], json!({"name": "names_orders"}));
        assert!(notes.iter().any(|n| n.starts_with("Name my-orders not used: Ducky calls it names_orders") && n.contains("new and empty")), "{notes:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_link_is_a_second_name_of_its_service() {
        let root = sandbox("link-alias");
        let (checked, notes) = with(&resolved(RESOLVED_NAMES), &root);
        assert!(checked["services"]["web"].get("links").is_none());
        assert_eq!(checked["services"]["db"]["networks"], json!({"back": {"aliases": ["database"]}}));
        assert!(checked["services"]["web"]["depends_on"]["db"].is_object());
        assert!(notes.iter().any(|n| n.contains("db:database")), "{notes:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_link_outside_the_stack_is_refused() {
        let root = sandbox("link-out");
        let mut model = resolved(RESOLVED_NAMES);
        model["services"]["web"]["links"] = json!(["other-db:db"]);
        assert_eq!(refused(&model, &root), "link outside the stack not allowed: other-db");
        let mut model = resolved(RESOLVED_NAMES);
        model["services"]["web"]["links"] = json!(["alone:x"]);
        assert!(refused(&model, &root).starts_with("link without a common network not allowed"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn network_none_passes_and_host_does_not() {
        let root = sandbox("netmode");
        let (checked, _) = with(&resolved(RESOLVED_NAMES), &root);
        assert_eq!(checked["services"]["alone"]["network_mode"], "none");
        assert_eq!(checked["services"]["side"]["network_mode"], "service:db");
        // The engine's bridge is every chat's: the stack's own network instead.
        assert!(checked["services"]["api"].get("network_mode").is_none());
        assert_eq!(checked["services"]["api"]["networks"], json!({"default": null}));
        assert_eq!(checked["networks"]["default"]["name"], "names_default");
        assert_eq!(refused(&resolved(RESOLVED_HOST_NETWORK), &root), "compose key not allowed: network_mode");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn another_stacks_container_is_no_network_mode() {
        let root = sandbox("netmode-other");
        for mode in ["container:shop-db-1", "service:elsewhere", "service:side", "ns:/proc/1/ns/net", "podman"] {
            let mut model = resolved(RESOLVED_NAMES);
            model["services"]["side"]["network_mode"] = json!(mode);
            assert_eq!(refused(&model, &root), "compose key not allowed: network_mode", "{mode}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mount_marks_are_dropped_and_a_subpath_stays_in_its_volume() {
        let root = sandbox("marks");
        let mut model = shop(&root);
        model["services"]["api"]["volumes"][0]["consistency"] = json!("cached");
        model["services"]["api"]["volumes"][0]["bind"]["selinux"] = json!("z");
        let (checked, notes) = with(&model, &root);
        assert_eq!(checked["services"]["api"]["volumes"][0]["bind"], json!({"create_host_path": true}));
        assert!(notes.iter().any(|n| n.contains("/data")), "{notes:?}");
        for bad in ["../x", "a/../../x", "/etc", "a\\..\\x"] {
            let mut model = shop(&root);
            model["services"]["db"]["volumes"][0]["volume"]["subpath"] = json!(bad);
            assert!(refused(&model, &root).starts_with("volume subpath not allowed"), "{bad}");
        }
        for kind in ["npipe", "cluster"] {
            let mut model = shop(&root);
            model["services"]["db"]["volumes"][0]["type"] = json!(kind);
            assert!(refused(&model, &root).starts_with("volume type not allowed"), "{kind}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Docker's secrets example as Compose 2.40.3 printed it on Dec 24 2026, with
    /// one saved secret and two configs added; the files' folder is the sandbox's.
    fn secrets_example(root: &Path) -> Value {
        let file = |name: &str| root.join("work").join(name).to_string_lossy().into_owned();
        json!({
            "name": "sec",
            "services": {"db": {
                "command": null, "entrypoint": null, "image": "mysql:latest", "networks": {"default": null},
                "environment": {"MYSQL_ROOT_PASSWORD_FILE": "/run/secrets/db_root_password"},
                "secrets": [
                    {"source": "db_root_password", "target": "/run/secrets/db_root_password"},
                    {"source": "db_password", "target": "/run/secrets/pw", "uid": "103", "gid": "103", "mode": "0440"},
                    {"source": "tok", "target": "/run/secrets/tok"}],
                "configs": [{"source": "conf"}, {"source": "inline", "target": "/etc/app.conf", "mode": "0444"}]}},
            "networks": {"default": {"name": "sec_default", "ipam": {}}},
            "secrets": {
                "db_password": {"name": "sec_db_password", "file": file("db_password.txt")},
                "db_root_password": {"name": "sec_db_root_password", "file": file("db_root_password.txt")},
                "tok": {"name": "sec_tok", "environment": "MY_TOKEN"}},
            "configs": {
                "conf": {"name": "sec_conf", "file": file("app.conf")},
                "inline": {"name": "sec_inline", "content": "debug=true\nname=x\n"}},
        })
    }

    #[test]
    fn dockers_secret_example_passes() {
        let root = sandbox("secrets");
        let model = secrets_example(&root);
        let (checked, notes) = with(&model, &root);
        assert_eq!(checked["services"]["db"]["secrets"], model["services"]["db"]["secrets"]);
        assert_eq!(checked["secrets"]["db_password"]["file"], expect(&root.join("work").join("db_password.txt")));
        assert!(notes.iter().any(|n| n.contains("db_password") && n.contains("uid")), "{notes:?}");
        let mut model = secrets_example(&root);
        model["secrets"]["db_password"] = json!({"external": true});
        assert!(refused(&model, &root).starts_with("external secret not allowed: db_password"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_link_made_since_is_refused_for_a_secret_too() {
        let root = sandbox("secret-link");
        let away = std::env::temp_dir().join(format!("ducky-stack-away-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&away).unwrap();
        let later = root.join("work").join("later");
        let mut model = secrets_example(&root);
        model["secrets"]["db_password"]["file"] = json!(later.join("pw.txt").to_string_lossy());
        let binds = host_binds(&model, &root).unwrap();
        assert_eq!(binds.len(), 3, "two secret files and one config file: {binds:?}");
        assert_eq!(still_inside(&binds, &root), Ok(()));
        crate::sandbox::paths::tests::link_folder(&away, &later);
        assert!(still_inside(&binds, &root).unwrap_err().starts_with("volume outside the sandbox"));
        let _ = std::fs::remove_dir(&later);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&away);
    }

    #[test]
    fn a_config_text_passes() {
        let root = sandbox("config-text");
        assert_eq!(with(&secrets_example(&root), &root).0["configs"]["inline"]["content"], "debug=true\nname=x\n");
        let mut model = secrets_example(&root);
        model["configs"]["inline"]["content"] = json!("a".repeat((1 << 20) + 1));
        assert_eq!(refused(&model, &root), "config text not allowed: inline is over 1 MB");
        let mut model = secrets_example(&root);
        model["secrets"]["tok"] = json!({"content": "s3cret"});
        assert_eq!(refused(&model, &root), "compose key not allowed: secrets.tok.content");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_environment_secret_is_the_saved_one() {
        let root = sandbox("saved");
        let (checked, _) = with(&secrets_example(&root), &root);
        // A variable nobody sets: Compose finds none of the PC's under it.
        assert_eq!(checked["secrets"]["tok"]["environment"], "DUCKY_SECRET_MY_TOKEN");
        // Ducky writes it, and a config's text, to a file and mounts that.
        let mut mounted = checked.clone();
        mounted["configs"]["inline"]["content"] = json!("price a$$b");
        let given = files::given(&mounted);
        let holds: Vec<_> = given.iter().map(|g| (g.top, g.key.as_str(), g.holds.clone())).collect();
        assert_eq!(holds, [("secrets", "tok", files::Holds::Secret("MY_TOKEN".into())), ("configs", "inline", files::Holds::Text("price a$b".into()))]);
        given.iter().for_each(|one| files::mount(&mut mounted, one, "/run/ducky/x"));
        assert_eq!(mounted["secrets"]["tok"], json!({"name": "sec_tok", "file": "/run/ducky/x"}));
        assert!(files::given(&mounted).is_empty());
        let mut model = secrets_example(&root);
        model["secrets"] = checked["secrets"].clone();
        for (key, def) in secrets_example(&root)["secrets"].as_object().unwrap() {
            if def.get("file").is_some() {
                model["secrets"][key] = def.clone();
            }
        }
        assert_eq!(with(&model, &root).0["secrets"]["tok"]["environment"], "DUCKY_SECRET_MY_TOKEN", "checked twice, named once");
        model["secrets"]["tok"]["environment"] = json!("MY TOKEN");
        assert!(refused(&model, &root).starts_with("secret name not allowed"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_undefined_source_is_refused() {
        let root = sandbox("undefined");
        let mut model = secrets_example(&root);
        model["services"]["db"]["secrets"][0]["source"] = json!("nobody");
        assert_eq!(refused(&model, &root), "secret not defined: nobody");
        let mut model = secrets_example(&root);
        model["services"]["db"]["configs"] = json!(["conf"]);
        assert!(refused(&model, &root).starts_with("configs must be long-form"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sctp_is_refused() {
        let root = sandbox("sctp");
        // As Compose 2.40.3 writes `5000:5000/sctp`.
        let port = |protocol: &str| json!({"ports": [{"mode": "ingress", "target": 5000, "published": "5000", "protocol": protocol}]});
        assert_eq!(web_refused(&root, port("sctp")), "port protocol not allowed: sctp (only tcp and udp)");
        assert_eq!(with_web(&root, port("udp")).0["ports"][0]["protocol"], "udp");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn at_most_50_services_and_50_ports() {
        let root = sandbox("size");
        let mut model = shop(&root);
        for n in 0..48 {
            model["services"][format!("extra{n}")] = json!({"image": "alpine"});
        }
        assert_eq!(refused(&model, &root), "too many services: 51 (at most 50)");
        let mut model = shop(&root);
        model["services"]["db"]["ports"] = json!((0..50).map(|p| json!({"target": 1000 + p})).collect::<Vec<_>>());
        assert_eq!(refused(&model, &root), "too many published ports: 51 (at most 50)");
        let _ = std::fs::remove_dir_all(&root);
    }
}
