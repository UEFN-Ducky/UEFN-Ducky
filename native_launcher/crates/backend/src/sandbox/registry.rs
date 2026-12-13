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

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use super::vm::names::{with_registry, REGISTRIES_CONF};
use super::vm::run_image::{Resolved, Resolver, Unresolved};
use super::vm::OwnerKey;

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
/// macOS/Linux: the Keychain / Secret Service through `keyring`.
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
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
    fn remove(&self, key: &str) -> Result<(), String> {
        match entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(not(windows))]
fn entry(key: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new("UEFN Ducky registry", key).map_err(|e| e.to_string())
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

pub struct Registry {
    client: Box<dyn Client>,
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
        Self { client, vault, project, policy: Policy::IfMissing, platform: host_platform(), private: Mutex::new(private), private_file }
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

    /// `docker.io/library/alpine:3 for linux/amd64 → sha256:…`
    pub fn describe(&self, image: &str, resolved: &Resolved) -> String {
        format!("{} for {} → {}", Reference::parse(image).source(), self.platform, resolved.id)
    }

    fn grant(&self, owner: &OwnerKey, scope: &str) -> Result<Option<Secret>, String> {
        match (self.project)(owner) {
            Some(project) => self.vault.get(&grant_key(&project, scope)),
            None => Ok(None),
        }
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

    fn fetch(&self, owner: &OwnerKey, r: &Reference) -> Result<Manifest, Unresolved> {
        let (auth, store_off) = match self.grant(owner, &r.scope()) {
            Ok(auth) => (auth, None),
            Err(why) => (None, Some(why)),
        };
        let m = self.client.manifest(r, &self.platform, auth.as_ref()).map_err(|e| self.explain(r, e, auth.is_some(), store_off.as_deref()))?;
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
        let cached = self.client.cached(&r, r.digest.as_deref());
        if r.is_local() {
            let id = cached.ok_or_else(|| Unresolved::Failed(format!("{image} isn't on this PC: build it first.")))?;
            return Ok(Resolved { id, cached: true });
        }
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

    fn pull(&self, owner: &OwnerKey, image: &str, resolved: &Resolved, timeout: Duration) -> Result<(), Unresolved> {
        let r = Reference::parse(image);
        self.authorize(owner, &resolved.id)?;
        let (auth, store_off) = match self.grant(owner, &r.scope()) {
            Ok(auth) => (auth, None),
            Err(why) => (None, Some(why)),
        };
        let got = self
            .client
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
            if *private && auth.map(Secret::expose) != Some(CANARY) {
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
    fn references_split_registry_repository_tag_and_digest() {
        let r = Reference::parse("alpine");
        assert_eq!((r.registry.as_str(), r.repository.as_str(), r.tag.as_deref(), r.digest), ("docker.io", "library/alpine", Some("latest"), None));
        let r = Reference::parse("localhost:5000/x/y:2@sha256:ab");
        assert_eq!((r.registry.as_str(), r.repository.as_str(), r.tag.as_deref(), r.digest.as_deref()), ("localhost:5000", "x/y", Some("2"), Some("sha256:ab")));
        assert_eq!(r.source(), "localhost:5000/x/y:2@sha256:ab");
        assert!(Reference::parse("localhost/ducky-ab/app:1").is_local());
    }

    #[test]
    fn a_public_image_resolves_to_its_digest_and_says_where_from() {
        let fake = Fake::with(&[("docker.io/library/alpine", "sha256:a1", false)]);
        let reg = registry(&fake, &Arc::default());
        let got = get(&reg, &chat("a1"), "alpine:3").unwrap();
        assert_eq!(got, Resolved { id: "sha256:a1".into(), cached: false });
        assert_eq!(reg.describe("alpine:3", &got), "docker.io/library/alpine:3 for linux/amd64 → sha256:a1");
        assert_eq!(get(&reg, &chat("a1"), "alpine:3").unwrap().cached, true, "the second run uses the cache");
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
