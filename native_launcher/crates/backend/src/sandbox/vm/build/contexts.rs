//! Labels, named folders, several tags and the smaller options of a build.
//!
//! [`resolve`] first turns what the caller wrote into what the builder gets: a named folder is
//! checked against the chat's sandbox, a `service:<name>` becomes that service's image.
//! [`args`] refuses a context that didn't go through it.
//!
//! Two options are no arguments. More tags: the build lands under a staging name, so
//! [`tag_all`] sets them once the image is verified. `pull`: the builder never fetches a base
//! itself (`--pull=never`), the registry port does, with the project's grants.

#![allow(clippy::disallowed_methods)] // sync code; async callers wrap it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::Options;
use crate::sandbox::vm::{Engine, OwnerKey};
use crate::sandbox::{builds, paths};

/// The build's own tag counts as one of them.
pub const MAX_TAGS: usize = 5;
const MAX_ENTRIES: usize = 50;
const MAX_VALUE: usize = 4096;
/// Bytes a build may ask for as `/dev/shm`.
const MAX_SHM: u64 = 8 << 30;
/// Label prefixes that belong to Ducky, Podman and Docker.
const RESERVED: [&str; 7] = ["ducky.", "io.podman.", "io.buildah.", "io.containers.", "com.docker.", "io.docker.", "org.dockerproject."];
const ULIMITS: [&str; 15] =
    ["core", "cpu", "data", "fsize", "locks", "memlock", "msgqueue", "nice", "nofile", "nproc", "rss", "rtprio", "rttime", "sigpending", "stack"];

/// A checked folder, as the build's client sees it.
const FOLDER: &str = "folder://";
/// An image in the engine's own store.
const IMAGE: &str = "container-image://";

fn fixed(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a fixed pattern")
}

static KEY: LazyLock<Regex> = LazyLock::new(|| fixed(r"^[A-Za-z0-9][A-Za-z0-9._/-]{0,127}$"));
static CONTEXT_NAME: LazyLock<Regex> = LazyLock::new(|| fixed(r"^[A-Za-z0-9][A-Za-z0-9._/:@-]{0,254}$"));
static IMAGE_NAME: LazyLock<Regex> = LazyLock::new(|| fixed(r"^[a-z0-9][a-zA-Z0-9._/:@-]{0,254}$"));
static HOST: LazyLock<Regex> = LazyLock::new(|| fixed(r"^[A-Za-z0-9](?:[A-Za-z0-9.-]{0,251}[A-Za-z0-9])?$"));
static SIZE: LazyLock<Regex> = LazyLock::new(|| fixed(r"^(?i)(\d{1,12})([bkmg]?)b?$"));
static STAGE_LINE: LazyLock<Regex> = LazyLock::new(|| fixed(r"^\[(\d+)/\d+\]\s"));

// ---------------------------------------------------------------- the arguments

/// The arguments for `podman build`; none when nothing of this group is set.
pub fn args(options: &Options) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    check_tags(options, None)?;
    for (key, value) in checked_pairs(&options.build_args, "build argument")? {
        out.push(format!("--build-arg={key}={value}"));
    }
    for (key, value) in checked_pairs(&options.labels, "label")? {
        let lower = key.to_lowercase();
        if let Some(prefix) = RESERVED.iter().find(|prefix| lower.starts_with(**prefix)) {
            return Err(format!("The label '{key}' can't be set: '{prefix}' belongs to Ducky or the engine. Use a prefix of your own."));
        }
        out.extend(["--label".to_string(), format!("{key}={value}")]);
    }
    if options.contexts.len() > MAX_ENTRIES {
        return Err(format!("At most {MAX_ENTRIES} named contexts."));
    }
    for (name, value) in &options.contexts {
        check_context_name(name)?;
        let value = match value.strip_prefix(FOLDER) {
            Some(folder) => folder,
            None if value.starts_with(IMAGE) => value,
            None => return Err(format!("The context '{name}' was not checked yet; nothing was built.")),
        };
        out.extend(["--build-context".to_string(), format!("{name}={value}")]);
    }
    // `manifest:` is Docker's word for the image itself; the others need a kind of index Podman doesn't write.
    let mut annotations = BTreeMap::new();
    for (key, value) in &options.annotations {
        if let Some((level, _)) = key.split_once(':').filter(|(level, _)| *level != "manifest") {
            return Err(format!("The annotation '{key}' can't be set: Ducky's builds annotate the image, not its '{level}'. Leave out '{level}:'."));
        }
        annotations.insert(key.strip_prefix("manifest:").unwrap_or(key).to_string(), value.clone());
    }
    for (key, value) in checked_pairs(&annotations, "annotation")? {
        out.extend(["--annotation".to_string(), format!("{key}={value}")]);
    }
    for entry in &options.add_host {
        out.push(format!("--add-host={}", host_entry(entry)?));
    }
    if let Some(size) = given(&options.shm_size) {
        out.push(format!("--shm-size={}", shm_bytes(size)?));
    }
    for limit in &options.ulimits {
        out.push(format!("--ulimit={}", ulimit(limit)?));
    }
    match given(&options.network) {
        None => {}
        Some("none") => out.push("--network=none".into()),
        Some("host") => return Err("A build can't use this PC's own network ('host'). Leave the network out, or use 'none'.".into()),
        Some(other) => return Err(format!("A build can't join the network '{other}'. Leave the network out, or use 'none'.")),
    }
    if let Some(at) = options.source_date_epoch {
        out.extend(["--build-arg".to_string(), format!("SOURCE_DATE_EPOCH={at}"), format!("--source-date-epoch={at}")]);
    }
    Ok(out)
}

fn given(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|value| !value.is_empty())
}

fn checked_pairs<'a>(pairs: &'a BTreeMap<String, String>, what: &str) -> Result<Vec<(&'a String, &'a String)>, String> {
    if pairs.len() > MAX_ENTRIES {
        return Err(format!("At most {MAX_ENTRIES} {what}s."));
    }
    for (key, value) in pairs {
        if !KEY.is_match(key) {
            return Err(format!("'{key}' is not a name for {what}s: letters, digits, '.', '_', '/' and '-'."));
        }
        if value.len() > MAX_VALUE || value.chars().any(char::is_control) {
            return Err(format!("The {what} '{key}' must be one line of at most {MAX_VALUE} characters."));
        }
    }
    Ok(pairs.iter().collect())
}

fn check_context_name(name: &str) -> Result<(), String> {
    if CONTEXT_NAME.is_match(name) {
        Ok(())
    } else {
        Err(format!("'{name}' is not a name for a context: letters, digits, '.', '_', '/', ':' and '-'."))
    }
}

/// `name:address` or `name=address`, as `name:address`.
fn host_entry(entry: &str) -> Result<String, String> {
    let entry = entry.trim();
    let cut = entry.find([':', '=']).ok_or_else(|| format!("'{entry}' is not name:address."))?;
    let (name, address) = (&entry[..cut], entry[cut + 1..].trim_matches(['[', ']']));
    if !HOST.is_match(name) {
        return Err(format!("'{name}' is not a host name."));
    }
    // Names Ducky gives a build so a cancel finds its steps (`marker`).
    if name.to_lowercase().starts_with("ducky-") {
        return Err(format!("The host name '{name}' is reserved: 'ducky-' belongs to Ducky."));
    }
    if address == "host-gateway" {
        return Err("A build can't reach this PC, so 'host-gateway' is not available.".into());
    }
    let address: IpAddr = address.parse().map_err(|_| format!("'{address}' is not an address for {name}."))?;
    Ok(format!("{name}:{address}"))
}

fn shm_bytes(size: &str) -> Result<u64, String> {
    let found = SIZE.captures(size).ok_or_else(|| format!("'{size}' is not a size. Example: 256m."))?;
    let unit = match found[2].to_lowercase().as_str() {
        "k" => 1u64 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        _ => 1,
    };
    let bytes = found[1].parse::<u64>().ok().and_then(|n| n.checked_mul(unit)).unwrap_or(u64::MAX);
    if bytes == 0 || bytes > MAX_SHM {
        return Err(format!("The shared memory must be above 0 and at most {} GB.", MAX_SHM >> 30));
    }
    Ok(bytes)
}

/// `nofile=1024` or `nofile=1024:2048`.
fn ulimit(limit: &str) -> Result<String, String> {
    let wrong = || format!("'{limit}' is not a limit. Example: nofile=1024:2048.");
    let (name, values) = limit.trim().split_once('=').ok_or_else(wrong)?;
    if !ULIMITS.contains(&name) {
        return Err(format!("'{name}' is not a limit. Known: {}.", ULIMITS.join(", ")));
    }
    let (soft, hard) = values.split_once(':').unwrap_or((values, values));
    let (soft, hard): (i64, i64) = (soft.parse().map_err(|_| wrong())?, hard.parse().map_err(|_| wrong())?);
    // -1 = no limit.
    if soft < -1 || hard < -1 || (hard != -1 && (soft == -1 || soft > hard)) {
        return Err(wrong());
    }
    Ok(format!("{name}={soft}:{hard}"))
}

// ---------------------------------------------------------------- named contexts

/// What a named context is checked against.
pub struct Place<'a> {
    pub sandbox: &'a Path,
    pub conv_id: &'a str,
    /// A path as the build's client sees it.
    pub to_box: &'a dyn Fn(&Path) -> Option<String>,
    /// A Compose service's image, once it is built ([`service_order`]).
    pub service: &'a dyn Fn(&str) -> Option<String>,
}

/// The options with every named context checked and in the builder's form. Runs nothing.
pub fn resolve(options: &Options, place: &Place) -> Result<Options, String> {
    let mut out = options.clone();
    for (name, value) in &mut out.contexts {
        check_context_name(name)?;
        *value = context(name, value.trim(), place)?;
    }
    Ok(out)
}

fn context(name: &str, value: &str, place: &Place) -> Result<String, String> {
    if let Some(service) = value.strip_prefix("service:") {
        let image = (place.service)(service).ok_or_else(|| format!("The context '{name}' uses the service '{service}', and there is no built image of it."))?;
        return Ok(format!("{IMAGE}{image}"));
    }
    if let Some(image) = ["docker-image://", IMAGE].iter().find_map(|prefix| value.strip_prefix(prefix)) {
        return image_context(name, image);
    }
    let lower = value.to_lowercase();
    if lower.contains("://") || lower.starts_with("git@") || lower.ends_with(".git") {
        return Err(format!("The context '{name}' is an address: clone it first (sandbox_clone), then name its folder."));
    }
    let path = Path::new(value);
    let path = if path.is_absolute() { path.to_path_buf() } else { place.sandbox.join(path) };
    let inside = paths::is_sandbox_path(&path, place.conv_id);
    if inside && path.is_dir() {
        // The builder reads it outside the walls, as it does the build's own folder.
        builds::links_stay_inside(&path, place.conv_id)?;
        let seen = (place.to_box)(&path).ok_or_else(|| format!("Ducky's Linux VM can't see '{value}'."))?;
        return Ok(format!("{FOLDER}{seen}"));
    }
    let like_a_path = value.is_empty() || value.contains('\\') || value.starts_with(['.', '/', '~']) || value.split('/').any(|part| part == "..") || Path::new(value).is_absolute();
    if !inside {
        return Err(format!("The context '{name}' ('{value}') is outside this chat's sandbox."));
    }
    if like_a_path || path.exists() {
        return Err(format!("The context '{name}' ('{value}') is not a folder in this sandbox."));
    }
    image_context(name, value)
}

fn image_context(name: &str, image: &str) -> Result<String, String> {
    if IMAGE_NAME.is_match(image) {
        Ok(format!("{IMAGE}{image}"))
    } else {
        Err(format!("The context '{name}' ('{image}') is neither a folder in this sandbox nor an image."))
    }
}

/// A checked context's value for `image`, which is in the engine's store.
pub fn stored(image: &str) -> String {
    format!("{IMAGE}{image}")
}

/// The images resolved contexts name: permitted and fetched like a `FROM` base before the build.
pub fn images(resolved: &Options) -> Vec<String> {
    let found: BTreeSet<&str> = resolved.contexts.values().filter_map(|value| value.strip_prefix(IMAGE)).collect();
    found.into_iter().map(String::from).collect()
}

/// The services this build's contexts build on (`service:<name>`).
pub fn services(options: &Options) -> Vec<String> {
    let found: BTreeSet<&str> = options.contexts.values().filter_map(|value| value.trim().strip_prefix("service:")).collect();
    found.into_iter().map(String::from).collect()
}

/// The order a Compose file's services are built in: each after the ones it builds on.
/// `needs` holds every service with a build and its [`services`].
pub fn service_order(needs: &BTreeMap<String, Vec<String>>) -> Result<Vec<String>, String> {
    fn visit(service: &str, needs: &BTreeMap<String, Vec<String>>, way: &mut Vec<String>, done: &mut Vec<String>) -> Result<(), String> {
        if done.iter().any(|name| name == service) {
            return Ok(());
        }
        if let Some(start) = way.iter().position(|name| name == service) {
            let circle = way[start..].iter().map(|name| format!("'{name}'")).collect::<Vec<_>>();
            return Err(match circle.as_slice() {
                [one] => format!("The service {one} builds on itself."),
                all => format!("The services {} build on each other; none can be built first.", all.join(" and ")),
            });
        }
        way.push(service.to_string());
        for base in &needs[service] {
            if !needs.contains_key(base) {
                return Err(format!("The service '{service}' builds on '{base}', and the file has no service '{base}' with a build."));
            }
            visit(base, needs, way, done)?;
        }
        way.pop();
        done.push(service.to_string());
        Ok(())
    }
    let mut done = Vec::with_capacity(needs.len());
    for service in needs.keys() {
        visit(service, needs, &mut Vec::new(), &mut done)?;
    }
    Ok(done)
}

// ---------------------------------------------------------------- tags

/// The tags beside the build's own, each once.
fn check_tags<'a>(options: &'a Options, own: Option<&str>) -> Result<Vec<&'a str>, String> {
    let mut tags: Vec<&str> = Vec::new();
    for tag in options.tags.iter().map(|tag| tag.trim()) {
        if !super::tag_ok(tag) {
            return Err(format!("'{tag}' is not an image tag: lowercase letters, digits, '.', '_' and '-', then an optional ':version'."));
        }
        if Some(tag) != own && !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    // Without the own tag at hand, one of them may be it.
    if tags.len() > if own.is_some() { MAX_TAGS - 1 } else { MAX_TAGS } {
        return Err(format!("An image gets at most {MAX_TAGS} tags in one build."));
    }
    Ok(tags)
}

/// After the image was verified and `own` points at it: the build's other tags, all on the
/// same image. Answers the full names. A tag that moves leaves its old image without a name.
pub fn tag_all(engine: &dyn Engine, owner: &OwnerKey, options: &Options, own: &str) -> Result<Vec<String>, String> {
    let image = super::image_name(owner, own);
    let mut names = Vec::new();
    for tag in check_tags(options, Some(own))? {
        let name = super::image_name(owner, tag);
        super::quick(engine, owner, &["tag", &image, &name]).map_err(|error| format!("The image was built as {image}, but couldn't get the tag {tag}: {error}"))?;
        names.push(name);
    }
    Ok(names)
}

// ---------------------------------------------------------------- several stages at once

/// Stages in a Dockerfile.
pub fn stage_count(dockerfile: &str) -> usize {
    dockerfile.lines().filter(|line| line.split_whitespace().next().is_some_and(|word| word.eq_ignore_ascii_case("FROM"))).count()
}

/// `--jobs` for a Dockerfile with several stages: never more than the stages, nor than the
/// processors the build may use (`cpus`).
pub fn jobs(dockerfile: &str, cpus: f64) -> Vec<String> {
    let most = stage_count(dockerfile).min(cpus.max(0.0) as usize);
    if most > 1 {
        vec![format!("--jobs={most}")]
    } else {
        Vec::new()
    }
}

/// With `--jobs` the stages' lines come mixed (`[2/3] STEP 4/7`, then `[1/3] STEP 2/5`): the
/// same lines, stage by stage, for `parse_stages`. A line without a stage goes with the stage
/// that spoke last; the build's final errors stay at the end.
pub fn sort_stage_lines(output: &str) -> String {
    let (mut head, mut last) = (Vec::new(), Vec::new());
    let mut stages: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
    let mut current = None;
    for line in output.lines() {
        if line.starts_with("Error: ") {
            last.push(line);
            continue;
        }
        if let Some(stage) = STAGE_LINE.captures(line).and_then(|found| found[1].parse().ok()) {
            current = Some(stage);
        }
        match current {
            Some(stage) => stages.entry(stage).or_default().push(line),
            None => head.push(line),
        }
    }
    let mut out = String::with_capacity(output.len() + 1);
    for line in head.into_iter().chain(stages.into_values().flatten()).chain(last) {
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod build_arg_tests {
    use super::*;

    #[test]
    fn a_build_argument_is_one_word_of_its_own() {
        let with = |name: &str, value: &str| args(&Options { build_args: BTreeMap::from([(name.to_string(), value.to_string())]), ..Default::default() });
        assert_eq!(with("MODE", "a b --privileged").unwrap(), ["--build-arg=MODE=a b --privileged"]);
        assert!(with("A B", "x").is_err() && with("MODE", "one\ntwo").is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake::Podman;
    use super::*;
    use std::path::PathBuf;

    fn pairs(list: &[(&str, &str)]) -> BTreeMap<String, String> {
        list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn with_context(value: &str) -> Options {
        Options { contexts: pairs(&[("shared", value)]), ..Default::default() }
    }

    /// A sandbox under the real root, removed on drop.
    struct Sbx(String);

    impl Sbx {
        fn new() -> Self {
            let sbx = Self(format!("b2e65e88-contexts-{}", crate::api::uuid4()));
            std::fs::create_dir_all(sbx.root().join("work").join("shared")).unwrap();
            sbx
        }
        fn root(&self) -> PathBuf {
            paths::root().join(&self.0)
        }
        fn resolve(&self, value: &str) -> Result<Options, String> {
            let to_box = |_: &Path| Some("/seen/shared".to_string());
            let service = |name: &str| (name == "base").then(|| "localhost/ducky-b2e65e88/base".to_string());
            resolve(&with_context(value), &Place { sandbox: &self.root(), conv_id: &self.0, to_box: &to_box, service: &service })
        }
    }

    impl Drop for Sbx {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.root());
        }
    }

    #[test]
    fn nothing_set_gives_no_argument() {
        assert_eq!(args(&Options::default()), Ok(Vec::new()));
    }

    #[test]
    fn a_context_outside_the_sandbox_is_refused() {
        let (sbx, other) = (Sbx::new(), Sbx::new());
        let elsewhere = other.root().join("work").to_string_lossy().into_owned();
        for value in ["../../elsewhere", elsewhere.as_str(), std::env::temp_dir().to_str().unwrap()] {
            assert!(sbx.resolve(value).unwrap_err().contains("outside this chat's sandbox"), "{value}");
        }
        for address in ["https://github.com/me/app.git", "git@github.com:me/app", "ssh://host/app"] {
            assert!(sbx.resolve(address).unwrap_err().contains("clone it first"), "{address}");
        }
        assert!(sbx.resolve("./missing").unwrap_err().contains("not a folder"));
        assert!(args(&with_context("work/shared")).is_err(), "never built unchecked");

        let folder = sbx.resolve("work/shared").unwrap();
        assert_eq!(args(&folder).unwrap(), ["--build-context", "shared=/seen/shared"]);
        assert!(images(&folder).is_empty());
        let image = sbx.resolve("alpine:3.20").unwrap();
        assert_eq!(args(&image).unwrap(), ["--build-context", "shared=container-image://alpine:3.20"]);
        assert_eq!(images(&image), ["alpine:3.20"], "permitted and fetched like a base");
    }

    #[test]
    fn a_service_base_is_built_first() {
        let needs: BTreeMap<String, Vec<String>> = [("api", vec!["base"]), ("base", vec![]), ("aaa", vec!["api"])].map(|(name, on)| (name.to_string(), on.into_iter().map(String::from).collect())).into();
        assert_eq!(service_order(&needs).unwrap(), ["base", "api", "aaa"]);
        assert_eq!(services(&with_context("service:base")), ["base"]);

        let sbx = Sbx::new();
        assert_eq!(args(&sbx.resolve("service:base").unwrap()).unwrap()[1], "shared=container-image://localhost/ducky-b2e65e88/base");
        assert!(sbx.resolve("service:gone").unwrap_err().contains("no built image"));
    }

    #[test]
    fn a_circle_is_refused() {
        let needs = |list: &[(&str, &str)]| -> BTreeMap<String, Vec<String>> { list.iter().map(|(name, on)| (name.to_string(), vec![on.to_string()])).collect() };
        let why = service_order(&needs(&[("web", "api"), ("api", "web")])).unwrap_err();
        assert!(why.contains("'web'") && why.contains("'api'"), "{why}");
        assert!(service_order(&needs(&[("web", "web")])).unwrap_err().contains("builds on itself"));
        assert!(service_order(&needs(&[("web", "gone")])).unwrap_err().contains("no service 'gone'"));
    }

    #[test]
    fn five_tags_one_image() {
        let owner = OwnerKey::new("b2e65e88-x", "b2e65e88-x");
        let podman = Podman::default();
        podman.0.lock().unwrap().tags.insert("ducky-b2e65e88/app".into(), "sha-1".into());
        let mut options = Options { tags: ["app:1", "app:1.2", "app:1.2.3", "app:stable", "app"].map(String::from).into(), ..Default::default() };
        let names = tag_all(&podman, &owner, &options, "app").unwrap();
        assert_eq!(names, ["ducky-b2e65e88/app:1", "ducky-b2e65e88/app:1.2", "ducky-b2e65e88/app:1.2.3", "ducky-b2e65e88/app:stable"]);
        assert!(names.iter().all(|name| podman.id(name).as_deref() == Some("sha-1")));
        options.tags.push("app:sixth".into());
        assert!(tag_all(&podman, &owner, &options, "app").unwrap_err().contains("at most 5"));
        assert!(args(&Options { tags: vec!["Bad Tag".into()], ..Default::default() }).is_err());
    }

    #[test]
    fn reserved_labels_are_refused() {
        for key in ["ducky.token", "Ducky.Token", "io.podman.x", "com.docker.compose.project", "io.buildah.version"] {
            assert!(args(&Options { labels: pairs(&[(key, "x")]), ..Default::default() }).unwrap_err().contains("belongs to"), "{key}");
        }
        let own = Options { labels: pairs(&[("org.opencontainers.image.title", "My app")]), ..Default::default() };
        assert_eq!(args(&own).unwrap(), ["--label", "org.opencontainers.image.title=My app"]);
        assert!(args(&Options { labels: pairs(&[("a", "x\n--privileged")]), ..Default::default() }).is_err());

        let annotate = |key: &str| args(&Options { annotations: pairs(&[(key, "x")]), ..Default::default() });
        assert!(annotate("index:title").unwrap_err().contains("'index'"));
        assert_eq!(annotate("manifest:title").unwrap(), ["--annotation", "title=x"]);
    }

    #[test]
    fn mixed_stage_lines_are_sorted() {
        let mixed = "[1/2] STEP 1/2: FROM rust AS build\n[2/2] STEP 1/2: FROM alpine\n[1/2] STEP 2/2: RUN cargo build\nCompiling\n--> 1a2b3c4d\n[2/2] STEP 2/2: COPY --from=build /a /a\n--> 2b3c4d5e\nError: x\n";
        let stages = super::super::parse_stages(&sort_stage_lines(mixed));
        assert_eq!(stages.iter().map(|s| (s.name.as_str(), s.steps.len())).collect::<Vec<_>>(), [("build", 2), ("alpine", 2)]);
        assert!(stages[0].log.contains("Compiling"));
        assert!(stages[1].log.contains("Error: x"));
        let plain = "Trying to pull x\nSTEP 1/1: FROM alpine\n--> 1a2b3c4d\n";
        assert_eq!(sort_stage_lines(plain), plain, "one stage stays as it is");

        let file = "FROM a AS x\nRUN y\nfrom b\nFROM c\n";
        assert_eq!(jobs(file, 2.5), ["--jobs=2"]);
        assert_eq!(jobs(file, 16.0), ["--jobs=3"]);
        assert!(jobs(file, 1.0).is_empty() && jobs("FROM a\n", 8.0).is_empty());
    }

    #[test]
    fn host_network_is_refused() {
        let network = |name: &str| args(&Options { network: Some(name.into()), ..Default::default() });
        assert!(network("host").unwrap_err().contains("own network"));
        assert!(network("container:db").is_err() && network("ns:/proc/1/ns/net").is_err());
        assert_eq!(network("none").unwrap(), ["--network=none"]);
    }

    #[test]
    fn the_smaller_options_are_checked() {
        let options = Options {
            add_host: vec!["db:10.0.0.5".into(), "six=[::1]".into()],
            shm_size: Some("256m".into()),
            ulimits: vec!["nofile=1024:2048".into(), "core=-1".into()],
            source_date_epoch: Some(1_700_000_000),
            ..Default::default()
        };
        assert_eq!(
            args(&options).unwrap(),
            ["--add-host=db:10.0.0.5", "--add-host=six:::1", "--shm-size=268435456", "--ulimit=nofile=1024:2048", "--ulimit=core=-1:-1", "--build-arg", "SOURCE_DATE_EPOCH=1700000000", "--source-date-epoch=1700000000"]
        );
        for bad in ["db", "db:host-gateway", "ducky-build-x-1:1.2.3.4", "a b:1.2.3.4", "db:nowhere"] {
            assert!(args(&Options { add_host: vec![bad.into()], ..Default::default() }).is_err(), "{bad}");
        }
        for bad in ["0", "9g", "lots", "-1m"] {
            assert!(args(&Options { shm_size: Some(bad.into()), ..Default::default() }).is_err(), "{bad}");
        }
        for bad in ["nofile", "nofile=9:1", "files=1", "nofile=x"] {
            assert!(args(&Options { ulimits: vec![bad.into()], ..Default::default() }).is_err(), "{bad}");
        }
    }
}
