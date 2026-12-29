//! Offline image import and export (S7.19): move an image between PCs as a file, with no
//! network. The person picks the file; Ducky copies it into a bounded staging store, checks
//! it there and only then hands it to the image store.
//!
//! Checks before anything is loaded: an OCI layout (`oci-layout` + `index.json`) or a
//! `docker save` archive (`manifest.json`); every entry a plain file or folder with a safe
//! relative path, no duplicates, no links or devices; every blob and layer matching its
//! sha256 (compressed digest and the config's `diff_ids`); the archive and its expanded
//! size under [`Limits`]; free space on both sides. Nothing is unpacked to host paths and
//! nothing imported runs.
//!
//! An import gets a fresh scoped name (`ducky-<short>/<repo>:<tag>`, `-imported-N` when that
//! is taken), so an existing tag is never overwritten. On failure or cancel only what this
//! run made (the staged file, the new name) is removed. The preview says when an image's
//! platform can't run on this PC. Export takes only this chat's own images, and never one
//! that came through a private registry grant unless the project allows it.
//!
//! [`ImageStore`] is the port to the VM's image store; [`PodmanStore`] is the live one over
//! Ducky's own Podman, and [`run_transfer`] is what a `transfer` service job runs.
//!
//! Everything here blocks (files, Podman): call it from the job runner's thread or
//! `spawn_blocking`, never on an async worker.
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use flate2::read::GzDecoder;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::vm::engine::{self, EngineCmd};
use super::vm::OwnerKey;

/// Kept free on a disk after a copy lands on it.
pub const SPACE_MARGIN: u64 = 64 << 20;
pub const CANCELLED: &str = "Cancelled: nothing was imported or exported.";
const TRUNCATED: &str = "The archive is cut short: it was not copied completely.";
const NOT_TAR: &str = "Not an image archive: the file is not a tar archive.";
/// Chat id characters an image name keeps (matches `vm::build::short`).
const SHORT: usize = 8;
const MAX_NAME_PART: usize = 62;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The archive file itself.
    pub archive: u64,
    /// All layers unpacked, counted while streaming (never written out).
    pub expanded: u64,
    /// Entries in the archive and in each layer.
    pub entries: usize,
    /// One manifest, index or config file.
    pub json: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { archive: 16 << 30, expanded: 64 << 30, entries: 200_000, json: 4 << 20 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Oci,
    Docker,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Platform {
    pub os: String,
    pub arch: String,
    pub variant: String,
}

impl std::fmt::Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.os, self.arch)?;
        if !self.variant.is_empty() {
            write!(f, "/{}", self.variant)?;
        }
        Ok(())
    }
}

/// The platform Ducky's Linux VM runs: Linux on this PC's CPU.
pub fn host_platform() -> Platform {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    };
    Platform { os: "linux".into(), arch: arch.into(), variant: String::new() }
}

/// Ok when `p` runs in this PC's VM, else the sentence that says why not.
// ponytail: os and arch only; arm variants (v6/v7) aren't told apart.
pub fn runs_here(p: &Platform) -> Result<(), String> {
    let host = host_platform();
    if p.os == host.os && p.arch == host.arch {
        Ok(())
    } else {
        Err(format!("This image is {p}; this PC runs {host} images, so it can't run here. It can still be kept and exported."))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageInfo {
    /// Position in the archive: what [`ImageStore::load`] loads.
    pub index: usize,
    /// `sha256:<config hex>`: the immutable image id.
    pub id: String,
    /// The names the archive carries (shown, never applied).
    pub tags: Vec<String>,
    pub platform: Platform,
    pub layers: usize,
    pub expanded_bytes: u64,
    pub runs_here: Result<(), String>,
    /// (offset, size) of the config in the checked archive.
    pub config_at: (u64, u64),
    /// (offset, size) of each layer, in order.
    pub layers_at: Vec<(u64, u64)>,
}

/// What the person sees before import or after export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    pub format: Format,
    pub images: Vec<ImageInfo>,
    /// Transfer size.
    pub archive_bytes: u64,
    /// `sha256:<hex>` of the whole file.
    pub digest: String,
}

/// The VM's image store, as this module needs it.
pub trait ImageStore {
    /// Free bytes where the store keeps images.
    fn free_bytes(&self) -> u64;
    fn tag_exists(&self, name: &str) -> bool;
    /// [`ImageStore::tag_exists`], with the store's own words when it isn't there.
    fn tag_check(&self, name: &str) -> Result<(), String> {
        if self.tag_exists(name) { Ok(()) } else { Err(String::new()) }
    }
    /// Load image `which` of the checked archive under `name` only, never the archive's own
    /// names (e.g. `skopeo copy docker-archive:<path>:@<which> containers-storage:<name>`).
    /// Returns the loaded image id.
    fn load(&self, archive: &Path, preview: &Preview, which: usize, name: &str) -> Result<String, String>;
    /// Remove `name`; its image only when nothing else uses it.
    fn untag(&self, name: &str);
    /// Write `name` to `to` as an OCI or Docker archive; every platform of a list.
    fn save(&self, name: &str, to: &Path) -> Result<(), String>;
    /// Make `name` one image for several platforms out of the loaded images `ids`; their names
    /// `parts` go, the images stay.
    fn join(&self, name: &str, _ids: &[String], _parts: &[String]) -> Result<(), String> {
        Err(format!("{name} holds several platforms, which this image store can't keep together."))
    }
}

/// A checked archive in the staging store; the file goes away when this is dropped.
pub struct Staged {
    temp: Temp,
    pub preview: Preview,
}

impl Staged {
    pub fn path(&self) -> &Path {
        &self.temp.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Imported {
    pub id: String,
    /// The fresh scoped name it got.
    pub name: String,
    pub platform: Platform,
    pub runs_here: Result<(), String>,
}

pub struct Export<'a> {
    pub owner: &'a OwnerKey,
    pub name: &'a str,
    /// The file the person chose; must not exist yet.
    pub dest: &'a Path,
    /// The image came through a private registry grant.
    pub private_grant: bool,
    /// The project allows exporting such images (off by default).
    pub allow_private: bool,
}

/// Read and check an archive without changing anything.
pub fn inspect_archive(path: &Path, limits: &Limits, cancel: &AtomicBool) -> Result<Preview, String> {
    let bytes = fs::metadata(path).map_err(|e| format!("Could not open {}: {e}", path.display()))?.len();
    if bytes > limits.archive {
        return Err(format!("The archive is {}; the most Ducky imports is {}.", size(bytes), size(limits.archive)));
    }
    let (archive, digest) = Archive::open(path, limits, cancel)?;
    let mut check = Check { a: archive, limits, cancel, left: limits.expanded };
    let has = |n: &str| check.a.members.contains_key(n);
    let (format, images) = if has("oci-layout") && has("index.json") {
        (Format::Oci, check.oci()?)
    } else if has("manifest.json") {
        (Format::Docker, check.docker()?)
    } else if has("repositories") {
        return Err("This is an old Docker archive (format v1), which Ducky can't import. Save it again with a current `docker save` or `podman save`.".into());
    } else {
        return Err("Not an image archive: it has neither an OCI index.json nor a Docker manifest.json.".into());
    };
    if images.is_empty() {
        return Err("The archive holds no image.".into());
    }
    Ok(Preview { format, images, archive_bytes: bytes, digest: format!("sha256:{digest}") })
}

/// Copy the chosen file into `staging` (bounded by size and `host_free`) and check it there.
pub fn stage(src: &Path, staging: &Path, host_free: u64, limits: &Limits, cancel: &AtomicBool) -> Result<Staged, String> {
    let bytes = fs::metadata(src).map_err(|e| format!("Could not open {}: {e}", src.display()))?.len();
    if bytes > limits.archive {
        return Err(format!("The archive is {}; the most Ducky imports is {}.", size(bytes), size(limits.archive)));
    }
    space(bytes, host_free, "this PC")?;
    fs::create_dir_all(staging).map_err(|e| format!("Could not make the staging folder: {e}"))?;
    let temp = Temp::new(staging, "import");
    copy(src, &temp.0, bytes, cancel)?;
    let preview = inspect_archive(&temp.0, limits, cancel)?;
    Ok(Staged { temp, preview })
}

/// Load image `which` of a staged archive under a fresh scoped name and check its id.
pub fn load_staged(store: &dyn ImageStore, owner: &OwnerKey, staged: Staged, which: usize, cancel: &AtomicBool) -> Result<Imported, String> {
    let image = staged.preview.images.get(which).ok_or("The archive has no such image.")?.clone();
    cancelled(cancel)?;
    space(image.expanded_bytes, store.free_bytes(), "Ducky's Linux VM")?;
    let name = fresh_name(store, owner, &image)?;
    let undo = |why: String| {
        store.untag(&name);
        why
    };
    let id = store.load(staged.path(), &staged.preview, which, &name).map_err(|e| undo(format!("Could not import the image: {e}")))?;
    if id != image.id {
        return Err(undo(format!("The imported image is {id}, not the {} the archive declared; it was removed.", image.id)));
    }
    cancelled(cancel).map_err(undo)?;
    Ok(Imported { id, name, platform: image.platform, runs_here: image.runs_here })
}

/// The archive is one image for several platforms: an OCI index whose images share a name and
/// differ in platform.
pub fn is_list(preview: &Preview) -> bool {
    let [first, _, ..] = preview.images.as_slice() else { return false };
    let platforms: std::collections::BTreeSet<String> = preview.images.iter().map(|i| i.platform.to_string()).collect();
    preview.format == Format::Oci && !first.tags.is_empty() && preview.images.iter().all(|i| i.tags == first.tags) && platforms.len() == preview.images.len()
}

/// The image an import takes when the person names none: the first that runs here.
fn first_here(preview: &Preview) -> usize {
    preview.images.iter().position(|i| i.runs_here.is_ok()).unwrap_or(0)
}

/// [`load_staged`] for a list ([`is_list`]): every platform, under one fresh name. Answers the
/// image that runs here (the first when none does).
pub fn load_list(store: &dyn ImageStore, owner: &OwnerKey, staged: Staged, cancel: &AtomicBool) -> Result<Imported, String> {
    let images = &staged.preview.images;
    let here = images.get(first_here(&staged.preview)).ok_or("The archive holds no image.")?;
    cancelled(cancel)?;
    space(images.iter().map(|i| i.expanded_bytes).sum(), store.free_bytes(), "Ducky's Linux VM")?;
    let name = fresh_name(store, owner, here)?;
    let run = format!("ducky-{}/importing-{}-{}", short(owner), std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
    let mut parts: Vec<String> = Vec::new();
    let mut load_all = || -> Result<(), String> {
        for (which, image) in images.iter().enumerate() {
            parts.push(format!("{run}:{which}"));
            let id = store.load(staged.path(), &staged.preview, which, &parts[which]).map_err(|e| format!("Could not import the {} image: {e}", image.platform))?;
            if id != image.id {
                return Err(format!("The imported {} image is {id}, not the {} the archive declared; it was removed.", image.platform, image.id));
            }
            cancelled(cancel)?;
        }
        let ids: Vec<String> = images.iter().map(|i| i.id.clone()).collect();
        store.join(&name, &ids, &parts).map_err(|e| format!("Could not import the image: {e}"))
    };
    if let Err(why) = load_all() {
        parts.iter().for_each(|part| store.untag(part));
        return Err(why);
    }
    Ok(Imported { id: here.id.clone(), name, platform: here.platform.clone(), runs_here: here.runs_here.clone() })
}

/// Export one of this chat's own images to `req.dest`, checked before it lands there.
pub fn save(store: &dyn ImageStore, req: &Export, staging: &Path, host_free: u64, limits: &Limits, cancel: &AtomicBool) -> Result<Preview, String> {
    let own = format!("ducky-{}/", short(req.owner));
    // A bare tag (`app:current`) is the chat's own, as `sandbox_run` reads it.
    let scoped = format!("{own}{}", req.name);
    let name = if req.name.contains('/') { req.name } else { scoped.as_str() };
    let bare = name.strip_prefix("localhost/").unwrap_or(name);
    if !bare.starts_with(&own) {
        return Err(format!("Only this chat's own images (built or imported here) can be exported; {} isn't one.", req.name));
    }
    if let Err(why) = store.tag_check(name) {
        let said = if why.is_empty() { String::new() } else { format!(" ({why})") };
        tracing::warn!("export found no {name}{said}");
        return Err(format!("{name} isn't in Ducky's Linux VM, so there is nothing to export{said}. Build or import it here first."));
    }
    if req.private_grant && !req.allow_private {
        return Err(format!(
            "{name} came from a private registry, so exporting it is off: it could share something that isn't yours to share. Allow private exports for this project to change that."
        ));
    }
    if req.dest.exists() {
        return Err(format!("{} already exists; choose a new file name.", req.dest.display()));
    }
    fs::create_dir_all(staging).map_err(|e| format!("Could not make the staging folder: {e}"))?;
    let temp = Temp::new(staging, "export");
    store.save(name, &temp.0).map_err(|e| format!("Could not export {name}: {e}"))?;
    cancelled(cancel)?;
    let preview = inspect_archive(&temp.0, limits, cancel)?;
    space(preview.archive_bytes, host_free, "the chosen drive")?;
    let part = Temp(req.dest.with_extension("partial"));
    copy(&temp.0, &part.0, preview.archive_bytes, cancel)?;
    fs::rename(&part.0, req.dest).map_err(|e| format!("Could not write {}: {e}", req.dest.display()))?;
    Ok(preview)
}

// ------------------------------------------------------------------ names

fn short(owner: &OwnerKey) -> String {
    owner.chat.chars().take(SHORT).collect::<String>().to_lowercase()
}

fn clean(s: &str, keep: impl Fn(char) -> bool) -> String {
    let out: String = s.chars().map(|c| if keep(c) { c } else { '-' }).collect();
    out.trim_start_matches(['.', '-']).chars().take(MAX_NAME_PART).collect()
}

/// `docker.io/library/app:1.0@sha256:…` → (`app`, `1.0`).
fn split_ref(r: &str) -> (String, String) {
    let r = r.split('@').next().unwrap_or(r);
    let last = r.rsplit('/').next().unwrap_or(r);
    let (repo, tag) = last.split_once(':').unwrap_or((last, "latest"));
    let repo = clean(&repo.to_lowercase(), |c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c));
    let tag = clean(tag, |c| c.is_ascii_alphanumeric() || "._-".contains(c));
    (if repo.is_empty() { "imported".into() } else { repo }, if tag.is_empty() { "latest".into() } else { tag })
}

/// The first `ducky-<short>/<repo>:<tag>[-imported-N]` that isn't taken.
fn fresh_name(store: &dyn ImageStore, owner: &OwnerKey, image: &ImageInfo) -> Result<String, String> {
    let (repo, tag) = match image.tags.first() {
        Some(t) => split_ref(t),
        None => ("imported".into(), image.id.trim_start_matches("sha256:").chars().take(12).collect()),
    };
    let base = format!("ducky-{}/{repo}", short(owner));
    for n in 0..=99 {
        let tag = if n == 0 { tag.clone() } else { format!("{}-imported-{n}", &tag[..tag.len().min(MAX_NAME_PART - 12)]) };
        let name = format!("{base}:{tag}");
        if !store.tag_exists(&name) {
            return Ok(name);
        }
    }
    Err(format!("Every name for {base} is taken; remove an older import first."))
}

// ------------------------------------------------------------------ files

static SEQ: AtomicU64 = AtomicU64::new(0);

/// A file this run made; removed on drop unless renamed away first.
struct Temp(PathBuf);

impl Temp {
    fn new(dir: &Path, kind: &str) -> Self {
        Temp(dir.join(format!("{kind}-{}-{}.partial", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed))))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn size(b: u64) -> String {
    if b >= 1 << 30 {
        format!("{:.1} GB", b as f64 / (1u64 << 30) as f64)
    } else {
        format!("{:.1} MB", b as f64 / (1u64 << 20) as f64)
    }
}

fn space(need: u64, free: u64, place: &str) -> Result<(), String> {
    if free < need.saturating_add(SPACE_MARGIN) {
        return Err(format!("Not enough free space on {place}: it needs {} and {} is free.", size(need + SPACE_MARGIN), size(free)));
    }
    Ok(())
}

fn cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) { Err(CANCELLED.into()) } else { Ok(()) }
}

fn io_err(e: io::Error) -> String {
    let text = e.to_string();
    if text == CANCELLED || text.starts_with("The image expands") { text } else { format!("Could not read the archive: {text}") }
}

/// Copy at most `cap` bytes (a source that grows past it is refused), checking `cancel`.
fn copy(src: &Path, dst: &Path, cap: u64, cancel: &AtomicBool) -> Result<u64, String> {
    let from = File::open(src).map_err(|e| format!("Could not open {}: {e}", src.display()))?;
    let mut to = File::create(dst).map_err(|e| format!("Could not write {}: {e}", dst.display()))?;
    let mut r = Hashing::new(from.take(cap + 1), u64::MAX, cancel);
    let n = io::copy(&mut r, &mut to).map_err(io_err)?;
    if n > cap {
        return Err(format!("{} changed while it was copied.", src.display()));
    }
    to.sync_all().map_err(|e| format!("Could not write {}: {e}", dst.display()))?;
    Ok(n)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// One ustar header for a file (`kind` b'0') of `size` bytes.
fn tar_header(name: &str, size: u64, kind: u8) -> [u8; 512] {
    let mut h = [0u8; 512];
    let n = name.as_bytes();
    h[..n.len().min(100)].copy_from_slice(&n[..n.len().min(100)]);
    h[100..107].copy_from_slice(b"0000644");
    h[108..115].copy_from_slice(b"0000000");
    h[116..123].copy_from_slice(b"0000000");
    h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
    h[136..147].copy_from_slice(b"00000000000");
    h[156] = kind;
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].fill(b' ');
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    h
}

/// Image `image` of the checked archive at `archive` as a `docker save` archive named only
/// `name`: the archive's own names never reach the store. Layers are copied as stored.
pub fn write_docker_archive(archive: &Path, image: &ImageInfo, name: &str, out: &mut dyn Write, cancel: &AtomicBool) -> io::Result<()> {
    let file = File::open(archive)?;
    let config = format!("{}.json", image.id.trim_start_matches("sha256:"));
    let layers: Vec<String> = (0..image.layers_at.len()).map(|i| format!("{i}/layer.tar")).collect();
    let manifest = serde_json::to_vec(&json!([{"Config": config, "RepoTags": [name], "Layers": layers}]))?;
    let pad = |out: &mut dyn Write, size: u64| out.write_all(&[0u8; 512][..(size.div_ceil(512) * 512 - size) as usize]);
    out.write_all(&tar_header("manifest.json", manifest.len() as u64, b'0'))?;
    out.write_all(&manifest)?;
    pad(out, manifest.len() as u64)?;
    for (member, &(at, size)) in std::iter::once((&config, &image.config_at)).chain(layers.iter().zip(&image.layers_at)) {
        out.write_all(&tar_header(member, size, b'0'))?;
        let mut f = &file;
        f.seek(SeekFrom::Start(at))?;
        if io::copy(&mut Hashing::new(f.take(size), u64::MAX, cancel), out)? != size {
            return Err(io::Error::other(TRUNCATED));
        }
        pad(out, size)?;
    }
    out.write_all(&[0u8; 1024])
}

/// Hashes and counts what passes through; errors past `cap` or once `cancel` is set.
struct Hashing<'c, R> {
    inner: R,
    hash: Sha256,
    n: u64,
    cap: u64,
    cancel: &'c AtomicBool,
}

impl<'c, R: Read> Hashing<'c, R> {
    fn new(inner: R, cap: u64, cancel: &'c AtomicBool) -> Self {
        Self { inner, hash: Sha256::new(), n: 0, cap, cancel }
    }
    fn hex(&self) -> String {
        hex(&self.hash.clone().finalize())
    }
}

impl<R: Read> Read for Hashing<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::other(CANCELLED));
        }
        let k = self.inner.read(buf)?;
        self.hash.update(&buf[..k]);
        self.n += k as u64;
        if self.n > self.cap {
            return Err(io::Error::other(format!("The image expands past the {} limit.", size(self.cap))));
        }
        Ok(k)
    }
}

// ------------------------------------------------------------------ tar

struct Entry {
    name: String,
    kind: u8,
    size: u64,
    offset: u64,
    /// A link's target (header `linkname`, or PAX `linkpath`).
    link: String,
}

/// Ok(false) on a clean end of input.
fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> Result<bool, String> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(io_err(e)),
        }
    }
    match got {
        0 => Ok(false),
        n if n < buf.len() => Err(TRUNCATED.into()),
        _ => Ok(true),
    }
}

fn drain(r: &mut dyn Read, n: u64) -> Result<(), String> {
    let got = io::copy(&mut (&mut *r).take(n), &mut io::sink()).map_err(io_err)?;
    if got < n { Err(TRUNCATED.into()) } else { Ok(()) }
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

fn parse_num(f: &[u8]) -> Result<u64, String> {
    if f[0] & 0x80 != 0 {
        let mut n = u64::from(f[0] & 0x7f);
        for &b in &f[1..] {
            n = n.checked_mul(256).and_then(|n| n.checked_add(u64::from(b))).ok_or(NOT_TAR)?;
        }
        return Ok(n);
    }
    let s = cstr(f);
    let s = s.trim();
    if s.is_empty() { Ok(0) } else { u64::from_str_radix(s, 8).map_err(|_| NOT_TAR.to_string()) }
}

/// Stream every entry of a tar (ustar, pax, GNU long names) through `each`.
fn walk(r: &mut dyn Read, max: usize, each: &mut dyn FnMut(&Entry, &mut dyn Read) -> Result<(), String>) -> Result<(), String> {
    let (mut pos, mut count) = (0u64, 0usize);
    let (mut long, mut pax_size, mut pax_link): (Option<String>, Option<u64>, Option<String>) = (None, None, None);
    let mut h = [0u8; 512];
    loop {
        if !read_full(r, &mut h)? || h.iter().all(|&b| b == 0) {
            return Ok(());
        }
        pos += 512;
        let sum: u64 = h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { 32 } else { u64::from(b) }).sum();
        if parse_num(&h[148..156])? != sum {
            return Err(NOT_TAR.into());
        }
        let size = match pax_size.take() {
            Some(s) => s,
            None => parse_num(&h[124..136])?,
        };
        let name = long.take().unwrap_or_else(|| {
            let name = cstr(&h[..100]);
            let prefix = if &h[257..262] == b"ustar" { cstr(&h[345..500]) } else { String::new() };
            if prefix.is_empty() { name } else { format!("{prefix}/{name}") }
        });
        let kind = h[156];
        match kind {
            b'x' | b'L' => {
                if size > 1 << 20 {
                    return Err(NOT_TAR.into());
                }
                let mut meta = vec![0; size as usize];
                if size > 0 && !read_full(r, &mut meta)? {
                    return Err(TRUNCATED.into());
                }
                if kind == b'L' {
                    long = Some(cstr(&meta));
                }
                for line in String::from_utf8_lossy(&meta).lines().filter(|_| kind == b'x') {
                    match line.split_once(' ').and_then(|(_, kv)| kv.split_once('=')) {
                        Some(("path", v)) => long = Some(v.to_string()),
                        Some(("size", v)) => pax_size = Some(v.parse().map_err(|_| NOT_TAR.to_string())?),
                        Some(("linkpath", v)) => pax_link = Some(v.to_string()),
                        _ => {}
                    }
                }
            }
            b'g' => drain(r, size)?,
            _ => {
                count += 1;
                if count > max {
                    return Err(format!("The archive has more than {max} entries."));
                }
                let mut data = (&mut *r).take(size);
                let link = pax_link.take().unwrap_or_else(|| cstr(&h[157..257]));
                each(&Entry { name, kind, size, offset: pos, link }, &mut data)?;
                let left = data.limit();
                drain(r, left)?;
            }
        }
        let padded = size.div_ceil(512) * 512;
        drain(r, padded - size)?;
        pos += padded;
    }
}

/// A safe relative path, `./` and trailing `/` dropped.
fn safe_name(name: &str) -> Result<String, String> {
    let n = name.trim_start_matches("./").trim_end_matches('/');
    let bad = n.starts_with('/') || n.contains(['\\', '\0', ':']) || n.split('/').any(|c| c == "..");
    if bad { Err(format!("The archive has an unsafe path ({name}), so it is refused.")) } else { Ok(n.to_string()) }
}

/// Where symlink `link` (an archive path) points: `target` read from the link's folder.
/// None when it leaves the archive or is absolute.
fn link_target(link: &str, target: &str) -> Option<String> {
    if target.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = link.split('/').collect();
    parts.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    safe_name(&parts.join("/")).ok()
}

// ------------------------------------------------------------------ archive

struct Archive {
    file: File,
    /// Path → (offset, size) of each file in the archive.
    members: BTreeMap<String, (u64, u64)>,
}

impl Archive {
    /// The member index and the whole file's sha256, in one pass.
    fn open(path: &Path, limits: &Limits, cancel: &AtomicBool) -> Result<(Self, String), String> {
        let file = File::open(path).map_err(|e| format!("Could not open {}: {e}", path.display()))?;
        let mut members = BTreeMap::new();
        let mut links = Vec::new();
        let digest = {
        let mut r = Hashing::new(io::BufReader::new(&file), u64::MAX, cancel);
        walk(&mut r, limits.entries, &mut |e, _| match e.kind {
            b'0' | 0 | b'7' => {
                if members.insert(safe_name(&e.name)?, (e.offset, e.size)).is_some() {
                    return Err(format!("The archive has {} twice, so it is refused.", e.name));
                }
                Ok(())
            }
            b'5' => safe_name(&e.name).map(drop),
            // `podman save` stores a layer two images share once and links the other name to it.
            b'1' | b'2' => {
                links.push((safe_name(&e.name)?, e.kind, e.link.clone()));
                Ok(())
            }
            _ => Err(format!("The archive holds a link or device ({}); image archives never do, so it is refused.", e.name)),
        })?;
        io::copy(&mut r, &mut io::sink()).map_err(io_err)?;
        r.hex()
        };
        // A link reads as the file it names, and only a file inside the archive.
        for (name, kind, target) in links {
            let to = if kind == b'2' { link_target(&name, &target) } else { safe_name(&target).ok() };
            let Some(&at) = to.as_ref().and_then(|t| members.get(t)) else {
                return Err(format!("The archive holds a link or device ({name} → {target}) that leads outside it or to nothing, so it is refused."));
            };
            if members.insert(name.clone(), at).is_some() {
                return Err(format!("The archive has {name} twice, so it is refused."));
            }
        }
        Ok((Self { file, members }, digest))
    }

    fn reader(&self, name: &str) -> Result<io::Take<&File>, String> {
        let &(at, size) = self.members.get(name).ok_or_else(|| format!("The archive is missing {name}."))?;
        let mut f = &self.file;
        f.seek(SeekFrom::Start(at)).map_err(io_err)?;
        Ok(f.take(size))
    }
}

struct Check<'a> {
    a: Archive,
    limits: &'a Limits,
    cancel: &'a AtomicBool,
    /// Expanded bytes still allowed.
    left: u64,
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or("")
}

fn arr(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}

fn digest_hex(d: &str) -> Result<String, String> {
    match d.strip_prefix("sha256:") {
        Some(h) if h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) => Ok(h.to_string()),
        _ => Err(format!("The archive uses a digest Ducky can't check ({d}); only sha256 is supported.")),
    }
}

fn damaged(what: &str) -> String {
    format!("{what} doesn't match its recorded sha256: the archive is damaged or was changed, so nothing was imported.")
}

/// Platform and `diff_ids` from an image config.
fn config_info(cfg: &Value) -> Result<(Platform, Vec<String>), String> {
    let (os, arch) = (s(&cfg["os"]), s(&cfg["architecture"]));
    if os.is_empty() || arch.is_empty() {
        return Err("The image config doesn't say its platform (os and architecture).".into());
    }
    let diffs = arr(&cfg["rootfs"]["diff_ids"]).iter().map(|d| digest_hex(s(d))).collect::<Result<_, _>>()?;
    Ok((Platform { os: os.into(), arch: arch.into(), variant: s(&cfg["variant"]).into() }, diffs))
}

impl Check<'_> {
    /// A JSON member (size-capped) and its sha256.
    fn json(&self, name: &str) -> Result<(Value, String), String> {
        let size = self.a.members.get(name).map_or(0, |m| m.1);
        if size > self.limits.json {
            return Err(format!("{name} is {} — too big for an image description.", self::size(size)));
        }
        let mut buf = Vec::new();
        self.a.reader(name)?.read_to_end(&mut buf).map_err(io_err)?;
        let v = serde_json::from_slice(&buf).map_err(|e| format!("{name} in the archive is not valid JSON: {e}"))?;
        Ok((v, hex(&Sha256::digest(&buf))))
    }

    /// An OCI descriptor's JSON blob, checked against its digest and size.
    fn blob(&self, desc: &Value) -> Result<Value, String> {
        let want = digest_hex(s(&desc["digest"]))?;
        let path = format!("blobs/sha256/{want}");
        let have = self.a.members.get(&path).ok_or_else(|| format!("The archive is missing {path}."))?.1;
        if desc["size"].as_u64().is_some_and(|n| n != have) {
            return Err(damaged(&path));
        }
        let (v, got) = self.json(&path)?;
        if got != want {
            return Err(damaged(&path));
        }
        Ok(v)
    }

    /// Stream one layer: its blob hash, its unpacked hash against `diff`, safe entry paths
    /// and the expanded size. Nothing is written anywhere.
    fn layer(&mut self, path: &str, want_blob: Option<&str>, media: &str, diff: &str) -> Result<(), String> {
        if media.contains("nondistributable") || media.contains("foreign") {
            return Err(format!("A layer of this image ({media}) may not be redistributed, so it can't be imported or exported."));
        }
        let mut head = [0u8; 4];
        let n = self.a.reader(path)?.read(&mut head).map_err(io_err)?;
        if media.contains("zstd") || head[..n] == [0x28, 0xb5, 0x2f, 0xfd] {
            return Err("This archive's layers are zstd-compressed, which Ducky can't import yet. Save it with gzip or uncompressed layers.".into());
        }
        let gz = head[..n].starts_with(&[0x1f, 0x8b]);
        let (max, cancel) = (self.limits.entries, self.cancel);
        let mut each = |e: &Entry, _: &mut dyn Read| {
            if e.name.split('/').any(|c| c == "..") {
                return Err(format!("A layer has an unsafe path ({}), so the image is refused.", e.name));
            }
            Ok(())
        };
        let mut outer = Hashing::new(io::BufReader::new(self.a.reader(path)?), u64::MAX, cancel);
        let (unpacked, used) = if gz {
            let mut inner = Hashing::new(GzDecoder::new(&mut outer), self.left, cancel);
            walk(&mut inner, max, &mut each)?;
            io::copy(&mut inner, &mut io::sink()).map_err(io_err)?;
            (inner.hex(), inner.n)
        } else {
            let mut inner = Hashing::new(&mut outer, self.left, cancel);
            walk(&mut inner, max, &mut each)?;
            io::copy(&mut inner, &mut io::sink()).map_err(io_err)?;
            (inner.hex(), inner.n)
        };
        io::copy(&mut outer, &mut io::sink()).map_err(io_err)?;
        if want_blob.is_some_and(|w| w != outer.hex()) || unpacked != diff {
            return Err(damaged(&format!("Layer {path}")));
        }
        self.left -= used;
        Ok(())
    }

    fn at(&self, path: &str) -> (u64, u64) {
        self.a.members.get(path).copied().unwrap_or_default()
    }

    fn image(&self, index: usize, id: String, tags: Vec<String>, platform: Platform, paths: (&str, &[String]), start: u64) -> ImageInfo {
        let runs_here = runs_here(&platform);
        let (config_at, layers_at) = (self.at(paths.0), paths.1.iter().map(|p| self.at(p)).collect::<Vec<_>>());
        ImageInfo { index, id, tags, platform, layers: layers_at.len(), expanded_bytes: start - self.left, runs_here, config_at, layers_at }
    }

    fn docker(&mut self) -> Result<Vec<ImageInfo>, String> {
        let (manifest, _) = self.json("manifest.json")?;
        let list = manifest.as_array().ok_or("manifest.json is not a list of images.")?;
        let mut images = Vec::new();
        for (i, entry) in list.iter().enumerate() {
            let cfg_path = safe_name(s(&entry["Config"]))?;
            let stem = cfg_path.rsplit('/').next().unwrap_or("").trim_end_matches(".json");
            let want = digest_hex(&format!("sha256:{stem}"))?;
            let (cfg, got) = self.json(&cfg_path)?;
            if got != want {
                return Err(damaged(&cfg_path));
            }
            let (platform, diffs) = config_info(&cfg)?;
            let layers = arr(&entry["Layers"]);
            if layers.len() != diffs.len() {
                return Err(damaged("The layer list"));
            }
            let start = self.left;
            let mut paths = Vec::new();
            for (layer, diff) in layers.iter().zip(&diffs) {
                let path = safe_name(s(layer))?;
                let blob = path.strip_prefix("blobs/sha256/").map(str::to_string);
                self.layer(&path, blob.as_deref(), "", diff)?;
                paths.push(path);
            }
            let tags = arr(&entry["RepoTags"]).iter().map(|t| s(t).to_string()).collect();
            images.push(self.image(i, format!("sha256:{want}"), tags, platform, (&cfg_path, &paths), start));
        }
        Ok(images)
    }

    fn oci(&mut self) -> Result<Vec<ImageInfo>, String> {
        let (layout, _) = self.json("oci-layout")?;
        if layout["imageLayoutVersion"] != "1.0.0" {
            return Err(format!("This OCI layout version ({}) isn't supported; Ducky reads 1.0.0.", layout["imageLayoutVersion"]));
        }
        let (index, _) = self.json("index.json")?;
        let is_index = |d: &Value| s(&d["mediaType"]).contains("image.index") || s(&d["mediaType"]).contains("manifest.list");
        let mut found: Vec<(Value, Vec<String>)> = Vec::new();
        for d in arr(&index["manifests"]) {
            let ann = &d["annotations"];
            let tag = match (s(&ann["io.containerd.image.name"]), s(&ann["org.opencontainers.image.ref.name"])) {
                ("", "") => None,
                ("", r) if !r.contains([':', '/']) => Some(format!("imported:{r}")),
                ("", r) | (r, _) => Some(r.to_string()),
            };
            let tags: Vec<String> = tag.into_iter().collect();
            if is_index(d) {
                // A multi-platform index saved for one platform: only the manifests it holds.
                for c in arr(&self.blob(d)?["manifests"]) {
                    if self.a.members.contains_key(&format!("blobs/sha256/{}", digest_hex(s(&c["digest"]))?)) {
                        found.push((c.clone(), tags.clone()));
                    }
                }
            } else {
                found.push((d.clone(), tags));
            }
        }
        let mut images = Vec::new();
        for (i, (desc, tags)) in found.into_iter().enumerate() {
            let manifest = self.blob(&desc)?;
            let (platform, diffs) = config_info(&self.blob(&manifest["config"])?)?;
            let config_hex = digest_hex(s(&manifest["config"]["digest"]))?;
            let id = format!("sha256:{config_hex}");
            let layers = arr(&manifest["layers"]);
            if layers.len() != diffs.len() {
                return Err(damaged("The layer list"));
            }
            let start = self.left;
            let mut paths = Vec::new();
            for (layer, diff) in layers.iter().zip(&diffs) {
                let want = digest_hex(s(&layer["digest"]))?;
                let path = format!("blobs/sha256/{want}");
                let have = self.a.members.get(&path).ok_or_else(|| format!("The archive is missing {path}."))?.1;
                if layer["size"].as_u64().is_some_and(|n| n != have) {
                    return Err(damaged(&path));
                }
                self.layer(&path, Some(&want), s(&layer["mediaType"]), diff)?;
                paths.push(path);
            }
            images.push(self.image(i, id, tags, platform, (&format!("blobs/sha256/{config_hex}"), &paths), start));
        }
        Ok(images)
    }
}

// ------------------------------------------------------------------ live store

/// Writes a program's stdin.
pub type Feed<'a> = &'a mut (dyn FnMut(&mut dyn Write) -> io::Result<()> + Send);

/// Runs one `podman` call: `args` as separate items (never a shell line), stdin from `feed`,
/// stdout into `sink` (else returned as text). Err carries podman's error.
pub trait Runner: Send + Sync {
    fn run(&self, args: &[String], feed: Option<Feed>, sink: Option<&mut dyn Write>) -> Result<String, String>;
    /// Runs a one-line shell script inside the VM, as the user Podman runs as, with `words` as
    /// `$1`, `$2`, …; its stdout into `sink`.
    fn guest(&self, _script: &str, _words: &[String], _sink: &mut dyn Write) -> Result<(), String> {
        Err("this engine runs no script in the VM".into())
    }
}

/// Ducky's own Podman (`engine::podman`), the client the VM's other callers use.
pub struct CommandRunner(pub EngineCmd);

/// `podman` (the call the engine makes) turned into one that runs `script` in the VM.
fn guest_call(podman: &EngineCmd, script: &str, words: &[String]) -> (EngineCmd, Vec<String>) {
    let mut cmd = podman.clone();
    // Lima: `limactl shell <vm> podman`, where any other program can stand for `podman`.
    if cmd.first_args.last().is_some_and(|last| last == "podman") {
        cmd.first_args.pop();
        return (cmd, args(&["sh", "-c", script, "ducky"]).into_iter().chain(words.iter().cloned()).collect());
    }
    // Windows: `podman machine …` takes the machine as a word, not as a connection, and ssh
    // joins its arguments into one remote command line, so everything travels quoted.
    let machine = cmd.env.iter().find(|(name, _)| name == "CONTAINER_CONNECTION").map(|(_, value)| value.clone()).unwrap_or_default();
    cmd.env.retain(|(name, _)| name != "CONTAINER_CONNECTION");
    let quoted: Vec<String> = [script, "ducky"].into_iter().chain(words.iter().map(String::as_str)).map(super::wsl::quote).collect();
    (cmd, args(&["machine", "ssh", &machine, &format!("sh -c {}", quoted.join(" "))]))
}

impl Runner for CommandRunner {
    fn guest(&self, script: &str, words: &[String], sink: &mut dyn Write) -> Result<(), String> {
        let (cmd, args) = guest_call(&self.0, script, words);
        CommandRunner(cmd).run(&args, None, Some(sink)).map(drop)
    }

    fn run(&self, args: &[String], feed: Option<Feed>, sink: Option<&mut dyn Write>) -> Result<String, String> {
        let what = args.first().map_or("podman", String::as_str);
        let mut child = self
            .0
            .command(args)
            .stdin(if feed.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("podman did not start: {e}"))?;
        let (stdin, mut stdout, mut stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let (fed, out, err) = std::thread::scope(|s| {
            let err = s.spawn(move || {
                let mut text = String::new();
                if let Some(e) = stderr.as_mut() {
                    let _ = e.read_to_string(&mut text);
                }
                text
            });
            let fed = s.spawn(move || match (feed, stdin) {
                (Some(feed), Some(mut w)) => feed(&mut w),
                _ => Ok(()),
            });
            let mut text = Vec::new();
            let out = match (stdout.as_mut(), sink) {
                (Some(o), Some(w)) => io::copy(o, w).map(drop),
                (Some(o), None) => o.read_to_end(&mut text).map(drop),
                _ => Ok(()),
            };
            (fed.join().unwrap_or_else(|_| Err(io::Error::other("the feed stopped"))), out.map(|()| text), err.join().unwrap_or_default())
        });
        let status = child.wait().map_err(|e| format!("podman {what}: {e}"))?;
        fed.map_err(io_err)?;
        let text = out.map_err(|e| format!("podman {what}: {e}"))?;
        if !status.success() {
            let last = err.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("").to_string();
            return Err(format!("podman {what} failed ({status}): {last}"));
        }
        Ok(String::from_utf8_lossy(&text).into_owned())
    }
}

/// [`ImageStore`] over Ducky's Podman. Archives go through stdin and stdout, so the machine
/// never needs to see a host drive. Never starts the engine: a stopped machine just fails.
pub struct PodmanStore<'c> {
    pub runner: Box<dyn Runner>,
    /// Stops a load midway (the archive stream ends early, so Podman loads nothing).
    pub cancel: &'c AtomicBool,
}

fn local(name: &str) -> String {
    if name.starts_with("localhost/") { name.to_string() } else { format!("localhost/{name}") }
}

fn args(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

impl<'c> PodmanStore<'c> {
    /// The store in `machine`, built per call like `project_services::inspect_engine`.
    pub fn of(machine: &engine::Machine, cancel: &'c AtomicBool) -> Self {
        let vm = engine::engine_of(machine);
        let cmd = engine::podman(vm.os(), &engine::Paths::of(machine), vm.machine());
        Self { runner: Box::new(CommandRunner(cmd)), cancel }
    }
}

/// Writes the list `$1` with all its platforms to stdout as an OCI archive. `podman save` takes
/// this PC's image out of a list and leaves the rest, and `manifest push` writes a file only,
/// so the archive stands in the VM for as long as it is read. One a dropped ssh left behind is
/// swept by a later export.
const SAVE_LIST: &str = "find /var/tmp -maxdepth 1 -name 'ducky-export-*' -mmin +120 -exec rm -rf {} + 2>/dev/null; \
    d=$(mktemp -d /var/tmp/ducky-export-XXXXXX) || exit 125; trap 'rm -rf \"$d\"' EXIT; trap 'exit 129' HUP INT TERM; \
    podman manifest push --all --quiet --format oci \"$1\" \"oci-archive:$d/image.tar:$1\" >&2 && cat \"$d/image.tar\"";

impl ImageStore for PodmanStore<'_> {
    // ponytail: free space as Podman reports its graph root; unknown (old Podman) skips the
    // check and Podman's own error stands.
    fn free_bytes(&self) -> u64 {
        let Ok(text) = self.runner.run(&args(&["info", "--format", "json"]), None, None) else { return u64::MAX };
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        let store = &v["store"];
        match (store["graphRootAllocated"].as_u64(), store["graphRootUsed"].as_u64()) {
            (Some(all), Some(used)) if all > 0 => all.saturating_sub(used),
            _ => u64::MAX,
        }
    }

    fn tag_exists(&self, name: &str) -> bool {
        self.tag_check(name).is_ok()
    }

    fn tag_check(&self, name: &str) -> Result<(), String> {
        self.runner.run(&args(&["image", "exists", &local(name)]), None, None).map(drop)
    }

    fn load(&self, archive: &Path, preview: &Preview, which: usize, name: &str) -> Result<String, String> {
        let image = preview.images.get(which).ok_or("The archive has no such image.")?;
        let cancel = self.cancel;
        let mut feed = |w: &mut dyn Write| write_docker_archive(archive, image, &local(name), w, cancel);
        self.runner.run(&args(&["load"]), Some(&mut feed), None)?;
        let id = self.runner.run(&args(&["image", "inspect", "--format", "{{.Id}}", &local(name)]), None, None)?;
        let id = id.trim().trim_start_matches("sha256:");
        Ok(format!("sha256:{id}"))
    }

    fn untag(&self, name: &str) {
        // `rmi` of one of several names only drops that name.
        let _ = self.runner.run(&args(&["rmi", &local(name)]), None, None);
    }

    fn save(&self, name: &str, to: &Path) -> Result<(), String> {
        let mut file = File::create(to).map_err(|e| format!("Could not write {}: {e}", to.display()))?;
        if self.runner.run(&args(&["manifest", "exists", &local(name)]), None, None).is_ok() {
            self.runner.guest(SAVE_LIST, &[local(name)], &mut file)?;
        } else {
            self.runner.run(&args(&["save", &local(name)]), None, Some(&mut file))?;
        }
        file.sync_all().map_err(|e| format!("Could not write {}: {e}", to.display()))
    }

    fn join(&self, name: &str, ids: &[String], parts: &[String]) -> Result<(), String> {
        let list = local(name);
        let mut create = args(&["manifest", "create", &list]);
        // By bare id: a name would be looked for in a registry first.
        create.extend(ids.iter().map(|id| id.trim_start_matches("sha256:").to_string()));
        if let Err(why) = self.runner.run(&create, None, None) {
            let _ = self.runner.run(&args(&["manifest", "rm", &list]), None, None);
            return Err(why);
        }
        for part in parts {
            // Never `rmi`: it would delete the image with its last name, and the list needs it.
            let _ = self.runner.run(&args(&["untag", &local(part), &local(part)]), None, None);
        }
        Ok(())
    }
}

/// Puts the image `name` of `from` into `to` as well: for what every chat shares (the cluster, the
/// saved templates) and a chat with a machine of its own. Wakes both. Blocks.
pub fn carry(name: &str, from: &engine::Machine, to: &engine::Machine) -> Result<(), String> {
    use super::vm::Commands as _;
    let (here, there) = (super::vm::vm_of(from), super::vm::vm_of(to));
    here.wake().and_then(|()| there.wake()).map_err(|e| e.to_string())?;
    let _held = (here.hold(), there.hold());
    let go_on = AtomicBool::new(false);
    carry_between(&PodmanStore::of(from, &go_on), &PodmanStore::of(to, &go_on), name, &staging_dir())
}

/// [`carry`]; the same image already there is left alone.
fn carry_between(from: &PodmanStore, to: &PodmanStore, name: &str, staging: &Path) -> Result<(), String> {
    let id = |store: &PodmanStore| store.runner.run(&args(&["image", "inspect", "--format", "{{.Id}}", &local(name)]), None, None).map(|id| id.trim().to_string());
    let wanted = id(from)?;
    if id(to).is_ok_and(|there| there == wanted) {
        return Ok(());
    }
    fs::create_dir_all(staging).map_err(|e| format!("Could not make the staging folder: {e}"))?;
    let temp = Temp::new(staging, "carry");
    from.save(name, &temp.0)?;
    let mut feed = |w: &mut dyn Write| File::open(&temp.0).and_then(|mut file| io::copy(&mut file, w)).map(drop);
    to.runner.run(&args(&["load"]), Some(&mut feed), None).map(drop)
}

/// Where imports and exports stage: Ducky's app data, outside every chat's sandbox.
pub fn staging_dir() -> PathBuf {
    crate::app_data_dir().join("sandbox-image-staging")
}

/// Free bytes on the disk that holds `path` (or its nearest existing folder). Unknown is
/// `u64::MAX`: the copy's own error then stands.
pub fn disk_free(path: &Path) -> u64 {
    disk_space(path).0
}

/// Free and total bytes on the disk that holds `path` (or its nearest existing folder); each
/// unknown one is `u64::MAX`.
pub fn disk_space(path: &Path) -> (u64, u64) {
    let dir = path.ancestors().find(|p| p.is_dir()).unwrap_or(Path::new("."));
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
        let (mut free, mut total) = (0u64, 0u64);
        // SAFETY: `wide` is NUL-terminated and outlives the call; the last output is optional.
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, std::ptr::null_mut()) };
        if ok != 0 { (free, total) } else { (u64::MAX, u64::MAX) }
    }
    #[cfg(not(windows))]
    {
        // ponytail: `df -Pk` (POSIX) instead of a statvfs binding; one call per transfer.
        std::process::Command::new("df")
            .arg("-Pk")
            .arg(dir)
            .output()
            .ok()
            .map_or((u64::MAX, u64::MAX), |o| df_space(&String::from_utf8_lossy(&o.stdout)))
    }
}

/// `df -Pk`'s second line: available and total 1024-byte blocks, as bytes (`u64::MAX` unread).
#[cfg_attr(windows, allow(dead_code))]
fn df_space(out: &str) -> (u64, u64) {
    let cols: Vec<&str> = out.lines().nth(1).map(|l| l.split_whitespace().collect()).unwrap_or_default();
    let kb = |i: usize| cols.get(i).and_then(|c| c.parse::<u64>().ok()).map_or(u64::MAX, |kb| kb * 1024);
    (kb(3), kb(1))
}

/// What a `transfer` service job runs (the job runner already did the engine's start check).
///
/// `args`, after the job's `transfer <service>`:
/// - `import <pc file> [image index]`: stage, check, load under a fresh `ducky-<short>/` name.
///   With no index an image for several platforms comes in whole; else the first that runs here.
/// - `export <image name> <pc file> [--private-grant] [--allow-private]`: the chosen file
///   must not exist; `--private-grant` marks an image that came through a registry grant,
///   which is refused unless `--allow-private` is also given.
pub fn run_transfer(owner: &OwnerKey, args: &[String], cancel: &AtomicBool) -> Result<Value, String> {
    transfer(&PodmanStore::of(&super::vm::machine_of(&owner.chat), cancel), owner, args, &staging_dir(), &disk_free, cancel)
}

fn transfer(store: &dyn ImageStore, owner: &OwnerKey, args: &[String], staging: &Path, free: &dyn Fn(&Path) -> u64, cancel: &AtomicBool) -> Result<Value, String> {
    let limits = Limits::default();
    let digest = |p: &Preview| json!({"digest": p.digest, "bytes": p.archive_bytes});
    let platforms = |images: &[ImageInfo]| json!(images.iter().map(|i| json!({"platform": i.platform.to_string(), "runs_here": i.runs_here.is_ok()})).collect::<Vec<_>>());
    match args {
        [dir, file, rest @ ..] if dir == "import" && rest.len() <= 1 => {
            let asked = rest.first().map(|n| n.parse::<usize>().map_err(|_| format!("{n:?} is not an image number"))).transpose()?;
            let staged = stage(Path::new(file), staging, free(staging), &limits, cancel)?;
            let archive = digest(&staged.preview);
            let whole = asked.is_none() && is_list(&staged.preview);
            let which = asked.unwrap_or_else(|| first_here(&staged.preview));
            // What came in: each platform of a list, else the one image.
            let taken = platforms(if whole { &staged.preview.images } else { staged.preview.images.get(which..=which).unwrap_or_default() });
            let got = if whole { load_list(store, owner, staged, cancel)? } else { load_staged(store, owner, staged, which, cancel)? };
            Ok(json!({
                "direction": "import", "id": got.id, "name": got.name, "platform": got.platform.to_string(),
                "runs_here": got.runs_here.is_ok(), "why": got.runs_here.err(), "platforms": taken, "archive": archive,
            }))
        }
        [dir, name, file, flags @ ..] if dir == "export" && flags.iter().all(|f| f == "--private-grant" || f == "--allow-private") => {
            let dest = Path::new(file);
            let has = |f: &str| flags.iter().any(|x| x == f);
            let req = Export { owner, name, dest, private_grant: has("--private-grant"), allow_private: has("--allow-private") };
            let preview = save(store, &req, staging, free(dest).min(free(staging)), &limits, cancel)?;
            let id = preview.images.get(first_here(&preview)).map(|i| i.id.clone());
            // The image is saved either way: a note that can't be written is said, not a failure.
            let (note, why) = match id.as_deref().map(|id| super::build_insight::export_note(id, dest)) {
                Some(Ok(beside)) => (beside, None),
                Some(Err(why)) => (None, Some(format!("The image is saved; the file about its build is not: {why}"))),
                None => (None, None),
            };
            Ok(json!({"direction": "export", "path": file, "id": id, "platforms": platforms(&preview.images), "archive": digest(&preview), "provenance": note, "note": why}))
        }
        _ => Err("transfer needs `import <pc file> [image index]` or `export <image name> <pc file> [--private-grant] [--allow-private]`".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use serde_json::json;
    use std::cell::RefCell;
    use std::io::Write;

    /// A machine with one image or none; what was loaded into it.
    struct OneImage(Option<&'static str>, std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>);

    impl Runner for OneImage {
        fn run(&self, args: &[String], feed: Option<Feed>, sink: Option<&mut dyn Write>) -> Result<String, String> {
            match args[0].as_str() {
                "image" => self.0.map(|id| format!("{id}\n")).ok_or_else(|| "no such image".into()),
                "save" => sink.unwrap().write_all(b"the archive").map(|()| String::new()).map_err(|e| e.to_string()),
                "load" => {
                    let mut got = Vec::new();
                    feed.unwrap()(&mut got).unwrap();
                    self.1.lock().unwrap().push(got);
                    Ok(String::new())
                }
                // `manifest exists`: it is no list.
                _ => Err(String::new()),
            }
        }
    }

    #[test]
    fn an_image_is_carried_to_another_machine_once() {
        let (staging, go_on) = (std::env::temp_dir().join(format!("ducky-carry-{}", crate::api::uuid4())), AtomicBool::new(false));
        let carried = |from: Option<&'static str>, to: Option<&'static str>| {
            let loaded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let store = |image| PodmanStore { runner: Box::new(OneImage(image, loaded.clone())), cancel: &go_on };
            let done = carry_between(&store(from), &store(to), "ducky-1a2b3c4d/api:1", &staging);
            let loaded = loaded.lock().unwrap().clone();
            (done.is_ok(), loaded)
        };
        assert_eq!(carried(Some("aaa"), None), (true, vec![b"the archive".to_vec()]));
        assert_eq!(carried(Some("aaa"), Some("old")).1.len(), 1, "built again under the same name");
        assert_eq!(carried(Some("aaa"), Some("aaa")), (true, Vec::new()), "it is there already");
        assert_eq!(carried(None, None), (false, Vec::new()));
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0, "the file between them is gone");
        let _ = fs::remove_dir_all(&staging);
    }

    fn owner() -> OwnerKey {
        OwnerKey::new("b2e65e88-ecd9", "box")
    }

    fn sha(b: &[u8]) -> String {
        hex(&Sha256::digest(b))
    }

    fn entry(out: &mut Vec<u8>, name: &str, data: &[u8], kind: u8) {
        out.extend(tar_header(name, data.len() as u64, kind));
        out.extend(data);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }

    fn link_entry(out: &mut Vec<u8>, name: &str, target: &str) {
        let mut h = tar_header(name, 0, b'2');
        h[157..157 + target.len()].copy_from_slice(target.as_bytes());
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        out.extend(h);
    }

    fn tar(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, data) in files {
            entry(&mut out, name, data, b'0');
        }
        out.resize(out.len() + 1024, 0);
        out
    }

    fn gz(b: &[u8]) -> Vec<u8> {
        let mut e = GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(b).unwrap();
        e.finish().unwrap()
    }

    /// A multistage build's result: a tool built in the first stage, the app in the second.
    fn layers() -> Vec<Vec<u8>> {
        vec![tar(&[("usr/bin/tool", b"built in the builder stage")]), tar(&[("app/run.sh", b"#!/bin/sh\necho hi\n")])]
    }

    fn config(arch: &str, layers: &[Vec<u8>]) -> Vec<u8> {
        let diffs: Vec<String> = layers.iter().map(|l| format!("sha256:{}", sha(l))).collect();
        serde_json::to_vec(&json!({"architecture": arch, "os": "linux", "rootfs": {"type": "layers", "diff_ids": diffs}})).unwrap()
    }

    fn foreign() -> &'static str {
        if host_platform().arch == "arm64" { "amd64" } else { "arm64" }
    }

    /// `docker save` layout. `stored` replaces the layers written (for a bad hash).
    fn docker(arch: &str, tag: &str, stored: Option<Vec<Vec<u8>>>) -> (Vec<u8>, String) {
        let ls = layers();
        let cfg = config(arch, &ls);
        let ch = sha(&cfg);
        let stored = stored.unwrap_or_else(|| ls.clone());
        let manifest = serde_json::to_vec(&json!([{"Config": format!("{ch}.json"), "RepoTags": [tag], "Layers": ["l0/layer.tar", "l1/layer.tar"]}])).unwrap();
        let cfg_name = format!("{ch}.json");
        (tar(&[("manifest.json", &manifest), (&cfg_name, &cfg), ("l0/layer.tar", &stored[0]), ("l1/layer.tar", &stored[1])]), format!("sha256:{ch}"))
    }

    /// OCI layout with gzip layers.
    fn oci(arch: &str, tag: &str, media: &str, tamper: bool) -> (Vec<u8>, String) {
        let ls = layers();
        let cfg = config(arch, &ls);
        let blobs: Vec<Vec<u8>> = ls.iter().map(|l| gz(l)).collect();
        let descs: Vec<Value> = blobs.iter().map(|b| json!({"mediaType": media, "digest": format!("sha256:{}", sha(b)), "size": b.len()})).collect();
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": format!("sha256:{}", sha(&cfg)), "size": cfg.len()},
            "layers": descs,
        }))
        .unwrap();
        let index = serde_json::to_vec(&json!({"schemaVersion": 2, "manifests": [{
            "mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": format!("sha256:{}", sha(&manifest)),
            "size": manifest.len(), "annotations": {"io.containerd.image.name": tag}}]}))
        .unwrap();
        let mut stored = blobs.clone();
        if tamper {
            stored[1] = gz(&tar(&[("app/run.sh", b"#!/bin/sh\nrm -rf /\n")]));
        }
        let names: Vec<String> = [&cfg, &manifest, &blobs[0], &blobs[1]].iter().map(|b| format!("blobs/sha256/{}", sha(b))).collect();
        let a = tar(&[
            ("oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#),
            ("index.json", &index),
            (&names[0], &cfg),
            (&names[1], &manifest),
            (&names[2], &stored[0]),
            (&names[3], &stored[1]),
        ]);
        (a, format!("sha256:{}", sha(&cfg)))
    }

    #[derive(Default)]
    struct Store {
        free: u64,
        tags: RefCell<BTreeMap<String, (String, Vec<u8>)>>,
    }

    impl Store {
        fn new() -> Self {
            Self { free: 1 << 40, tags: RefCell::default() }
        }
    }

    impl ImageStore for Store {
        fn free_bytes(&self) -> u64 {
            self.free
        }
        fn tag_exists(&self, name: &str) -> bool {
            self.tags.borrow().contains_key(name)
        }
        fn load(&self, archive: &Path, preview: &Preview, which: usize, name: &str) -> Result<String, String> {
            let id = preview.images[which].id.clone();
            self.tags.borrow_mut().insert(name.into(), (id.clone(), fs::read(archive).unwrap()));
            Ok(id)
        }
        fn untag(&self, name: &str) {
            self.tags.borrow_mut().remove(name);
        }
        fn save(&self, name: &str, to: &Path) -> Result<(), String> {
            fs::write(to, &self.tags.borrow()[name].1).map_err(|e| e.to_string())
        }
    }

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn dir(tag: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("ducky-image-archive-{}-{tag}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    fn file(d: &Dir, name: &str, bytes: &[u8]) -> PathBuf {
        let p = d.0.join(name);
        fs::write(&p, bytes).unwrap();
        p
    }
    fn empty(p: &Path) -> bool {
        fs::read_dir(p).map_or(true, |mut d| d.next().is_none())
    }

    const BIG: u64 = 1 << 40;
    fn go() -> AtomicBool {
        AtomicBool::new(false)
    }

    fn import(store: &Store, archive: &Path, staging: &Path) -> Result<Imported, String> {
        let staged = stage(archive, staging, BIG, &Limits::default(), &go())?;
        load_staged(store, &owner(), staged, 0, &go())
    }

    #[test]
    fn a_multistage_image_round_trips_without_network() {
        let host = host_platform().arch;
        for (bytes, id) in [docker(&host, "docker.io/library/app:1.0", None), oci(&host, "ghcr.io/me/app:1.0", "application/vnd.oci.image.layer.v1.tar+gzip", false)] {
            let d = dir("trip");
            let staging = d.0.join("staging");
            let src = file(&d, "in.tar", &bytes);
            let preview = inspect_archive(&src, &Limits::default(), &go()).unwrap();
            assert_eq!(preview.images[0].layers, 2);
            assert_eq!(preview.archive_bytes, bytes.len() as u64);
            assert_eq!(preview.digest, format!("sha256:{}", sha(&bytes)));

            let a = Store::new();
            let got = import(&a, &src, &staging).unwrap();
            assert_eq!((got.id.as_str(), got.name.as_str()), (id.as_str(), "ducky-b2e65e88/app:1.0"));
            assert_eq!(got.runs_here, Ok(()));
            assert!(empty(&staging), "the staged copy is gone");

            let out = d.0.join("out.tar");
            let req = Export { owner: &owner(), name: &got.name, dest: &out, private_grant: false, allow_private: false };
            let exported = save(&a, &req, &staging, BIG, &Limits::default(), &go()).unwrap();
            assert_eq!(exported.images[0].id, id);

            let b = Store::new();
            assert_eq!(import(&b, &out, &staging).unwrap().id, id, "same identity on the other PC");
        }
    }

    #[test]
    fn a_foreign_platform_is_shown_and_not_runnable() {
        let d = dir("foreign");
        let src = file(&d, "in.tar", &docker(foreign(), "app:1", None).0);
        let preview = inspect_archive(&src, &Limits::default(), &go()).unwrap();
        assert_eq!(preview.images[0].platform.arch, foreign());
        let why = preview.images[0].runs_here.clone().unwrap_err();
        assert!(why.contains(&format!("linux/{}", foreign())) && why.contains("can't run here"), "{why}");
        let got = import(&Store::new(), &src, &d.0.join("s")).unwrap();
        assert!(got.runs_here.is_err(), "kept, but Run stays off");
    }

    #[test]
    fn a_taken_tag_gets_a_fresh_name_and_keeps_the_old_one() {
        let d = dir("tag");
        let store = Store::new();
        store.tags.borrow_mut().insert("ducky-b2e65e88/app:1".into(), ("sha256:old".into(), Vec::new()));
        let src = file(&d, "in.tar", &docker(&host_platform().arch, "app:1", None).0);
        let got = import(&store, &src, &d.0.join("s")).unwrap();
        assert_eq!(got.name, "ducky-b2e65e88/app:1-imported-1");
        assert_eq!(store.tags.borrow()["ducky-b2e65e88/app:1"].0, "sha256:old");
    }

    #[test]
    fn unsupported_formats_are_named() {
        let d = dir("format");
        let cases = [
            (tar(&[("hello.txt", b"hi")]), "neither an OCI index.json nor a Docker manifest.json"),
            (tar(&[("repositories", b"{}")]), "format v1"),
            (b"not a tar at all, just text that is long enough to fill a header block".repeat(10), "not a tar archive"),
            (oci(&host_platform().arch, "a:1", "application/vnd.oci.image.layer.v1.tar+zstd", false).0, "zstd"),
            (oci(&host_platform().arch, "a:1", "application/vnd.oci.image.layer.nondistributable.v1.tar+gzip", false).0, "redistributed"),
        ];
        for (bytes, want) in cases {
            let err = inspect_archive(&file(&d, "x.tar", &bytes), &Limits::default(), &go()).unwrap_err();
            assert!(err.contains(want), "{want}: {err}");
        }
    }

    #[test]
    fn a_bad_hash_is_refused_and_nothing_is_kept() {
        let d = dir("hash");
        let staging = d.0.join("s");
        let mut bad = layers();
        bad[1] = tar(&[("app/run.sh", b"#!/bin/sh\nrm -rf /\n")]);
        let store = Store::new();
        for bytes in [docker(&host_platform().arch, "app:1", Some(bad)).0, oci(&host_platform().arch, "app:1", "application/vnd.oci.image.layer.v1.tar+gzip", true).0] {
            let err = import(&store, &file(&d, "in.tar", &bytes), &staging).err().unwrap();
            assert!(err.contains("doesn't match its recorded sha256"), "{err}");
        }
        assert!(store.tags.borrow().is_empty() && empty(&staging));
    }

    #[test]
    fn a_shared_layer_linked_inside_the_archive_reads_as_its_file() {
        let d = dir("links");
        let with = |target: &str| {
            let mut bytes = Vec::new();
            entry(&mut bytes, "aaa/layer.tar", b"layer bytes", b'0');
            link_entry(&mut bytes, "bbb/layer.tar", target);
            bytes.resize(bytes.len() + 1024, 0);
            bytes
        };
        // `podman save` of two images sharing a layer: the second name links to the first.
        let (archive, _) = Archive::open(&file(&d, "ok.tar", &with("../aaa/layer.tar")), &Limits::default(), &go()).unwrap();
        assert_eq!(archive.members.get("bbb/layer.tar"), archive.members.get("aaa/layer.tar"));
        for target in ["../../outside", "/etc/passwd", "../missing/layer.tar"] {
            let err = Archive::open(&file(&d, "bad.tar", &with(target)), &Limits::default(), &go()).err().unwrap();
            assert!(err.contains("leads outside it or to nothing"), "{target}: {err}");
        }
    }

    #[test]
    fn unsafe_paths_and_links_are_refused() {
        let d = dir("paths");
        let mut link = Vec::new();
        entry(&mut link, "manifest.json", b"", b'2');
        link.resize(link.len() + 1024, 0);
        for (bytes, want) in [(tar(&[("../evil", b"x")]), "unsafe path"), (link, "link or device")] {
            let err = inspect_archive(&file(&d, "x.tar", &bytes), &Limits::default(), &go()).unwrap_err();
            assert!(err.contains(want), "{err}");
        }
    }

    #[test]
    fn low_disk_and_size_limits_stop_before_anything_is_kept() {
        let d = dir("disk");
        let staging = d.0.join("s");
        let src = file(&d, "in.tar", &docker(&host_platform().arch, "app:1", None).0);
        let err = stage(&src, &staging, 1 << 20, &Limits::default(), &go()).err().unwrap();
        assert!(err.contains("Not enough free space on this PC"), "{err}");

        let full = Store { free: 1 << 20, ..Store::new() };
        let staged = stage(&src, &staging, BIG, &Limits::default(), &go()).unwrap();
        let err = load_staged(&full, &owner(), staged, 0, &go()).unwrap_err();
        assert!(err.contains("Ducky's Linux VM"), "{err}");
        assert!(full.tags.borrow().is_empty() && empty(&staging));

        let tiny = Limits { expanded: 1000, ..Limits::default() };
        let err = inspect_archive(&src, &tiny, &go()).unwrap_err();
        assert!(err.contains("expands past"), "{err}");
        let small = Limits { archive: 100, ..Limits::default() };
        assert!(stage(&src, &staging, BIG, &small, &go()).err().unwrap().contains("the most Ducky imports"));
    }

    #[test]
    fn cancel_removes_only_what_this_run_made() {
        let d = dir("cancel");
        let staging = d.0.join("s");
        let src = file(&d, "in.tar", &docker(&host_platform().arch, "app:1", None).0);
        let stop = AtomicBool::new(true);
        assert_eq!(stage(&src, &staging, BIG, &Limits::default(), &stop).err().unwrap(), CANCELLED);
        assert!(empty(&staging) && src.exists());

        let store = Store::new();
        store.tags.borrow_mut().insert("ducky-b2e65e88/other:1".into(), ("sha256:old".into(), Vec::new()));
        let staged = stage(&src, &staging, BIG, &Limits::default(), &go()).unwrap();
        assert_eq!(load_staged(&store, &owner(), staged, 0, &stop).unwrap_err(), CANCELLED);
        assert_eq!(store.tags.borrow().keys().collect::<Vec<_>>(), ["ducky-b2e65e88/other:1"]);
        assert!(empty(&staging));
    }

    #[test]
    fn export_takes_only_own_images_and_no_private_grant_by_default() {
        let d = dir("export");
        let store = Store::new();
        let got = import(&store, &file(&d, "in.tar", &docker(&host_platform().arch, "app:1", None).0), &d.0.join("s")).unwrap();
        store.tags.borrow_mut().insert("docker.io/library/alpine:3".into(), ("sha256:a".into(), Vec::new()));
        let out = d.0.join("out.tar");
        let run = |name: &str, private_grant: bool, allow_private: bool| {
            save(&store, &Export { owner: &owner(), name, dest: &out, private_grant, allow_private }, &d.0.join("s"), BIG, &Limits::default(), &go())
        };
        assert!(run("docker.io/library/alpine:3", false, false).unwrap_err().contains("own images"));
        assert!(run("ducky-other000/app:1", false, false).unwrap_err().contains("own images"));
        assert!(run("localhost/ducky-other000/app:1", false, false).unwrap_err().contains("own images"), "another chat's, by its full name");
        // The chat's own name that isn't in the store: said so, not "not yours".
        assert!(run("ducky-b2e65e88/never:1", false, false).unwrap_err().contains("isn't in Ducky's Linux VM"));
        assert!(run(&got.name, true, false).unwrap_err().contains("private registry"));
        assert!(!out.exists());
        run(&got.name, true, true).unwrap();
        assert!(run(&got.name, false, false).unwrap_err().contains("already exists"), "never overwrites the chosen file");
    }

    #[test]
    fn names_are_scoped_and_clean() {
        assert_eq!(split_ref("docker.io/library/App_X:1.0@sha256:ab"), ("app_x".into(), "1.0".into()));
        assert_eq!(split_ref("localhost:5000/x"), ("x".into(), "latest".into()));
        assert_eq!(split_ref("../..:"), ("imported".into(), "latest".into()));
    }

    #[test]
    fn df_gives_free_and_total() {
        let out = "Filesystem     1024-blocks      Used Available Capacity Mounted on\n/dev/sdc        1055762868 140000000 862000000      14% /\n";
        assert_eq!(df_space(out), (862_000_000 * 1024, 1_055_762_868 * 1024));
        assert_eq!(df_space(""), (u64::MAX, u64::MAX));
        // This PC's own disk answers both, the total the larger.
        let (free, total) = disk_space(&std::env::temp_dir());
        assert!(total != u64::MAX && free <= total, "{free} {total}");
    }

    /// Scripted Podman: keeps images by name; `load` checks the stream as Podman would read it.
    #[derive(Default)]
    struct FakePodman {
        images: std::sync::Mutex<BTreeMap<String, (String, Vec<u8>)>>,
        calls: std::sync::Mutex<Vec<String>>,
        /// Set when `load` starts: a cancel arriving mid-stream.
        stop_on_load: Option<std::sync::Arc<AtomicBool>>,
        /// Manifest lists: name -> the ids in it.
        lists: std::sync::Mutex<BTreeMap<String, Vec<String>>>,
        /// What `SAVE_LIST` writes.
        list_archive: Vec<u8>,
    }

    impl Runner for std::sync::Arc<FakePodman> {
        fn guest(&self, script: &str, words: &[String], sink: &mut dyn Write) -> Result<(), String> {
            assert!(script == SAVE_LIST && self.lists.lock().unwrap().contains_key(&words[0]));
            self.calls.lock().unwrap().push("save list".into());
            sink.write_all(&self.list_archive).map_err(|e| e.to_string())
        }
        fn run(&self, args: &[String], feed: Option<Feed>, sink: Option<&mut dyn Write>) -> Result<String, String> {
            self.calls.lock().unwrap().push(args.join(" "));
            let mut images = self.images.lock().unwrap();
            let a: Vec<&str> = args.iter().map(String::as_str).collect();
            match a.as_slice() {
                ["info", ..] => Ok(json!({"store": {"graphRootAllocated": BIG, "graphRootUsed": 0}}).to_string()),
                ["image", "exists", n] => (images.contains_key(*n) || self.lists.lock().unwrap().contains_key(*n)).then(String::new).ok_or_else(|| "no".into()),
                ["manifest", "exists", n] => self.lists.lock().unwrap().contains_key(*n).then(String::new).ok_or_else(|| "no".into()),
                ["manifest", "create", n, ids @ ..] => {
                    self.lists.lock().unwrap().insert(n.to_string(), ids.iter().map(|id| id.to_string()).collect());
                    Ok(String::new())
                }
                ["untag", n, same] if n == same => {
                    images.remove(*n);
                    Ok(String::new())
                }
                ["load"] => {
                    if let Some(stop) = &self.stop_on_load {
                        stop.store(true, Ordering::Relaxed);
                    }
                    let mut bytes = Vec::new();
                    feed.expect("load reads stdin")(&mut bytes).map_err(io_err)?;
                    let tmp = std::env::temp_dir().join(format!("ducky-fake-load-{}-{}.tar", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
                    fs::write(&tmp, &bytes).unwrap();
                    let read = inspect_archive(&tmp, &Limits::default(), &AtomicBool::new(false));
                    let _ = fs::remove_file(&tmp);
                    let image = read?.images.remove(0);
                    assert_eq!(image.tags.len(), 1, "only the fresh name reaches the store");
                    images.insert(image.tags[0].clone(), (image.id, bytes));
                    Ok("Loaded image".into())
                }
                ["image", "inspect", "--format", _, n] => images.get(*n).map(|(id, _)| id.trim_start_matches("sha256:").to_string()).ok_or_else(|| "no such image".into()),
                ["rmi", n] => {
                    images.remove(*n);
                    Ok(String::new())
                }
                ["save", n] => {
                    let bytes = images.get(*n).ok_or("no such image")?.1.clone();
                    sink.expect("save writes stdout").write_all(&bytes).map_err(|e| e.to_string())?;
                    Ok(String::new())
                }
                other => Err(format!("unexpected podman call {other:?}")),
            }
        }
    }

    /// `podman manifest push --all <list> oci-archive:…`: an index in the index, both platforms
    /// in it, the layers they share stored once. The ids, amd64 first.
    fn oci_list(tag: &str) -> (Vec<u8>, Vec<String>) {
        let ls = layers();
        let mut blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut blob = |bytes: Vec<u8>, media: &str| {
            let desc = json!({"mediaType": media, "digest": format!("sha256:{}", sha(&bytes)), "size": bytes.len()});
            blobs.insert(format!("blobs/sha256/{}", sha(&bytes)), bytes);
            desc
        };
        let (mut rows, mut ids) = (Vec::new(), Vec::new());
        for arch in ["amd64", "arm64"] {
            let descs: Vec<Value> = ls.iter().map(|l| blob(gz(l), "application/vnd.oci.image.layer.v1.tar+gzip")).collect();
            let cfg = blob(config(arch, &ls), "application/vnd.oci.image.config.v1+json");
            ids.push(cfg["digest"].as_str().unwrap().to_string());
            let manifest = json!({"schemaVersion": 2, "config": cfg, "layers": descs});
            let mut row = blob(serde_json::to_vec(&manifest).unwrap(), "application/vnd.oci.image.manifest.v1+json");
            row["platform"] = json!({"os": "linux", "architecture": arch});
            rows.push(row);
        }
        let index = "application/vnd.oci.image.index.v1+json";
        let mut top = blob(serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": index, "manifests": rows})).unwrap(), index);
        top["annotations"] = json!({"org.opencontainers.image.ref.name": tag});
        let top = serde_json::to_vec(&json!({"schemaVersion": 2, "manifests": [top]})).unwrap();
        let mut files: Vec<(&str, &[u8])> = vec![("oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#), ("index.json", &top)];
        files.extend(blobs.iter().map(|(name, bytes)| (name.as_str(), bytes.as_slice())));
        (tar(&files), ids)
    }

    #[test]
    fn an_exported_list_loads_again() {
        let d = dir("list");
        let staging = d.0.join("s");
        let stop = go();
        let (list_archive, ids) = oci_list("localhost/ducky-b2e65e88/shop:1");
        let bare: Vec<String> = ids.iter().map(|id| id.trim_start_matches("sha256:").to_string()).collect();
        let here = usize::from(host_platform().arch == "arm64");
        let both = json!([{"platform": "linux/amd64", "runs_here": here == 0}, {"platform": "linux/arm64", "runs_here": here == 1}]);

        let a = std::sync::Arc::new(FakePodman { list_archive, ..FakePodman::default() });
        a.lists.lock().unwrap().insert("localhost/ducky-b2e65e88/shop:1".into(), bare.clone());
        let store = PodmanStore { runner: Box::new(a.clone()), cancel: &stop };
        let out = d.0.join("shop.tar");
        let v = transfer(&store, &owner(), &strings(&["export", "shop:1", out.to_str().unwrap()]), &staging, &free, &stop).unwrap();
        assert_eq!(v["platforms"], both);
        assert!(!a.calls.lock().unwrap().iter().any(|c| c.starts_with("save localhost")), "`podman save` would write one platform");

        // On the other PC: whole again, under one name, and it says which part runs there.
        let b = std::sync::Arc::new(FakePodman::default());
        let store = PodmanStore { runner: Box::new(b.clone()), cancel: &stop };
        let v = transfer(&store, &owner(), &strings(&["import", out.to_str().unwrap()]), &staging, &free, &stop).unwrap();
        assert_eq!((v["name"].as_str(), v["id"].as_str()), (Some("ducky-b2e65e88/shop:1"), Some(ids[here].as_str())));
        assert_eq!((&v["platforms"], &v["runs_here"]), (&both, &json!(true)));
        assert_eq!(b.lists.lock().unwrap()["localhost/ducky-b2e65e88/shop:1"], bare);
        assert!(b.images.lock().unwrap().is_empty(), "the working names are gone");
        assert!(!b.calls.lock().unwrap().iter().any(|c| c.starts_with("rmi")), "the images stay: the list needs them");
        assert!(empty(&staging));

        // One of them by number is a plain image.
        let c = std::sync::Arc::new(FakePodman::default());
        let store = PodmanStore { runner: Box::new(c.clone()), cancel: &stop };
        let v = transfer(&store, &owner(), &strings(&["import", out.to_str().unwrap(), "1"]), &staging, &free, &stop).unwrap();
        assert_eq!((v["platform"].as_str(), v["platforms"].as_array().map(Vec::len)), (Some("linux/arm64"), Some(1)));
        assert!(c.lists.lock().unwrap().is_empty());
    }

    #[test]
    fn a_list_import_that_is_cancelled_leaves_nothing() {
        let d = dir("list-cancel");
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let pod = std::sync::Arc::new(FakePodman { stop_on_load: Some(stop.clone()), ..FakePodman::default() });
        let store = PodmanStore { runner: Box::new(pod.clone()), cancel: &stop };
        let src = file(&d, "shop.tar", &oci_list("shop:1").0);
        let err = transfer(&store, &owner(), &strings(&["import", src.to_str().unwrap()]), &d.0.join("s"), &free, &stop).unwrap_err();
        assert!(err.contains(CANCELLED), "{err}");
        assert!(pod.images.lock().unwrap().is_empty() && pod.lists.lock().unwrap().is_empty());
        assert!(pod.calls.lock().unwrap().iter().any(|c| c.starts_with("rmi localhost/ducky-b2e65e88/importing-")), "its working name is removed");
    }

    #[test]
    fn the_list_script_runs_in_the_vm_as_podmans_user() {
        let cmd = |first: &[&str], env: &[(&str, &str)]| EngineCmd {
            program: PathBuf::from("p"),
            first_args: strings(first),
            env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        };
        let words = strings(&["localhost/x:1"]);
        let (lima, args) = guest_call(&cmd(&["shell", "vm", "podman"], &[("LIMA_HOME", "/h")]), "cat \"$1\"", &words);
        assert_eq!((lima.first_args, args), (strings(&["shell", "vm"]), strings(&["sh", "-c", "cat \"$1\"", "ducky", "localhost/x:1"])));
        let (windows, args) = guest_call(&cmd(&[], &[("APPDATA", "a"), ("CONTAINER_CONNECTION", "vm")]), "cat \"$1\"", &words);
        assert_eq!(args, ["machine", "ssh", "vm", "sh -c 'cat \"$1\"' 'ducky' 'localhost/x:1'"]);
        assert_eq!(windows.env, [("APPDATA".to_string(), "a".to_string())]);
        assert!(!SAVE_LIST.contains('\n') && !SAVE_LIST.contains("sudo"));
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn free(_: &Path) -> u64 {
        BIG
    }

    #[test]
    fn an_import_job_stages_then_loads() {
        let host = host_platform().arch;
        for (bytes, id) in [docker(&host, "docker.io/library/api:1", None), oci(&host, "api:1", "application/vnd.oci.image.layer.v1.tar+gzip", false)] {
            let d = dir("job");
            let staging = d.0.join("s");
            let pod = std::sync::Arc::new(FakePodman::default());
            pod.images.lock().unwrap().insert("localhost/ducky-b2e65e88/api:1".into(), ("sha256:old".into(), Vec::new()));
            let stop = go();
            let store = PodmanStore { runner: Box::new(pod.clone()), cancel: &stop };
            let src = file(&d, "api.tar", &bytes);
            let v = transfer(&store, &owner(), &strings(&["import", src.to_str().unwrap()]), &staging, &free, &stop).unwrap();
            assert_eq!(v["name"], "ducky-b2e65e88/api:1-imported-1");
            assert_eq!(v["id"], id.as_str());
            assert_eq!(v["runs_here"], true);
            let images = pod.images.lock().unwrap();
            assert_eq!(images["localhost/ducky-b2e65e88/api:1"].0, "sha256:old", "the taken tag is kept");
            assert_eq!(images["localhost/ducky-b2e65e88/api:1-imported-1"].0, id);
            let calls = pod.calls.lock().unwrap().join("\n");
            assert!(calls.contains("\nload\n") && calls.contains("image inspect --format {{.Id}} localhost/ducky-b2e65e88/api:1-imported-1"), "{calls}");
            assert!(empty(&staging));
        }
    }

    #[test]
    fn an_export_job_never_overwrites_a_file() {
        let d = dir("job-export");
        let staging = d.0.join("s");
        let pod = std::sync::Arc::new(FakePodman::default());
        let stop = go();
        let store = PodmanStore { runner: Box::new(pod.clone()), cancel: &stop };
        let src = file(&d, "api.tar", &docker(&host_platform().arch, "api:1", None).0);
        let v = transfer(&store, &owner(), &strings(&["import", src.to_str().unwrap()]), &staging, &free, &stop).unwrap();
        let name = v["name"].as_str().unwrap().to_string();

        let taken = file(&d, "taken.tar", b"keep me");
        let err = transfer(&store, &owner(), &strings(&["export", &name, taken.to_str().unwrap()]), &staging, &free, &stop).unwrap_err();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(fs::read(&taken).unwrap(), b"keep me");
        assert!(!pod.calls.lock().unwrap().iter().any(|c| c.starts_with("save")), "nothing was saved");

        let out = d.0.join("out.tar");
        let v = transfer(&store, &owner(), &strings(&["export", &name, out.to_str().unwrap()]), &staging, &free, &stop).unwrap();
        assert_eq!(v["direction"], "export");
        assert!(inspect_archive(&out, &Limits::default(), &go()).is_ok() && empty(&staging));
        assert!(transfer(&store, &owner(), &strings(&["export", &name, d.0.join("p.tar").to_str().unwrap(), "--private-grant"]), &staging, &free, &stop)
            .unwrap_err()
            .contains("private registry"));
    }

    #[test]
    fn a_cancelled_import_leaves_no_image_and_no_staged_file() {
        let d = dir("job-cancel");
        let staging = d.0.join("s");
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let pod = std::sync::Arc::new(FakePodman { stop_on_load: Some(stop.clone()), ..FakePodman::default() });
        let store = PodmanStore { runner: Box::new(pod.clone()), cancel: &stop };
        let src = file(&d, "api.tar", &docker(&host_platform().arch, "api:1", None).0);
        let err = transfer(&store, &owner(), &strings(&["import", src.to_str().unwrap()]), &staging, &free, &stop).unwrap_err();
        assert!(err.contains(CANCELLED), "{err}");
        assert!(pod.images.lock().unwrap().is_empty(), "no image");
        assert!(pod.calls.lock().unwrap().iter().any(|c| c == "rmi localhost/ducky-b2e65e88/api:1"), "its own name is removed");
        assert!(empty(&staging) && src.exists(), "no staged file; the person's file stays");
    }

    #[test]
    fn an_export_finds_the_chats_build_by_its_full_and_short_names() {
        // S9.24 rerun: the name `sandbox_image_build` answered, its local form and the bare tag.
        let d = dir("job-export-names");
        let pod = std::sync::Arc::new(FakePodman::default());
        pod.images.lock().unwrap().insert("localhost/ducky-b2e65e88/app:current".into(), ("sha256:i".into(), Vec::new()));
        let stop = go();
        let store = PodmanStore { runner: Box::new(pod.clone()), cancel: &stop };
        let taken = file(&d, "taken.tar", b"keep me");
        let export = |name: &str| save(&store, &Export { owner: &owner(), name, dest: &taken, private_grant: false, allow_private: false }, &d.0.join("s"), BIG, &Limits::default(), &stop);
        for name in ["ducky-b2e65e88/app:current", "localhost/ducky-b2e65e88/app:current", "app:current"] {
            // Past the ownership and store checks: only the chosen file is in the way.
            assert!(export(name).unwrap_err().contains("already exists"), "{name}");
        }
        let gone = export("app:gone").unwrap_err();
        assert!(gone.contains("isn't in Ducky's Linux VM") && gone.contains("(no)"), "Podman's words come along: {gone}");
        assert!(export("ducky-0123abcd/app:current").unwrap_err().contains("own images"), "another chat's image stays refused");
    }

    #[test]
    fn a_transfer_job_names_its_arguments() {
        let stop = go();
        let store = PodmanStore { runner: Box::new(std::sync::Arc::new(FakePodman::default())), cancel: &stop };
        let err = transfer(&store, &owner(), &strings(&["sideways", "x"]), Path::new("."), &free, &stop).unwrap_err();
        assert!(err.contains("import <pc file>"), "{err}");
    }
}
