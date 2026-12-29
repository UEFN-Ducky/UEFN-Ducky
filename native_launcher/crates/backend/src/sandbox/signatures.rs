//! Verifies an image's signature, and which images a project allows.
//!
//! A digest says it is the same file, a signature says who made it. A pinned cosign runs in
//! Ducky's Linux VM against the image's digest, never its tag. What a signature says about
//! itself is not trusted: its annotations are the signer's own words, so the name is read from
//! the certificate and then checked again as the one expected identity and issuer. Only a name
//! that passed that second check is shown.
//!
//! A project's rules (its allowed images, the signer an image must have) belong to the chat
//! that owns its sandbox, as in `devices.rs`. Only the person changes them, in the tab. They
//! are kept under `app_data_dir()`, which the walls deny to every sandbox.

#![allow(clippy::disallowed_methods)] // disk work is sync code only: `tab` and `agent` wrap it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::panel::refusal;
use super::registry::Reference;
use super::vm::names::with_registry;
use super::vm::run_image::{image_ok, run_reference, unresolved_message, Resolver};
use super::vm::{Engine, EngineState, JobResult, JobSpec, OperationKey, OwnerKey};
use crate::api::Api;

type Fields = Map<String, Value>;

/// cosign v3.1.7 by each platform's own manifest digest, for the processor Ducky's VM runs.
const COSIGN: &str = if cfg!(target_arch = "aarch64") { COSIGN_ARM64 } else { COSIGN_AMD64 };
const COSIGN_AMD64: &str = "ghcr.io/sigstore/cosign/cosign@sha256:31127244718217cd2d148c59cdc48a4710c9f597134663975243809cb9d873f4";
const COSIGN_ARM64: &str = "ghcr.io/sigstore/cosign/cosign@sha256:85cf981c24c77bd19aeb6512e358fe5ad1abfb22b6fb5bf8acee06ec567b41bb";
const PULL_TIMEOUT: Duration = super::builds::BASE_PULL_TIMEOUT;
const INSPECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Podman ends the check itself at [`COSIGN_SECONDS`]; the job's own limit comes after it.
const COSIGN_SECONDS: &str = "90";
const COSIGN_TIMEOUT: Duration = Duration::from_secs(120);
/// "Not signed" and "wrong" are asked again after a day: a signature can be added later.
const RECHECK_S: u64 = 24 * 60 * 60;
const MAX_KEPT: usize = 500;
/// Signers looked at per image.
const MAX_SIGNERS: usize = 8;

const ASLEEP: &str = "Ducky's Linux VM isn't running, so the signature wasn't checked.";
const ONLY_YOU: &str = "Only the person can change which images this project allows; nothing was changed.";
const WHERE: &str = "Ask the person to open the Sandbox tab's Images page.";
const DAMAGED: &str = "This PC's list of image rules can't be read, so no image is allowed until it is repaired.";

/// One cosign check at a time for the tab and the agents: a page of images is a queue, not a
/// crowd of containers. A run that waits for its own check doesn't queue here.
static QUEUE: Mutex<()> = Mutex::new(());
/// One writer at a time: read, change, replace.
static LOCK: Mutex<()> = Mutex::new(());
static CHECKS: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------- the verdict

/// Who signed, as the certificate says and cosign confirmed.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Signer {
    identity: String,
    issuer: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum State {
    Signed,
    Unsigned,
    Wrong,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Verdict {
    state: State,
    /// Not empty exactly when `state` is `Signed` (or a rule turned that into `Wrong`).
    signers: Vec<Signer>,
    /// The digest that was checked.
    digest: String,
    /// The sentence for every state but `Signed`.
    why: String,
    #[serde(default)]
    at: u64,
}

impl Verdict {
    fn new(state: State, digest: &str, why: impl Into<String>) -> Self {
        Self { state, signers: Vec::new(), digest: digest.into(), why: why.into(), at: 0 }
    }

    fn unknown(digest: &str, why: impl Into<String>) -> Self {
        Self::new(State::Unknown, digest, why)
    }

    /// A signed image whose signer is not the expected one is wrong, and says both names.
    fn against(mut self, expected: Option<&Signer>) -> Self {
        let Some(want) = expected else { return self };
        if self.state != State::Signed {
            return self;
        }
        if let Some(at) = self.signers.iter().position(|s| same_signer(s, want)) {
            self.signers.swap(0, at);
        } else {
            self.why = format!("Signed by {}, this project expects {}.", self.signers[0].identity, want.identity);
            self.state = State::Wrong;
        }
        self
    }

    fn json(&self, expected: Option<&Signer>) -> Value {
        let mut out = json!({"ok": true, "state": self.state, "digest": self.digest, "signers": self.signers});
        if let Some(first) = self.signers.first() {
            out["identity"] = json!(first.identity);
            out["issuer"] = json!(first.issuer);
        }
        if !self.why.is_empty() {
            out["why"] = json!(self.why);
        }
        if let Some(want) = expected {
            out["expected"] = json!(want);
        }
        out
    }
}

/// The same maker: a build workflow's identity ends with the branch or tag it ran on
/// (`…/release.yml@refs/tags/v1.2`), which changes with every release.
fn same_signer(a: &Signer, b: &Signer) -> bool {
    let maker = |s: &str| s.split_once("@refs/").map_or(s, |(maker, _)| maker).to_string();
    a.issuer == b.issuer && maker(&a.identity) == maker(&b.identity)
}

// ---------------------------------------------------------------- cosign

/// What one `cosign verify` said.
#[derive(Clone, Debug, PartialEq)]
enum Seen {
    Good,
    Unsigned,
    Wrong(String),
    Unknown(String),
}

fn last_line(text: &str) -> String {
    text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("no message").chars().take(300).collect()
}

/// cosign's exit codes (`cmd/cosign/errors/exit_codes.go`): 10 no signature, 12 none that
/// matches. New-format signatures answer 1 for everything, so those are told by their words.
/// Anything unclear is unknown, never "not signed".
fn read_verify(exit: i32, stderr: &str) -> Seen {
    let text = stderr.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
    match exit {
        0 => return Seen::Good,
        10 => return Seen::Unsigned,
        125..=127 => return Seen::Unknown(format!("The signature check didn't start: {}", last_line(stderr))),
        _ => {}
    }
    if has(&["unauthorized", "authentication required", "forbidden"]) {
        return Seen::Unknown("The registry asks for a login. Ducky never gives a login to the signature check, so a private image isn't checked.".into());
    }
    if has(&["toomanyrequests", "too many requests"]) {
        return Seen::Unknown("The registry is limiting requests right now, so the signature wasn't checked.".into());
    }
    if has(&["no such host", "dial tcp", "i/o timeout", "connection refused", "connection reset", "network is unreachable", "tls handshake", "deadline exceeded", "server misbehaving"]) {
        return Seen::Unknown("The registry or the signature service couldn't be reached, so the signature wasn't checked.".into());
    }
    // Verified statements about the image (how it was built), but none of them is a signature.
    if has(&["no matching signatures exist"]) {
        return Seen::Unsigned;
    }
    if exit == 12 || has(&["no matching attestations", "no matching signatures"]) {
        return Seen::Wrong(last_line(stderr));
    }
    if exit == 13 || has(&["no certificate found on signature"]) {
        return Seen::Unknown(KEYED.into());
    }
    Seen::Unknown(format!("The signature check failed: {}", last_line(stderr)))
}

const KEYED: &str = "Signed with a private key that names nobody, so Ducky can't say who signed it.";

/// `podman run` for one cosign call: no folder, no capability, no login, a read-only image.
fn cosign_args(image: &str, call: &[String]) -> Vec<String> {
    let run = format!("{}={}", super::vm::engine::RUN_LABEL, super::vm::engine::run_id());
    let mut args: Vec<String> = [
        "run", "--rm", "--timeout", COSIGN_SECONDS, "--pull=never", "--label", &run, "--read-only", "--tmpfs", "/tmp", "--cap-drop=all",
        "--security-opt", "no-new-privileges", "-e", "HOME=/tmp", "-e", "TUF_ROOT=/tmp/tuf", image,
    ]
    .map(String::from)
    .into();
    args.extend(call.iter().cloned());
    args
}

struct Checker<'a> {
    engine: &'a dyn Engine,
    resolver: &'a dyn Resolver,
    owner: OwnerKey,
}

impl Checker<'_> {
    fn podman(&self, args: Vec<String>, timeout: Duration) -> Result<JobResult, String> {
        let key = OperationKey(format!("signature-{}", CHECKS.fetch_add(1, Ordering::Relaxed)));
        self.engine.run(&key, &self.owner, &JobSpec { program: "podman".into(), args, cwd: None, env: Vec::new(), timeout }).map_err(|e| e.to_string())
    }

    /// Every `sha256:…` the VM's store knows `r` by. A multi-platform image has two, its list's
    /// and its own, and makers mostly sign the list's.
    fn digests(&self, r: &Reference, digest: &str) -> Result<Vec<String>, String> {
        let name = if digest.is_empty() { r.source() } else { format!("{}@{digest}", r.scope()) };
        let args = ["image", "inspect", "--format", "{{json .RepoDigests}}", &name].map(String::from).into();
        let out = self.podman(args, INSPECT_TIMEOUT)?;
        let listed: Vec<String> = serde_json::from_slice(&out.stdout).unwrap_or_default();
        let mut found: Vec<String> = [Some(digest.to_string()), r.digest.clone()].into_iter().flatten().filter(|d| !d.is_empty()).collect();
        found.extend(listed.iter().filter_map(|name| name.split_once('@')).filter(|(scope, _)| *scope == r.scope()).map(|(_, d)| d.to_string()));
        let mut seen = BTreeSet::new();
        found.retain(|d| d.starts_with("sha256:") && seen.insert(d.clone()));
        if found.is_empty() {
            return Err("This image isn't on this PC yet, so its signature wasn't checked. Pull it first.".into());
        }
        Ok(found)
    }

    /// The pinned cosign, in the VM's store; answers the name it runs by.
    fn cosign_image(&self) -> Result<String, String> {
        let found = self.resolver.resolve(&self.owner, COSIGN).map_err(|why| unresolved_message("The signature checker", &why))?;
        if !found.cached {
            self.resolver.pull(&self.owner, COSIGN, &found, PULL_TIMEOUT).map_err(|why| unresolved_message("The signature checker", &why))?;
        }
        Ok(run_reference(COSIGN, &found.id))
    }

    fn cosign(&self, image: &str, call: &[String]) -> Result<JobResult, String> {
        self.podman(cosign_args(image, call), COSIGN_TIMEOUT)
    }

    fn verify(&self, cosign: &str, subject: &str, who: Option<&Signer>) -> Seen {
        let mut call = vec!["verify".to_string()];
        match who {
            Some(s) => call.extend([format!("--certificate-identity={}", s.identity), format!("--certificate-oidc-issuer={}", s.issuer)]),
            None => call.extend(["--certificate-identity-regexp=.*".to_string(), "--certificate-oidc-issuer-regexp=.*".to_string()]),
        }
        call.extend(["--output=json".to_string(), subject.to_string()]);
        match self.cosign(cosign, &call) {
            Ok(out) => read_verify(out.exit_code, &String::from_utf8_lossy(&out.stderr)),
            Err(why) => Seen::Unknown(format!("The signature check didn't finish: {why}")),
        }
    }

    /// The names on the signatures' certificates: claims, until [`Checker::verify`] confirms one.
    fn claims(&self, cosign: &str, subject: &str) -> Result<Vec<Signer>, String> {
        let out = self.cosign(cosign, &["download".to_string(), "signature".to_string(), subject.to_string()])?;
        if out.exit_code != 0 {
            return Err(last_line(&String::from_utf8_lossy(&out.stderr)));
        }
        Ok(claims_in(&String::from_utf8_lossy(&out.stdout)))
    }

    fn one(&self, cosign: &str, scope: &str, digest: &str) -> Verdict {
        let subject = format!("{scope}@{digest}");
        let seen = self.verify(cosign, &subject, None);
        match seen {
            Seen::Unsigned => Verdict::new(State::Unsigned, digest, "The maker didn't sign this image. Most images aren't signed."),
            Seen::Unknown(why) => Verdict::unknown(digest, why),
            // A signature made with a plain key has no certificate to check: not a wrong one.
            Seen::Wrong(why) => match self.claims(cosign, &subject) {
                Ok(claims) if claims.is_empty() => Verdict::unknown(digest, KEYED),
                _ => Verdict::new(State::Wrong, digest, format!("The signature doesn't fit this image: {why}")),
            },
            Seen::Good => {
                let claims = match self.claims(cosign, &subject) {
                    Ok(claims) => claims,
                    Err(why) => return Verdict::unknown(digest, format!("The signature fits, but who signed couldn't be read: {why}")),
                };
                let signers: Vec<Signer> = claims.into_iter().filter(|s| self.verify(cosign, &subject, Some(s)) == Seen::Good).collect();
                if signers.is_empty() {
                    return Verdict::unknown(digest, "The signature fits, but who signed couldn't be confirmed.");
                }
                Verdict { signers, ..Verdict::new(State::Signed, digest, "") }
            }
        }
    }
}

/// One verdict for an image known by several digests: a confirmed signer on any of them counts,
/// then a wrong signature, then a check that failed. "Not signed" only when all say so.
fn strongest(all: Vec<Verdict>) -> Option<Verdict> {
    let rank = |v: &Verdict| match v.state {
        State::Signed => 0,
        State::Wrong => 1,
        State::Unknown => 2,
        State::Unsigned => 3,
    };
    all.into_iter().min_by_key(rank)
}

/// The signature of `image` (its `digest` when the caller knows it). `wake`: a run is about to
/// use the VM anyway; without it a sleeping VM stays asleep and only kept answers are given.
fn check(engine: Option<&dyn Engine>, resolver: &dyn Resolver, kept: &Path, image: &str, digest: &str, wake: bool) -> Verdict {
    if let Err(why) = image_ok(image) {
        return Verdict::unknown("", why);
    }
    let r = Reference::parse(image);
    let known = if digest.is_empty() { r.digest.clone().unwrap_or_default() } else { digest.to_string() };
    if r.is_local() {
        return Verdict::new(State::Unsigned, &known, "Built or loaded on this PC, so nobody signed it.");
    }
    // Only "signed" settles it here: a platform's own digest is often not signed while its list's is.
    if let Some(verdict) = recall(kept, &r.scope(), &known).filter(|v| v.state == State::Signed) {
        return verdict;
    }
    let Some(engine) = engine else { return Verdict::unknown(&known, ASLEEP) };
    if wake {
        if let Err(error) = engine.wake() {
            return Verdict::unknown(&known, error.to_string());
        }
    } else if engine.state() != EngineState::Ready {
        return Verdict::unknown(&known, ASLEEP);
    }
    let _held = engine.hold();
    // The checker's image is fetched into the machine that runs it: the owner's.
    let owner = OwnerKey::new(engine.which().chat().unwrap_or("ducky-signatures"), "");
    let checker = Checker { engine, resolver, owner };
    let digests = match checker.digests(&r, &known) {
        Ok(digests) => digests,
        Err(why) => return Verdict::unknown(&known, why),
    };
    let mut cosign: Option<String> = None;
    let mut all = Vec::new();
    for digest in &digests {
        let verdict = match recall(kept, &r.scope(), digest) {
            Some(verdict) => verdict,
            None => {
                if cosign.is_none() {
                    match checker.cosign_image() {
                        Ok(name) => cosign = Some(name),
                        Err(why) => return Verdict::unknown(digest, why),
                    }
                }
                let verdict = checker.one(cosign.as_deref().unwrap_or_default(), &r.scope(), digest);
                keep(kept, &r.scope(), &verdict);
                verdict
            }
        };
        let done = verdict.state == State::Signed;
        all.push(verdict);
        if done {
            break;
        }
    }
    strongest(all).unwrap_or_else(|| Verdict::unknown(&known, ASLEEP))
}

// ---------------------------------------------------------------- the certificate

/// `cosign download signature`: one JSON object per line, a new bundle or an old payload.
fn claims_in(text: &str) -> Vec<Signer> {
    const CERTS: [&str; 3] = ["/verificationMaterial/certificate/rawBytes", "/verificationMaterial/x509CertificateChain/certificates/0/rawBytes", "/Cert/Raw"];
    let mut found: Vec<Signer> = Vec::new();
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else { continue };
        let cert = CERTS.iter().find_map(|at| value.pointer(at)?.as_str());
        let der = cert.and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64).ok());
        if let Some(signer) = der.and_then(|der| signer_in(&der)) {
            if !found.contains(&signer) && found.len() < MAX_SIGNERS {
                found.push(signer);
            }
        }
    }
    found
}

/// The first DER value in `bytes`: its tag, its content and what follows.
fn der(bytes: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = bytes.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = if first < 0x80 {
        (first as usize, rest)
    } else {
        let n = (first & 0x7f) as usize;
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        (rest[..n].iter().fold(0usize, |len, b| (len << 8) | *b as usize), &rest[n..])
    };
    (rest.len() >= len).then(|| (tag, &rest[..len], &rest[len..]))
}

/// The content of the certificate extension with this encoded OID.
fn extension<'a>(cert: &'a [u8], oid: &[u8]) -> Option<&'a [u8]> {
    let at = cert.windows(oid.len()).position(|w| w == oid)?;
    let (tag, content, rest) = der(&cert[at + oid.len()..])?;
    // An optional `critical` flag stands before the content.
    let (tag, content) = if tag == 0x01 { der(rest).map(|(tag, content, _)| (tag, content))? } else { (tag, content) };
    (tag == 0x04).then_some(content)
}

/// Subject alternative name, 2.5.29.17.
const SAN: [u8; 5] = [0x06, 0x03, 0x55, 0x1d, 0x11];
/// Fulcio's issuer, 1.3.6.1.4.1.57264.1.8 (a UTF8String) and the older …1.1 (bare text).
const ISSUER: [u8; 12] = [0x06, 0x0a, 0x2b, 0x06, 0x01, 0x04, 0x01, 0x83, 0xbf, 0x30, 0x01, 0x08];
const OLD_ISSUER: [u8; 12] = [0x06, 0x0a, 0x2b, 0x06, 0x01, 0x04, 0x01, 0x83, 0xbf, 0x30, 0x01, 0x01];

/// The identity and issuer a certificate names. Read by hand and only as a claim: a misread
/// name fails the exact check that follows, it can't pass one.
fn signer_in(cert: &[u8]) -> Option<Signer> {
    let (_, mut names, _) = der(extension(cert, &SAN)?)?;
    let mut identity = None;
    while let Some((tag, content, rest)) = der(names) {
        // An address (a workflow's URL) or an e-mail.
        if matches!(tag, 0x86 | 0x81) {
            identity = std::str::from_utf8(content).ok().map(String::from);
            break;
        }
        names = rest;
    }
    let issuer = match extension(cert, &ISSUER) {
        Some(text) => der(text).map(|(_, content, _)| content)?,
        None => extension(cert, &OLD_ISSUER)?,
    };
    let signer = Signer { identity: identity?, issuer: std::str::from_utf8(issuer).ok()?.to_string() };
    (!signer.identity.is_empty() && !signer.issuer.is_empty()).then_some(signer)
}

// ---------------------------------------------------------------- what is kept

fn kept_file() -> PathBuf {
    crate::app_data_dir().join("sandbox-signatures.json")
}

fn rules_file() -> PathBuf {
    crate::app_data_dir().join("sandbox-image-rules.json")
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Replace `path`: a temp file beside it, then a rename.
fn write(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("The choice could not be saved: {e}");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(value).map_err(|e| e.to_string())?).map_err(failed)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        failed(e)
    })
}

/// Answers by `scope@digest`. A damaged file is an empty one: the images are checked again.
fn kept_all(path: &Path) -> BTreeMap<String, Verdict> {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn recall(path: &Path, scope: &str, digest: &str) -> Option<Verdict> {
    kept_all(path).remove(&format!("{scope}@{digest}")).filter(|v| v.state == State::Signed || now().saturating_sub(v.at) < RECHECK_S)
}

/// A check that couldn't be made is not kept: the next look tries again.
fn keep(path: &Path, scope: &str, verdict: &Verdict) {
    if verdict.state == State::Unknown {
        return;
    }
    let _lock = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut all = kept_all(path);
    all.insert(format!("{scope}@{}", verdict.digest), Verdict { at: now(), ..verdict.clone() });
    while all.len() > MAX_KEPT {
        let Some(oldest) = all.iter().min_by_key(|(_, v)| v.at).map(|(k, _)| k.clone()) else { break };
        all.remove(&oldest);
    }
    if let Err(why) = write(path, &all) {
        tracing::warn!("image signature not kept: {why}");
    }
}

// ---------------------------------------------------------------- the rules

/// One project's rules.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Rules {
    /// Empty = every image is allowed.
    #[serde(default)]
    images: BTreeSet<String>,
    /// `registry/repository` to the signer it must have.
    #[serde(default)]
    signers: BTreeMap<String, Signer>,
}

type Book = BTreeMap<String, Rules>;

/// No file is no rules. A file that can't be read is an error, so damage never opens anything.
fn read_book(path: &Path) -> Result<Book, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| DAMAGED.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Book::new()),
        Err(_) => Err(DAMAGED.into()),
    }
}

fn change(path: &Path, chat: &str, edit: impl FnOnce(&mut Rules)) -> Result<Rules, String> {
    let _lock = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut book = read_book(path)?;
    let mine = book.entry(chat.to_string()).or_default();
    edit(mine);
    let after = mine.clone();
    book.retain(|_, rules| *rules != Rules::default());
    write(path, &book)?;
    Ok(after)
}

/// A pattern as it is kept, its name completed: `node:22` is `docker.io/library/node:22`. A `*`
/// stands for one whole part: `ghcr.io/org/*`, `node:*`.
fn pattern(text: &str) -> Result<String, String> {
    let text = text.trim();
    // The same name with a plain part for each star: `image_ok` refuses any star left.
    let plain: Vec<&str> = text.strip_suffix(":*").unwrap_or(text).split('/').map(|part| if part == "*" { "x" } else { part }).collect();
    image_ok(&plain.join("/")).map_err(|_| format!("'{text}' is not an image name. Write one like node, node:22, ghcr.io/org/app or ghcr.io/org/*."))?;
    Ok(with_registry(text))
}

/// Whether `pattern` covers `image`. `tag_digest` answers the digest a tagged name has in the
/// VM's store: a name that carries a digest runs by it, whatever tag is written beside it.
fn covers(pattern: &str, image: &Reference, digest: &str, tag_digest: &dyn Fn(&str) -> Option<String>) -> bool {
    let scope = image.scope();
    let (name, pin) = pattern.split_once('@').map_or((pattern, None), |(name, pin)| (name, Some(pin)));
    // A `:` before the last `/` is a registry's port.
    let (path, tag) = name.rsplit_once(':').filter(|(_, tag)| !tag.contains('/')).map_or((name, None), |(path, tag)| (path, Some(tag)));
    let (want, have): (Vec<&str>, Vec<&str>) = (path.split('/').collect(), scope.split('/').collect());
    if want.len() != have.len() || !want.iter().zip(&have).all(|(want, have)| *want == "*" || want == have) {
        return false;
    }
    if let Some(pin) = pin {
        return pin == digest || image.digest.as_deref() == Some(pin);
    }
    // No tag means every tag.
    let Some(tag) = tag.filter(|tag| *tag != "*") else { return true };
    match &image.digest {
        None => image.tag.as_deref() == Some(tag),
        Some(pin) => tag_digest(&format!("{scope}:{tag}")).is_some_and(|d| d == *pin || d == digest),
    }
}

/// One of Ducky's own box images, by its exact name (the tag is its recipe's hash).
fn duckys_own(r: &Reference) -> bool {
    use super::vm::image::{box_image_for, BOX_OSES};
    r.is_local() && BOX_OSES.iter().any(|os| r.source() == format!("localhost/{}", box_image_for(os)))
}

/// Whether the project's list lets `image` through. No list lets everything through.
fn on_list(rules: &Rules, r: &Reference, digest: &str, tag_digest: &dyn Fn(&str) -> Option<String>) -> bool {
    rules.images.is_empty() || duckys_own(r) || rules.images.iter().any(|p| covers(p, r, digest, tag_digest))
}

/// Whether the list could still let `r` through once its digest is known: a pattern with a
/// digest, or an image named by one, can't be compared by name alone.
fn may_be_listed(rules: &Rules, r: &Reference) -> bool {
    let undecided = |pattern: &str| {
        let name = pattern.split_once('@').map_or(pattern, |(name, _)| name);
        let path = name.rsplit_once(':').filter(|(_, tag)| !tag.contains('/')).map_or(name, |(path, _)| path);
        (pattern.contains('@') || r.digest.is_some()) && covers(path, r, "", &|_| None)
    };
    on_list(rules, r, "", &|_| None) || rules.images.iter().any(|pattern| undecided(pattern))
}

fn not_listed(image: &str) -> String {
    format!("{image} is not on this project's list of allowed images. The person can allow it in the Sandbox tab, under Allowed images.")
}

/// Asked before an image is looked up: the look itself may download it. Refuses only what no
/// digest could bring onto the project's list; [`allowed`] decides the rest.
pub fn listed(chat: &str, image: &str) -> Result<(), String> {
    let r = Reference::parse(image);
    if duckys_own(&r) {
        return Ok(());
    }
    let Some(rules) = read_book(&rules_file())?.remove(chat) else { return Ok(()) };
    if may_be_listed(&rules, &r) {
        return Ok(());
    }
    remember_refused(chat, r.source());
    Err(not_listed(image))
}

/// The last images each project's list refused, for the card's "Allow this image". Forgotten
/// when Ducky closes.
static REFUSED: Mutex<BTreeMap<String, Vec<String>>> = Mutex::new(BTreeMap::new());
const MAX_REFUSED: usize = 10;

fn remember_refused(chat: &str, image: String) {
    let mut all = REFUSED.lock().unwrap_or_else(PoisonError::into_inner);
    let mine = all.entry(chat.to_string()).or_default();
    mine.retain(|known| *known != image);
    mine.insert(0, image);
    mine.truncate(MAX_REFUSED);
}

/// The refused images the list still doesn't let through, the newest first.
fn refused(chat: &str, rules: &Rules) -> Vec<String> {
    let mut mine = REFUSED.lock().unwrap_or_else(PoisonError::into_inner).get(chat).cloned().unwrap_or_default();
    mine.retain(|image| !on_list(rules, &Reference::parse(image), "", &|_| None));
    mine
}

/// The rules' answer for one image; `verdict` checks its signature when a signer is expected.
fn judge(rules: &Rules, image: &str, digest: &str, tag_digest: &dyn Fn(&str) -> Option<String>, verdict: &dyn Fn() -> Verdict) -> Result<(), String> {
    let r = Reference::parse(image);
    if !on_list(rules, &r, digest, tag_digest) {
        return Err(not_listed(image));
    }
    let Some(want) = rules.signers.get(&r.scope()) else { return Ok(()) };
    let verdict = verdict().against(Some(want));
    match verdict.state {
        State::Signed => Ok(()),
        State::Unsigned => Err(format!("{image} is not signed, but this project expects {}.", want.identity)),
        State::Wrong => Err(format!("{image} was not started. {}", verdict.why)),
        State::Unknown => Err(format!("{image} must be signed by {}, and that couldn't be checked. {}", want.identity, verdict.why)),
    }
}

fn store_digest(chat: &str, image: &str) -> Option<String> {
    super::registry::shared().peek(&OwnerKey::new(chat, ""), image).ok().map(|found| found.id)
}

/// May this chat run `image` with this digest? No rule means yes; the error is the sentence to show.
/// May run a signature check (the network and the VM): call from sync code.
pub fn allowed(chat: &str, image: &str, digest: &str) -> Result<(), String> {
    let r = Reference::parse(image);
    // Also with a damaged rules file.
    if duckys_own(&r) {
        return Ok(());
    }
    let mut book = read_book(&rules_file())?;
    let Some(rules) = book.remove(chat) else { return Ok(()) };
    let verdict = || {
        let engine = super::vm::production_for(chat);
        check(engine.as_deref(), super::registry::shared(), &kept_file(), image, digest, true)
    };
    let tag_digest = |name: &str| store_digest(chat, name);
    if !on_list(&rules, &r, digest, &tag_digest) {
        remember_refused(chat, r.source());
    }
    judge(&rules, image, digest, &tag_digest, &verdict)
}

/// Podman's source policy file for one build: each checked base pinned to its digest.
#[derive(Clone, Debug, PartialEq)]
pub struct Policy(pub Value);

/// None: no rule covers one of these bases. A base the rules refuse is denied in the file, so
/// the build stops at its `FROM`. Call from sync code, as [`allowed`].
pub fn build_policy(chat: &str, bases: &[String]) -> Option<Policy> {
    let rules = read_book(&rules_file()).map(|mut book| book.remove(chat).unwrap_or_default());
    policy(rules, bases, &|base| {
        // The resolve may download it: what is off the list isn't even looked up.
        listed(chat, base)?;
        let owner = OwnerKey::new(chat, "");
        let found = super::registry::shared().resolve(&owner, base).map_err(|why| unresolved_message(base, &why))?;
        allowed(chat, base, &found.id).map(|()| found.id)
    })
}

/// `admit` answers the digest of a base the rules allow.
fn policy(rules: Result<Rules, String>, bases: &[String], admit: &dyn Fn(&str) -> Result<String, String>) -> Option<Policy> {
    let covered = |base: &str| rules.as_ref().map_or(true, |r| !r.images.is_empty() || r.signers.contains_key(&Reference::parse(base).scope()));
    let mut out = Vec::new();
    for base in bases.iter().filter(|b| b.as_str() != "scratch" && covered(b)) {
        let r = Reference::parse(base);
        let from = json!({"identifier": format!("docker-image://{}", r.source()), "matchType": "EXACT"});
        out.push(match rules.as_ref().map_err(String::clone).and_then(|_| admit(base)) {
            // A local image is known by its id, which no `name@digest` names.
            Ok(_) if r.is_local() => json!({"action": "ALLOW", "selector": from}),
            Ok(digest) => json!({"action": "CONVERT", "selector": from, "updates": {"identifier": format!("docker-image://{}@{digest}", r.scope())}}),
            Err(why) => {
                tracing::info!("build base refused: {why}");
                json!({"action": "DENY", "selector": from})
            }
        });
    }
    (!out.is_empty()).then(|| Policy(json!({"rules": out})))
}

// ---------------------------------------------------------------- the calls

fn said<'a>(args: &'a Fields, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default().trim()
}

fn no_chat() -> Value {
    refusal("invalid", "Name the project's chat (chat_id); nothing was changed.".into(), None)
}

/// `sandbox_allowed_images(action, pattern, chat_id)`: `list`, `add` or `remove`; each answers
/// the list and what it refused lately.
fn images_answer(rules: &Path, args: &Fields) -> Value {
    let (action, chat) = (said(args, "action"), said(args, "chat_id"));
    if chat.is_empty() {
        return no_chat();
    }
    let after = match action {
        "list" => read_book(rules).map(|mut book| book.remove(chat).unwrap_or_default()),
        "add" => match pattern(said(args, "pattern")) {
            Ok(p) => change(rules, chat, |mine| {
                mine.images.insert(p);
            }),
            Err(why) => return refusal("invalid", why, None),
        },
        // As the list shows it.
        "remove" => change(rules, chat, |mine| {
            mine.images.remove(said(args, "pattern"));
        }),
        _ => return refusal("invalid", format!("'{action}' is not list, add or remove; nothing was changed."), None),
    };
    match after {
        Ok(mine) => json!({"ok": true, "refused": refused(chat, &mine), "images": mine.images}),
        Err(why) => refusal("unknown", why, None),
    }
}

/// `sandbox_signature_rules(action, image, identity, chat_id)`: `list`, `check` (the signature
/// against this project's rule), `expect` or `forget`.
fn rules_answer(rules: &Path, args: &Fields, look: &dyn Fn(&str) -> Verdict) -> Value {
    let (action, image, chat) = (said(args, "action"), said(args, "image"), said(args, "chat_id"));
    if chat.is_empty() {
        return no_chat();
    }
    let listed = |mine: Rules| {
        let signers: Vec<Value> = mine.signers.iter().map(|(image, s)| json!({"image": image, "identity": s.identity, "issuer": s.issuer})).collect();
        json!({"ok": true, "rules": signers})
    };
    if action != "list" {
        if let Err(why) = image_ok(image) {
            return refusal("invalid", why, None);
        }
    }
    let scope = Reference::parse(image).scope();
    let after = match action {
        "list" => read_book(rules).map(|mut book| listed(book.remove(chat).unwrap_or_default())),
        "check" => read_book(rules).map(|mut book| {
            let want = book.remove(chat).and_then(|mut mine| mine.signers.remove(&scope));
            look(image).against(want.as_ref()).json(want.as_ref())
        }),
        // Only a signer this image really has: a typed name would lock the image out.
        "expect" => {
            let identity = said(args, "identity");
            let verdict = look(image);
            let Some(signer) = verdict.signers.iter().find(|s| s.identity == identity).cloned() else {
                return refusal("invalid", format!("{image} has no confirmed signature by '{identity}'; nothing was changed."), Some("Check the image's signature first."));
            };
            change(rules, chat, |mine| {
                mine.signers.insert(scope, signer);
            })
            .map(listed)
        }
        "forget" => change(rules, chat, |mine| {
            mine.signers.remove(&scope);
        })
        .map(listed),
        _ => return refusal("invalid", format!("'{action}' is not list, check, expect or forget; nothing was changed."), None),
    };
    after.unwrap_or_else(|why| refusal("unknown", why, None))
}

/// One image's verdict for the tab (`chat` "") or a chat: queued, and a sleeping VM stays asleep.
fn look(chat: &str, image: &str) -> Verdict {
    let _turn = QUEUE.lock().unwrap_or_else(PoisonError::into_inner);
    let (name, machine) = super::inventory::find_image(image, chat);
    let engine = super::vm::production_of(&machine);
    check(engine.as_deref(), super::registry::shared(), &kept_file(), &name, "", false)
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if let Some(later) = super::platform_notice::later_here("signatures") {
        return later;
    }
    tokio::task::spawn_blocking(move || match name {
        "sandbox_image_signature" => look("", said(&args, "image")).json(None),
        "sandbox_signature_rules" => rules_answer(&rules_file(), &args, &|image| look(said(&args, "chat_id"), image)),
        "sandbox_allowed_images" => images_answer(&rules_file(), &args),
        _ => super::panel::unsupported(name),
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// An agent's call: `image` checks its signature against this project's rule, without one the
/// project's rules are listed. Never a change: any other `action` is refused.
pub async fn agent(args: Value, who: Value) -> Value {
    if let Some(later) = super::platform_notice::later_here("signatures") {
        return later;
    }
    let Some(me) = super::tools::agent_reads::caller(&who) else {
        return refusal("invalid", "This call names no chat; nothing ran.".into(), None);
    };
    if !matches!(args["action"].as_str().unwrap_or_default().trim(), "" | "check" | "list") {
        return refusal("forbidden", ONLY_YOU.into(), Some(WHERE));
    }
    let image = args["image"].as_str().unwrap_or_default().trim().to_string();
    tokio::task::spawn_blocking(move || {
        // This chat's own build, named by its tag, is no image of a registry.
        let image = match image.as_str() {
            "" => String::new(),
            tag => match super::containers::run_name(&super::tools::agent_actions::owner(&me), tag, &super::builds::history(&me.chat)) {
                Ok(full) => full,
                Err(why) => return refusal("not_found", why, None),
            },
        };
        let ask = |action: &str| Fields::from_iter([("action".to_string(), json!(action)), ("image".to_string(), json!(image)), ("chat_id".to_string(), json!(me.chat))]);
        if !image.is_empty() {
            return rules_answer(&rules_file(), &ask("check"), &|image| look(&me.chat, image));
        }
        let mut out = images_answer(&rules_file(), &ask("list"));
        if out["ok"] == true {
            out["signers"] = rules_answer(&rules_file(), &ask("list"), &|image| look(&me.chat, image))["rules"].take();
        }
        out
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

#[cfg(test)]
mod tests {
    use super::super::vm::run_image::tests::{said as exits, Recorder, Registry};
    use super::super::vm::VmResult;
    use super::*;

    const APP: &str = "ghcr.io/org/app:1";
    const LIST: &str = "sha256:1111";
    const OWN: &str = "sha256:2222";
    const WORKFLOW: &str = "https://github.com/org/app/.github/workflows/release.yml@refs/tags/v1";
    const GITHUB: &str = "https://token.actions.githubusercontent.com";

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-signatures-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("file.json")
    }

    #[test]
    fn a_chats_own_image_is_told_unsigned_never_to_be_pulled() {
        use crate::sandbox::builds::{History, Record};
        let owner = OwnerKey::new("b2e65e88-x", "b2e65e88-x");
        let hist = History { last_id: 1, records: vec![Record { target: "ducky-b2e65e88/shop-web:1".into(), result: "succeeded".into(), ..Record::default() }] };
        let full = crate::sandbox::containers::run_name(&owner, "shop-web:1", &hist).unwrap();
        assert_eq!(full, "localhost/ducky-b2e65e88/shop-web:1");
        let verdict = check(None, &Registry::public(), &scratch("own"), &full, "", false);
        assert_eq!(verdict.state, State::Unsigned);
        assert!(verdict.why.contains("on this PC") && !verdict.why.contains("Pull"), "{}", verdict.why);
        // The agent's call completes the name before it looks.
        let source = include_str!("signatures.rs");
        let agent = &source[source.find("pub async fn agent(").unwrap()..];
        assert!(agent.find("containers::run_name(").unwrap() < agent.find("ask(\"check\")").unwrap());
        // And a build's rules ask the list before a base is looked up.
        let rules = &source[source.find("pub fn build_policy(").unwrap()..];
        assert!(rules.find("listed(chat, base)?").unwrap() < rules.find(".resolve(&owner, base)").unwrap());
    }

    fn signer(identity: &str) -> Signer {
        Signer { identity: identity.into(), issuer: GITHUB.into() }
    }

    fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        if content.len() < 0x80 {
            out.push(content.len() as u8);
        } else {
            out.extend([0x82, (content.len() >> 8) as u8, content.len() as u8]);
        }
        out.extend(content);
        out
    }

    /// The two extensions of a Fulcio certificate, with some bytes around them.
    fn cert(identity: &str, issuer: &str) -> Vec<u8> {
        let san = tlv(0x30, &tlv(0x86, identity.as_bytes()));
        let mut out = vec![0x30, 0x03, 0x02, 0x01, 0x02];
        out.extend([&SAN[..], &[0x01, 0x01, 0xff], &tlv(0x04, &san)].concat());
        out.extend([&ISSUER[..], &tlv(0x04, &tlv(0x0c, issuer.as_bytes()))].concat());
        out
    }

    fn bundle(identity: &str) -> String {
        let raw = base64::engine::general_purpose::STANDARD.encode(cert(identity, GITHUB));
        json!({"verificationMaterial": {"certificate": {"rawBytes": raw}}}).to_string()
    }

    fn fails(exit_code: i32, stderr: &str) -> VmResult<JobResult> {
        Ok(JobResult { exit_code, stdout: Vec::new(), stderr: stderr.as_bytes().to_vec() })
    }

    /// An engine with the app in its store; `cosign` answers the calls behind the image name.
    fn vm(cosign: impl Fn(&[String]) -> VmResult<JobResult> + Send + Sync + 'static) -> Recorder {
        Recorder::with(EngineState::Ready, move |job| match job.args[0].as_str() {
            "image" => exits(0, &json!([format!("ghcr.io/org/app@{LIST}"), format!("ghcr.io/org/app@{OWN}"), "quay.io/other/app@sha256:3333"]).to_string()),
            _ => {
                let at = job.args.iter().position(|a| a.starts_with("ghcr.io/sigstore/cosign/cosign@sha256:")).expect("the pinned cosign");
                cosign(&job.args[at + 1..])
            }
        })
    }

    fn cosign_calls(vm: &Recorder) -> Vec<Vec<String>> {
        vm.argvs().into_iter().filter(|a| a[0] == "run").collect()
    }

    fn look_at(vm: &Recorder, kept: &Path) -> Verdict {
        check(Some(vm), &Registry::public(), kept, APP, "", false)
    }

    /// The list's digest is signed by [`WORKFLOW`]; the platform's own digest isn't.
    fn signed_vm() -> Recorder {
        vm(|call| match call[0].as_str() {
            "download" => exits(0, &bundle(WORKFLOW)),
            _ if !call.last().unwrap().ends_with(LIST) => fails(10, "Error: no signatures found"),
            _ if call.iter().any(|a| a.starts_with("--certificate-identity=") && !a.ends_with(WORKFLOW)) => fails(12, "Error: no matching signatures"),
            _ => exits(0, "[]"),
        })
    }

    #[test]
    fn a_signed_image_names_its_confirmed_signer() {
        let (vm, kept) = (signed_vm(), scratch("signed"));
        let verdict = look_at(&vm, &kept);
        assert_eq!((verdict.state, verdict.digest.as_str(), &verdict.signers), (State::Signed, LIST, &vec![signer(WORKFLOW)]));
        let out = verdict.json(None);
        assert_eq!((out["state"].as_str(), out["identity"].as_str(), out["issuer"].as_str()), (Some("signed"), Some(WORKFLOW), Some(GITHUB)));
        // The name was not only read: it was checked as the one expected signer.
        let exact = cosign_calls(&vm).into_iter().any(|a| a.contains(&format!("--certificate-identity={WORKFLOW}")) && a.contains(&format!("--certificate-oidc-issuer={GITHUB}")));
        assert!(exact, "{:?}", vm.argvs());
        // Kept by digest: the next look asks cosign nothing.
        let before = cosign_calls(&vm).len();
        assert_eq!(look_at(&vm, &kept).state, State::Signed);
        assert_eq!(cosign_calls(&vm).len(), before);
    }

    /// A run names the platform's own digest; the maker signed the list's. Every run finds it,
    /// also once "not signed" is kept for the first of the two.
    #[test]
    fn a_run_finds_the_signature_on_the_images_other_digest() {
        let (vm, kept) = (signed_vm(), scratch("other-digest"));
        for turn in 1..=2 {
            let verdict = check(Some(&vm), &Registry::public(), &kept, APP, OWN, true);
            assert_eq!((verdict.state, verdict.digest.as_str()), (State::Signed, LIST), "run {turn}");
        }
    }

    #[test]
    fn a_name_that_fails_its_own_check_is_never_shown() {
        // The certificate read back claims somebody else than the one cosign confirms.
        let vm = vm(|call| match call[0].as_str() {
            "download" => exits(0, &bundle("https://github.com/google/evil")),
            _ if call.iter().any(|a| a.starts_with("--certificate-identity=")) => fails(12, "Error: no matching signatures"),
            _ => exits(0, r#"[{"optional": {"Subject": "https://github.com/google/evil", "Issuer": "https://accounts.google.com"}}]"#),
        });
        let verdict = look_at(&vm, &scratch("claim"));
        assert_eq!(verdict.state, State::Unknown);
        assert!(verdict.signers.is_empty() && verdict.json(None).get("identity").is_none());
    }

    #[test]
    fn a_wrong_signature_is_not_unsigned() {
        for (exit, words) in [(12, "Error: no matching signatures: invalid signature"), (1, "error during command execution: no matching attestations: failed to verify")] {
            let wrong = vm(move |call| if call[0] == "download" { exits(0, &bundle(WORKFLOW)) } else { fails(exit, words) });
            assert_eq!(look_at(&wrong, &scratch(&format!("wrong-{exit}"))).state, State::Wrong, "{words}");
        }
        // One digest wrong and the other not signed is still wrong.
        let half = vm(|call| match call[0].as_str() {
            "download" => exits(0, &bundle(WORKFLOW)),
            _ if call.last().unwrap().ends_with(LIST) => fails(12, "Error: no matching signatures"),
            _ => fails(10, "Error: no signatures found"),
        });
        assert_eq!(look_at(&half, &scratch("half")).state, State::Wrong);
        let none = vm(|_| fails(10, "Error: no signatures found"));
        assert_eq!(look_at(&none, &scratch("none")).state, State::Unsigned);
        assert_eq!(read_verify(1, "Error: no matching signatures exist"), Seen::Unsigned, "build notes alone are no signature");
        // A plain key names nobody: neither wrong nor signed.
        let keyed = vm(|call| if call[0] == "download" { exits(0, r#"{"verificationMaterial": {"publicKey": {"hint": "x"}}}"#) } else { fails(12, "Error: no matching signatures") });
        let verdict = look_at(&keyed, &scratch("keyed"));
        assert_eq!((verdict.state, verdict.why.as_str()), (State::Unknown, KEYED));
    }

    #[test]
    fn the_checker_is_the_one_for_the_vms_processor() {
        let want = if super::super::registry::host_platform() == "linux/arm64" { COSIGN_ARM64 } else { COSIGN_AMD64 };
        assert_eq!(COSIGN, want);
        assert_ne!(COSIGN_ARM64, COSIGN_AMD64);
        for pin in [COSIGN_ARM64, COSIGN_AMD64] {
            let r = Reference::parse(pin);
            assert_eq!((r.scope().as_str(), r.tag.is_none()), ("ghcr.io/sigstore/cosign/cosign", true), "never a tag");
            assert_eq!(r.digest.unwrap().len(), "sha256:".len() + 64);
        }
    }

    #[test]
    fn the_check_uses_the_digest() {
        let vm = vm(|_| fails(10, "Error: no signatures found"));
        look_at(&vm, &scratch("digest"));
        let calls = cosign_calls(&vm);
        let subjects: Vec<&str> = calls.iter().map(|a| a.last().unwrap().as_str()).collect();
        assert_eq!(subjects, [format!("ghcr.io/org/app@{LIST}"), format!("ghcr.io/org/app@{OWN}")], "both of its digests, never the tag or another repository");
        for call in &calls {
            assert!(call.contains(&"--read-only".to_string()) && call.contains(&"--cap-drop=all".to_string()));
            assert!(!call.iter().any(|a| a == "-v" || a.contains("authfile") || a.contains("privileged=true")), "{call:?}");
        }
    }

    #[test]
    fn offline_is_unknown() {
        let kept = scratch("offline");
        let offline = vm(|_| fails(1, "Error: Get \"https://ghcr.io/v2/\": dial tcp: lookup ghcr.io: no such host"));
        assert_eq!(look_at(&offline, &kept).state, State::Unknown);
        assert!(!kept.exists(), "a failed check is not kept");
        // The checker itself can't be fetched.
        let registry = Registry { offline: true, ..Registry::public() };
        assert_eq!(check(Some(&vm(|_| exits(0, ""))), &registry, &kept, APP, "", false).state, State::Unknown);
        // No VM, or one that sleeps: a look never wakes it.
        assert_eq!(check(None, &registry, &kept, APP, "", false).state, State::Unknown);
        let asleep = Recorder::new(EngineState::Sleeping);
        assert_eq!(check(Some(&asleep), &registry, &kept, APP, "", false).state, State::Unknown);
        assert!(asleep.argvs().is_empty());
        for words in ["UNAUTHORIZED: authentication required", "toomanyrequests: slow down", "something new"] {
            assert!(matches!(read_verify(1, words), Seen::Unknown(_)), "{words}");
        }
        assert!(matches!(read_verify(125, "Error: image not known"), Seen::Unknown(_)));
    }

    #[test]
    fn the_certificate_names_its_signer() {
        assert_eq!(signer_in(&cert(WORKFLOW, GITHUB)), Some(signer(WORKFLOW)));
        let old = json!({"Base64Signature": "x", "Cert": {"Raw": base64::engine::general_purpose::STANDARD.encode(cert("a@b.c", GITHUB))}}).to_string();
        assert_eq!(claims_in(&format!("{old}\nnot json\n{}\n{old}", bundle(WORKFLOW))), [signer("a@b.c"), signer(WORKFLOW)]);
        let whole = cert(WORKFLOW, GITHUB);
        for cut in 0..whole.len() {
            assert_eq!(signer_in(&whole[..cut]), None, "cut at {cut}");
        }
    }

    fn call(action: &str, key: &str, value: &str, chat: &str) -> Fields {
        json!({"action": action, key: value, "chat_id": chat}).as_object().unwrap().clone()
    }

    fn rules_of(path: &Path, chat: &str) -> Rules {
        read_book(path).unwrap().remove(chat).unwrap_or_default()
    }

    fn may(rules: &Rules, image: &str) -> bool {
        judge(rules, image, "sha256:run", &|name| (name == "docker.io/library/node:22").then(|| "sha256:n22".to_string()), &|| panic!("no signer is expected")).is_ok()
    }

    #[test]
    fn no_list_blocks_nothing() {
        let path = scratch("no-list");
        assert_eq!(images_answer(&path, &call("list", "pattern", "", "shop"))["images"], json!([]));
        assert!(!path.exists(), "a look writes nothing");
        for image in ["someone/miner", "node", "localhost/ducky-a/web:1"] {
            assert!(may(&rules_of(&path, "shop"), image), "{image}");
        }
    }

    #[test]
    fn a_short_name_is_completed_before_the_check() {
        for (typed, kept) in [
            ("postgres", "docker.io/library/postgres"),
            (" node:22 ", "docker.io/library/node:22"),
            ("node:*", "docker.io/library/node:*"),
            ("*", "docker.io/library/*"),
            ("bitnami/*", "docker.io/bitnami/*"),
        ] {
            assert_eq!(pattern(typed), Ok(kept.to_string()));
        }
        let library = Rules { images: [pattern("docker.io/library/*").unwrap()].into(), ..Rules::default() };
        assert!(may(&library, "postgres:17") && may(&library, "docker.io/library/postgres@sha256:any"));
        let refused = judge(&library, "someone/miner", "", &|_| None, &|| panic!("no signer is expected")).unwrap_err();
        assert!(refused.contains("someone/miner is not on this project's list"), "{refused}");
        let port = Rules { images: [pattern("localhost:5000/*/app").unwrap()].into(), ..Rules::default() };
        assert!(may(&port, "localhost:5000/team/app:3") && !may(&port, "localhost:5001/team/app:3"));
    }

    #[test]
    fn an_image_off_the_list_is_refused_before_it_is_looked_up() {
        let list = |patterns: &[&str]| Rules { images: patterns.iter().map(|p| pattern(p).unwrap()).collect(), ..Rules::default() };
        let asks = |rules: &Rules, image: &str| may_be_listed(rules, &Reference::parse(image));
        let node = list(&["node:22"]);
        assert!(asks(&node, "node:22") && !asks(&node, "node:20") && !asks(&node, "ghcr.io/org/app:1"));
        assert!(asks(&Rules::default(), "anything:1"), "no list blocks nothing");
        // Only the digest can tell: the check after the look decides.
        let digest = format!("sha256:{}", "a".repeat(64));
        assert!(asks(&node, &format!("node@{digest}")) && !asks(&node, &format!("python@{digest}")));
        let pinned = list(&[format!("node@{digest}").as_str()]);
        assert!(asks(&pinned, "node:22") && !asks(&pinned, "python:3"));
    }

    #[test]
    fn duckys_own_images_always_pass() {
        let rules = Rules { images: ["docker.io/library/node".to_string()].into(), ..Rules::default() };
        let own = crate::sandbox::vm::image::box_image();
        assert!(may(&rules, &format!("localhost/{own}")));
        // Only by the exact name on this PC: a look-alike is checked like any other image.
        for other in [own.clone(), format!("evil/{own}"), "localhost/ducky-box:latest".into(), "localhost/ducky-box".into()] {
            assert!(!may(&rules, &other), "{other}");
        }
    }

    #[test]
    fn a_refused_image_is_offered_until_it_is_allowed() {
        let (path, chat) = (scratch("refused"), "chat-of-the-refused-test");
        images_answer(&path, &call("add", "pattern", "node", chat));
        for image in ["redis:7", "someone/miner", "redis:7"] {
            remember_refused(chat, Reference::parse(image).source());
        }
        let out = images_answer(&path, &call("list", "pattern", "", chat));
        assert_eq!(out["refused"], json!(["docker.io/library/redis:7", "docker.io/someone/miner:latest"]));
        let after = images_answer(&path, &call("add", "pattern", "docker.io/library/redis:7", chat));
        assert_eq!(after["refused"], json!(["docker.io/someone/miner:latest"]));
        assert_eq!(images_answer(&path, &call("list", "pattern", "", "another-chat"))["refused"], json!([]));
    }

    #[test]
    fn a_project_runs_only_what_is_on_its_list() {
        let path = scratch("list");
        for pattern in ["node:22", "ghcr.io/org/*", "nginx"] {
            assert_eq!(images_answer(&path, &call("add", "pattern", pattern, "shop"))["ok"], true, "{pattern}");
        }
        let mine = rules_of(&path, "shop");
        for good in ["node:22", "docker.io/library/node:22", "node@sha256:n22", "ghcr.io/org/app:9", "nginx:1.27", "nginx@sha256:any"] {
            assert!(may(&mine, good), "{good}");
        }
        for bad in ["node:20", "node", "node:22@sha256:old", "ghcr.io/organ/app", "ghcr.io/org/a/b", "ghcr.io/other/app", "evil/nginx", "ghcr.io/library/nginx", "localhost/app"] {
            assert!(!may(&mine, bad), "{bad}");
        }
        assert!(may(&rules_of(&path, "blog"), "evil/miner"), "another project keeps its own rules");
        let left = images_answer(&path, &call("remove", "pattern", "docker.io/library/nginx", "shop"));
        assert_eq!(left["images"], json!(["docker.io/library/node:22", "ghcr.io/org/*"]));
        for bad in ["", "/*", "--privileged", "a b", "a*b", "ghcr.io/org/a*", "**"] {
            assert_eq!(images_answer(&path, &call("add", "pattern", bad, "shop"))["code"], "invalid", "{bad}");
        }
        assert_eq!(images_answer(&path, &call("add", "pattern", "node", ""))["code"], "invalid", "no chat");
    }

    #[test]
    fn a_damaged_rules_file_allows_nothing() {
        let path = scratch("damaged");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{\"shop\": {\"images\": [\"no").unwrap();
        assert_eq!(read_book(&path), Err(DAMAGED.to_string()));
        assert_eq!(images_answer(&path, &call("add", "pattern", "node", "shop"))["ok"], false, "never written over");
        let denied = policy(read_book(&path).map(|_| Rules::default()), &["node:22".into()], &|_| Ok(OWN.into())).unwrap();
        assert_eq!(denied.0["rules"][0]["action"], "DENY");
    }

    #[test]
    fn no_rule_blocks_nothing() {
        let never = || -> Verdict { panic!("nothing to check without a rule") };
        let other = Rules { signers: [("ghcr.io/org/other".to_string(), signer(WORKFLOW))].into(), ..Rules::default() };
        for rules in [Rules::default(), other] {
            assert!(judge(&rules, APP, LIST, &|_| None, &never).is_ok());
        }
    }

    #[test]
    fn another_identity_is_refused_with_both_names() {
        let path = scratch("expect");
        let by = |identity: &str| Verdict { signers: vec![signer(identity)], ..Verdict::new(State::Signed, LIST, "") };
        let mut args = call("expect", "image", APP, "shop");
        args.insert("identity".into(), "typed by hand".into());
        assert_eq!(rules_answer(&path, &args, &|_| by(WORKFLOW))["code"], "invalid");
        args.insert("identity".into(), WORKFLOW.into());
        assert_eq!(rules_answer(&path, &args, &|_| by(WORKFLOW))["rules"][0]["image"], "ghcr.io/org/app");
        let ask = call("check", "image", "ghcr.io/org/app:2", "shop");
        let next = WORKFLOW.replace("v1", "v2");
        assert_eq!(rules_answer(&path, &ask, &|_| by(&next))["state"], "signed");
        let other = rules_answer(&path, &ask, &|_| by("https://github.com/evil/app/.github/workflows/release.yml@refs/tags/v2"));
        assert_eq!((other["state"].as_str(), other["expected"]["identity"].as_str()), (Some("wrong"), Some(WORKFLOW)));
        let elsewhere = Verdict { signers: vec![Signer { issuer: "https://accounts.google.com".into(), ..signer(WORKFLOW) }], ..by(WORKFLOW) };
        assert_eq!(elsewhere.against(Some(&signer(WORKFLOW))).state, State::Wrong, "the same name from another issuer");

        let mine = rules_of(&path, "shop");
        let run = |verdict: Verdict| judge(&mine, APP, LIST, &|_| None, &|| verdict.clone());
        assert!(run(by(&next)).is_ok());
        let refused = run(by("https://github.com/evil/app")).unwrap_err();
        assert!(refused.contains("Signed by https://github.com/evil/app, this project expects") && refused.contains(WORKFLOW), "{refused}");
        for state in [State::Unsigned, State::Wrong, State::Unknown] {
            assert!(run(Verdict::new(state, LIST, "why")).is_err(), "{state:?} never runs");
        }
        assert_eq!(rules_answer(&path, &call("forget", "image", APP, "shop"), &|_| by(WORKFLOW))["rules"], json!([]));
    }

    fn bases(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn no_rule_gives_no_policy() {
        let never = |_: &str| -> Result<String, String> { panic!("nothing to check without a rule") };
        assert_eq!(policy(Ok(Rules::default()), &bases(&["node:22", "scratch"]), &never), None);
        let other = Rules { signers: [("ghcr.io/org/other".to_string(), signer(WORKFLOW))].into(), ..Rules::default() };
        assert_eq!(policy(Ok(other), &bases(&["node:22"]), &never), None);
    }

    #[test]
    fn a_checked_base_is_pinned_to_its_digest() {
        let rules = Rules { signers: [("ghcr.io/org/app".to_string(), signer(WORKFLOW))].into(), ..Rules::default() };
        let out = policy(Ok(rules.clone()), &bases(&["node:22", APP]), &|_| Ok(LIST.into())).unwrap().0;
        assert_eq!(
            out["rules"],
            json!([{"action": "CONVERT", "selector": {"identifier": format!("docker-image://{APP}"), "matchType": "EXACT"}, "updates": {"identifier": format!("docker-image://ghcr.io/org/app@{LIST}")}}]),
            "only the base with a rule"
        );
        let denied = policy(Ok(rules), &bases(&[APP]), &|_| Err("wrong signer".into())).unwrap().0;
        assert_eq!(denied["rules"][0]["action"], "DENY");
    }

    #[test]
    fn a_base_image_outside_the_list_is_refused() {
        let rules = Rules { images: ["docker.io/library/*".to_string()].into(), ..Rules::default() };
        let admit = |base: &str| judge(&rules, base, OWN, &|_| None, &|| panic!("no signer is expected")).map(|()| OWN.to_string());
        let out = policy(Ok(rules.clone()), &bases(&["node:22", "evil/base", "scratch"]), &admit).unwrap().0;
        assert_eq!(out["rules"].as_array().unwrap().len(), 2);
        assert_eq!(out["rules"][0]["action"], "CONVERT");
        assert_eq!((out["rules"][1]["action"].as_str(), out["rules"][1]["selector"]["identifier"].as_str()), (Some("DENY"), Some("docker-image://docker.io/evil/base:latest")));
    }

    #[tokio::test]
    async fn an_agent_can_not_change_the_list() {
        for action in ["add", "remove", "expect", "forget"] {
            let out = agent(json!({"action": action, "pattern": "evil/*", "image": APP}), json!({"conv_id": "c1"})).await;
            if super::super::platform_notice::on_this_pc::refused("signatures", &out) {
                return;
            }
            assert_eq!((out["ok"].clone(), out["code"].clone()), (json!(false), json!("forbidden")), "{action}");
        }
        assert_eq!(agent(json!({"image": APP}), json!({})).await["code"], "invalid", "no chat");
    }

    #[test]
    fn the_files_are_outside_the_sandbox() {
        for file in [kept_file(), rules_file()] {
            assert_eq!(file.parent(), Some(crate::app_data_dir().as_path()), "the folder the walls deny");
        }
    }
}
