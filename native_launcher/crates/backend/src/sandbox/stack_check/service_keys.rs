//! The keys of a service, and its mounts, ports and health check.
//!
//! A key that opens nothing passes with its own check of the value; one that Ducky decides
//! itself (its caps, its container names) is taken out with a note. Checking a checked copy
//! again changes nothing.

use serde_json::{json, Map, Value};

use super::{build_keys, guest, keys, labels, object_or_none, project, scale, Ctx};
use crate::sandbox::run_options::lasting_host_name;
use crate::sandbox::vm::run_image::PIDS_LIMIT;

const SERVICE: &[&str] = &[
    "image", "command", "entrypoint", "environment", "ports", "volumes", "depends_on", "healthcheck",
    "working_dir", "user", "restart", "networks", "labels", "expose", "tmpfs", "init", "tty", "stdin_open",
    "stop_signal", "stop_grace_period", "hostname", "mem_limit", "cpus", "platform", "pull_policy", "profiles",
    "read_only", "cap_drop", "cap_add", "security_opt", "shm_size", "ulimits", "logging", "pids_limit", "sysctls",
    "group_add", "dns", "dns_search", "dns_opt", "annotations", "attach", "domainname", "network_mode",
    "secrets", "configs",
];
const MOUNT: &[&str] = &["type", "source", "target", "read_only", "bind", "volume", "tmpfs"];
const MOUNT_BIND: &[&str] = &["create_host_path"];
const MOUNT_VOLUME: &[&str] = &["nocopy", "subpath"];
const MOUNT_TMPFS: &[&str] = &["size", "mode"];
const PORT: &[&str] = &["mode", "target", "published", "protocol", "host_ip", "name", "app_protocol"];
const HEALTH: &[&str] = &["test", "interval", "timeout", "retries", "start_period", "start_interval", "disable"];
const DEPENDS: &[&str] = &["condition", "required", "restart"];
const SERVICE_NETWORK: &[&str] = &["aliases", OWN_NAME];
/// `false`: the service's own name is no name of it on that network, only its aliases are.
/// Compose leaves the name out of the list it gives the engine; nothing else changes.
const OWN_NAME: &str = "use_service_name_alias";
/// A service network's settings that change nothing on Ducky's networks.
const NETWORK_UNUSED: &[&str] = &["priority", "gw_priority", "interface_name", "mac_address"];
const LOGGING: &[&str] = &["driver", "options"];

/// Ducky's own caps rule here: these are taken out.
const CAPS_RULE: &[&str] = &[
    "mem_reservation", "memswap_limit", "mem_swappiness", "cpu_shares", "cpu_quota", "cpu_period", "cpuset",
    "blkio_config", "oom_score_adj",
];
/// Keys the check knows and refuses, each with what to do instead.
const REFUSED: &[(&str, &str)] = &[
    ("use_api_socket", "it hands the container the engine itself, and with it every other container; no service gets that"),
    ("umask", "Ducky's engine has no such setting; set it in the command: sh -c \"umask 0027 && exec my-program\""),
];
/// What every container of Podman has anyway: only these can be given back.
const DEFAULT_CAPS: &[&str] = &[
    "CHOWN", "DAC_OVERRIDE", "FOWNER", "FSETID", "KILL", "NET_BIND_SERVICE", "SETFCAP", "SETGID", "SETPCAP",
    "SETUID", "SYS_CHROOT",
];
/// Annotations the runtime acts on (`run.oci.keep_original_groups` passes on the PC's groups).
const RUNTIME_ANNOTATIONS: &[&str] = &["run.oci.", "module.wasm.", "io.crun.", "io.container."];
/// `always` becomes this many tries: a container that restarts for ever keeps the VM awake.
const TRIES: u64 = 10;
const MAX_SHM: u64 = 1 << 30;
const MAX_LOG: u64 = 100 << 20;
const MAX_LOG_FILES: u64 = 10;
const MAX_NOFILE: i64 = 262_144;
const MAX_NPROC: i64 = 4096;
/// What a file may ask for over the usual [`PIDS_LIMIT`]: a desktop with five browsers open had
/// 1,950 threads. The memory cap is what stops a runaway program.
const MOST_PIDS: i64 = 8192;

pub fn check(model: &mut Value, ctx: &Ctx, notes: &mut Vec<String>) -> Result<(), String> {
    connect(model, notes)?;
    let allowed = [SERVICE, build_keys::SERVICE, scale::SERVICE].concat();
    for (name, service) in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten() {
        if let Some(service) = service.as_object_mut() {
            take_out(name, service, notes);
        }
        if let Some((key, why)) = REFUSED.iter().find(|(key, _)| service.get(*key).is_some_and(|v| !v.is_null())) {
            return Err(format!("compose key not allowed: {key} ({why})"));
        }
        keys(service, &allowed, "")?;
        labels(service.get("labels"), &format!("services.{name}.labels."))?;
        if let Some(service) = service.as_object_mut() {
            restart(name, service, notes)?;
            tighten(name, service, notes)?;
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
        if let Some(Value::Object(nets)) = service.get_mut("networks") {
            for (net, how) in nets.iter_mut() {
                if let Some(how) = how.as_object_mut() {
                    for key in NETWORK_UNUSED.iter().filter(|key| how.remove(**key).is_some()) {
                        notes.push(format!("{name}: {key} on network {net} not used"));
                    }
                }
                keys(how, SERVICE_NETWORK, "networks.")?;
                if how.get(OWN_NAME).is_some_and(|v| !v.is_null() && !v.is_boolean()) {
                    return Err(format!("networks.{OWN_NAME} not allowed: only true or false"));
                }
            }
        }
        for port in service.get_mut("ports").and_then(Value::as_array_mut).into_iter().flatten() {
            object_or_none(Some(&*port), "ports")?;
            keys(port, PORT, "ports.")?;
            if let Some(other) = port.get("protocol").filter(|p| !p.is_null() && *p != "tcp" && *p != "udp") {
                return Err(format!("port protocol not allowed: {} (only tcp and udp)", other.as_str().unwrap_or("?")));
            }
            // Every entry publishes (a bare target gets a random port): all on loopback only.
            port["host_ip"] = Value::String("127.0.0.1".into());
        }
        for volume in service.get_mut("volumes").and_then(Value::as_array_mut).into_iter().flatten() {
            mount(name, volume, ctx, notes)?;
        }
        keep_host_name(name, service);
    }
    Ok(())
}

/// A service with a named volume keeps its computer name when its container is made anew
/// ([`lasting_host_name`]). Copies stay apart, a name the file sets stays, and on another
/// service's network it has that one's.
fn keep_host_name(name: &str, service: &mut Value) {
    let named = service.get("hostname").is_some_and(|v| !v.is_null());
    let shares = service.get("network_mode").and_then(Value::as_str).is_some_and(|mode| mode.starts_with("service:"));
    let keeps_data = service.get("volumes").and_then(Value::as_array).into_iter().flatten()
        .any(|v| v["type"] == "volume" && v["source"].as_str().is_some_and(|source| !source.is_empty()));
    if !keeps_data || named || shares || scale::copies(service) > 1 {
        return;
    }
    if let Some(host) = lasting_host_name(name) {
        service["hostname"] = host.into();
    }
}

fn mount(name: &str, volume: &mut Value, ctx: &Ctx, notes: &mut Vec<String>) -> Result<(), String> {
    // `config --format json` writes every volume long-form; a short string skips this check.
    let Some(map) = volume.as_object_mut() else {
        return Err(format!("volume of {name} must be long-form: {volume}"));
    };
    let mut unused = map.remove("consistency").is_some();
    // `:z` and `:Z`: SELinux marks, nothing in Ducky's VM reads them.
    unused |= map.get_mut("bind").and_then(Value::as_object_mut).is_some_and(|bind| bind.remove("selinux").is_some());
    if unused {
        let target = map.get("target").and_then(Value::as_str).unwrap_or_default();
        notes.push(format!("{name}: consistency and z marks of {target} not used"));
    }
    keys(volume, MOUNT, "volumes.")?;
    for (sub, allowed) in [("bind", MOUNT_BIND), ("volume", MOUNT_VOLUME), ("tmpfs", MOUNT_TMPFS)] {
        if let Some(options) = volume.get(sub) {
            keys(options, allowed, &format!("volumes.{sub}."))?;
        }
    }
    if let Some(sub) = volume.pointer("/volume/subpath") {
        let ok = sub.as_str().is_some_and(|s| !s.starts_with('/') && !s.contains('\\') && s.split('/').all(|part| part != ".."));
        if !ok {
            return Err(format!("volume subpath not allowed: {sub} (a folder inside the volume, without ..)"));
        }
    }
    match volume.get("type").and_then(Value::as_str) {
        Some("bind") => {
            // Compose 5 leaves this out when it is true, 2.40 did when it was false. Written out,
            // a checked copy says the same to both.
            if let Some(bind) = volume.get_mut("bind").and_then(Value::as_object_mut) {
                bind.entry("create_host_path").or_insert(Value::Bool(true));
            }
            let source = volume.get("source").and_then(Value::as_str).unwrap_or_default().to_string();
            volume["source"] = Value::String(guest(&source, ctx.root, "volume")?);
        }
        Some("volume") | Some("tmpfs") => {}
        other => return Err(format!("volume type not allowed: {}", other.unwrap_or("none"))),
    }
    Ok(())
}

// ---------------------------------------------------------------- how services reach each other

/// The networks a service is on; none with a `network_mode` of its own.
fn networks_of(service: &Value) -> Vec<String> {
    if service.get("network_mode").is_some_and(|mode| !mode.is_null()) {
        return Vec::new();
    }
    match service.get("networks") {
        Some(Value::Object(nets)) if !nets.is_empty() => nets.keys().cloned().collect(),
        _ => vec!["default".into()],
    }
}

/// `network_mode` and `links`, written as the stack's own networks.
fn connect(model: &mut Value, notes: &mut Vec<String>) -> Result<(), String> {
    let project = project(model);
    let Some(services) = model.get_mut("services").and_then(Value::as_object_mut) else { return Ok(()) };
    let names: Vec<String> = services.keys().cloned().collect();
    let (mut links, mut bridged) = (Vec::new(), false);
    for (name, service) in services.iter_mut() {
        let Some(service) = service.as_object_mut() else { continue };
        if let Some(mode) = service.get("network_mode").filter(|mode| !mode.is_null()).cloned() {
            match mode.as_str().unwrap_or_default() {
                "none" => {}
                // The engine's own bridge is shared by every chat: the stack's network instead.
                "bridge" => {
                    service.remove("network_mode");
                    service.entry("networks").or_insert_with(|| json!({"default": null}));
                    bridged = true;
                    notes.push(format!("{name}: network_mode bridge is the stack's own network"));
                }
                other if other.strip_prefix("service:").is_some_and(|to| to != name && names.iter().any(|n| n == to)) => {}
                _ => return Err("compose key not allowed: network_mode".into()),
            }
        }
        match service.remove("links") {
            None | Some(Value::Null) => {}
            Some(Value::Array(items)) => {
                for link in &items {
                    let link = link.as_str().unwrap_or_default();
                    let (to, alias) = link.split_once(':').unwrap_or((link, link));
                    if !names.iter().any(|n| n == to) {
                        return Err(format!("link outside the stack not allowed: {to}"));
                    }
                    let deps = service.entry("depends_on").or_insert_with(|| json!({}));
                    if let Some(deps) = deps.as_object_mut() {
                        deps.entry(to.to_string()).or_insert_with(|| json!({"condition": "service_started", "required": true}));
                    }
                    links.push((name.clone(), to.to_string(), alias.to_string()));
                }
            }
            Some(_) => return Err("links must be long-form: a list of services".into()),
        }
    }
    for (name, to, alias) in links {
        let mine = networks_of(&services[&name]);
        let shared: Vec<String> = networks_of(&services[&to]).into_iter().filter(|net| mine.contains(net)).collect();
        if shared.is_empty() {
            return Err(format!("link without a common network not allowed: {name} and {to}"));
        }
        // A service that keeps its name off a network gets it there after all: the link asks for it.
        let named = |net: &String| services[&to].get("networks").and_then(|nets| nets.get(net)?.get(OWN_NAME)) != Some(&Value::Bool(false));
        if alias == to && shared.iter().all(named) {
            notes.push(format!("{name}: the link to {to} is its name on the stack's network"));
            continue;
        }
        for net in shared {
            let service = &mut services[&to];
            if !service["networks"].is_object() {
                service["networks"] = json!({});
            }
            let how = &mut service["networks"][&net];
            if !how.is_object() {
                *how = json!({});
            }
            if !how["aliases"].is_array() {
                how["aliases"] = json!([]);
            }
            if let Some(aliases) = how["aliases"].as_array_mut().filter(|all| !all.iter().any(|a| a == alias.as_str())) {
                aliases.push(alias.clone().into());
            }
        }
        notes.push(format!("{name}: the link {to}:{alias} is a second name of {to} on the stack's network"));
    }
    if bridged {
        if !model["networks"].is_object() {
            model["networks"] = json!({});
        }
        if model["networks"].get("default").is_none() {
            model["networks"]["default"] = json!({"name": format!("{project}_default")});
        }
    }
    Ok(())
}

/// `dns` of every service, taken out for a project with network rules: its own gate answers
/// names there, and a name server of the file's choice would go around it.
pub fn drop_dns(model: &mut Value) -> Vec<String> {
    let services = model.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten();
    services
        .filter_map(|(name, service)| service.as_object_mut()?.remove("dns").map(|_| format!("{name}: dns not used, this project's network rules answer names")))
        .collect()
}

// ---------------------------------------------------------------- single keys

fn take_out(name: &str, service: &mut Map<String, Value>, notes: &mut Vec<String>) {
    if service.remove("container_name").is_some() {
        notes.push(format!("{name}: container_name not used, Ducky names its containers itself"));
    }
    if service.remove("pull_refresh_after").is_some() {
        notes.push(format!("{name}: pull_refresh_after not used, Ducky pulls an image once; pull it again on the Images page"));
    }
    let gone: Vec<&str> = CAPS_RULE.iter().copied().filter(|key| service.remove(*key).is_some()).collect();
    if !gone.is_empty() {
        notes.push(format!("{name}: {} not used, Ducky's own caps rule here", gone.join(", ")));
    }
}

fn restart(name: &str, service: &mut Map<String, Value>, notes: &mut Vec<String>) -> Result<(), String> {
    let Some(asked) = service.get("restart").and_then(Value::as_str).map(str::to_string) else { return Ok(()) };
    let limited = format!("on-failure:{TRIES}");
    match asked.as_str() {
        "no" | "" => return Ok(()),
        "always" | "unless-stopped" => {
            notes.push(format!(
                "{name}: restart {asked} runs as {TRIES} tries on failure, since Ducky's VM sleeps when idle. Turn on 'Start with Ducky' for a project that should come back."
            ));
        }
        "on-failure" => {}
        other => {
            let tries = other.strip_prefix("on-failure:").and_then(|n| n.parse::<u64>().ok());
            match tries {
                Some(1..=TRIES) => return Ok(()),
                Some(_) => notes.push(format!("{name}: at most {TRIES} tries on failure")),
                None => return Err(format!("restart policy not allowed: {other} (use no, on-failure, always or unless-stopped)")),
            }
        }
    }
    service.insert("restart".into(), limited.into());
    Ok(())
}

/// A string, or a list of strings and numbers, as words.
fn words(value: Option<&Value>, key: &str) -> Result<Vec<String>, String> {
    let word = |item: &Value| match item {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => Ok(number.to_string()),
        _ => Err(format!("{key} not allowed: write it as a list of words")),
    };
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items.iter().map(word).collect(),
        Some(one) => word(one).map(|w| vec![w]),
    }
}

/// `268435456`, `256m`, `1gb`.
pub(super) fn bytes(value: &Value) -> Option<u64> {
    let text = match value {
        Value::Number(number) => return number.as_u64(),
        Value::String(text) => text.trim().to_ascii_lowercase(),
        _ => return None,
    };
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = match text[digits.len()..].trim_end_matches('b') {
        "" => 1u64,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => return None,
    };
    let number = digits.trim().parse::<f64>().ok().filter(|n| *n >= 0.0)?;
    Some((number * unit as f64) as u64)
}

fn whole(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.trim().parse().ok())
}

/// The keys that only tighten or describe, each value checked.
fn tighten(name: &str, service: &mut Map<String, Value>, notes: &mut Vec<String>) -> Result<(), String> {
    for key in ["read_only", "attach"] {
        if service.get(key).is_some_and(|v| !v.is_boolean() && !v.is_null()) {
            return Err(format!("{key} not allowed: only true or false"));
        }
    }
    if service.get("domainname").is_some_and(|v| !v.is_string() && !v.is_null()) {
        return Err("domainname not allowed: write it as text".into());
    }
    words(service.get("cap_drop"), "cap_drop")?;
    for cap in words(service.get("cap_add"), "cap_add")? {
        let plain = cap.to_ascii_uppercase();
        if !DEFAULT_CAPS.contains(&plain.strip_prefix("CAP_").unwrap_or(&plain)) {
            return Err(format!("cap_add not allowed: {cap} (only what a container has anyway: {})", DEFAULT_CAPS.join(", ")));
        }
    }
    for option in words(service.get("security_opt"), "security_opt")? {
        if !["no-new-privileges", "no-new-privileges:true", "no-new-privileges=true"].contains(&option.as_str()) {
            let what = option.split([':', '=']).next().unwrap_or_default();
            return Err(format!("security_opt not allowed: {what} (only no-new-privileges:true)"));
        }
    }
    if let Some(size) = service.get("shm_size").filter(|v| !v.is_null()) {
        if !bytes(size).is_some_and(|size| size <= MAX_SHM) {
            return Err("shm_size not allowed: at most 1 GB".into());
        }
    }
    if let Some(limits) = service.get_mut("ulimits") {
        ulimits(name, limits, notes)?;
    }
    if let Some(asked) = service.get("pids_limit").filter(|v| !v.is_null()) {
        let asked = whole(asked).ok_or("pids_limit not allowed: write a number")?;
        // 0 and -1 are 'no limit' to Compose: Ducky's usual one instead.
        let given = if asked <= 0 { i64::from(PIDS_LIMIT) } else { asked.min(MOST_PIDS) };
        if given != asked {
            notes.push(format!("{name}: pids_limit is {given}, Ducky's {}", if asked <= 0 { "own" } else { "highest" }));
            service.insert("pids_limit".into(), given.into());
        }
    }
    if let Some(all) = service.get("sysctls") {
        sysctls(all)?;
    }
    if let Some(group) = words(service.get("group_add"), "group_add")?.iter().find(|g| g.is_empty() || !g.bytes().all(|b| b.is_ascii_digit())) {
        return Err(format!("group_add not allowed: {group} (only group numbers)"));
    }
    for server in words(service.get("dns"), "dns")? {
        let public = server.parse::<std::net::IpAddr>().is_ok_and(|ip| !crate::tools_web::text::blocked_ip(ip));
        if !public {
            return Err(format!("dns not allowed: {server} (only a public address)"));
        }
    }
    words(service.get("dns_search"), "dns_search")?;
    words(service.get("dns_opt"), "dns_opt")?;
    if let Some(annotations) = service.get("annotations") {
        labels(Some(annotations), &format!("services.{name}.annotations."))?;
        let names: Vec<String> = match annotations {
            Value::Object(map) => map.keys().cloned().collect(),
            other => words(Some(other), "annotations")?,
        };
        if let Some(bad) = names.iter().find(|n| RUNTIME_ANNOTATIONS.iter().any(|p| n.starts_with(p))) {
            return Err(format!("annotations not allowed: {} (the engine acts on it)", bad.split('=').next().unwrap_or_default()));
        }
    }
    if let Some(log) = service.get_mut("logging").filter(|v| !v.is_null()) {
        logging(name, log, notes)?;
    }
    Ok(())
}

/// `nofile` and `nproc`, lowered to Ducky's ceiling.
pub(super) fn ulimits(name: &str, limits: &mut Value, notes: &mut Vec<String>) -> Result<(), String> {
    if limits.is_null() {
        return Ok(());
    }
    let map = limits.as_object_mut().ok_or("ulimits not allowed: write them as names with numbers")?;
    for (key, limit) in map.iter_mut() {
        let most = match key.as_str() {
            "nofile" => MAX_NOFILE,
            "nproc" => MAX_NPROC,
            other => return Err(format!("ulimits not allowed: {other} (only nofile and nproc)")),
        };
        let mut lowered = false;
        let mut lower = |value: &mut Value| -> Result<(), String> {
            let asked = whole(value).ok_or_else(|| format!("ulimits not allowed: {key} needs numbers"))?;
            if asked < 0 || asked > most {
                *value = most.into();
                lowered = true;
            }
            Ok(())
        };
        match limit {
            Value::Object(both) => {
                keys_of_limit(both)?;
                both.values_mut().try_for_each(&mut lower)?;
            }
            one => lower(one)?,
        }
        if lowered {
            notes.push(format!("{name}: ulimit {key} is {most}, Ducky's highest"));
        }
    }
    Ok(())
}

fn keys_of_limit(both: &Map<String, Value>) -> Result<(), String> {
    match both.keys().find(|key| !["soft", "hard"].contains(&key.as_str())) {
        Some(key) => Err(format!("compose key not allowed: ulimits.{key}")),
        None => Ok(()),
    }
}

/// Settings that count only inside the container's own network.
fn sysctls(all: &Value) -> Result<(), String> {
    let pairs: Vec<(String, String)> = match all {
        Value::Null => Vec::new(),
        Value::Object(map) => map.iter().map(|(k, v)| (k.clone(), v.as_str().map_or_else(|| v.to_string(), str::to_string))).collect(),
        list => words(Some(list), "sysctls")?.iter().map(|w| w.split_once('=').map_or((w.clone(), String::new()), |(k, v)| (k.into(), v.into()))).collect(),
    };
    for (key, value) in pairs {
        let numbers: Vec<Option<u32>> = value.split_whitespace().map(|n| n.parse().ok()).collect();
        let ok = match key.as_str() {
            "net.core.somaxconn" => matches!(numbers[..], [Some(1..=65_535)]),
            "net.ipv4.ip_unprivileged_port_start" => matches!(numbers[..], [Some(0..=65_535)]),
            "net.ipv4.ip_local_port_range" => matches!(numbers[..], [Some(low @ 1..=65_535), Some(high @ 1..=65_535)] if low < high),
            "net.ipv6.conf.all.disable_ipv6" => matches!(numbers[..], [Some(0 | 1)]),
            _ => return Err(format!("sysctls not allowed: {key}")),
        };
        if !ok {
            return Err(format!("sysctls not allowed: {key} has a value out of range"));
        }
    }
    Ok(())
}

/// Only `json-file` (`k8s-file` is Podman's own name for it), and never without a size.
fn logging(name: &str, log: &mut Value, notes: &mut Vec<String>) -> Result<(), String> {
    object_or_none(Some(&*log), "logging")?;
    keys(log, LOGGING, "logging.")?;
    match log.get("driver").and_then(Value::as_str) {
        Some("k8s-file") => {}
        None | Some("" | "json-file") => log["driver"] = "json-file".into(),
        Some(other) => return Err(format!("logging not allowed: driver {other} (only json-file)")),
    }
    if !log["options"].is_object() {
        log["options"] = json!({});
    }
    keys(&log["options"], &["max-size", "max-file"], "logging.options.")?;
    let options = &mut log["options"];
    match options.get("max-size").filter(|v| !v.is_null()) {
        None => options["max-size"] = "10m".into(),
        Some(size) => {
            let size = bytes(size).filter(|n| *n > 0).ok_or("logging not allowed: max-size needs a size like 10m")?;
            if size > MAX_LOG {
                options["max-size"] = "100m".into();
                notes.push(format!("{name}: a log file is at most 100 MB"));
            }
        }
    }
    if let Some(files) = options.get("max-file").filter(|v| !v.is_null()) {
        let files = bytes(files).filter(|n| *n > 0).ok_or("logging not allowed: max-file needs a number")?;
        if files > MAX_LOG_FILES {
            options["max-file"] = MAX_LOG_FILES.to_string().into();
            notes.push(format!("{name}: at most {MAX_LOG_FILES} log files"));
        }
    }
    Ok(())
}
