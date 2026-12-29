//! A service's `build` and `develop` keys, and the extra host names of both.

use std::net::IpAddr;
use std::path::Path;

use serde_json::{json, Map, Value};

use super::super::fetch::blocked_ip;
use super::super::vm::build::tag_ok;
use super::{deploy, inside, keys, labels, object_or_none, Ctx};

/// The service keys this file checks.
pub const SERVICE: &[&str] = &["build", "develop", "extra_hosts"];
const BUILD: &[&str] = &[
    "context", "dockerfile", "dockerfile_inline", "args", "target", "secrets", "ssh", "cache_from", "platforms", "labels",
    "additional_contexts", "tags", "pull", "no_cache", "shm_size", "ulimits", "network", "extra_hosts",
];
/// They change nothing about the image itself.
const BUILD_DROPPED: &[&str] = &["cache_to", "provenance", "sbom"];
const BUILD_SECRET: &[&str] = &["source", "target", "uid", "gid", "mode"];
const PLATFORMS: &[&str] = &["linux/amd64", "linux/arm64"];
const MAX_TAGS: usize = 5;
const MAX_INLINE: usize = 1024 * 1024;
const MAX_SHM: f64 = 1024.0 * 1024.0 * 1024.0;
/// The ceilings of a service's own `ulimits`.
const ULIMITS: &[(&str, i64)] = &[("nofile", 1_048_576), ("nproc", 65_536)];

const WATCH: &[&str] = &["action", "path", "target", "ignore", "include", "initial_sync", "exec"];
const WATCH_EXEC: &[&str] = &["command", "user", "working_dir", "environment"];

pub fn check(model: &mut Value, ctx: &Ctx, notes: &mut Vec<String>) -> Result<(), String> {
    for (name, service) in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten() {
        object_or_none(service.get("build"), "build")?;
        if let Some(build) = service.get_mut("build").and_then(Value::as_object_mut) {
            check_build(name, build, ctx, notes)?;
        }
        check_develop(service, ctx)?;
    }
    service_hosts(model, notes)
}

// ---------------------------------------------------------------- build

fn check_build(name: &str, build: &mut Map<String, Value>, ctx: &Ctx, notes: &mut Vec<String>) -> Result<(), String> {
    for key in BUILD_DROPPED {
        if build.remove(*key).is_some_and(|v| !v.is_null()) {
            notes.push(format!("{name}: build.{key} is not used."));
        }
    }
    // An absent key and an empty one are the same to Compose.
    build.retain(|_, value| !value.is_null());
    // Podman can't leave out the cache of one stage: the whole build goes without it, so no
    // stage the file wants fresh is ever an old one.
    if let Some(stages) = build.remove("no_cache_filter") {
        let stages = texts(Some(&stages), "build.no_cache_filter")?;
        if !stages.is_empty() {
            notes.push(format!("{name}: build.no_cache_filter builds every stage without the cache, not only {}.", stages.join(", ")));
            build.insert("no_cache".into(), true.into());
        }
    }
    if let Some(key) = build.keys().find(|key| !BUILD.contains(&key.as_str())) {
        return Err(format!("compose key not allowed: build.{key}"));
    }

    // The compose program reads the build context on the PC: checked, kept a host path.
    let context = build.get("context").and_then(Value::as_str).unwrap_or(".");
    no_address(context, "build context")?;
    let context = inside(context, ctx.root, "build context")?;
    if let Some(file) = build.get("dockerfile").and_then(Value::as_str) {
        if build.contains_key("dockerfile_inline") {
            return Err(format!("build.dockerfile and build.dockerfile_inline exclude each other: {name}"));
        }
        inside(&Path::new(&context).join(file).to_string_lossy(), ctx.root, "dockerfile")?;
    }
    if let Some(text) = build.get("dockerfile_inline") {
        let text = text.as_str().ok_or_else(|| format!("build.dockerfile_inline of {name} must be text"))?;
        if text.len() > MAX_INLINE {
            return Err(format!("build.dockerfile_inline of {name} is too long (at most 1 MB)"));
        }
    }
    for key in ["pull", "no_cache"] {
        if build.get(key).is_some_and(|v| !v.is_boolean()) {
            return Err(format!("build.{key} of {name} must be true or false"));
        }
    }
    if build.get("network").is_some_and(|network| network != "none") {
        return Err("compose key not allowed: build.network".into());
    }
    if let Some(size) = build.get("shm_size") {
        if !deploy::bytes(size).is_some_and(|n| n > 0.0 && n <= MAX_SHM) {
            return Err(format!("build.shm_size not allowed: {size} (at most 1 GB)"));
        }
    }
    labels(build.get("labels"), "build.labels.")?;
    if let Some(limits) = build.get("ulimits") {
        ulimits(limits)?;
    }
    build_tags(build)?;
    build_platforms(build)?;
    build_contexts(build, ctx)?;
    build_secrets(name, build, notes)?;
    build_ssh(build)?;
    build_cache(name, build, notes)?;
    if let Some(hosts) = build.get("extra_hosts") {
        for (host, to) in host_pairs(hosts, "build.extra_hosts")? {
            public(&host, &to, "build.extra_hosts")?;
        }
    }
    Ok(())
}

/// A context that is an address: Compose would fetch it itself, past Ducky's rules.
fn no_address(raw: &str, what: &str) -> Result<(), String> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("://") || ["git@", "github.com/"].iter().any(|start| lower.starts_with(start)) {
        return Err(format!("{what} is an address: {raw} (clone it first, into the sandbox, and name that folder)"));
    }
    Ok(())
}

/// The texts of a list, or of one text alone.
fn texts<'a>(value: Option<&'a Value>, at: &str) -> Result<Vec<&'a str>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(one)) => Ok(vec![one]),
        Some(Value::Array(items)) => {
            items.iter().map(|item| item.as_str().ok_or_else(|| format!("{at} must be a list of texts: {item}"))).collect()
        }
        Some(other) => Err(format!("{at} must be a list of texts: {other}")),
    }
}

/// A name that ends up in an engine's argument: no space, comma, `=` or leading dash.
fn plain(name: &str) -> bool {
    name.len() <= 128
        && name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// An image or repository as an argument: like [`plain`], with its slashes, tag and digest.
fn reference(name: &str) -> bool {
    name.len() <= 512
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-/:@".contains(c))
}

fn ulimits(value: &Value) -> Result<(), String> {
    let map = value.as_object().ok_or_else(|| format!("build.ulimits must be long-form: {value}"))?;
    for (key, limit) in map {
        let Some((_, most)) = ULIMITS.iter().find(|(known, _)| known == key) else {
            return Err(format!("compose key not allowed: build.ulimits.{key}"));
        };
        let at = format!("build.ulimits.{key}");
        let numbers: Vec<&Value> = match limit {
            Value::Object(both) => {
                keys(limit, &["soft", "hard"], &format!("{at}."))?;
                both.values().collect()
            }
            one => vec![one],
        };
        // -1 is 'no limit': above every ceiling.
        if numbers.is_empty() || !numbers.iter().all(|n| n.as_i64().is_some_and(|n| (1..=*most).contains(&n))) {
            return Err(format!("{at} not allowed: {limit} (1 to {most})"));
        }
    }
    Ok(())
}

/// Short names only: a full one could take the place of another chat's or a public image.
fn build_tags(build: &Map<String, Value>) -> Result<(), String> {
    let tags = texts(build.get("tags"), "build.tags")?;
    if tags.len() > MAX_TAGS {
        return Err(format!("too many build.tags: {} (at most {MAX_TAGS})", tags.len()));
    }
    match tags.iter().find(|tag| !tag_ok(tag)) {
        Some(tag) => Err(format!("build.tags not allowed: {tag} (a short name like app:dev, without a registry or a folder)")),
        None => Ok(()),
    }
}

fn build_platforms(build: &Map<String, Value>) -> Result<(), String> {
    match texts(build.get("platforms"), "build.platforms")?.iter().find(|p| !PLATFORMS.contains(p)) {
        Some(platform) => Err(format!("build.platforms not allowed: {platform} (use {})", PLATFORMS.join(" or "))),
        None => Ok(()),
    }
}

/// `name: <folder in the sandbox>`, `docker-image://<image>` or `service:<name>`. That the
/// service exists, and is built first, is `vm::build::contexts`' part.
fn build_contexts(build: &Map<String, Value>, ctx: &Ctx) -> Result<(), String> {
    let at = "build.additional_contexts";
    let pairs: Vec<(&str, &str)> = match build.get("additional_contexts") {
        None => Vec::new(),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(key, to)| to.as_str().map(|to| (key.as_str(), to)).ok_or_else(|| format!("{at}.{key} must be text: {to}")))
            .collect::<Result<_, _>>()?,
        list => texts(list, at)?
            .into_iter()
            .map(|item| item.split_once('=').ok_or_else(|| format!("{at} must be name=folder: {item}")))
            .collect::<Result<_, _>>()?,
    };
    for (key, to) in pairs {
        if !reference(key) {
            return Err(format!("{at} not allowed: {key} is no plain name"));
        }
        if let Some(image) = to.strip_prefix("docker-image://") {
            if !reference(image) {
                return Err(format!("{at}.{key} is no image: {to}"));
            }
        } else if let Some(service) = to.strip_prefix("service:") {
            if !plain(service) {
                return Err(format!("{at}.{key} is no service: {to}"));
            }
        } else {
            no_address(to, &format!("{at}.{key}"))?;
            inside(to, ctx.root, "build context")?;
        }
    }
    Ok(())
}

/// Each becomes `{"source": <saved name>}`: the value is Ducky's saved secret of that name, so
/// what the file says about its own file, owner and mode has nothing to act on.
fn build_secrets(name: &str, build: &mut Map<String, Value>, notes: &mut Vec<String>) -> Result<(), String> {
    let Some(list) = build.get_mut("secrets") else { return Ok(()) };
    let items = list.as_array_mut().ok_or("build.secrets must be a list")?;
    for item in items {
        if !item.is_string() {
            object_or_none(Some(&*item), "build.secrets")?;
            keys(item, BUILD_SECRET, "build.secrets.")?;
        }
        let source = item.as_str().or_else(|| item.get("source")?.as_str()).unwrap_or_default().to_string();
        if !plain(&source) {
            return Err(format!("build.secrets not allowed: \"{source}\" is no name of a saved secret"));
        }
        let target = item.get("target").and_then(Value::as_str).unwrap_or_default();
        if !target.is_empty() && target.strip_prefix("/run/secrets/").unwrap_or(target) != source {
            return Err(format!("build.secrets.target not allowed: {target} (the Dockerfile names it by its own name, id={source})"));
        }
        notes.push(format!("{name}: the build reads the secret {source} saved in Ducky, not one from the file."));
        *item = json!({"source": source});
    }
    Ok(())
}

/// One saved key, by name; never a path or the PC's own agent.
fn build_ssh(build: &mut Map<String, Value>) -> Result<(), String> {
    let Some(value) = build.get("ssh") else { return Ok(()) };
    let names: Vec<String> = match value {
        Value::Object(map) => map
            .iter()
            .map(|(key, path)| match path.as_str() {
                Some(path) if !path.is_empty() => format!("{key}={path}"),
                _ => key.clone(),
            })
            .collect(),
        list => texts(Some(list), "build.ssh")?.into_iter().map(String::from).collect(),
    };
    if let Some(bad) = names.iter().find(|name| !plain(name)) {
        return Err(format!("build.ssh not allowed: {bad} (only the name of a key saved in Ducky, never a path)"));
    }
    if names.len() > 1 {
        return Err(format!("build.ssh not allowed: {} keys (one per build)", names.len()));
    }
    build.insert("ssh".into(), json!(names));
    Ok(())
}

/// One bare repository, as Podman wants it. `type=registry,ref=<repo>` is the same thing.
fn build_cache(name: &str, build: &mut Map<String, Value>, notes: &mut Vec<String>) -> Result<(), String> {
    let mut repos = Vec::new();
    for from in texts(build.get("cache_from"), "build.cache_from")? {
        let repo = if from.contains('=') {
            let parts: Vec<(&str, &str)> = from.split(',').filter_map(|part| part.split_once('=')).collect();
            let part = |key: &str| parts.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
            if part("type") != Some("registry") {
                return Err(format!("build.cache_from not allowed: {from} (only a repository of a registry)"));
            }
            part("ref").unwrap_or_default()
        } else {
            from
        };
        let last = repo.rsplit('/').next().unwrap_or_default();
        if !reference(repo) || last.is_empty() || last.contains(':') || repo.contains('@') {
            return Err(format!("build.cache_from not allowed: {from} (a repository without a tag or digest, like ghcr.io/me/app-cache)"));
        }
        repos.push(repo.to_string());
    }
    if repos.len() > 1 {
        notes.push(format!("{name}: only the first build.cache_from is used: {}.", repos[0]));
        repos.truncate(1);
    }
    if build.contains_key("cache_from") {
        build.insert("cache_from".into(), json!(repos));
    }
    Ok(())
}

// ---------------------------------------------------------------- develop

/// The rules stay as written: `compose_watch` follows the folders on the PC.
fn check_develop(service: &Value, ctx: &Ctx) -> Result<(), String> {
    let Some(develop) = service.get("develop").filter(|d| !d.is_null()) else { return Ok(()) };
    object_or_none(Some(develop), "develop")?;
    keys(develop, &["watch"], "develop.")?;
    let rules = match develop.get("watch") {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Array(rules)) => rules,
        Some(other) => return Err(format!("develop.watch must be a list: {other}")),
    };
    for rule in rules {
        if !rule.is_object() {
            return Err(format!("develop.watch must be long-form: {rule}"));
        }
        keys(rule, WATCH, "develop.watch.")?;
        let text = |key: &str| rule.get(key).and_then(Value::as_str).unwrap_or_default();
        let action = text("action");
        let copies = match action {
            "sync" | "sync+restart" | "sync+exec" => true,
            "restart" => false,
            "rebuild" if service.get("build").is_some_and(Value::is_object) => false,
            "rebuild" => return Err("develop.watch: rebuild needs a build part in the same service".into()),
            other => return Err(format!("develop.watch action not allowed: \"{other}\" (sync, rebuild, restart, sync+restart or sync+exec)")),
        };
        inside(text("path"), ctx.root, "watch path")?;
        let target = text("target");
        if copies && target.is_empty() {
            return Err(format!("develop.watch: {action} of {} needs a target", text("path")));
        }
        if !target.is_empty() && !container_path(target) {
            return Err(format!("develop.watch target not allowed: {target} (a full path in the container)"));
        }
        texts(rule.get("ignore"), "develop.watch.ignore")?;
        texts(rule.get("include"), "develop.watch.include")?;
        if rule.get("initial_sync").is_some_and(|v| !v.is_null() && !v.is_boolean()) {
            return Err("develop.watch.initial_sync must be true or false".into());
        }
        watch_exec(rule.get("exec").filter(|e| !unset(e)), action)?;
    }
    Ok(())
}

fn container_path(path: &str) -> bool {
    path.starts_with('/') && !path.split('/').any(|part| part == "..") && !path.contains('\0')
}

/// Nothing was written there. Compose gives every watch rule an `exec` back, `{"command": null}`
/// for one that has none (its Go struct is never left out of the JSON).
fn unset(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::String(text) => text.is_empty(),
        Value::Array(list) => list.is_empty(),
        Value::Object(map) => map.values().all(unset),
        _ => false,
    }
}

fn watch_exec(exec: Option<&Value>, action: &str) -> Result<(), String> {
    let at = "develop.watch.exec";
    let Some(exec) = exec else {
        return if action == "sync+exec" { Err(format!("{at}.command is missing for sync+exec")) } else { Ok(()) };
    };
    object_or_none(Some(exec), at)?;
    keys(exec, WATCH_EXEC, &format!("{at}."))?;
    if action != "sync+exec" {
        return Err(format!("{at} belongs to the action sync+exec, not {action}"));
    }
    if texts(exec.get("command"), &format!("{at}.command"))?.first().is_none_or(|program| program.is_empty()) {
        return Err(format!("{at}.command is empty"));
    }
    for key in ["user", "working_dir"] {
        if exec.get(key).is_some_and(|v| !v.is_null() && !v.is_string()) {
            return Err(format!("{at}.{key} must be text"));
        }
    }
    if exec.get("user").and_then(Value::as_str).is_some_and(|user| user.starts_with('-')) {
        return Err(format!("{at}.user is no user name"));
    }
    match exec.get("environment") {
        None | Some(Value::Null) | Some(Value::Object(_)) => Ok(()),
        list => texts(list, &format!("{at}.environment")).map(drop),
    }
}

// ---------------------------------------------------------------- extra_hosts

/// `name=address` pairs: Compose writes a list; a map (of one or several addresses) is read too.
fn host_pairs(value: &Value, at: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    match value {
        Value::Object(map) => {
            for (host, to) in map {
                for to in texts(Some(to), at)? {
                    out.push((host.clone(), to.to_string()));
                }
            }
        }
        list => {
            for item in texts(Some(list), at)? {
                let (host, to) = item.split_once('=').or_else(|| item.split_once(':')).ok_or_else(|| format!("{at} must be name=address: {item}"))?;
                out.push((host.to_string(), to.to_string()));
            }
        }
    }
    match out.iter().find(|(host, _)| !plain(host)) {
        Some((host, _)) => Err(format!("{at} not allowed: {host} is no host name")),
        None => Ok(out),
    }
}

/// A public address passes. The PC (`host-gateway`), its home network and loopback don't.
fn public(host: &str, to: &str, at: &str) -> Result<(), String> {
    let bare = to.strip_prefix('[').and_then(|t| t.strip_suffix(']')).unwrap_or(to);
    match bare.parse::<IpAddr>() {
        Ok(ip) if !blocked_ip(ip) => Ok(()),
        _ => Err(format!("{at} not allowed: {host} -> {to} (only a public address, or for a running service the name of one in this stack)")),
    }
}

/// A service's own `extra_hosts`. One that names a service of this stack becomes that service's
/// alias on the networks both are in; a shared network of other chats never gets one.
fn service_hosts(model: &mut Value, notes: &mut Vec<String>) -> Result<(), String> {
    let at = "extra_hosts";
    let own: Vec<String> = model.get("services").and_then(Value::as_object).map(|s| s.keys().cloned().collect()).unwrap_or_default();
    for name in &own {
        let Some(value) = model["services"][name].get(at).filter(|v| !v.is_null()) else { continue };
        let (named, addresses): (Vec<_>, Vec<_>) = host_pairs(value, at)?.into_iter().partition(|(_, to)| own.contains(to));
        for (host, to) in &addresses {
            public(host, to, at)?;
        }
        if named.is_empty() {
            continue;
        }
        for (host, to) in &named {
            let shared: Vec<String> = network_names(&model["services"][name])
                .into_iter()
                .filter(|net| network_names(&model["services"][to]).contains(net))
                .filter(|net| !model.get("networks").and_then(|n| n.get(net)?.get("external")).is_some_and(|e| e != false))
                .collect();
            if shared.is_empty() {
                return Err(format!("{at} not allowed: {host} -> {to} ({name} and {to} share no network of this stack)"));
            }
            alias(&mut model["services"][to], &shared, host);
            notes.push(format!("{name}: {host} is another name of {to} in this stack."));
        }
        let left: Vec<String> = addresses.iter().map(|(host, to)| format!("{host}={to}")).collect();
        model["services"][name][at] = json!(left);
    }
    Ok(())
}

/// The networks a service is in; one that names none is in `default`.
fn network_names(service: &Value) -> Vec<String> {
    match service.get("networks") {
        Some(Value::Object(map)) if !map.is_empty() => map.keys().cloned().collect(),
        Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).map(String::from).collect(),
        _ if service.get("network_mode").is_some_and(|mode| !mode.is_null()) => Vec::new(),
        _ => vec!["default".into()],
    }
}

fn alias(service: &mut Value, networks: &[String], host: &str) {
    if !service["networks"].is_object() {
        service["networks"] = Value::Object(network_names(service).into_iter().map(|net| (net, Value::Null)).collect());
    }
    for net in networks {
        let entry = &mut service["networks"][net];
        if !entry["aliases"].is_array() {
            entry["aliases"] = json!([]);
        }
        if let Some(list) = entry["aliases"].as_array_mut().filter(|list| !list.iter().any(|known| known == host)) {
            list.push(json!(host));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sandbox() -> PathBuf {
        let root = std::env::temp_dir().join(format!("ducky-build-keys-{}", crate::api::uuid4()));
        std::fs::create_dir_all(root.join("work").join("web")).unwrap();
        root
    }

    /// The model after the check, and the notes.
    fn run(services: Value, root: &Path) -> Result<(Value, Vec<String>), String> {
        let mut model = json!({"name": "shop", "services": services, "networks": {"default": {"name": "shop_default"}, "team": {"external": true}}});
        let mut notes = Vec::new();
        check(&mut model, &Ctx { root, joined: &[], volumes: &[] }, &mut notes)?;
        Ok((model, notes))
    }

    /// One service whose build has `extra` beside its folder.
    fn build(extra: Value, root: &Path) -> Result<(Value, Vec<String>), String> {
        let mut build = json!({"context": root.join("work").to_string_lossy()});
        build.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        run(json!({"api": {"build": build}}), root).map(|(model, notes)| (model["services"]["api"]["build"].clone(), notes))
    }

    fn done(root: &Path) {
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn good_build_keys_pass_unchanged() {
        let root = sandbox();
        for extra in [
            json!({"dockerfile": "Dockerfile", "target": "dev", "args": {"MODE": "fast"}}),
            json!({"pull": true, "no_cache": false, "network": "none"}),
            json!({"shm_size": "67108864", "ulimits": {"nproc": 1024, "nofile": {"soft": 1024, "hard": 65536}}}),
            json!({"labels": {"app": "shop"}, "tags": ["app:dev", "app"]}),
            json!({"platforms": ["linux/amd64", "linux/arm64"], "cache_from": ["ghcr.io/me/shop-cache"], "ssh": ["default"]}),
            json!({"secrets": [{"source": "npm"}], "extra_hosts": ["mirror=1.1.1.1"]}),
            json!({"additional_contexts": {"shared": root.join("work").join("web").to_string_lossy(), "base": "docker-image://alpine:3.20", "lib": "service:lib"}}),
        ] {
            let (after, _) = build(extra.clone(), &root).unwrap_or_else(|why| panic!("{extra}: {why}"));
            for (key, value) in extra.as_object().unwrap() {
                assert_eq!(&after[key], value, "{key}");
            }
        }
        done(&root);
    }

    #[test]
    fn bad_build_values_are_refused() {
        let root = sandbox();
        for (extra, said) in [
            (json!({"shm_size": "2g"}), "build.shm_size not allowed"),
            (json!({"ulimits": {"nofile": -1}}), "build.ulimits.nofile not allowed"),
            (json!({"ulimits": {"memlock": 1}}), "compose key not allowed: build.ulimits.memlock"),
            (json!({"labels": {"ducky.token": "x"}}), "reserved label not allowed"),
            (json!({"tags": ["a", "b", "c", "d", "e", "f"]}), "too many build.tags"),
            (json!({"tags": ["ducky-other/app"]}), "build.tags not allowed"),
            (json!({"platforms": ["windows/amd64"]}), "build.platforms not allowed"),
            (json!({"cache_from": ["ghcr.io/me/app:latest"]}), "build.cache_from not allowed"),
            (json!({"cache_from": ["type=local,src=/etc"]}), "build.cache_from not allowed"),
            (json!({"secrets": [{"source": "npm,src=/etc/passwd"}]}), "build.secrets not allowed"),
            (json!({"secrets": [{"source": "npm", "target": "token"}]}), "build.secrets.target not allowed"),
            (json!({"ssh": ["default=/home/me/.ssh/id_rsa"]}), "build.ssh not allowed"),
            (json!({"ssh": {"default": "/run/agent.sock"}}), "build.ssh not allowed"),
            (json!({"additional_contexts": {"up": std::env::temp_dir().to_string_lossy()}}), "build context outside the sandbox"),
            (json!({"additional_contexts": {"far": "https://github.com/a/b.git"}}), "build.additional_contexts.far is an address"),
            (json!({"pull": "yes"}), "build.pull"),
        ] {
            let why = build(extra.clone(), &root).unwrap_err();
            assert!(why.starts_with(said), "{extra}: {why}");
        }
        done(&root);
    }

    #[test]
    fn an_inline_dockerfile_passes() {
        let root = sandbox();
        let inline = json!({"dockerfile_inline": "FROM alpine\nRUN true\n"});
        assert_eq!(build(inline.clone(), &root).unwrap().0["dockerfile_inline"], inline["dockerfile_inline"]);
        let both = json!({"dockerfile_inline": "FROM alpine", "dockerfile": "Dockerfile"});
        assert!(build(both, &root).unwrap_err().contains("exclude each other"));
        done(&root);
    }

    #[test]
    fn a_build_on_the_host_network_is_refused() {
        let root = sandbox();
        for network in ["host", "default", "container:db"] {
            assert_eq!(build(json!({"network": network}), &root).unwrap_err(), "compose key not allowed: build.network");
        }
        for key in ["privileged", "entitlements", "isolation"] {
            assert_eq!(build(json!({key: true}), &root).unwrap_err(), format!("compose key not allowed: build.{key}"));
        }
        done(&root);
    }

    #[test]
    fn a_git_address_says_clone_it_first() {
        let root = sandbox();
        for context in ["https://github.com/a/b.git#main", "git@github.com:a/b.git", "github.com/a/b", "ssh://git@host/a"] {
            assert!(run(json!({"api": {"build": {"context": context}}}), &root).unwrap_err().contains("clone it first"), "{context}");
        }
        done(&root);
    }

    #[test]
    fn cache_to_provenance_and_sbom_go_with_a_note() {
        let root = sandbox();
        let (after, notes) = build(json!({"cache_to": ["type=local,dest=/x"], "provenance": true, "sbom": true}), &root).unwrap();
        assert_eq!(after.as_object().unwrap().len(), 1, "{after}");
        assert_eq!(notes.len(), 3, "{notes:?}");
        let (after, notes) = build(json!({"cache_from": ["type=registry,ref=ghcr.io/me/a", "ghcr.io/me/b"]}), &root).unwrap();
        assert_eq!(after["cache_from"], json!(["ghcr.io/me/a"]));
        assert_eq!(notes.len(), 1, "{notes:?}");
        done(&root);
    }

    #[test]
    fn a_stage_without_cache_is_a_build_without_cache() {
        let root = sandbox();
        for stages in [json!(["deps"]), json!("deps")] {
            let (after, notes) = build(json!({"no_cache_filter": stages, "no_cache": false}), &root).unwrap();
            assert!(after.get("no_cache_filter").is_none() && after["no_cache"] == true, "{after}");
            assert!(notes[0].contains("not only deps"), "{notes:?}");
        }
        let (after, notes) = build(json!({"no_cache_filter": []}), &root).unwrap();
        assert!(after.get("no_cache").is_none() && notes.is_empty(), "{after}");
        assert!(build(json!({"no_cache_filter": {"a": 1}}), &root).is_err());
        done(&root);
    }

    /// One service with `rules` to watch.
    fn watch(rules: Value, root: &Path) -> Result<Value, String> {
        let web = json!({"build": {"context": root.join("work").to_string_lossy()}, "develop": {"watch": rules}});
        run(json!({"web": web}), root).map(|(model, _)| model["services"]["web"]["develop"]["watch"].clone())
    }

    #[test]
    fn dockers_watch_example_passes_unchanged() {
        let root = sandbox();
        let at = |file: &str| root.join("work").join(file).to_string_lossy().into_owned();
        let rules = json!([
            {"action": "sync", "path": at("web"), "target": "/src/web", "initial_sync": true, "ignore": ["node_modules/"]},
            {"action": "rebuild", "path": at("package.json")},
            {"action": "restart", "path": at("app.conf"), "include": ["*.conf"]},
            {"action": "sync+restart", "path": at("proxy"), "target": "/etc/nginx/conf.d"},
            {"action": "sync+exec", "path": at("conf"), "target": "/etc/app",
             "exec": {"command": ["app", "reload"], "user": "app", "working_dir": "/srv", "environment": {"A": "b"}}},
        ]);
        assert_eq!(watch(rules.clone(), &root), Ok(rules));
        done(&root);
    }

    #[test]
    fn a_plain_sync_rule_of_compose_is_taken() {
        let root = sandbox();
        let web = root.join("work").join("web").to_string_lossy().into_owned();
        // `docker compose config --format json` of files that never name `exec`.
        for exec in [json!({"command": null}), json!({}), json!({"command": [], "user": "", "privileged": false, "environment": {}})] {
            let rules = json!([
                {"path": web, "action": "sync", "target": "/src/web", "exec": exec},
                {"path": web, "action": "rebuild", "exec": exec},
                {"path": web, "action": "restart", "exec": exec},
                {"path": web, "action": "sync+restart", "target": "/src/web", "exec": exec},
            ]);
            assert_eq!(watch(rules.clone(), &root), Ok(rules), "{exec}");
            // The one action that runs a command still needs it.
            let why = watch(json!([{"path": web, "action": "sync+exec", "target": "/src/web", "exec": exec}]), &root).unwrap_err();
            assert_eq!(why, "develop.watch.exec.command is missing for sync+exec", "{exec}");
        }
        // What somebody did write is never read as nothing.
        let asks = json!([{"path": web, "action": "sync", "target": "/src/web", "exec": {"command": null, "privileged": true}}]);
        assert_eq!(watch(asks, &root).unwrap_err(), "compose key not allowed: develop.watch.exec.privileged");
        done(&root);
    }

    #[test]
    fn a_watch_path_outside_the_sandbox_is_refused() {
        let root = sandbox();
        let up = root.join("work").join("..").join("..").to_string_lossy().into_owned();
        for path in [up, std::env::temp_dir().to_string_lossy().into_owned(), String::new()] {
            let why = watch(json!([{"action": "sync", "path": path, "target": "/x"}]), &root).unwrap_err();
            assert!(why.starts_with("watch path outside the sandbox"), "{path}: {why}");
        }
        let web = root.join("work").join("web").to_string_lossy().into_owned();
        for (rule, said) in [
            (json!({"action": "copy", "path": web}), "develop.watch action not allowed"),
            (json!({"action": "sync", "path": web}), "develop.watch: sync"),
            (json!({"action": "sync", "path": web, "target": "/a/../etc"}), "develop.watch target not allowed"),
            (json!({"action": "sync", "path": web, "target": "/a", "poll": 1}), "compose key not allowed: develop.watch.poll"),
        ] {
            let why = watch(json!([rule]), &root).unwrap_err();
            assert!(why.starts_with(said), "{why}");
        }
        let no_build = json!({"web": {"image": "a", "develop": {"watch": [{"action": "rebuild", "path": web}]}}});
        assert!(run(no_build, &root).unwrap_err().contains("needs a build"));
        done(&root);
    }

    #[test]
    fn a_privileged_watch_command_is_refused() {
        let root = sandbox();
        let web = root.join("work").join("web").to_string_lossy().into_owned();
        let rule = |action: &str, exec: Value| json!([{"action": action, "path": web, "target": "/a", "exec": exec}]);
        let said = watch(rule("sync+exec", json!({"command": ["sh"], "privileged": true})), &root).unwrap_err();
        assert_eq!(said, "compose key not allowed: develop.watch.exec.privileged");
        assert!(watch(rule("sync+exec", json!({"command": []})), &root).is_err());
        assert!(watch(rule("sync+exec", Value::Null), &root).is_err(), "sync+exec without a command");
        assert!(watch(rule("sync", json!({"command": ["sh"]})), &root).is_err(), "a command nothing would run");
        done(&root);
    }

    #[test]
    fn extra_hosts_to_the_host_gateway_is_refused() {
        let root = sandbox();
        for to in ["host-gateway", "192.168.1.10", "10.0.0.1", "127.0.0.1", "169.254.169.254", "[::1]", "fd00::1", "nowhere"] {
            let service = run(json!({"api": {"image": "a", "extra_hosts": [format!("pc={to}")]}}), &root).unwrap_err();
            assert!(service.starts_with("extra_hosts not allowed: pc"), "{to}: {service}");
            assert!(build(json!({"extra_hosts": [format!("pc={to}")]}), &root).unwrap_err().starts_with("build.extra_hosts not allowed: pc"), "{to}");
        }
        let fine = json!({"api": {"image": "a", "extra_hosts": ["dns=1.1.1.1", "dns6=2606:4700:4700::1111"]}});
        assert_eq!(run(fine.clone(), &root).unwrap().0["services"], fine);
        done(&root);
    }

    #[test]
    fn extra_hosts_to_a_service_is_its_other_name() {
        let root = sandbox();
        let hosts = json!(["database=db", "dns=1.1.1.1"]);
        let (model, notes) = run(json!({
            "api": {"image": "a", "extra_hosts": hosts, "networks": {"default": null, "team": null}},
            "db": {"image": "b", "networks": {"default": null, "team": null}}}), &root).unwrap();
        assert_eq!(model["services"]["api"]["extra_hosts"], json!(["dns=1.1.1.1"]));
        assert_eq!(model["services"]["db"]["networks"], json!({"default": {"aliases": ["database"]}, "team": null}), "no name on a shared network");
        assert_eq!(notes.len(), 1, "{notes:?}");
        let apart = json!({
            "api": {"image": "a", "extra_hosts": ["database=db"], "networks": {"team": null}},
            "db": {"image": "b", "networks": {"team": null}}});
        assert!(run(apart, &root).unwrap_err().contains("share no network"));
        done(&root);
    }
}
