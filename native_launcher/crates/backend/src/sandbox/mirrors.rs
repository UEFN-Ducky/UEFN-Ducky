//! Registry mirrors, and how much of Docker Hub's pull limit is left.
//!
//! A mirror stands in for one registry (`docker.io` → `mirror.firm/dockerhub`) and is asked
//! first; the original is asked when the mirror fails, unless that is switched off. It is written
//! into Ducky's own registry settings inside the VM, so every pull there follows it: images,
//! `FROM` lines of builds and the clusters' node images. Nothing on the PC changes.
//!
//! A mirror's sign-in is its own saved entry: it never sees Docker Hub's.

#![allow(clippy::disallowed_methods)] // files, the credential store and the VM: only inside spawn_blocking

use std::path::PathBuf;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::panel::{refusal, unsupported};
use super::proxy::{into_each, machines_up, vm_sh, Found, Place};
use super::registry::{OsVault, Secret, Vault};
use crate::api::Api;

type Fields = Map<String, Value>;

const HUB: &str = "docker.io";
/// Beside Ducky's `ducky.conf` / `50-ducky.conf`, which only say how short names resolve.
const VM_FILE: &str = "/etc/containers/registries.conf.d/90-ducky-mirrors.conf";
/// Docker's own way to read the limit without using any of it.
const LIMIT_TOKEN: &str = "https://auth.docker.io/token?service=registry.docker.io&scope=repository:ratelimitpreview/test:pull";
const LIMIT_IMAGE: &str = "https://registry-1.docker.io/v2/ratelimitpreview/test/manifests/latest";

/// `host[:port]`, and for a mirror a path behind it. Only these characters: the text goes into a
/// settings file and a shell line.
static HOST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9]([a-z0-9.-]*[a-z0-9])?(:[0-9]{1,5})?$").expect("host"));
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9]([a-z0-9.-]*[a-z0-9])?(:[0-9]{1,5})?(/[a-z0-9]+([._-]+[a-z0-9]+)*)*$").expect("address"));

#[derive(Clone, Debug, PartialEq, Eq)]
struct Mirror {
    registry: String,
    /// `mirror.firm/dockerhub`, no scheme.
    address: String,
    /// Plain http: only this PC's own, or after the person's yes.
    plain: bool,
    /// The original is asked when the mirror fails.
    fallback: bool,
    user: String,
}

impl Mirror {
    fn host(&self) -> &str {
        self.address.split('/').next().unwrap_or_default()
    }

    fn key(&self) -> String {
        format!("mirror:{}:{}", self.registry, self.host())
    }

    fn json(&self) -> Value {
        json!({"registry": self.registry, "address": self.address, "http": self.plain, "fallback": self.fallback, "user": self.user})
    }

    fn from_json(value: &Value) -> Option<Mirror> {
        let text = |key: &str| value[key].as_str().unwrap_or_default().to_string();
        let mirror = Mirror { registry: text("registry"), address: text("address"), plain: value["http"] == true, fallback: value["fallback"] != false, user: text("user") };
        // The file could have been edited by hand: the same check as a typed one.
        (HOST.is_match(&mirror.registry) && ADDRESS.is_match(&mirror.address)).then_some(mirror)
    }
}

/// What the person typed, checked. Err: (code, words); `confirm` is a question.
fn typed(values: &Value) -> Result<Mirror, (&'static str, String)> {
    let text = |key: &str| values[key].as_str().unwrap_or_default().trim().trim_end_matches('/').to_string();
    let registry = match text("registry").to_lowercase().trim_start_matches("https://") {
        "" | "docker" | "hub" | "hub.docker.com" | "index.docker.io" | "registry-1.docker.io" => HUB.to_string(),
        other => other.to_string(),
    };
    if !HOST.is_match(&registry) {
        return Err(("invalid", format!("{registry} is not a registry. Write its host, like docker.io or ghcr.io.")));
    }
    let raw = text("address").to_lowercase();
    let (plain, address) = match (raw.strip_prefix("http://"), raw.strip_prefix("https://")) {
        (Some(rest), _) => (true, rest),
        (_, Some(rest)) => (false, rest),
        _ => (false, raw.as_str()),
    };
    if !ADDRESS.is_match(address) {
        return Err(("invalid", "That is not a mirror's address. Write it like mirror.firm/dockerhub.".into()));
    }
    let mirror = Mirror { registry, address: address.to_string(), plain, fallback: values["fallback"] != false, user: text("user") };
    if mirror.host() == mirror.registry && !mirror.address.contains('/') {
        return Err(("invalid", "A mirror needs another address than the registry itself.".into()));
    }
    if mirror.user.contains(':') {
        return Err(("invalid", "A user name can't have a ':' in it.".into()));
    }
    let name = mirror.host().split(':').next().unwrap_or_default();
    let here = name == "localhost" || name.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback());
    if plain && !here && values["yes"] != true {
        return Err(("confirm", format!("{} uses plain http: anyone on the way can read the pulls and change the images. Use it anyway?", mirror.host())));
    }
    Ok(mirror)
}

// ---------------------------------------------------------------- the VM's registry settings

/// Podman's `[[registry]]` entries. With the original as the way out, the mirror is listed before
/// it; without, the registry's place simply is the mirror's.
fn registries_conf(mirrors: &[Mirror]) -> String {
    mirrors
        .iter()
        .map(|m| {
            let (registry, address) = (json!(m.registry), json!(m.address));
            if m.fallback {
                format!("[[registry]]\nprefix = {registry}\nlocation = {registry}\n[[registry.mirror]]\nlocation = {address}\ninsecure = {}\n\n", m.plain)
            } else {
                format!("[[registry]]\nprefix = {registry}\nlocation = {address}\ninsecure = {}\n\n", m.plain)
            }
        })
        .collect()
}

/// The mirrors into `machine`, which is up. Podman reads the file at each pull. Blocks.
pub(super) fn put_into(machine: &super::vm::Machine) -> Result<(), String> {
    let script = format!("set -e; umask 022; mkdir -p /etc/containers/registries.conf.d; cat > {VM_FILE}.new; if [ -s {VM_FILE}.new ]; then mv -f {VM_FILE}.new {VM_FILE}; else rm -f {VM_FILE}.new {VM_FILE}; fi");
    vm_sh(machine, true, &script, registries_conf(&load()).into_bytes(), Duration::from_secs(60)).map(drop)
}

/// [`put_into`] every machine that is up. Ok(false): none is, and the next start does it
/// (`proxy::at_vm_start`).
pub async fn apply_to_vm() -> Result<bool, String> {
    tokio::task::spawn_blocking(|| into_each(put_into)).await.map_err(|error| error.to_string())?
}

// ---------------------------------------------------------------- for the pull

/// The sign-ins of `registry`'s mirror for a pull's auth file: `(host, user:password)`. Podman
/// picks by host, so the registry's own login never goes to the mirror, nor this one to it. Blocks.
pub fn logins_for(registry: &str) -> Vec<(String, Secret)> {
    let vault = vault();
    load()
        .iter()
        .filter(|m| m.registry == registry && !m.user.is_empty())
        .filter_map(|m| {
            let password = vault.get(&m.key()).ok().flatten()?;
            Some((m.host().to_string(), Secret::new(format!("{}:{}", m.user, password.expose()))))
        })
        .collect()
}

/// `registry` has a mirror over plain http the person said yes to: `--tls-verify=true` in the
/// pull would overrule it, so the pull leaves that word out. The registry itself is asked over
/// https all the same. Blocks.
pub fn plain_http(registry: &str) -> bool {
    load().iter().any(|m| m.registry == registry && m.plain)
}

/// Podman's words about a failed pull from `registry`, when a mirror or Docker Hub's limit is the
/// reason: a refusal with its way out. None: another reason. Blocks.
pub fn explain(registry: &str, said: &str) -> Option<Value> {
    explain_with(load().iter().find(|m| m.registry == registry), registry, said)
}

fn explain_with(mirror: Option<&Mirror>, registry: &str, said: &str) -> Option<Value> {
    let lower = said.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    if registry == HUB && has(&["toomanyrequests", "too many requests", "pull rate limit"]) {
        return Some(refusal(
            "busy",
            "Docker Hub says: too many requests. It limits how many images one address may pull without a sign-in.".into(),
            Some("Sign in to docker.io on the Images page, or set a mirror for docker.io in the sandbox settings."),
        ));
    }
    let mirror = mirror.filter(|m| lower.contains(m.host()))?;
    if has(&["x509", "certificate"]) {
        return Some(refusal(
            "invalid",
            format!("The mirror {} has a certificate the Linux VM doesn't trust.", mirror.host()),
            Some("Switch your company's certificate on under Certificates first, then try again."),
        ));
    }
    if has(&["unauthorized", "authentication required", "denied"]) {
        return Some(refusal("forbidden", format!("The mirror {} wants a sign-in of its own.", mirror.host()), Some("Type its user name and password beside the mirror.")));
    }
    None
}

// ---------------------------------------------------------------- where it is kept

fn folder() -> PathBuf {
    crate::app_data_dir().join("sandbox").join("mirrors")
}

fn vault() -> OsVault {
    OsVault::new(folder())
}

fn load() -> Vec<Mirror> {
    let list: Vec<Value> = std::fs::read(folder().join("mirrors.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();
    list.iter().filter_map(Mirror::from_json).collect()
}

fn store(mirrors: &[Mirror]) -> Result<(), String> {
    let list: Vec<Value> = mirrors.iter().map(Mirror::json).collect();
    std::fs::create_dir_all(folder()).and_then(|()| std::fs::write(folder().join("mirrors.json"), json!(list).to_string())).map_err(|error| error.to_string())
}

/// One mirror per registry: a new one takes the old one's place, and its saved password goes
/// unless it is the same mirror and user.
fn save(mirror: Mirror, password: Option<&str>) -> Result<(), String> {
    let (mut all, vault) = (load(), vault());
    if let Some(old) = all.iter().find(|m| m.registry == mirror.registry) {
        if old.host() != mirror.host() || old.user != mirror.user {
            vault.remove(&old.key())?;
        }
    }
    if let Some(password) = password.filter(|password| !password.is_empty() && !mirror.user.is_empty()) {
        vault.put(&mirror.key(), &Secret::new(password)).map_err(|why| format!("The password can't be saved on this PC: {why}"))?;
    }
    all.retain(|m| m.registry != mirror.registry);
    all.push(mirror);
    all.sort_by(|a, b| a.registry.cmp(&b.registry));
    store(&all)
}

fn remove(registry: &str) -> Result<(), String> {
    let (gone, kept): (Vec<Mirror>, Vec<Mirror>) = load().into_iter().partition(|m| m.registry == registry);
    for mirror in &gone {
        vault().remove(&mirror.key())?;
    }
    store(&kept)
}

fn list() -> Value {
    let vault = vault();
    let rows: Vec<Value> = load()
        .iter()
        .map(|m| {
            let mut row = m.json();
            row["signed_in"] = json!(matches!(vault.get(&m.key()), Ok(Some(_))));
            row
        })
        .collect();
    json!({"ok": true, "mirrors": rows})
}

/// Whether the VM reaches a mirror just saved: what is wrong, in words, or None.
fn try_mirror(mirror: &Mirror) -> Option<String> {
    let scheme = if mirror.plain { "http" } else { "https" };
    // Any answer will do (401 is a registry's usual one): only the way there is tried.
    // Any machine that is up: all have the same way out.
    let machine = machines_up().into_iter().next()?;
    let said = vm_sh(&machine, false, &format!("curl -sS -m 10 -o /dev/null {scheme}://{}/v2/ 2>&1", mirror.host()), Vec::new(), Duration::from_secs(30)).err()?;
    let known = explain_with(Some(mirror), &mirror.registry, &format!("{} {said}", mirror.host()));
    Some(match known {
        Some(known) => format!("{} {}", known["error"].as_str().unwrap_or_default(), known["fix"].as_str().unwrap_or_default()),
        None => format!("The Linux VM can't reach {}: {said}", mirror.host()),
    })
}

// ---------------------------------------------------------------- Docker Hub's limit

/// `100;w=21600`: how many, and in how many seconds.
fn limit_header(text: &str) -> Option<(u64, u64)> {
    let (count, rest) = text.split_once(';').unwrap_or((text, ""));
    Some((count.trim().parse().ok()?, rest.trim().strip_prefix("w=").and_then(|seconds| seconds.parse().ok()).unwrap_or(21_600)))
}

/// How many pulls without a sign-in Docker Hub still gives this address. Asking uses none.
async fn hub_limit() -> Result<Value, String> {
    let found = Found::now(Place::Downloads).await;
    let way = super::fetch::way_to(&found, LIMIT_TOKEN, 20.0).await?;
    let answer = match way.client.get(way.url.clone()).send().await {
        Ok(answer) => answer.text().await.map_err(|error| error.to_string())?,
        Err(error) => return Err(way.pick.explain(&way.url, &super::proxy::whole_error(&error)).await),
    };
    let token = serde_json::from_str::<Value>(&answer).ok().and_then(|answer| answer["token"].as_str().map(String::from)).ok_or("Docker Hub gave no answer about its limit.")?;
    let way = super::fetch::way_to(&found, LIMIT_IMAGE, 20.0).await?;
    let answer = way.client.head(way.url.clone()).bearer_auth(token).send().await.map_err(|error| super::proxy::whole_error(&error))?;
    let header = |name: &str| answer.headers().get(name).and_then(|value| value.to_str().ok()).and_then(limit_header);
    Ok(match (header("ratelimit-limit"), header("ratelimit-remaining")) {
        (Some((most, seconds)), Some((left, _))) => json!({"ok": true, "limit": most, "left": left, "hours": seconds / 3600}),
        // No such header: this address has no limit now.
        _ => json!({"ok": true, "limit": null, "left": null}),
    })
}

// ---------------------------------------------------------------- the tab

/// The tab's calls; `name` is the panel method. `action`: `list`, `save` (`registry`, `address`,
/// `fallback`, `user`, `password`, `yes`), `remove` (`registry`) or `limit`.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if let Some(later) = super::platform_notice::later_here("mirrors") {
        return later;
    }
    let values = args.get("values").cloned().unwrap_or(Value::Null);
    let blocked = |error: tokio::task::JoinError| refusal("unknown", error.to_string(), None);
    let mut saved = None;
    match args.get("action").and_then(Value::as_str).unwrap_or_default() {
        "list" => return tokio::task::spawn_blocking(list).await.unwrap_or_else(blocked),
        "limit" => return hub_limit().await.unwrap_or_else(|why| refusal("disconnected", why, None)),
        "save" => {
            let mirror = match typed(&values) {
                Ok(mirror) => mirror,
                Err((code, words)) => {
                    let mut no = refusal("invalid", words.clone(), None);
                    if code == "confirm" {
                        no["ask"] = json!(words);
                    }
                    return no;
                }
            };
            saved = Some(mirror.clone());
            match tokio::task::spawn_blocking(move || save(mirror, values["password"].as_str())).await {
                Ok(Ok(())) => {}
                Ok(Err(why)) => return refusal("invalid", why, None),
                Err(error) => return blocked(error),
            }
        }
        "remove" => {
            let registry = values["registry"].as_str().unwrap_or_default().to_string();
            match tokio::task::spawn_blocking(move || remove(&registry)).await {
                Ok(Ok(())) => {}
                Ok(Err(why)) => return refusal("invalid", why, None),
                Err(error) => return blocked(error),
            }
        }
        _ => return unsupported(name),
    }
    let note = match apply_to_vm().await {
        Ok(true) => match saved {
            Some(mirror) => tokio::task::spawn_blocking(move || try_mirror(&mirror)).await.ok().flatten(),
            None => None,
        },
        Ok(false) => Some("The Linux VM is off: it gets this at its next start.".into()),
        Err(why) => Some(format!("Saved, but the Linux VM did not take it: {why}")),
    };
    let mut out = tokio::task::spawn_blocking(list).await.unwrap_or_else(blocked);
    if let Some(note) = note {
        out["note"] = json!(note);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mirror(values: Value) -> Mirror {
        typed(&values).unwrap()
    }

    #[test]
    fn the_mirror_is_asked_first() {
        let conf = registries_conf(&[mirror(json!({"registry": "docker.io", "address": "https://mirror.firm/dockerhub/"}))]);
        assert_eq!(conf, "[[registry]]\nprefix = \"docker.io\"\nlocation = \"docker.io\"\n[[registry.mirror]]\nlocation = \"mirror.firm/dockerhub\"\ninsecure = false\n\n");
        // The original switched off: there is no other place to ask.
        let only = registries_conf(&[mirror(json!({"registry": "ghcr.io", "address": "mirror.firm/ghcr", "fallback": false}))]);
        assert_eq!(only, "[[registry]]\nprefix = \"ghcr.io\"\nlocation = \"mirror.firm/ghcr\"\ninsecure = false\n\n");
        assert_eq!(registries_conf(&[]), "", "no mirror, no file");
    }

    #[test]
    fn a_mirror_with_a_path_is_used_in_a_build() {
        // Builds read the same folder of settings files as pulls: one entry serves both.
        assert!(VM_FILE.starts_with(super::super::vm::names::REGISTRIES_PATH.rsplit_once('/').unwrap().0));
        let m = mirror(json!({"address": "mirror.firm:5000/team/docker-hub"}));
        assert_eq!((m.registry.as_str(), m.host(), m.address.as_str()), ("docker.io", "mirror.firm:5000", "mirror.firm:5000/team/docker-hub"));
        assert!(registries_conf(&[m]).contains("location = \"mirror.firm:5000/team/docker-hub\""));
    }

    #[test]
    fn the_pull_limit_is_named() {
        let said = "Error: initializing source docker://alpine:latest: reading manifest: toomanyrequests: You have reached your unauthenticated pull rate limit.";
        let no = explain_with(None, "docker.io", said).unwrap();
        assert_eq!(no["code"], "busy");
        assert!(no["fix"].as_str().unwrap().contains("Sign in to docker.io") && no["fix"].as_str().unwrap().contains("mirror"));
        assert!(explain_with(None, "ghcr.io", said).is_none(), "only Docker Hub's limit has these ways out");
        assert_eq!(limit_header("76;w=21600"), Some((76, 21_600)));
        assert_eq!(limit_header("x"), None);
    }

    #[test]
    fn http_needs_a_yes() {
        let (code, words) = typed(&json!({"address": "http://mirror.firm/hub"})).unwrap_err();
        assert!(code == "confirm" && words.contains("plain http"));
        let yes = mirror(json!({"address": "http://mirror.firm/hub", "yes": true}));
        assert!(yes.plain && registries_conf(&[yes]).contains("insecure = true"));
        for here in ["http://localhost:5000", "http://127.0.0.1:5000/hub"] {
            assert!(mirror(json!({"address": here})).plain, "{here}");
        }
        assert_eq!(typed(&json!({"address": "http://127.evil.firm"})).map(|_| ()).unwrap_err().0, "confirm");
        assert!(!mirror(json!({"address": "mirror.firm"})).plain, "no scheme is https");
    }

    #[test]
    fn a_mirrors_certificate_and_sign_in_are_named() {
        let m = mirror(json!({"address": "mirror.firm/hub", "user": "me"}));
        let no = explain_with(Some(&m), "docker.io", "pinging container registry mirror.firm: x509: certificate signed by unknown authority").unwrap();
        assert!(no["code"] == "invalid" && no["fix"].as_str().unwrap().contains("Certificates first"));
        assert_eq!(explain_with(Some(&m), "docker.io", "mirror.firm/hub/alpine: unauthorized").unwrap()["code"], "forbidden");
        assert!(explain_with(Some(&m), "docker.io", "docker.io: unauthorized").is_none(), "that was the registry, not the mirror");
        assert_eq!(m.key(), "mirror:docker.io:mirror.firm", "its own entry");
        assert!(m.json().get("password").is_none());
    }

    #[test]
    fn only_plain_addresses_reach_the_settings_file() {
        for bad in ["", "mirror firm", "mirror.firm/a b", "mirror.firm\"\ninsecure = true", "a.b/../c", "docker.io", "ftp://x.y"] {
            assert!(typed(&json!({"address": bad})).is_err(), "{bad}");
        }
        assert!(typed(&json!({"registry": "ghcr.io/x", "address": "m.firm"})).is_err());
        let m = mirror(json!({"address": "m.firm/hub", "fallback": false}));
        assert_eq!(Mirror::from_json(&m.json()), Some(m));
        assert_eq!(Mirror::from_json(&json!({"registry": "docker.io", "address": "x\"y"})), None);
    }
}
