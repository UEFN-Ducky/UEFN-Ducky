//! Registry access for Ducky's Podman (S7.11 step 4, S7.18).
//!
//! S7.11: Linux runs Podman with no machine, so Ducky's Podman environment (S6.1) points
//! `CONTAINERS_REGISTRIES_CONF` at Ducky's own copy of the registries file. The person's
//! `/etc/containers` and `~/.config/containers` are never written.
//!
//! S7.18: every image resolves to one immutable digest for this PC's platform before it
//! runs. Private registries need a pull-only grant the person connected for one registry,
//! repository and project (the Sandbox tab's Images page, never an agent tool). The secret
//! sits in the OS credential store and only ever reaches [`Client`], the backend's isolated
//! pull: never an argv, a build, a container, a compose file, a log or an agent's answer.
//! A digest that came from a private scope is authorized again on every use, cache hits
//! included, so an image name alone never opens another project's private image.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{json, Value};

use super::vm::names::{with_registry, REGISTRIES_CONF};
use super::vm::run_image::{Resolved, Resolver, Unresolved};
use super::vm::{Machine, OwnerKey};

pub const ENV: &str = "CONTAINERS_REGISTRIES_CONF";
const FILE: &str = "registries.conf";

/// Write `<dir>/registries.conf` (only when it differs) and return the env pair for
/// Ducky's Podman jobs.
pub fn linux_env(dir: &Path) -> std::io::Result<(String, PathBuf)> {
    let path = dir.join(FILE);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(REGISTRIES_CONF) {
        std::fs::create_dir_all(dir)?;
        std::fs::write(&path, REGISTRIES_CONF)?;
    }
    Ok((ENV.to_string(), path))
}

// ---------------------------------------------------------------- references

/// `registry/repository[:tag][@digest]`, short names given Docker Hub (S7.11).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl Reference {
    pub fn parse(image: &str) -> Self {
        let full = with_registry(image);
        let (rest, digest) = match full.split_once('@') {
            Some((rest, digest)) => (rest.to_string(), Some(digest.to_string())),
            None => (full, None),
        };
        let (registry, path) = rest.split_once('/').map(|(r, p)| (r.to_string(), p.to_string())).unwrap_or_default();
        let (repository, tag) = match path.rsplit_once(':') {
            Some((repo, tag)) => (repo.to_string(), Some(tag.to_string())),
            None => (path, None),
        };
        let tag = if tag.is_none() && digest.is_none() { Some("latest".into()) } else { tag };
        Self { registry, repository, tag, digest }
    }

    /// What a grant names: `registry/repository`.
    pub fn scope(&self) -> String {
        format!("{}/{}", self.registry, self.repository)
    }

    /// The exact source shown to the person.
    pub fn source(&self) -> String {
        let tag = self.tag.as_ref().map(|t| format!(":{t}")).unwrap_or_default();
        let digest = self.digest.as_ref().map(|d| format!("@{d}")).unwrap_or_default();
        format!("{}{tag}{digest}", self.scope())
    }

    /// The name one list with several of its platforms gets in the VM's store: its own, or for an
    /// image named by its digest, which no list made here can have, one of Ducky's.
    fn list_name(&self) -> String {
        let Some(digest) = &self.digest else { return self.source() };
        let short: String = digest.rsplit(':').next().unwrap_or_default().chars().take(12).collect();
        format!("localhost/ducky-base/{}:{short}", self.repository.rsplit('/').next().unwrap_or_default())
    }

    /// Built in the VM (S7.2): never fetched from a registry.
    pub fn is_local(&self) -> bool {
        self.registry == "localhost"
    }
}

/// The platform Ducky's VM runs: the host's own architecture, no emulated fallback.
pub fn host_platform() -> String {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("linux/{arch}")
}

// ---------------------------------------------------------------- secrets

/// A registry credential. Never printed: `Debug` shows nothing, there is no `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
    /// Only [`Client`] implementations read it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(redacted)")
    }
}

/// The OS credential store. An error is the reason private registries are off.
pub trait Vault: Send + Sync {
    fn put(&self, key: &str, value: &Secret) -> Result<(), String>;
    fn get(&self, key: &str) -> Result<Option<Secret>, String>;
    fn remove(&self, key: &str) -> Result<(), String>;
}

/// Windows: DPAPI-sealed files (bound to this Windows account), one per grant.
/// macOS/Linux: the Keychain / Secret Service ([`crate::store::os_keyring`]).
pub struct OsVault {
    #[cfg_attr(not(windows), allow(dead_code))]
    dir: PathBuf,
}

impl OsVault {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }
}

#[cfg(windows)]
impl OsVault {
    fn path(&self, key: &str) -> PathBuf {
        use sha2::{Digest, Sha256};
        let hash: String = Sha256::digest(key.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        self.dir.join(hash)
    }
}

#[cfg(windows)]
impl Vault for OsVault {
    fn put(&self, key: &str, value: &Secret) -> Result<(), String> {
        let sealed = crate::store::seal::protect_secret(value.expose()).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        std::fs::write(self.path(key), sealed).map_err(|e| e.to_string())
    }
    fn get(&self, key: &str) -> Result<Option<Secret>, String> {
        match std::fs::read(self.path(key)) {
            Ok(blob) => crate::store::seal::unprotect_secret(&blob).map(|s| Some(Secret(s))).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
    fn remove(&self, key: &str) -> Result<(), String> {
        match std::fs::remove_file(self.path(key)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        }
    }
}

#[cfg(not(windows))]
impl Vault for OsVault {
    fn put(&self, key: &str, value: &Secret) -> Result<(), String> {
        entry(key)?.set_password(value.expose()).map_err(|e| e.to_string())
    }
    fn get(&self, key: &str) -> Result<Option<Secret>, String> {
        match entry(key)?.get_password() {
            Ok(s) => Ok(Some(Secret(s))),
            Err(os_keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
    fn remove(&self, key: &str) -> Result<(), String> {
        match entry(key)?.delete_credential() {
            Ok(()) | Err(os_keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(not(windows))]
use crate::store::os_keyring;

#[cfg(not(windows))]
fn entry(key: &str) -> Result<os_keyring::Entry, String> {
    os_keyring::Entry::new("UEFN Ducky registry", key).map_err(|e| e.to_string())
}

fn grant_key(project: &str, scope: &str) -> String {
    format!("grant:{project}:{scope}")
}

// ---------------------------------------------------------------- the registry port

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullError {
    /// The registry refused this scope (no access, or anonymous on a private repo).
    Denied,
    /// The grant's token expired or was revoked at the registry.
    Expired,
    RateLimited { retry_after: Duration },
    /// The certificate failed the system trust store.
    Tls(String),
    NotFound,
    Offline,
    /// The pull stopped part way; what was fetched stays for the next try.
    Interrupted,
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub digest: String,
    pub platform: String,
}

/// The backend's isolated pull. Implementations check TLS against the system trust store
/// (no insecure registries), never read the person's Podman credentials, and hand `auth` to
/// the engine through a per-pull file that is gone when the pull ends.
pub trait Client: Send + Sync {
    /// The digest `r` names for `platform` (the platform's own manifest, no fallback).
    fn manifest(&self, r: &Reference, platform: &str, auth: Option<&Secret>) -> Result<Manifest, PullError>;
    /// Pull exactly `digest`; answers the digest that landed in the VM's store.
    fn pull(&self, r: &Reference, digest: &str, platform: &str, auth: Option<&Secret>, timeout: Duration) -> Result<String, PullError>;
    /// The digest in the VM's store for `r` (by `digest` when given, else by tag).
    fn cached(&self, r: &Reference, digest: Option<&str>) -> Option<String>;
    /// [`Client::cached`] for a caller that uses the engine next (a run, a build, a pull): asked
    /// even when the engine doesn't read as up, as the registry step after it would be.
    fn cached_for_use(&self, r: &Reference, digest: Option<&str>) -> Option<String> {
        self.cached(r, digest)
    }
    /// A chat's own build (`localhost/…`) in the VM's store, or Podman's own words for why it
    /// isn't there (empty when the client has none).
    fn built(&self, r: &Reference, digest: Option<&str>) -> Result<String, String> {
        self.cached_for_use(r, digest).ok_or_else(String::new)
    }
    /// The store's facts about `r` (id, platform, size, layer count) for a preview; None when
    /// the client can't say. Reads only.
    fn info(&self, _r: &Reference) -> Option<Value> {
        None
    }
    /// Pull `r` once per platform (the VM's own first) and keep them all as one list, under
    /// [`Reference::list_name`]: a build with `--pull=never` then finds the right one for each
    /// platform. The manifests that landed.
    fn gather(&self, _r: &Reference, _platforms: &[String], _auth: Option<&Secret>, _timeout: Duration) -> Result<Vec<Manifest>, PullError> {
        Err(PullError::Other("This engine can't fetch an image for several platforms.".into()))
    }
    /// Push the local image `name` to `to`, a list with each of its platforms; the platforms pushed.
    fn push(&self, _name: &str, _to: &Reference, _auth: &Secret, _timeout: Duration) -> Result<Vec<String>, PullError> {
        Err(PullError::Other("This engine can't push images.".into()))
    }
}

/// When Ducky asks the registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// The cache answers; the registry only for what is missing.
    IfMissing,
    /// The cache only.
    Offline,
    /// Ask the registry every time for the tag's current digest.
    Refresh,
}

/// The client of a chat's own machine; None: the chat is in the shared one.
type OwnClient = fn(&str) -> Option<&'static dyn Client>;

pub struct Registry {
    client: Box<dyn Client>,
    /// An image is pulled into the machine it runs in. None (tests): there is one machine.
    own: Option<OwnClient>,
    vault: Box<dyn Vault>,
    /// The project a chat belongs to: grants are per project.
    project: Box<dyn Fn(&OwnerKey) -> Option<String> + Send + Sync>,
    pub policy: Policy,
    pub platform: String,
    /// Digest → the private scope it came from. Not secret, so a plain file: it must stay
    /// checkable even when the credential store is down.
    private: Mutex<HashMap<String, String>>,
    private_file: Option<PathBuf>,
}

impl Registry {
    pub fn new(
        client: Box<dyn Client>,
        vault: Box<dyn Vault>,
        project: Box<dyn Fn(&OwnerKey) -> Option<String> + Send + Sync>,
        private_file: Option<PathBuf>,
    ) -> Self {
        let private = private_file
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self { client, own: None, vault, project, policy: Policy::IfMissing, platform: host_platform(), private: Mutex::new(private), private_file }
    }

    /// The client of the machine `owner`'s containers are in.
    fn client(&self, owner: &OwnerKey) -> &dyn Client {
        self.own.and_then(|own| own(&owner.chat)).unwrap_or(&*self.client)
    }

    /// The person connected `registry/repository` for `project` (Images page only).
    pub fn connect(&self, project: &str, registry: &str, repository: &str, secret: &Secret) -> Result<(), String> {
        if project.is_empty() || registry.is_empty() || repository.is_empty() {
            return Err("A grant names one registry, one repository and one project.".into());
        }
        let scope = format!("{registry}/{repository}");
        self.vault.put(&grant_key(project, &scope), secret).map_err(|why| off(&why))
    }

    /// Future pulls and runs lose access; running containers keep going.
    pub fn revoke(&self, project: &str, registry: &str, repository: &str) -> Result<(), String> {
        self.vault.remove(&grant_key(project, &format!("{registry}/{repository}"))).map_err(|why| off(&why))
    }

    /// What the VM's store holds for `image`, asking no registry (the Images page's preview):
    /// `NotCached` when it isn't there. [`Resolver::resolve`] can't serve a preview: Podman's
    /// client reads a remote digest by pulling (`PodmanClient::manifest`), so a preview pulled.
    pub fn peek(&self, owner: &OwnerKey, image: &str) -> Result<Resolved, Unresolved> {
        let r = Reference::parse(image);
        let id = self.client(owner).cached(&r, r.digest.as_deref()).ok_or(Unresolved::NotCached)?;
        if r.is_local() {
            return Ok(Resolved { id, cached: true });
        }
        check_pin(&r, &id)?;
        self.authorize(owner, &id)?;
        Ok(Resolved { id, cached: true })
    }

    /// What the store of `owner`'s machine says about `image` (id, platform, size, layers), asking
    /// no registry.
    pub fn image_info(&self, owner: &OwnerKey, image: &str) -> Option<Value> {
        self.client(owner).info(&Reference::parse(image))
    }

    /// `docker.io/library/alpine:3 for linux/amd64 → sha256:…`
    pub fn describe(&self, image: &str, resolved: &Resolved) -> String {
        format!("{} for {} → {}", Reference::parse(image).source(), self.platform, resolved.id)
    }

    /// The grant for `registry/repository`, else the project's login for the registry host.
    fn grant(&self, owner: &OwnerKey, scope: &str) -> Result<Option<Secret>, String> {
        let Some(project) = (self.project)(owner) else { return Ok(None) };
        if let Some(secret) = self.vault.get(&grant_key(&project, scope))? {
            return Ok(Some(secret));
        }
        match scope.split_once('/') {
            Some((host, _)) => self.vault.get(&grant_key(&project, host)),
            None => Ok(None),
        }
    }

    /// Whether `owner`'s project may pull `scope` (`registry/repository`): a store that
    /// can't be read answers false.
    pub fn has_grant(&self, owner: &OwnerKey, scope: &str) -> bool {
        matches!(self.grant(owner, scope), Ok(Some(_)))
    }

    /// The Images page's Connect: a login for the `registry` host, for `project` only.
    /// Answers the page's `connection`; the secret is never in it.
    pub fn connect_login(&self, project: &str, registry: &str, username: &str, secret: &Secret) -> Value {
        let bad = project.is_empty() || registry.is_empty() || registry.contains('/') || username.is_empty() || username.contains(':');
        let saved = if bad {
            Err("Connect needs a project, a registry host (like ghcr.io) and a user name without ':'.".to_string())
        } else if secret.expose().is_empty() {
            Err("Connect needs a password or token.".to_string())
        } else {
            let login = Secret::new(format!("{username}:{}", secret.expose()));
            self.vault.put(&grant_key(project, registry), &login).map_err(|why| off(&why))
        };
        connection(project, registry, username, saved.map(|()| "connected"))
    }

    /// The Images page's Revoke: future pulls lose the login; running containers keep going.
    pub fn revoke_login(&self, project: &str, registry: &str) -> Value {
        let username = self.vault.get(&grant_key(project, registry)).ok().flatten().and_then(|s| s.expose().split_once(':').map(|(u, _)| u.to_string()));
        let removed = self.vault.remove(&grant_key(project, registry)).map_err(|why| off(&why));
        connection(project, registry, &username.unwrap_or_default(), removed.map(|()| "revoked"))
    }

    /// A digest from a private scope runs only for a project holding that scope's grant.
    fn authorize(&self, owner: &OwnerKey, digest: &str) -> Result<(), Unresolved> {
        let Some(scope) = self.private.lock().unwrap().get(digest).cloned() else { return Ok(()) };
        let registry = scope.split('/').next().unwrap_or_default().to_string();
        match self.grant(owner, &scope) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(Unresolved::NoGrant { registry }),
            Err(why) => Err(Unresolved::Failed(off(&why))),
        }
    }

    fn mark_private(&self, digest: &str, scope: &str) {
        let mut private = self.private.lock().unwrap();
        if private.insert(digest.into(), scope.into()).as_deref() != Some(scope) {
            if let Some(path) = &self.private_file {
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                // ponytail: rewrite the whole small map; a failed write only re-asks after a restart.
                let _ = serde_json::to_vec(&*private).map(|b| std::fs::write(path, b));
            }
        }
    }

    fn explain(&self, r: &Reference, error: PullError, authed: bool, store_off: Option<&str>) -> Unresolved {
        let registry = r.registry.clone();
        match error {
            PullError::Denied if !authed && store_off.is_some() => Unresolved::Failed(off(store_off.unwrap_or_default())),
            PullError::Denied => Unresolved::NoGrant { registry },
            PullError::Expired => Unresolved::Failed(format!("Access to {registry} expired. Reconnect {registry} in the Sandbox tab's Images page.")),
            PullError::RateLimited { retry_after } => Unresolved::Failed(format!(
                "{registry} is limiting pulls right now; try again in {} s. Ducky doesn't retry on its own.",
                retry_after.as_secs().max(1)
            )),
            PullError::Tls(why) => Unresolved::Failed(format!(
                "{registry}'s certificate isn't trusted by this PC ({why}). Ducky never pulls without a valid certificate."
            )),
            PullError::NotFound => Unresolved::Failed(format!("{} has no image for {}.", r.source(), self.platform)),
            PullError::Offline => Unresolved::NotCached,
            PullError::Interrupted => Unresolved::Failed(format!("The pull of {} was interrupted; run it again to pick it up.", r.source())),
            PullError::Other(why) => Unresolved::Failed(why),
        }
    }

    /// The base image of a build for `platforms`, fetched for each of them through the project's
    /// grant, as [`Resolver::pull`] does for this PC's own. An image built here is left alone.
    /// One named by its digest may be the index of all its platforms: its list can't have that
    /// name, so the name it got is answered, for the build to use in its place.
    pub fn pull_platforms(&self, owner: &OwnerKey, image: &str, platforms: &[String], timeout: Duration) -> Result<Option<String>, Unresolved> {
        let r = Reference::parse(image);
        if r.is_local() {
            return Ok(None);
        }
        if self.policy == Policy::Offline {
            return Err(Unresolved::NotCached);
        }
        let (auth, store_off) = match self.grant(owner, &r.scope()) {
            Ok(auth) => (auth, None),
            Err(why) => (None, Some(why)),
        };
        let got = self.client(owner).gather(&r, platforms, auth.as_ref(), timeout).map_err(|e| match e {
            PullError::NotFound => Unresolved::Failed(format!("{} has no image for {}.", r.source(), platforms.join(" or "))),
            e => self.explain(&r, e, auth.is_some(), store_off.as_deref()),
        })?;
        for m in got.iter().filter(|_| auth.is_some()) {
            self.mark_private(&m.digest, &r.scope());
        }
        Ok((r.digest.is_some() && platforms.len() > 1).then(|| r.list_name()))
    }

    /// The newest image behind `image`'s tag, fetched although one is here (a build's `pull`). An
    /// image built here and one named by its digest have no newer one.
    pub fn pull_newer(&self, owner: &OwnerKey, image: &str) -> Result<(), Unresolved> {
        let r = Reference::parse(image);
        if r.is_local() || r.digest.is_some() {
            return Ok(());
        }
        if self.policy == Policy::Offline {
            return Err(Unresolved::NotCached);
        }
        self.fetch(owner, &r).map(drop)
    }

    /// The content of a login file for `image`'s registry (`podman build --authfile`): the
    /// project's own login, or none. Never empty text: without a file Podman reads the person's
    /// logins. It goes into the VM's memory for one build only (`vm::build::stage_for`).
    pub fn login_file(&self, owner: &OwnerKey, image: &str) -> Secret {
        let r = Reference::parse(image);
        let auth = self.grant(owner, &r.scope()).unwrap_or_else(|why| {
            tracing::warn!("a build goes on without its registry login: {}", off(&why));
            None
        });
        Secret::new(login_text(&r.registry, auth.as_ref()))
    }

    /// Push one of this chat's own images (`ducky-<short>/…`) to `to` (`registry/repository:tag`)
    /// with the project's login; the platforms that are there now. It leaves this PC: call it
    /// only on the person's word, never on an agent's own.
    pub fn push(&self, owner: &OwnerKey, image: &str, to: &str, timeout: Duration) -> Result<Vec<String>, String> {
        let name = image.strip_prefix("localhost/").unwrap_or(image);
        if !name.starts_with(&format!("ducky-{}/", super::vm::build::short(owner))) {
            return Err(format!("Only this chat's own images (built or imported here) can be pushed; {image} isn't one."));
        }
        let r = Reference::parse(to);
        if r.is_local() || r.digest.is_some() || r.scope().starts_with("docker.io/library/") {
            return Err(format!("'{to}' is no place to push to: name the registry, your repository and a tag, like ghcr.io/me/shop:1."));
        }
        let registry = &r.registry;
        let auth = self.grant(owner, &r.scope()).map_err(|why| off(&why))?.ok_or_else(|| format!("Connect {registry} in the Sandbox tab's Images page first: this project has no login for it."))?;
        self.client(owner).push(&format!("localhost/{name}"), &r, &auth, timeout).map_err(|error| match error {
            PullError::Denied => format!("{registry} refused the push to {}: the login may not write there.", r.scope()),
            PullError::Expired => format!("Access to {registry} expired. Reconnect {registry} in the Sandbox tab's Images page."),
            PullError::RateLimited { retry_after } => format!("{registry} is limiting requests right now; try again in {} s.", retry_after.as_secs().max(1)),
            PullError::Tls(why) => format!("{registry}'s certificate isn't trusted by this PC ({why}). Ducky never pushes without a valid certificate."),
            PullError::NotFound => format!("{image} isn't on this PC, or {registry} has no repository {}.", r.repository),
            PullError::Offline => format!("{registry} can't be reached."),
            PullError::Interrupted => format!("The push to {} was interrupted; run it again.", r.source()),
            PullError::Other(why) => why,
        })
    }

    fn fetch(&self, owner: &OwnerKey, r: &Reference) -> Result<Manifest, Unresolved> {
        let (auth, store_off) = match self.grant(owner, &r.scope()) {
            Ok(auth) => (auth, None),
            Err(why) => (None, Some(why)),
        };
        let m = self.client(owner).manifest(r, &self.platform, auth.as_ref()).map_err(|e| self.explain(r, e, auth.is_some(), store_off.as_deref()))?;
        if m.platform != self.platform {
            return Err(Unresolved::Failed(format!(
                "{} has no {} build (the registry offered {}); Ducky doesn't run another architecture.",
                r.source(),
                self.platform,
                m.platform
            )));
        }
        check_pin(r, &m.digest)?;
        if auth.is_some() {
            self.mark_private(&m.digest, &r.scope());
        }
        Ok(m)
    }
}

/// `RegistryConnection` in the Images page (`RunImage.tsx`).
fn connection(project: &str, registry: &str, username: &str, state: Result<&str, String>) -> Value {
    let mut out = json!({ "registry": registry, "username": username, "project": project, "state": "failed" });
    match state {
        Ok(state) => out["state"] = state.into(),
        Err(why) => out["error"] = why.into(),
    }
    out
}

/// The registry Ducky's sandboxes use: Ducky's own Podman, the OS credential store, and the
/// private-digest file under Ducky's app data. A chat's project is its owner's `sandbox`
/// (the project root), as the inventory and `project_services::checks` match it.
pub fn shared() -> &'static Registry {
    static SHARED: OnceLock<Registry> = OnceLock::new();
    SHARED.get_or_init(|| {
        let root = crate::app_data_dir().join("sandbox").join("registry");
        remove_old_auth(&super::paths::root());
        let mut registry = Registry::new(
            Box::new(client_in(Machine::Shared)),
            Box::new(OsVault::new(root.join("grants"))),
            Box::new(|owner: &OwnerKey| (!owner.sandbox.is_empty()).then(|| owner.sandbox.clone())),
            Some(root.join("private.json")),
        );
        registry.own = Some(own_client);
        registry
    })
}

fn client_in(machine: Machine) -> PodmanClient {
    let looked = machine.clone();
    PodmanClient::new(auth_dir(&crate::app_data_dir()), podman_runner(machine), Box::new(move || engine_ready(&looked)))
}

/// [`OwnClient`] of this PC, made once per machine.
// ponytail: a few hundred bytes stay for each chat that had a machine of its own in this run.
fn own_client(chat: &str) -> Option<&'static dyn Client> {
    static OWN: Mutex<BTreeMap<Machine, &'static PodmanClient>> = Mutex::new(BTreeMap::new());
    let machine = super::vm::machine_of(chat);
    if machine == Machine::Shared {
        return None;
    }
    let mut own = OWN.lock().unwrap_or_else(|p| p.into_inner());
    Some(*own.entry(machine.clone()).or_insert_with(|| Box::leak(Box::new(client_in(machine)))))
}

// ---------------------------------------------------------------- Podman as the client

/// The folder under Ducky's sandboxes folder where older Ducky builds wrote a macOS pull's auth
/// file, on the one folder the Lima guest mounts. Removed once at start ([`remove_old_auth`]).
const AUTH_IN_SANDBOXES: &str = ".ducky-registry-auth";

/// Where a pull's auth file is written, on every OS: Ducky's app data, never the sandboxes
/// mount. Windows' Podman is a remote client that reads the file on the PC itself; macOS and
/// Linux run Podman in their Lima guest, which gets the file's bytes over stdin for the call
/// (`engine::podman_with_host_file`).
fn auth_dir(app_data: &Path) -> PathBuf {
    app_data.join("sandbox").join("registry").join("auth")
}

/// Removes [`AUTH_IN_SANDBOXES`] and only it: an upgrade leaves no old credential file on the
/// mount. A link there goes as a link (`remove_dir_all` never follows it).
fn remove_old_auth(sandboxes: &Path) {
    let old = sandboxes.join(AUTH_IN_SANDBOXES);
    match std::fs::symlink_metadata(&old) {
        Ok(meta) if meta.is_dir() => drop(std::fs::remove_dir_all(&old)),
        Ok(_) => drop(std::fs::remove_file(&old)),
        Err(_) => {}
    }
}

/// Runs Podman with `args` within `timeout`: `(succeeded, stdout, stderr)`, or why it
/// didn't finish ("timed out" when it ran out of time).
pub type Runner = Box<dyn Fn(&[String], Duration) -> Result<(bool, String, String), String> + Send + Sync>;

const TIMED_OUT: &str = "timed out";
const VM_NOT_UP: &str = "Ducky's Linux VM isn't running, so the image can't be checked or pulled. Run it again: a run wakes the VM.";
const INSPECT_TIMEOUT: Duration = Duration::from_secs(30);
/// The whole download of an image by its name (see `manifest`). Only a cap: one that goes silent
/// ends by itself, and a slow one that is cut off starts again from nothing.
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// The pause before a pull that read as offline is tried once more.
const OFFLINE_RETRY: Duration = if cfg!(test) { Duration::ZERO } else { Duration::from_secs(5) };
static AUTH_SEQ: AtomicU64 = AtomicU64::new(0);

/// [`Client`] over Ducky's own Podman (`vm::engine`), built per call. Credentials travel in
/// a per-pull auth file that is removed when the call ends: never argv, env or a log. The
/// person's own Podman logins are never read (`--authfile` always names Ducky's file, or a
/// missing one for public pulls).
pub struct PodmanClient {
    auth_dir: PathBuf,
    run: Runner,
    /// The engine is up: `cached` never starts or wakes it.
    ready: Box<dyn Fn() -> bool + Send + Sync>,
}

impl PodmanClient {
    pub fn new(auth_dir: PathBuf, run: Runner, ready: Box<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self { auth_dir, run, ready }
    }

    /// `pull -q` then read back the digest and platform that landed.
    fn pull_and_read(&self, r: &Reference, name: &str, platform: &str, auth: Option<&Secret>, timeout: Duration) -> Result<(String, String), PullError> {
        let file = AuthFile::write(&self.auth_dir, &r.registry, auth)?;
        let started = Instant::now();
        let mut args: Vec<String> = ["pull", "-q"].map(String::from).into();
        // Over https with a valid certificate, unless the person said yes to a plain mirror: the
        // word would overrule the VM's own list, where the registry itself stays on https.
        if !super::mirrors::plain_http(&r.registry) {
            args.push("--tls-verify=true".into());
        }
        args.extend(["--platform", platform, "--authfile"].map(String::from));
        args.push(file.path_str());
        args.push(name.into());
        let mut retried = false;
        loop {
            match (self.run)(&args, timeout.saturating_sub(started.elapsed()).max(Duration::from_secs(5))) {
                Ok((true, _, _)) => break,
                // Podman could not reach a machine that is not up: its failed dial is not the PC's network.
                Ok((false, _, _)) if !(self.ready)() => return Err(PullError::Other(VM_NOT_UP.into())),
                Ok((false, _, stderr)) => {
                    let error = classify(&stderr, auth);
                    if error != PullError::Offline {
                        return Err(error);
                    }
                    // Podman's own words: the answer the person gets ("offline") doesn't carry them.
                    tracing::warn!("pull of {name} read as offline{}: {}", if retried { "" } else { ", trying once more" }, scrub(last_line(&stderr), auth));
                    // One failed dial is not "offline": in macOS's VM a lookup timed out while another
                    // pull of the same image went through (two parallel stack_ups). A PC that is
                    // really offline fails the second try too, fast.
                    if retried || started.elapsed() + OFFLINE_RETRY >= timeout {
                        return Err(error);
                    }
                    retried = true;
                    std::thread::sleep(OFFLINE_RETRY);
                }
                Err(why) if why == TIMED_OUT => return Err(PullError::Interrupted),
                Err(why) => return Err(PullError::Other(scrub(&why, auth))),
            }
        }
        drop(file);
        let left = timeout.saturating_sub(started.elapsed()).max(Duration::from_secs(5));
        // Podman's own words ride along: a read-back that misses says why, and a machine that
        // stopped after the pull says that, not "pulled but can't be read back".
        let out = self.inspect_why(name, "{{.Digest}} {{.Os}}/{{.Architecture}}", left).map_err(|why| {
            if (self.ready)() { PullError::Other(format!("{name} was pulled but can't be read back ({})", scrub(&why, auth))) } else { PullError::Other(VM_NOT_UP.into()) }
        })?;
        let (digest, platform) = out.split_once(' ').ok_or(PullError::Other(format!("{name}: unexpected answer from Podman")))?;
        Ok((digest.to_string(), platform.to_string()))
    }

    fn store_info(&self, r: &Reference) -> Option<Value> {
        // The layer digests, base first: a built image starts with its base's (S7.18 Inspect).
        let out = self.inspect_why(&r.source(), "{{.Id}}|{{.Os}}/{{.Architecture}}|{{.Size}}|{{range .RootFS.Layers}}{{.}} {{end}}", INSPECT_TIMEOUT).ok()?;
        let mut f = out.split('|');
        let id = f.next()?;
        let id = if id.starts_with("sha256:") { id.to_string() } else { format!("sha256:{id}") };
        let (platform, size) = (f.next()?, f.next()?.parse::<u64>().ok()?);
        let layers: Vec<&str> = f.next().unwrap_or_default().split_whitespace().collect();
        Some(json!({"id": id, "platform": platform, "size": size, "layers": layers}))
    }

    /// One short Podman call: its stdout, or its last words.
    fn call(&self, args: &[&str]) -> Result<String, PullError> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        match (self.run)(&args, INSPECT_TIMEOUT) {
            Ok((true, out, _)) => Ok(out),
            Ok((false, _, stderr)) => Err(PullError::Other(format!("podman {}: {}", args[0], last_line(&stderr)))),
            Err(why) => Err(PullError::Other(format!("podman {}: {why}", args[0]))),
        }
    }

    /// `podman image inspect --format <format> <name>`, or what Podman said when it found nothing.
    fn inspect_why(&self, name: &str, format: &str, timeout: Duration) -> Result<String, String> {
        let args: Vec<String> = ["image", "inspect", "--format", format, name].iter().map(|a| a.to_string()).collect();
        match (self.run)(&args, timeout) {
            Ok((true, out, _)) if !out.trim().is_empty() => Ok(out.trim().to_string()),
            Ok((true, _, _)) => Err(format!("podman image inspect answered no {format} for {name}")),
            Ok((false, _, stderr)) => Err(format!("podman image inspect {name}: {}", last_line(&stderr))),
            Err(why) => Err(format!("podman image inspect {name}: {why}")),
        }
    }
}

fn last_line(text: &str) -> &str {
    text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("failed with no message")
}

impl Client for PodmanClient {
    fn info(&self, r: &Reference) -> Option<Value> {
        self.store_info(r)
    }

    // ponytail: Podman has no platform-aware remote digest read, so the manifest step pulls
    // (`-q`) and reads the digest back; the later `pull` of that digest is then a cache hit.
    fn manifest(&self, r: &Reference, platform: &str, auth: Option<&Secret>) -> Result<Manifest, PullError> {
        let (digest, platform) = self.pull_and_read(r, &r.source(), platform, auth, MANIFEST_TIMEOUT)?;
        Ok(Manifest { digest, platform })
    }

    fn pull(&self, r: &Reference, digest: &str, platform: &str, auth: Option<&Secret>, timeout: Duration) -> Result<String, PullError> {
        let name = format!("{}@{digest}", r.scope());
        self.pull_and_read(r, &name, platform, auth, timeout).map(|(digest, _)| digest)
    }

    fn cached(&self, r: &Reference, digest: Option<&str>) -> Option<String> {
        if !(self.ready)() {
            return None;
        }
        self.cached_for_use(r, digest)
    }

    fn gather(&self, r: &Reference, platforms: &[String], auth: Option<&Secret>, timeout: Duration) -> Result<Vec<Manifest>, PullError> {
        let (name, started) = (r.source(), Instant::now());
        let (mut got, mut ids) = (Vec::new(), Vec::new());
        // A digest stays the name of what came last: the VM's own, or a run of it would get another.
        let order: Vec<&String> = if r.digest.is_some() { platforms.iter().rev().collect() } else { platforms.iter().collect() };
        for wanted in order {
            let left = timeout.saturating_sub(started.elapsed());
            let (digest, platform) = self.pull_and_read(r, &name, wanted, auth, left)?;
            if platform != *wanted && r.digest.is_some() {
                return Err(PullError::Other(format!("{name} is pinned to one platform's image. Name it by its tag to build for {}.", platforms.join(" and "))));
            }
            if platform != *wanted {
                return Err(PullError::Other(format!("{name} has no {wanted} build (the registry offered {platform}).")));
            }
            // By id: the next pull takes the name away from this one.
            ids.push(self.inspect_why(&name, "{{.Id}}", INSPECT_TIMEOUT).map_err(PullError::Other)?.trim_start_matches("sha256:").to_string());
            got.push(Manifest { digest, platform });
        }
        if let [_, _, ..] = ids.as_slice() {
            // A list can't be made under a name that is taken.
            let list = r.list_name();
            if r.digest.is_some() {
                // Ducky's own name, from an earlier build; mostly there is none.
                let _ = self.call(&["manifest", "rm", &list]);
            } else {
                self.call(&["untag", &name, &name])?;
            }
            let mut create = vec!["manifest", "create", list.as_str()];
            create.extend(ids.iter().map(String::as_str));
            if let Err(error) = self.call(&create) {
                let _ = self.call(&["manifest", "rm", &list]);
                if r.digest.is_none() {
                    let _ = self.call(&["tag", &ids[0], &name]);
                }
                return Err(error);
            }
        }
        Ok(got)
    }

    fn push(&self, name: &str, to: &Reference, auth: &Secret, timeout: Duration) -> Result<Vec<String>, PullError> {
        let list = self.call(&["manifest", "exists", name]).is_ok();
        // Read before the push: what is said to be there is what was sent.
        let platforms: Vec<String> = if list {
            super::vm::build::platforms::read(&self.call(&["manifest", "inspect", name])?).into_keys().collect()
        } else {
            vec![self.inspect_why(name, "{{.Os}}/{{.Architecture}}", INSPECT_TIMEOUT).map_err(PullError::Other)?]
        };
        let file = AuthFile::write(&self.auth_dir, &to.registry, Some(auth))?;
        // A plain `podman push` of a list sends this PC's image only.
        let verb: &[&str] = if list { &["manifest", "push", "--all"] } else { &["push"] };
        let mut args: Vec<String> = verb.iter().chain(&["--quiet", "--tls-verify=true", "--authfile"]).map(|a| a.to_string()).collect();
        args.extend([file.path_str(), name.to_string(), format!("docker://{}", to.source())]);
        match (self.run)(&args, timeout) {
            Ok((true, _, _)) => Ok(platforms),
            Ok((false, _, stderr)) => Err(classify(&stderr, Some(auth))),
            Err(why) if why == TIMED_OUT => Err(PullError::Interrupted),
            Err(why) => Err(PullError::Other(scrub(&why, Some(auth)))),
        }
    }

    // The run path wakes its engine and then resolves; `ready` is a fresh probe of the machine
    // that can still read "not up" then, and a local build would read as missing.
    fn cached_for_use(&self, r: &Reference, digest: Option<&str>) -> Option<String> {
        self.built(r, digest).ok()
    }

    fn built(&self, r: &Reference, digest: Option<&str>) -> Result<String, String> {
        let name = digest.map_or_else(|| r.source(), |d| format!("{}@{d}", r.scope()));
        // A local build runs by its image id (`run_reference` passes it bare): `podman run` reads
        // a bare `sha256:<id>`, never a bare manifest digest, which a local build may also have.
        if r.is_local() {
            return self.inspect_why(&name, "{{.Id}}", INSPECT_TIMEOUT).map(|id| if id.starts_with("sha256:") { id } else { format!("sha256:{id}") });
        }
        self.inspect_why(&name, "{{.Digest}}", INSPECT_TIMEOUT)
    }
}

/// A Docker-format auth file's content for one registry; `{"auths":{}}` without a login.
fn login_text(registry: &str, auth: Option<&Secret>) -> String {
    let entry = |secret: &Secret| json!({ "auth": base64::engine::general_purpose::STANDARD.encode(secret.expose()) });
    // A mirror's own sign-in stands under its own host: neither ever sees the other's.
    let mut auths: serde_json::Map<String, Value> = super::mirrors::logins_for(registry).iter().map(|(host, login)| (host.clone(), entry(login))).collect();
    if let Some(secret) = auth {
        auths.insert(registry.to_string(), entry(secret));
    }
    json!({ "auths": auths }).to_string()
}

/// A Docker-format auth file for one registry, private to this user, gone on drop. A public
/// pull gets an empty one (`{"auths":{}}`), so Podman never falls back to the person's logins.
struct AuthFile(PathBuf);

impl AuthFile {
    fn write(dir: &Path, registry: &str, auth: Option<&Secret>) -> Result<Self, PullError> {
        let path = dir.join(format!("auth-{}-{}.json", std::process::id(), AUTH_SEQ.fetch_add(1, Ordering::Relaxed)));
        let failed = |e: std::io::Error| PullError::Other(format!("Ducky couldn't prepare the registry login: {e}"));
        // Made for this account only (it may sit beside the sandboxes, on macOS); a folder that
        // is already there keeps its own mode.
        let mut folder = std::fs::DirBuilder::new();
        folder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
        folder.create(dir).map_err(failed)?;
        let body = login_text(registry, auth);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = Self(path);
        use std::io::Write as _;
        options.open(&file.0).and_then(|mut f| f.write_all(body.as_bytes())).map_err(failed)?;
        Ok(file)
    }

    fn path_str(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

impl Drop for AuthFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Podman's error text as a [`PullError`], with the secret scrubbed from anything kept.
fn classify(stderr: &str, auth: Option<&Secret>) -> PullError {
    let text = stderr.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
    if has(&["toomanyrequests", "too many requests", "rate limit"]) {
        PullError::RateLimited { retry_after: Duration::from_secs(60) }
    } else if has(&["expired"]) {
        PullError::Expired
    } else if has(&["unauthorized", "denied", "authentication required", "forbidden"]) {
        PullError::Denied
    } else if has(&["x509", "certificate", "tls:"]) {
        PullError::Tls(scrub(stderr.trim().lines().last().unwrap_or_default(), auth))
    } else if has(&["manifest unknown", "not found", "no image found", "no matching manifest"]) {
        PullError::NotFound
    } else if has(&["no such host", "network is unreachable", "dial tcp", "connection refused", "i/o timeout"]) {
        PullError::Offline
    } else {
        PullError::Other(scrub(stderr.trim().lines().last().unwrap_or("Podman failed"), auth))
    }
}

fn scrub(text: &str, auth: Option<&Secret>) -> String {
    let Some(secret) = auth else { return text.to_string() };
    let encoded = base64::engine::general_purpose::STANDARD.encode(secret.expose());
    let mut out = text.replace(&encoded, "***");
    for part in std::iter::once(secret.expose()).chain(secret.expose().split_once(':').map(|(_, s)| s)) {
        if !part.is_empty() {
            out = out.replace(part, "***");
        }
    }
    out
}

fn engine_ready(machine: &Machine) -> bool {
    use super::vm::Health as _;
    matches!(super::vm::engine::engine_of(machine).state(), super::vm::EngineState::Ready)
}

/// Ducky's Podman for `machine` (`project_services::inspect_engine`'s command), with a deadline.
// On macOS and Linux Podman runs inside Lima (`limactl shell`): the auth file's bytes go into
// the guest over stdin.
pub(crate) fn podman_runner(machine: Machine) -> Runner {
    Box::new(move |args: &[String], timeout: Duration| {
        if args.first().is_some_and(|verb| verb == "pull") {
            return watched_pull(&machine, args, timeout);
        }
        use std::io::{Read as _, Write as _};
        use std::process::Stdio;
        let vm = super::vm::engine::engine_of(&machine);
        let (cmd, args, file) = super::vm::engine::podman_with_host_file(vm.os(), &super::vm::engine::Paths::of(&machine), vm.machine(), args, "--authfile")
            .map_err(|e| format!("Ducky couldn't read the registry login file: {e}"))?;
        let stdin = if file.is_some() { Stdio::piped() } else { Stdio::null() };
        let mut child = cmd.command(&args).stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
        if let (Some(bytes), Some(mut pipe)) = (file, child.stdin.take()) {
            // Closed when written: the guest's `cat` ends there.
            std::thread::spawn(move || pipe.write_all(&bytes));
        }
        let read = |mut pipe: Box<dyn std::io::Read + Send>| {
            std::thread::spawn(move || {
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text);
                text
            })
        };
        let out = child.stdout.take().map(|p| read(Box::new(p)));
        let err = child.stderr.take().map(|p| read(Box::new(p)));
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait().map_err(|e| e.to_string())? {
                Some(status) => break Some(status),
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                None => std::thread::sleep(Duration::from_millis(100)),
            }
        };
        let text = |h: Option<std::thread::JoinHandle<String>>| h.and_then(|h| h.join().ok()).unwrap_or_default();
        let (stdout, stderr) = (text(out), text(err));
        match status {
            Some(status) => Ok((status.success(), stdout, stderr)),
            None => Err(TIMED_OUT.into()),
        }
    })
}

/// A refusal of another module as one sentence: what is wrong, then its way out.
fn sentence(no: &Value) -> String {
    format!("{} {}", no["error"].as_str().unwrap_or_default(), no["fix"].as_str().unwrap_or_default()).trim().to_string()
}

/// `podman pull …`, looked after while it runs: the VM's proxy is this PC's of now, a nearly full
/// disk stops it, one that went silent is tried once more, and a failure on the internet says
/// which one it was. An error is the sentence to show; Podman's other failures are its own answer.
fn watched_pull(machine: &Machine, args: &[String], timeout: Duration) -> Result<(bool, String, String), String> {
    use super::health_watch::{self as watch, Cause};
    use super::vm::engine;
    use std::sync::atomic::AtomicBool;
    let image = args.last().cloned().unwrap_or_default();
    let registry = Reference::parse(&image).registry;
    if let Some(Err(why)) = super::vm::on_own_thread(super::proxy::vm_in_step(machine.clone())) {
        tracing::warn!(target: "sandbox_vm", %why, "the VM's proxy is not this PC's of now");
    }
    let (stop, told) = (std::sync::Arc::new(AtomicBool::new(false)), std::sync::Arc::new(Mutex::new(String::new())));
    let end = {
        let (stop, told) = (stop.clone(), told.clone());
        move |why: &str| {
            *told.lock().unwrap_or_else(|p| p.into_inner()) = why.to_string();
            stop.store(true, Ordering::SeqCst);
        }
    };
    // Nothing to tidy: Podman drops the layers of a pull that was cut off.
    let running = watch::big_job("pull", &image, Box::new(end), Box::new(|| {})).map_err(|no| sentence(&no))?;
    let vm = engine::engine_of(machine);
    let deadline = Instant::now() + timeout;
    let mut again = false;
    loop {
        let (cmd, call, file) = engine::podman_with_host_file(vm.os(), &engine::Paths::of(machine), vm.machine(), args, "--authfile")
            .map_err(|e| format!("Ducky couldn't read the registry login file: {e}"))?;
        let left = || deadline.saturating_duration_since(Instant::now()).max(Duration::from_secs(5));
        let ran = watch::once_more(&format!("The download of {image}"), || watch::run_download(machine, cmd.command(&call), file.clone(), left(), &stop, &|| running.beat()));
        if running.stopped() {
            return Err(told.lock().unwrap_or_else(|p| p.into_inner()).clone());
        }
        let ran = ran?;
        if ran.ok {
            watch::download_worked();
            return Ok((true, ran.stdout, ran.stderr));
        }
        // A VM that is not up fails the dial too: that is not the internet, and the caller says so.
        if !engine_ready(machine) {
            return Ok((false, ran.stdout, ran.stderr));
        }
        if let Some(no) = super::mirrors::explain(&registry, &ran.stderr) {
            return Err(sentence(&no));
        }
        match watch::cause_of(&ran.stderr, watch::pc_sees()) {
            None => return Ok((false, ran.stdout, ran.stderr)),
            // One failed dial is not "offline": see `pull_and_read`.
            Some(Cause::NoNetwork | Cause::NoNames | Cause::AddressDown) if !again && Instant::now() + OFFLINE_RETRY < deadline => {
                again = true;
                std::thread::sleep(OFFLINE_RETRY);
            }
            Some(_) => {
                return match watch::download_failed(&ran.stderr, &image, &registry, &[]) {
                    Some(no) => Err(sentence(&no)),
                    None => Ok((false, ran.stdout, ran.stderr)),
                };
            }
        }
    }
}

fn off(why: &str) -> String {
    format!("Private registries are off on this PC: the secure credential store isn't available ({why}).")
}

fn check_pin(r: &Reference, digest: &str) -> Result<(), Unresolved> {
    match &r.digest {
        Some(pin) if pin != digest => Err(Unresolved::Failed(format!("{} is pinned to {pin} but the registry served {digest}; nothing ran.", r.source()))),
        _ => Ok(()),
    }
}

impl Resolver for Registry {
    fn resolve(&self, owner: &OwnerKey, image: &str) -> Result<Resolved, Unresolved> {
        let r = Reference::parse(image);
        // Every resolve is followed by engine work (the run, build or pull it is for), and the
        // registry step below asks the engine's Podman anyway: never gated on `ready`. Only
        // `peek` (a preview) leaves a sleeping engine alone.
        if r.is_local() {
            // Podman's own words with the answer: a build that just answered Ok and then reads
            // as missing must say why (S9.24 rerun).
            let id = self.client(owner).built(&r, r.digest.as_deref()).map_err(|why| {
                let said = if why.is_empty() { String::new() } else { format!(" ({why})") };
                tracing::warn!("local image lookup missed {image}{said}");
                Unresolved::Failed(format!("{image} isn't on this PC: build it first.{said}"))
            })?;
            return Ok(Resolved { id, cached: true });
        }
        let cached = self.client(owner).cached_for_use(&r, r.digest.as_deref());
        let (digest, hit) = match (self.policy, cached) {
            (Policy::Offline, None) => return Err(Unresolved::NotCached),
            (Policy::Offline | Policy::IfMissing, Some(digest)) => (digest, true),
            (_, cached) => {
                let m = self.fetch(owner, &r)?;
                let hit = cached.as_deref() == Some(m.digest.as_str());
                (m.digest, hit)
            }
        };
        check_pin(&r, &digest)?;
        self.authorize(owner, &digest)?;
        Ok(Resolved { id: digest, cached: hit })
    }

    /// What the VM's store has, asked no registry: a private one still needs this project's grant.
    fn in_store(&self, owner: &OwnerKey, image: &str) -> bool {
        self.peek(owner, image).is_ok()
    }

    fn pull(&self, owner: &OwnerKey, image: &str, resolved: &Resolved, timeout: Duration) -> Result<(), Unresolved> {
        let r = Reference::parse(image);
        self.authorize(owner, &resolved.id)?;
        let (auth, store_off) = match self.grant(owner, &r.scope()) {
            Ok(auth) => (auth, None),
            Err(why) => (None, Some(why)),
        };
        let got = self
            .client(owner)
            .pull(&r, &resolved.id, &self.platform, auth.as_ref(), timeout)
            .map_err(|e| self.explain(&r, e, auth.is_some(), store_off.as_deref()))?;
        if got != resolved.id {
            return Err(Unresolved::Failed(format!("{} should be {} but {got} arrived; it won't run.", r.source(), resolved.id)));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::vm::run_image::unresolved_message;
    use super::*;
    use std::sync::Arc;

    const CANARY: &str = "canary-s3cr3t-7f1d";

    #[test]
    fn the_auth_file_is_where_the_podman_that_reads_it_sees_it() {
        let data = Path::new("/u/Library/Application Support/UEFN-Ducky");
        // Every OS: app data, never the sandboxes mount (macOS and Linux hand the bytes to their
        // Lima guest over stdin, `engine::podman_with_host_file`; Windows' client reads the PC's).
        assert_eq!(auth_dir(data), data.join("sandbox").join("registry").join("auth"));
        assert!(!auth_dir(data).starts_with(data.join("sandboxes")));
        // An older build's folder on the mount goes at start, and nothing else beside it.
        let root = std::env::temp_dir().join(format!("ducky-old-auth-{}", crate::api::uuid4()));
        std::fs::create_dir_all(root.join(AUTH_IN_SANDBOXES)).unwrap();
        std::fs::write(root.join(AUTH_IN_SANDBOXES).join("auth-1-0.json"), "{\"auths\":{}}").unwrap();
        std::fs::create_dir_all(root.join("chat-1")).unwrap();
        std::fs::write(root.join("chat-1").join("keep.txt"), "x").unwrap();
        remove_old_auth(&root);
        assert!(!root.join(AUTH_IN_SANDBOXES).exists(), "the old credential folder is gone");
        assert!(root.join("chat-1").join("keep.txt").is_file(), "a sandbox beside it stays");
        remove_old_auth(&root); // nothing there: no error
        let _ = std::fs::remove_dir_all(&root);
        // The pull names the file it wrote, at the path where it was written; gone afterwards.
        let dir = std::env::temp_dir().join(format!("ducky-auth-{}", crate::api::uuid4())).join("auth");
        let (seen, file) = (Arc::new(Mutex::new(Vec::<String>::new())), Arc::new(Mutex::new(None)));
        let (s, f) = (Arc::clone(&seen), Arc::clone(&file));
        let client = PodmanClient::new(
            dir.clone(),
            Box::new(move |args: &[String], _| {
                // The read-back after the pull (`image inspect`) names no auth file.
                let Some(at) = args.iter().position(|a| a == "--authfile") else { return Ok((true, "sha256:abc linux/amd64".into(), String::new())) };
                let path = args[at + 1].clone();
                *f.lock().unwrap() = Some((Path::new(&path).is_file(), std::fs::read_to_string(&path).unwrap_or_default()));
                s.lock().unwrap().push(path);
                Ok((true, "sha256:abc linux/amd64".into(), String::new()))
            }),
            Box::new(|| true),
        );
        let r = Reference::parse("busybox");
        client.manifest(&r, "linux/amd64", Some(&Secret::new(format!("u:{CANARY}")))).unwrap();
        let path = seen.lock().unwrap()[0].clone();
        assert!(Path::new(&path).starts_with(&dir), "{path}");
        let (existed, body) = file.lock().unwrap().clone().unwrap();
        assert!(existed && body.contains("auths"), "the file was there while Podman ran");
        assert!(!Path::new(&path).exists(), "the file is removed after the pull");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        }
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
    const API: &str = "registry.example/team/api";

    #[test]
    fn linux_podman_gets_duckys_own_registries_file() {
        let dir = std::env::temp_dir().join(format!("ducky-registry-{}", std::process::id()));
        let (key, path) = linux_env(&dir).unwrap();
        assert_eq!(key, "CONTAINERS_REGISTRIES_CONF");
        assert!(path.starts_with(&dir));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), REGISTRIES_CONF);
        assert_eq!(linux_env(&dir).unwrap().1, path, "a second call reuses the file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct Fake {
        /// scope → (digest per tag, private)
        repos: HashMap<String, (String, bool)>,
        platform: Option<String>,
        error: Mutex<Option<PullError>>,
        /// What a pull lands, when not the asked digest.
        lands: Option<String>,
        /// Tag (`scope:tag`) and digest entries in the VM's store.
        store: Mutex<Vec<String>>,
        calls: Mutex<u32>,
        seen_auth: Mutex<Vec<String>>,
    }

    impl Fake {
        fn with(repos: &[(&str, &str, bool)]) -> Arc<Self> {
            Arc::new(Self { repos: repos.iter().map(|(s, d, p)| (s.to_string(), (d.to_string(), *p))).collect(), ..Self::default() })
        }
        fn answer(&self, r: &Reference, auth: Option<&Secret>) -> Result<String, PullError> {
            *self.calls.lock().unwrap() += 1;
            if let Some(e) = self.error.lock().unwrap().clone() {
                return Err(e);
            }
            if let Some(a) = auth {
                self.seen_auth.lock().unwrap().push(a.expose().into());
            }
            let (digest, private) = self.repos.get(&r.scope()).ok_or(PullError::NotFound)?;
            if *private && !auth.is_some_and(|a| a.expose().ends_with(CANARY)) {
                return Err(PullError::Denied);
            }
            Ok(digest.clone())
        }
    }

    struct Shared(Arc<Fake>);
    impl Client for Shared {
        fn manifest(&self, r: &Reference, platform: &str, auth: Option<&Secret>) -> Result<Manifest, PullError> {
            let digest = self.0.answer(r, auth)?;
            Ok(Manifest { digest, platform: self.0.platform.clone().unwrap_or_else(|| platform.into()) })
        }
        fn pull(&self, r: &Reference, digest: &str, _: &str, auth: Option<&Secret>, _: Duration) -> Result<String, PullError> {
            self.0.answer(r, auth)?;
            let got = self.0.lands.clone().unwrap_or_else(|| digest.into());
            let mut store = self.0.store.lock().unwrap();
            store.push(got.clone());
            store.push(format!("{}:{}", r.scope(), r.tag.clone().unwrap_or_default()));
            Ok(got)
        }
        fn cached(&self, r: &Reference, digest: Option<&str>) -> Option<String> {
            let store = self.0.store.lock().unwrap();
            match digest {
                Some(d) => store.contains(&d.to_string()).then(|| d.to_string()),
                None => {
                    let tag = format!("{}:{}", r.scope(), r.tag.clone().unwrap_or_default());
                    store.iter().position(|e| *e == tag).and_then(|i| i.checked_sub(1)).map(|i| store[i].clone())
                }
            }
        }
    }

    #[derive(Default)]
    struct MemVault {
        map: Mutex<HashMap<String, Secret>>,
        broken: bool,
    }
    struct SharedVault(Arc<MemVault>);
    impl Vault for SharedVault {
        fn put(&self, key: &str, value: &Secret) -> Result<(), String> {
            if self.0.broken {
                return Err("no Secret Service on this desktop".into());
            }
            self.0.map.lock().unwrap().insert(key.into(), value.clone());
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<Secret>, String> {
            if self.0.broken {
                return Err("no Secret Service on this desktop".into());
            }
            Ok(self.0.map.lock().unwrap().get(key).cloned())
        }
        fn remove(&self, key: &str) -> Result<(), String> {
            self.0.map.lock().unwrap().remove(key);
            Ok(())
        }
    }

    /// Chat `a…` and `b…` are in project A, chat `c…` in project C.
    fn registry(fake: &Arc<Fake>, vault: &Arc<MemVault>) -> Registry {
        let project = |o: &OwnerKey| Some(if o.chat.starts_with('c') { "C".to_string() } else { "A".to_string() });
        let mut r = Registry::new(Box::new(Shared(fake.clone())), Box::new(SharedVault(vault.clone())), Box::new(project), None);
        r.platform = "linux/amd64".into();
        r
    }

    fn chat(id: &str) -> OwnerKey {
        OwnerKey::new(id, "box")
    }

    /// Resolve and pull as `run_image::run` does; the answer or the person-facing message.
    fn get(reg: &Registry, owner: &OwnerKey, image: &str) -> Result<Resolved, String> {
        let resolved = reg.resolve(owner, image).map_err(|w| unresolved_message(image, &w))?;
        if !resolved.cached {
            reg.pull(owner, image, &resolved, Duration::from_secs(60)).map_err(|w| unresolved_message(image, &w))?;
        }
        Ok(resolved)
    }

    fn no_canary(texts: &[String]) {
        for t in texts {
            assert!(!t.contains(CANARY), "secret leaked: {t}");
        }
    }

    #[test]
    fn a_refusal_is_one_sentence_with_its_way_out() {
        assert_eq!(sentence(&json!({"error": "No internet.", "fix": "Connect this PC."})), "No internet. Connect this PC.");
        assert_eq!(sentence(&json!({"error": "No internet."})), "No internet.");
        // Every real pull goes through the watch, and only a pull.
        let source = include_str!("registry.rs");
        let runner = &source[source.find("pub(crate) fn podman_runner(").unwrap()..];
        assert!(runner.find("return watched_pull(&machine, args, timeout);").unwrap() < runner.find("cmd.command(&args)").unwrap());
    }

    #[test]
    fn references_split_registry_repository_tag_and_digest() {
        let r = Reference::parse("alpine");
        assert_eq!((r.registry.as_str(), r.repository.as_str(), r.tag.as_deref(), r.digest), ("docker.io", "library/alpine", Some("latest"), None));
        let r = Reference::parse("localhost:5000/x/y:2@sha256:ab");
        assert_eq!((r.registry.as_str(), r.repository.as_str(), r.tag.as_deref(), r.digest.as_deref()), ("localhost:5000", "x/y", Some("2"), Some("sha256:ab")));
        assert_eq!(r.source(), "localhost:5000/x/y:2@sha256:ab");
        assert!(Reference::parse("localhost/ducky-ab/app:1").is_local());
    }

    #[test]
    fn a_peek_reads_the_store_and_never_asks_the_registry() {
        let fake = Fake::with(&[("docker.io/library/nginx", "sha256:n1", false), (API, "sha256:p1", true)]);
        let vault = Arc::new(MemVault::default());
        let reg = registry(&fake, &vault);
        assert_eq!(reg.peek(&chat("a1"), "nginx:1"), Err(Unresolved::NotCached));
        assert_eq!(*fake.calls.lock().unwrap(), 0, "nothing pulled, no manifest asked");
        get(&reg, &chat("a1"), "nginx:1").unwrap();
        let calls = *fake.calls.lock().unwrap();
        assert_eq!(reg.peek(&chat("a1"), "nginx:1"), Ok(Resolved { id: "sha256:n1".into(), cached: true }));
        assert_eq!(*fake.calls.lock().unwrap(), calls);
        // A private digest in the store still needs this project's grant.
        vault.map.lock().unwrap().insert(grant_key("A", API), Secret::new(format!("u:{CANARY}")));
        get(&reg, &chat("a1"), &format!("{API}:1")).unwrap();
        assert!(matches!(reg.peek(&chat("c1"), &format!("{API}:1")), Err(Unresolved::NoGrant { .. })));
    }

    #[test]
    fn an_image_already_here_needs_no_registry() {
        let fake = Fake::with(&[("docker.io/library/nginx", "sha256:n1", false)]);
        let reg = registry(&fake, &Arc::new(MemVault::default()));
        assert!(!reg.in_store(&chat("a1"), "nginx:1"));
        get(&reg, &chat("a1"), "nginx:1").unwrap();
        let calls = *fake.calls.lock().unwrap();
        assert!(reg.in_store(&chat("a1"), "nginx:1"));
        assert_eq!(*fake.calls.lock().unwrap(), calls, "no registry was asked");
    }

    #[test]
    fn a_newer_base_is_asked_for_although_one_is_here() {
        let fake = Fake::with(&[("docker.io/library/nginx", "sha256:n1", false)]);
        let reg = registry(&fake, &Arc::new(MemVault::default()));
        get(&reg, &chat("a1"), "nginx:1").unwrap();
        let calls = || *fake.calls.lock().unwrap();
        let before = calls();
        reg.pull_newer(&chat("a1"), "nginx:1").unwrap();
        assert_eq!(calls(), before + 1);
        // Nothing newer stands behind these.
        reg.pull_newer(&chat("a1"), "nginx@sha256:n1").unwrap();
        reg.pull_newer(&chat("a1"), "localhost/ducky-a1/app:1").unwrap();
        assert_eq!(calls(), before + 1);
    }

    #[test]
    fn a_builds_login_file_is_the_projects_or_empty() {
        let (fake, vault) = (Fake::with(&[]), Arc::new(MemVault::default()));
        let reg = registry(&fake, &vault);
        assert_eq!(reg.login_file(&chat("a1"), "ghcr.io/me/cache").expose(), r#"{"auths":{}}"#);
        vault.map.lock().unwrap().insert(grant_key("A", "ghcr.io"), Secret::new(format!("me:{CANARY}")));
        let file: Value = serde_json::from_str(reg.login_file(&chat("a1"), "ghcr.io/me/cache").expose()).unwrap();
        assert_eq!(file["auths"]["ghcr.io"]["auth"], base64::engine::general_purpose::STANDARD.encode(format!("me:{CANARY}")));
        assert_eq!(reg.login_file(&chat("c1"), "ghcr.io/me/cache").expose(), r#"{"auths":{}}"#, "another project's");
    }

    #[test]
    fn a_public_image_resolves_to_its_digest_and_says_where_from() {
        let fake = Fake::with(&[("docker.io/library/alpine", "sha256:a1", false)]);
        let reg = registry(&fake, &Arc::default());
        let got = get(&reg, &chat("a1"), "alpine:3").unwrap();
        assert_eq!(got, Resolved { id: "sha256:a1".into(), cached: false });
        assert_eq!(reg.describe("alpine:3", &got), "docker.io/library/alpine:3 for linux/amd64 → sha256:a1");
        assert!(get(&reg, &chat("a1"), "alpine:3").unwrap().cached, "the second run uses the cache");
    }

    #[test]
    fn a_denied_scope_asks_to_reconnect_and_pulls_nothing() {
        let fake = Fake::with(&[(API, "sha256:p1", true), ("registry.example/team/web", "sha256:w1", true)]);
        let vault = Arc::new(MemVault::default());
        let reg = registry(&fake, &vault);
        let err = get(&reg, &chat("a1"), &format!("{API}:1")).unwrap_err();
        assert!(err.contains("Reconnect registry.example"), "{err}");
        reg.connect("A", "registry.example", "team/web", &Secret::new(CANARY)).unwrap();
        assert!(get(&reg, &chat("a1"), &format!("{API}:1")).unwrap_err().contains("Reconnect"), "a grant covers one repository only");
        assert!(fake.store.lock().unwrap().is_empty());
        no_canary(&[err]);
    }

    #[test]
    fn expiry_rate_limits_tls_and_interruptions_answer_once_without_retrying() {
        let fake = Fake::with(&[(API, "sha256:p1", true)]);
        let vault = Arc::new(MemVault::default());
        let reg = registry(&fake, &vault);
        reg.connect("A", "registry.example", "team/api", &Secret::new(CANARY)).unwrap();
        let cases = [
            (PullError::Expired, "expired. Reconnect"),
            (PullError::RateLimited { retry_after: Duration::from_secs(30) }, "try again in 30 s"),
            (PullError::Tls("unknown issuer".into()), "never pulls without a valid certificate"),
            (PullError::Interrupted, "run it again"),
        ];
        let mut texts = Vec::new();
        for (error, want) in cases {
            *fake.calls.lock().unwrap() = 0;
            *fake.error.lock().unwrap() = Some(error);
            let err = get(&reg, &chat("a1"), &format!("{API}:1")).unwrap_err();
            assert!(err.contains(want), "{err}");
            assert_eq!(*fake.calls.lock().unwrap(), 1, "no retry loop: {err}");
            texts.push(err);
        }
        no_canary(&texts);
    }

    #[test]
    fn a_mismatched_digest_never_runs() {
        let fake = Fake::with(&[("docker.io/library/alpine", "sha256:a1", false)]);
        let reg = registry(&fake, &Arc::default());
        let err = get(&reg, &chat("a1"), "alpine@sha256:other").unwrap_err();
        assert!(err.contains("pinned to sha256:other but the registry served sha256:a1"), "{err}");
        let fake = Arc::new(Fake { lands: Some("sha256:evil".into()), ..Arc::try_unwrap(Fake::with(&[("docker.io/library/alpine", "sha256:a1", false)])).ok().unwrap() });
        let reg = registry(&fake, &Arc::default());
        assert!(get(&reg, &chat("a1"), "alpine").unwrap_err().contains("sha256:evil arrived; it won't run"));
    }

    #[test]
    fn another_architecture_is_refused_not_emulated() {
        let fake = Arc::new(Fake { platform: Some("linux/arm64".into()), ..Arc::try_unwrap(Fake::with(&[("docker.io/library/alpine", "sha256:a1", false)])).ok().unwrap() });
        let reg = registry(&fake, &Arc::default());
        assert!(get(&reg, &chat("a1"), "alpine").unwrap_err().contains("no linux/amd64 build"));
    }

    #[test]
    fn another_owner_with_the_same_tag_is_refused_even_from_the_cache() {
        let fake = Fake::with(&[(API, "sha256:p1", true)]);
        let vault = Arc::new(MemVault::default());
        let reg = registry(&fake, &vault);
        reg.connect("A", "registry.example", "team/api", &Secret::new(CANARY)).unwrap();
        assert!(get(&reg, &chat("a1"), &format!("{API}:1")).is_ok());
        assert!(get(&reg, &chat("b1"), &format!("{API}:1")).is_ok(), "same project, same grant");
        let calls = *fake.calls.lock().unwrap();
        for image in [format!("{API}:1"), format!("{API}@sha256:p1")] {
            let err = get(&reg, &chat("c1"), &image).unwrap_err();
            assert!(err.contains("Reconnect registry.example"), "{err}");
        }
        assert_eq!(*fake.calls.lock().unwrap(), calls, "a cache hit still checks the grant, and asks nobody");
    }

    #[test]
    fn revoke_stops_new_uses() {
        let fake = Fake::with(&[(API, "sha256:p1", true)]);
        let vault = Arc::new(MemVault::default());
        let reg = registry(&fake, &vault);
        reg.connect("A", "registry.example", "team/api", &Secret::new(CANARY)).unwrap();
        assert!(get(&reg, &chat("a1"), &format!("{API}:1")).is_ok());
        reg.revoke("A", "registry.example", "team/api").unwrap();
        assert!(get(&reg, &chat("a1"), &format!("{API}:1")).unwrap_err().contains("Reconnect"));
        assert!(vault.map.lock().unwrap().is_empty());
    }

    #[test]
    fn offline_runs_the_approved_cache_only() {
        let fake = Fake::with(&[(API, "sha256:p1", true), ("docker.io/library/alpine", "sha256:a1", false)]);
        let vault = Arc::new(MemVault::default());
        let mut reg = registry(&fake, &vault);
        reg.connect("A", "registry.example", "team/api", &Secret::new(CANARY)).unwrap();
        assert!(get(&reg, &chat("a1"), &format!("{API}@sha256:p1")).is_ok());
        reg.policy = Policy::Offline;
        *fake.error.lock().unwrap() = Some(PullError::Offline);
        assert_eq!(get(&reg, &chat("a1"), &format!("{API}@sha256:p1")).unwrap(), Resolved { id: "sha256:p1".into(), cached: true });
        assert!(get(&reg, &chat("c1"), &format!("{API}@sha256:p1")).unwrap_err().contains("Reconnect"), "a second project has no grant");
        assert!(get(&reg, &chat("a1"), "alpine").unwrap_err().contains("offline"));
        reg.policy = Policy::Refresh;
        assert!(get(&reg, &chat("a1"), &format!("{API}@sha256:p1")).unwrap_err().contains("offline"), "refresh asks the registry");
    }

    #[test]
    fn a_missing_secure_store_turns_private_access_off_with_the_reason() {
        let fake = Fake::with(&[(API, "sha256:p1", true), ("docker.io/library/alpine", "sha256:a1", false)]);
        let vault = Arc::new(MemVault { broken: true, ..MemVault::default() });
        let reg = registry(&fake, &vault);
        let err = reg.connect("A", "registry.example", "team/api", &Secret::new(CANARY)).unwrap_err();
        assert!(err.contains("Private registries are off") && err.contains("no Secret Service"), "{err}");
        assert!(get(&reg, &chat("a1"), "alpine").is_ok(), "public images still run");
        let err = get(&reg, &chat("a1"), &format!("{API}:1")).unwrap_err();
        assert!(err.contains("Private registries are off"), "{err}");
        no_canary(&[err]);
    }

    #[test]
    fn the_secret_reaches_only_the_client() {
        let fake = Fake::with(&[(API, "sha256:p1", true)]);
        let vault = Arc::new(MemVault::default());
        let reg = registry(&fake, &vault);
        let secret = Secret::new(CANARY);
        reg.connect("A", "registry.example", "team/api", &secret).unwrap();
        let got = get(&reg, &chat("a1"), &format!("{API}:1")).unwrap();
        assert_eq!(fake.seen_auth.lock().unwrap().first().map(String::as_str), Some(CANARY));
        no_canary(&[format!("{secret:?}"), format!("{got:?}"), reg.describe(API, &got), format!("{:?}", reg.private.lock().unwrap())]);
        no_canary(&fake.store.lock().unwrap().clone());
    }

    #[test]
    fn a_login_covers_its_host_for_one_project_only() {
        let fake = Fake::with(&[(API, "sha256:p1", true)]);
        let vault = Arc::new(MemVault::default());
        let reg = registry(&fake, &vault);
        let answer = reg.connect_login("A", "registry.example", "bob", &Secret::new(CANARY));
        assert_eq!(answer, json!({ "registry": "registry.example", "username": "bob", "project": "A", "state": "connected" }));
        assert!(get(&reg, &chat("a1"), &format!("{API}:1")).is_ok());
        assert!(reg.has_grant(&chat("a1"), "registry.example/any/repo"), "the login covers the whole host");
        assert!(!reg.has_grant(&chat("a1"), "ghcr.io/team/api"));
        assert!(!reg.has_grant(&chat("c1"), API));
        assert!(get(&reg, &chat("c1"), &format!("{API}:1")).unwrap_err().contains("Reconnect registry.example"));
        let revoked = reg.revoke_login("A", "registry.example");
        assert_eq!(revoked["state"], "revoked");
        assert_eq!(revoked["username"], "bob");
        assert!(!reg.has_grant(&chat("a1"), API));
        no_canary(&[answer.to_string(), revoked.to_string()]);
        let refused = reg.connect_login("A", "registry.example/team", "bob", &Secret::new(CANARY));
        assert_eq!(refused["state"], "failed");
        no_canary(&[refused.to_string()]);
    }

    #[test]
    fn has_grant_is_false_without_a_login() {
        let fake = Fake::with(&[(API, "sha256:p1", true)]);
        let reg = registry(&fake, &Arc::default());
        assert!(!reg.has_grant(&chat("a1"), API));
        let broken = registry(&fake, &Arc::new(MemVault { broken: true, ..MemVault::default() }));
        assert!(!broken.has_grant(&chat("a1"), API), "a store that can't be read is no grant");
        assert_eq!(broken.connect_login("A", "registry.example", "bob", &Secret::new(CANARY))["state"], "failed");
    }

    /// A runner that answers `pull` and `inspect` and records each call, plus whether the
    /// auth file existed (and what it held) while Podman ran.
    fn podman_fake(ok: bool, dir: &Path) -> (PodmanClient, Arc<Mutex<Vec<(Vec<String>, Option<String>)>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let run: Runner = Box::new(move |args: &[String], _| {
            let file = args.iter().position(|a| a == "--authfile").and_then(|i| std::fs::read_to_string(&args[i + 1]).ok());
            seen.lock().unwrap().push((args.to_vec(), file));
            match (args[0].as_str(), ok) {
                ("pull", true) => Ok((true, "abc\n".into(), String::new())),
                ("pull", false) => Ok((false, String::new(), format!("Error: unauthorized: bad login {CANARY}"))),
                _ => Ok((true, "sha256:p1 linux/amd64\n".into(), String::new())),
            }
        });
        (PodmanClient::new(dir.to_path_buf(), run, Box::new(|| true)), calls)
    }

    #[test]
    fn the_auth_file_is_gone_after_a_pull() {
        let dir = std::env::temp_dir().join(format!("ducky-auth-{}", std::process::id()));
        let r = Reference::parse(API);
        let secret = Secret::new(format!("bob:{CANARY}"));
        for ok in [true, false] {
            let (client, calls) = podman_fake(ok, &dir);
            let got = client.pull(&r, "sha256:p1", "linux/amd64", Some(&secret), Duration::from_secs(60));
            let calls = calls.lock().unwrap().clone();
            let (args, file) = &calls[0];
            assert_eq!(args[0], "pull");
            assert!(args.iter().all(|a| !a.contains(CANARY)), "never in argv: {args:?}");
            let file = file.clone().expect("the auth file existed during the pull");
            assert!(file.contains(&base64::engine::general_purpose::STANDARD.encode(secret.expose())) && file.contains("registry.example"));
            let path = &args[args.iter().position(|a| a == "--authfile").unwrap() + 1];
            assert!(!Path::new(path).exists(), "removed when the call ends");
            match got {
                Ok(digest) => assert_eq!(digest, "sha256:p1"),
                Err(e) => {
                    assert_eq!(e, PullError::Denied);
                    no_canary(&[format!("{e:?}")]);
                }
            }
        }
        let (client, calls) = podman_fake(true, &dir);
        client.pull(&r, "sha256:p1", "linux/amd64", None, Duration::from_secs(60)).unwrap();
        assert_eq!(calls.lock().unwrap()[0].1.as_deref(), Some(r#"{"auths":{}}"#), "a public pull reads no credentials");
        let _ = std::fs::remove_dir_all(&dir);
    }

    type Calls = Arc<Mutex<Vec<(Vec<String>, Option<String>)>>>;

    /// A registry over a Podman whose store holds the list `localhost/ducky-a1/shop:1` (both
    /// platforms) and the plain image `localhost/ducky-a1/one:1`. A pull lands as asked.
    fn list_registry(dir: &Path) -> (Registry, Calls) {
        let calls: Calls = Arc::default();
        let seen = calls.clone();
        let landed = Mutex::new(String::new());
        let run: Runner = Box::new(move |args: &[String], _| {
            let file = args.iter().position(|a| a == "--authfile").and_then(|i| std::fs::read_to_string(&args[i + 1]).ok());
            seen.lock().unwrap().push((args.to_vec(), file));
            let words: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = match words.as_slice() {
                ["manifest", "exists", name] if !name.ends_with("shop:1") => return Ok((false, String::new(), String::new())),
                ["manifest", "inspect", _] => json!({"manifests": [
                    {"digest": "sha256:x", "platform": {"os": "linux", "architecture": "amd64"}},
                    {"digest": "sha256:a", "platform": {"os": "linux", "architecture": "arm64", "variant": "v8"}},
                ]})
                .to_string(),
                ["pull", _, _, _, platform, ..] => {
                    *landed.lock().unwrap() = platform.to_string();
                    String::new()
                }
                ["image", "inspect", _, format, _] => {
                    let platform = landed.lock().unwrap().clone();
                    match *format {
                        "{{.Id}}" => format!("sha256:id-{}", platform.replace('/', "-")),
                        "{{.Os}}/{{.Architecture}}" => "linux/amd64".into(),
                        _ => format!("sha256:{} {platform}", platform.replace('/', "-")),
                    }
                }
                _ => String::new(),
            };
            Ok((true, out, String::new()))
        });
        let client = PodmanClient::new(dir.to_path_buf(), run, Box::new(|| true));
        let reg = Registry::new(Box::new(client), Box::new(SharedVault(Arc::default())), Box::new(|_: &OwnerKey| Some("A".into())), None);
        (reg, calls)
    }

    #[test]
    fn a_list_is_pushed_with_each_platform() {
        let dir = std::env::temp_dir().join(format!("ducky-push-{}", std::process::id()));
        let (reg, calls) = list_registry(&dir);
        let minute = Duration::from_secs(60);
        let refused = reg.push(&chat("a1"), "ducky-a1/shop:1", "registry.example/team/shop:1", minute).unwrap_err();
        assert!(refused.contains("Connect registry.example") && calls.lock().unwrap().is_empty(), "{refused}");
        reg.connect_login("A", "registry.example", "bob", &Secret::new(CANARY));

        let sent = reg.push(&chat("a1"), "ducky-a1/shop:1", "registry.example/team/shop:1", minute).unwrap();
        assert_eq!(sent, ["linux/amd64", "linux/arm64"]);
        let (args, file) = calls.lock().unwrap().last().cloned().unwrap();
        assert_eq!(args[..5], ["manifest", "push", "--all", "--quiet", "--tls-verify=true"]);
        assert_eq!(args[7..], ["localhost/ducky-a1/shop:1", "docker://registry.example/team/shop:1"]);
        // `--authfile` with a file of the PC: `podman_with_host_file` takes it into the VM.
        assert_eq!(args[5], "--authfile");
        assert!(file.expect("the login was there during the push").contains("registry.example"));
        assert!(!Path::new(&args[6]).exists(), "and is gone after it");
        no_canary(&args);

        // One platform goes out the plain way.
        assert_eq!(reg.push(&chat("a1"), "ducky-a1/one:1", "registry.example/team/one:1", minute).unwrap(), ["linux/amd64"]);
        assert_eq!(calls.lock().unwrap().last().unwrap().0[0], "push");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_chats_own_image_goes_out_and_only_to_a_named_repository() {
        let (reg, calls) = list_registry(&std::env::temp_dir());
        reg.connect_login("A", "docker.io", "bob", &Secret::new(CANARY));
        let push = |image: &str, to: &str| reg.push(&chat("a1"), image, to, Duration::from_secs(60)).unwrap_err();
        for image in ["docker.io/library/alpine:3", "ducky-b2/shop:1", "localhost/ducky-b2/shop:1", "--all"] {
            assert!(push(image, "docker.io/me/shop:1").contains("own images"), "{image}");
        }
        for to in ["shop:1", "localhost/shop:1", "docker.io/me/shop@sha256:ab"] {
            assert!(push("ducky-a1/shop:1", to).contains("no place to push to"), "{to}");
        }
        assert!(calls.lock().unwrap().is_empty(), "nothing ran");
    }

    #[test]
    fn a_base_is_fetched_for_each_platform_and_kept_as_one_list() {
        let dir = std::env::temp_dir().join(format!("ducky-gather-{}", std::process::id()));
        let (reg, calls) = list_registry(&dir);
        let both = ["linux/amd64".to_string(), "linux/arm64".to_string()];
        let minute = Duration::from_secs(60);
        reg.pull_platforms(&chat("a1"), "alpine:3", &both, minute).unwrap();
        let ran: Vec<Vec<String>> = calls.lock().unwrap().iter().map(|(args, _)| args.clone()).collect();
        assert_eq!(ran.iter().filter(|a| a[0] == "pull").map(|a| a[4].as_str()).collect::<Vec<_>>(), both);
        assert_eq!(ran.last().unwrap()[..], ["manifest", "create", "docker.io/library/alpine:3", "id-linux-amd64", "id-linux-arm64"]);
        assert_eq!(ran[ran.len() - 2][0], "untag", "the name is free before the list takes it");

        // One platform needs no list; an image built here is never fetched.
        calls.lock().unwrap().clear();
        reg.pull_platforms(&chat("a1"), "alpine:3", &both[1..], minute).unwrap();
        reg.pull_platforms(&chat("a1"), "localhost/ducky-a1/shop:1", &both, minute).unwrap();
        assert!(calls.lock().unwrap().iter().all(|(args, _)| args[0] == "pull" || args[0] == "image"));

        // The digest of an index holds every platform: its list gets a name of Ducky's own, and
        // the VM's own image is pulled last, so the digest still names that one.
        calls.lock().unwrap().clear();
        let index = format!("python@sha256:{}", "ab12".repeat(16));
        assert_eq!(reg.pull_platforms(&chat("a1"), &index, &both, minute).unwrap().as_deref(), Some("localhost/ducky-base/python:ab12ab12ab12"));
        let ran: Vec<Vec<String>> = calls.lock().unwrap().iter().map(|(args, _)| args.clone()).collect();
        assert_eq!(ran.iter().filter(|a| a[0] == "pull").map(|a| a[4].as_str()).collect::<Vec<_>>(), ["linux/arm64", "linux/amd64"]);
        assert_eq!(ran.last().unwrap()[..], ["manifest", "create", "localhost/ducky-base/python:ab12ab12ab12", "id-linux-arm64", "id-linux-amd64"]);
        assert!(!ran.iter().any(|a| a[0] == "untag"), "the pinned name stays");

        // The digest of one platform's image: Podman pulls that one, whatever platform is asked for.
        let run: Runner = Box::new(|args: &[String], _| Ok((true, if args[0] == "image" { "sha256:one linux/amd64".into() } else { String::new() }, String::new())));
        let client = PodmanClient::new(dir.clone(), run, Box::new(|| true));
        let one = Registry::new(Box::new(client), Box::new(SharedVault(Arc::default())), Box::new(|_: &OwnerKey| None), None);
        let pinned = one.pull_platforms(&chat("a1"), "alpine@sha256:ab", &both, minute);
        assert!(matches!(pinned, Err(Unresolved::Failed(why)) if why.contains("pinned to one platform")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_never_starts_the_engine() {
        let calls = Arc::new(Mutex::new(0));
        let seen = calls.clone();
        let run: Runner = Box::new(move |_, _| {
            *seen.lock().unwrap() += 1;
            Ok((true, "sha256:p1\n".into(), String::new()))
        });
        let asleep = PodmanClient::new(std::env::temp_dir(), run, Box::new(|| false));
        assert_eq!(asleep.cached(&Reference::parse(API), None), None);
        assert_eq!(*calls.lock().unwrap(), 0, "a sleeping engine is never asked");
    }

    #[test]
    fn a_local_build_runs_while_the_engine_reads_asleep() {
        // The S9.24 rerun: the run woke the engine, the machine probe still read "not up", and
        // the chat's own build read as "isn't on this PC: build it first".
        let asked = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let seen = asked.clone();
        let run: Runner = Box::new(move |args, _| {
            seen.lock().unwrap().push(args.to_vec());
            Ok((true, "sha256:local1\n".into(), String::new()))
        });
        let client = PodmanClient::new(std::env::temp_dir(), run, Box::new(|| false));
        let reg = Registry::new(Box::new(client), Box::new(SharedVault(Arc::new(MemVault::default()))), Box::new(|_: &OwnerKey| None), None);
        let image = "localhost/ducky-ducky-fx/app:current";
        assert_eq!(reg.resolve(&chat("a1"), image), Ok(Resolved { id: "sha256:local1".into(), cached: true }));
        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 1, "one local inspect, no pull: {asked:?}");
        assert_eq!(asked[0][..2], ["image".to_string(), "inspect".to_string()]);
        assert_eq!(asked[0].last().map(String::as_str), Some(image));
        drop(asked);
        // The preview still never asks a sleeping engine.
        assert_eq!(reg.peek(&chat("a1"), image), Err(Unresolved::NotCached));
    }

    fn local_registry(run: Runner) -> Registry {
        let client = PodmanClient::new(std::env::temp_dir(), run, Box::new(|| true));
        Registry::new(Box::new(client), Box::new(SharedVault(Arc::new(MemVault::default()))), Box::new(|_: &OwnerKey| None), None)
    }

    #[test]
    fn a_local_build_runs_by_its_id_even_with_a_manifest_digest() {
        // The S9.24 rerun: the build's manifest digest went to `podman run` bare, "image not known".
        let reg = local_registry(Box::new(|args, _| match args[3].as_str() {
            "{{.Digest}}" => Ok((true, "sha256:adb6manifest\n".into(), String::new())),
            _ => Ok((true, "4f1c0ffee\n".into(), String::new())),
        }));
        let image = "localhost/ducky-ducky-fx/app:current";
        assert_eq!(reg.resolve(&chat("a1"), image), Ok(Resolved { id: "sha256:4f1c0ffee".into(), cached: true }));
        // A public image is never answered by its id: its digest is what a pin and a grant check.
        assert_eq!(reg.client.cached_for_use(&Reference::parse("alpine:3.20"), None).as_deref(), Some("sha256:adb6manifest"));
    }

    #[test]
    fn a_preview_reads_a_local_build_from_the_store_only() {
        let reg = local_registry(Box::new(|args, _| match args[3].as_str() {
            f if f.starts_with("{{.Id}}|") => Ok((true, "4f1c0ffee|linux/amd64|5242880|sha256:aa sha256:bb \n".into(), String::new())),
            "{{.Id}}" => Ok((true, "4f1c0ffee\n".into(), String::new())),
            other => panic!("asked {other}"),
        }));
        let image = "localhost/ducky-ducky-fx/app:current";
        assert_eq!(reg.peek(&chat("a1"), image), Ok(Resolved { id: "sha256:4f1c0ffee".into(), cached: true }));
        let info = json!({"id": "sha256:4f1c0ffee", "platform": "linux/amd64", "size": 5_242_880, "layers": ["sha256:aa", "sha256:bb"]});
        assert_eq!(reg.image_info(&chat("a1"), image), Some(info));
    }

    /// An image pulled into the shared machine is not in a chat's own one, and the other way round.
    #[test]
    fn a_chat_with_a_machine_of_its_own_asks_that_ones_podman() {
        static OWN: std::sync::LazyLock<PodmanClient> = std::sync::LazyLock::new(|| PodmanClient::new(std::env::temp_dir(), Box::new(|_: &[String], _: Duration| Ok((true, "sha256:own\n".into(), String::new()))), Box::new(|| true)));
        let mut reg = local_registry(Box::new(|_: &[String], _: Duration| Ok((true, "sha256:shared\n".into(), String::new()))));
        reg.own = Some(|chat| (chat == "a-own").then_some(&*OWN as &dyn Client));
        let id = |who: &str| reg.resolve(&chat(who), "localhost/ducky-x/app:1").unwrap().id;
        assert_eq!((id("a1").as_str(), id("a-own").as_str()), ("sha256:shared", "sha256:own"));
    }

    #[test]
    fn a_missing_local_build_says_what_podman_said() {
        let reg = local_registry(Box::new(|_, _| Ok((false, String::new(), "Error: localhost/ducky-ducky-fx/app:current: image not known\n".into()))));
        let image = "localhost/ducky-ducky-fx/app:current";
        match reg.resolve(&chat("a1"), image) {
            Err(Unresolved::Failed(why)) => assert!(why.starts_with(&format!("{image} isn't on this PC: build it first. (")) && why.contains("image not known"), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_read_back_that_misses_says_why_and_a_stopped_vm_says_so() {
        // vm-x64-guests (macOS): the pull went through, the VM stopped before the read-back, and
        // the answer was a bare "was pulled but can't be read back" with Podman's words dropped.
        let run = || -> Runner {
            Box::new(|args, _| match args[0].as_str() {
                "pull" => Ok((true, "abc\n".into(), String::new())),
                _ => Ok((false, String::new(), "Error: cannot connect to Podman: ssh: connect to host 127.0.0.1 port 60022: Connection refused".into())),
            })
        };
        let r = Reference::parse(API);
        let up = PodmanClient::new(std::env::temp_dir(), run(), Box::new(|| true));
        let Err(PullError::Other(why)) = up.manifest(&r, "linux/amd64", None) else { panic!("a read-back that missed was no error") };
        assert!(why.contains("was pulled but can't be read back") && why.contains("Connection refused"), "{why}");
        let stopped = PodmanClient::new(std::env::temp_dir(), run(), Box::new(|| false));
        assert!(matches!(stopped.manifest(&r, "linux/amd64", None), Err(PullError::Other(why)) if why == VM_NOT_UP));
    }

    #[test]
    fn a_failed_dial_is_offline_only_when_the_vm_is_up() {
        let refused = || -> Runner { Box::new(|_, _| Ok((false, String::new(), "Error: unable to connect to Podman socket: dial tcp 127.0.0.1:53431: connection refused".into()))) };
        let r = Reference::parse(API);
        let asleep = PodmanClient::new(std::env::temp_dir(), refused(), Box::new(|| false));
        assert_eq!(asleep.manifest(&r, "linux/amd64", None).err(), Some(PullError::Other(VM_NOT_UP.into())), "a stopped VM is not 'offline'");
        let up = PodmanClient::new(std::env::temp_dir(), refused(), Box::new(|| true));
        assert_eq!(up.manifest(&r, "linux/amd64", None).err(), Some(PullError::Offline));
    }

    /// A Mac's slow VM needed more than ten minutes for Grafana's image and was cut off each time.
    #[test]
    fn a_slow_download_by_name_gets_an_hour() {
        let given = Arc::new(Mutex::new(Duration::ZERO));
        let seen = given.clone();
        let run: Runner = Box::new(move |args, left| {
            if args[0] == "pull" {
                *seen.lock().unwrap() = left;
            }
            Ok((true, "sha256:b5 linux/amd64\n".into(), String::new()))
        });
        let client = PodmanClient::new(std::env::temp_dir(), run, Box::new(|| true));
        assert!(client.manifest(&Reference::parse("grafana/grafana"), "linux/amd64", None).is_ok());
        assert!(*given.lock().unwrap() > Duration::from_secs(55 * 60), "a slow connection is cut off");
    }

    #[test]
    fn one_failed_dial_is_tried_again_before_it_reads_as_offline() {
        let pulls = Arc::new(AtomicU64::new(0));
        let seen = pulls.clone();
        let flaky: Runner = Box::new(move |args, _| match args[0].as_str() {
            "pull" if seen.fetch_add(1, Ordering::SeqCst) == 0 => {
                Ok((false, String::new(), "Error: initializing source docker://busybox:1.36: pinging container registry registry-1.docker.io: Get \"https://registry-1.docker.io/v2/\": dial tcp: lookup registry-1.docker.io on 192.168.5.3:53: read udp: i/o timeout".into()))
            }
            "pull" => Ok((true, "sha256:1d\n".into(), String::new())),
            _ => Ok((true, "sha256:b5 linux/amd64\n".into(), String::new())),
        });
        let client = PodmanClient::new(std::env::temp_dir(), flaky, Box::new(|| true));
        let got = client.manifest(&Reference::parse("busybox:1.36"), "linux/amd64", None);
        assert_eq!(got.map(|m| m.digest), Ok("sha256:b5".to_string()), "the second try pulled it");
        assert_eq!(pulls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn podman_errors_become_clear_answers_without_the_secret() {
        let secret = Secret::new(format!("bob:{CANARY}"));
        assert_eq!(classify("Error: toomanyrequests: slow down", None), PullError::RateLimited { retry_after: Duration::from_secs(60) });
        assert_eq!(classify("Error: unauthorized: authentication required", None), PullError::Denied);
        assert_eq!(classify("Error: token expired", None), PullError::Expired);
        assert_eq!(classify("dial tcp: lookup ghcr.io: no such host", None), PullError::Offline);
        assert_eq!(classify("manifest unknown", None), PullError::NotFound);
        match classify(&format!("x509: certificate signed by unknown authority ({CANARY})"), Some(&secret)) {
            PullError::Tls(why) => assert!(why.contains("x509") && !why.contains(CANARY), "{why}"),
            other => panic!("{other:?}"),
        }
        match classify(&format!("weird {CANARY}"), Some(&secret)) {
            PullError::Other(why) => assert!(!why.contains(CANARY), "{why}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn private_digests_survive_a_restart() {
        let file = std::env::temp_dir().join(format!("ducky-private-{}.json", std::process::id()));
        let fake = Fake::with(&[(API, "sha256:p1", true)]);
        let vault = Arc::new(MemVault::default());
        let project = |o: &OwnerKey| Some(if o.chat.starts_with('c') { "C".to_string() } else { "A".to_string() });
        let reg = Registry::new(Box::new(Shared(fake.clone())), Box::new(SharedVault(vault.clone())), Box::new(project), Some(file.clone()));
        reg.connect("A", "registry.example", "team/api", &Secret::new(CANARY)).unwrap();
        assert!(get(&reg, &chat("a1"), &format!("{API}:1")).is_ok());
        let again = Registry::new(Box::new(Shared(fake.clone())), Box::new(SharedVault(vault)), Box::new(project), Some(file.clone()));
        assert!(again.resolve(&chat("c1"), &format!("{API}@sha256:p1")).is_err());
        assert!(!std::fs::read_to_string(&file).unwrap().contains(CANARY));
        let _ = std::fs::remove_file(file);
    }
}
