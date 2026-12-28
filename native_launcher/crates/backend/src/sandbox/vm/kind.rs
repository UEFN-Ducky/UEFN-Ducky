//! The real cluster's tools (S7.9 step 1): kind, kubectl and helm, pinned per OS and CPU
//! (S1.5; the SHA-256s are the publishers' own, read 2026-12-13) and downloaded into
//! `tools_root()/k8s` on first cluster use, never before. kind has no Windows-on-Arm build.

use std::path::{Path, PathBuf};

use super::super::net_rules::BuildNetwork;
use super::super::runtimes::{self, Arch, Kind, Manifest, Os, Selection, Target};
use super::super::{fetch, paths};

pub const KIND_VERSION: &str = "0.33.0";
pub const KUBECTL_VERSION: &str = "1.37.4";
pub const HELM_VERSION: &str = "4.3.3";
/// The node image kind starts (943 MB, S1.5).
#[cfg(test)] // a start takes its image from `cluster_options::VERSIONS`; its default is this one
pub const NODE_IMAGE: &str = "kindest/node:v1.37.0";
/// The three tools, in the order [`ensure_tools`] sets them up.
pub const NAMES: [&str; 3] = ["kind", "kubectl", "helm"];

const MAX_BYTES: u64 = 300 * 1024 * 1024;

macro_rules! kind_row {
    ($os:expr, $arch:expr, $asset:literal, $sha:literal, $check:literal) => {
        Manifest {
            name: "kind",
            version: KIND_VERSION,
            os: $os,
            arch: $arch,
            kind: Kind::File,
            url: concat!("https://github.com/kubernetes-sigs/kind/releases/download/v0.33.0/", $asset),
            sha256: $sha,
            folder: "kind-0.33.0",
            strip: "",
            check: $check,
        }
    };
}

macro_rules! kubectl_row {
    ($os:expr, $arch:expr, $path:literal, $sha:literal, $check:literal) => {
        Manifest {
            name: "kubectl",
            version: KUBECTL_VERSION,
            os: $os,
            arch: $arch,
            kind: Kind::File,
            url: concat!("https://dl.k8s.io/release/v1.37.4/bin/", $path),
            sha256: $sha,
            folder: "kubectl-1.37.4",
            strip: "",
            check: $check,
        }
    };
}

macro_rules! helm_row {
    ($os:expr, $arch:expr, $kind:expr, $asset:literal, $strip:literal, $sha:literal, $check:literal) => {
        Manifest {
            name: "helm",
            version: HELM_VERSION,
            os: $os,
            arch: $arch,
            kind: $kind,
            url: concat!("https://get.helm.sh/", $asset),
            sha256: $sha,
            folder: "helm-4.3.3",
            strip: $strip,
            check: $check,
        }
    };
}

pub const TOOLS: [Manifest; 17] = [
    kind_row!(Os::Windows, Arch::X64, "kind-windows-amd64", "4b22adaa135368c5a465d56bbd8e520cbea87272a06ca00b6078e7b81515c9fc", "kind.exe"),
    kind_row!(Os::Macos, Arch::X64, "kind-darwin-amd64", "5a99f26f57246dc9319dd294803313197a0f34d33c525b3ea8b655db5916ece0", "kind"),
    kind_row!(Os::Macos, Arch::Arm64, "kind-darwin-arm64", "0c8c7dbe5e23594a198b786c4bc13dacc101fa6196b0cb0b23a1ca44e61f4b4f", "kind"),
    kind_row!(Os::Linux, Arch::X64, "kind-linux-amd64", "aee6151561422756b764a4ae28e7f44cda5af5a9eead3cc9985112b1de8d8e0d", "kind"),
    kind_row!(Os::Linux, Arch::Arm64, "kind-linux-arm64", "20022bee6cfcd5086cb7234d218e3454e6090022f2a8f55d1fa7fcf42c3867a2", "kind"),
    kubectl_row!(Os::Windows, Arch::X64, "windows/amd64/kubectl.exe", "f167b827e2592ab050128d6d73c6d369fad6e6092b89c27ef1c48b923688acee", "kubectl.exe"),
    kubectl_row!(Os::Windows, Arch::Arm64, "windows/arm64/kubectl.exe", "70169e0334a33371bd9581b30ccbc74fb74c862154c8695a3db13256c1608d17", "kubectl.exe"),
    kubectl_row!(Os::Macos, Arch::X64, "darwin/amd64/kubectl", "c05ca5243893c412800aae8f5fbec76408775bc4df5bff20c0d174cc8a51f410", "kubectl"),
    kubectl_row!(Os::Macos, Arch::Arm64, "darwin/arm64/kubectl", "8d1fa50cc2f7d4bce004a0fd91c3e4d25cb4f8af4ba72c0ca2f6087c594b4e70", "kubectl"),
    kubectl_row!(Os::Linux, Arch::X64, "linux/amd64/kubectl", "dbb78632a3ce9f64c5dbe98bf4200d3063ef67f806745cdf95caf0e1497f4ca8", "kubectl"),
    kubectl_row!(Os::Linux, Arch::Arm64, "linux/arm64/kubectl", "266da77a984d697e61062c7e37ddfee81b95804913ea7e564a9188a04784d871", "kubectl"),
    helm_row!(Os::Windows, Arch::X64, Kind::Zip, "helm-v4.3.3-windows-amd64.zip", "windows-amd64", "ba71dfd72058f833fdbda342c8679afe934e5685b453c8adb5eea32ed56b8d18", "helm.exe"),
    helm_row!(Os::Windows, Arch::Arm64, Kind::Zip, "helm-v4.3.3-windows-arm64.zip", "windows-arm64", "1ceedde39647d3ea2a06d1d2af3ef0e9133834400948339243c0032fb6b0a074", "helm.exe"),
    helm_row!(Os::Macos, Arch::X64, Kind::Tar, "helm-v4.3.3-darwin-amd64.tar.gz", "darwin-amd64", "5507653dc84c6df03802241446486777b421737ea15cf16f5bc59db8b31244fe", "helm"),
    helm_row!(Os::Macos, Arch::Arm64, Kind::Tar, "helm-v4.3.3-darwin-arm64.tar.gz", "darwin-arm64", "f9159afca8952e25e7fd4f9b74b07cb402b11a6c38c5366f930cfd2ef27f5462", "helm"),
    helm_row!(Os::Linux, Arch::X64, Kind::Tar, "helm-v4.3.3-linux-amd64.tar.gz", "linux-amd64", "6cdf79e68da335e67f615c89c9ff090ff4733dbfef5ee8fd5f93ffbdd7460656", "helm"),
    helm_row!(Os::Linux, Arch::Arm64, Kind::Tar, "helm-v4.3.3-linux-arm64.tar.gz", "linux-arm64", "4df87b2eb63600185b960efb3eb16524e4cc50a0165555943639fae4ca462637", "helm"),
];

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Where the cluster tools live: their own folder beside the portable runtimes.
pub fn k8s_root() -> PathBuf {
    paths::tools_root().join("k8s")
}

/// Why this PC can't have one of the tools (no build published for it), or None.
pub fn missing_build(target: Option<Target>) -> Option<String> {
    let Some(target) = target else {
        return Some("kind, kubectl and helm have no build for this PC's OS or CPU".into());
    };
    NAMES.iter().find(|name| !TOOLS.iter().any(|row| row.name == **name && row.os == target.os && row.arch == target.arch)).map(|name| match (target.os, target.arch) {
        (Os::Windows, Arch::Arm64) if *name == "kind" => "kind has no Windows on Arm build".to_string(),
        _ => format!("{name} has no build for this PC's OS and CPU"),
    })
}

/// The three tools, ready to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tools {
    pub kind: PathBuf,
    pub kubectl: PathBuf,
    pub helm: PathBuf,
}

impl Tools {
    fn from(found: &[PathBuf]) -> Self {
        Tools { kind: found[0].clone(), kubectl: found[1].clone(), helm: found[2].clone() }
    }
}

#[cfg(unix)]
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn make_runnable(file: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).map_err(|error| error.to_string())
}

#[cfg(not(unix))]
fn make_runnable(_file: &Path) -> Result<(), String> {
    Ok(())
}

/// One tool under `base`: the pinned build when ready, else downloaded, checked and unpacked.
async fn ensure_one(name: &str, target: Option<Target>, base: &Path) -> Result<PathBuf, String> {
    let (asked, at) = (name.to_string(), base.to_path_buf());
    let chosen = tokio::task::spawn_blocking(move || runtimes::select_in(TOOLS.iter(), &asked, target, &at).map(|selection| match selection {
        Selection::Installed(spec, folder) => (spec, Some(folder)),
        Selection::Setup(spec) | Selection::Update { to: spec, .. } => (spec, None),
    }))
    .await
    .map_err(|error| error.to_string())??;
    let (spec, ready) = chosen;
    let folder = base.join(spec.folder);
    if ready.is_some() {
        return Ok(folder.join(spec.check));
    }
    let download = base.join(format!("{}.download", spec.folder));
    let got = fetch::download(spec.url, &download, MAX_BYTES, spec.sha256, 1800.0).await;
    let (from, dest) = (download.clone(), folder.clone());
    let done = match got {
        Ok(_) => tokio::task::spawn_blocking(move || {
            runtimes::install(&from, &dest, spec.kind, spec.strip, spec.check).and_then(|()| make_runnable(&dest.join(spec.check)))
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|done| done),
        Err(error) => Err(error),
    };
    #[allow(clippy::disallowed_methods)] // a blocking thread
    let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(download)).await;
    done.map(|()| folder.join(spec.check)).map_err(|error| format!("Setting up {name} {} failed: {error}", spec.version))
}

/// kind, kubectl and helm for this PC, downloaded on first cluster use; one setup at a time.
pub async fn ensure_tools() -> Result<Tools, String> {
    let target = Target::current();
    if let Some(reason) = missing_build(target) {
        return Err(reason);
    }
    let _held = LOCK.lock().await;
    let base = k8s_root();
    let mut found = Vec::with_capacity(NAMES.len());
    for name in NAMES {
        found.push(ensure_one(name, target, &base).await?);
    }
    let folders: Vec<PathBuf> = found.iter().filter_map(|exe| exe.parent().map(Path::to_path_buf)).collect();
    let _ = tokio::task::spawn_blocking(move || folders.iter().for_each(|folder| crate::sandbox::label::tools_in(folder))).await;
    Ok(Tools::from(&found))
}

// ---- sandbox_k8s commands (S7.10) ----

pub const KUBECTL_VERBS: [&str; 12] = ["get", "describe", "logs", "apply", "delete", "create", "rollout", "scale", "wait", "top", "exec", "version"];
pub const HELM_VERBS: [&str; 11] = ["install", "upgrade", "uninstall", "list", "status", "history", "rollback", "template", "repo", "pull", "version"];
/// Flags that would point a command at another cluster, user or credential. Ducky adds the
/// one `--kubeconfig` itself, last.
pub const REFUSED_FLAGS: [&str; 23] = [
    "--kubeconfig", "--context", "--server", "-s", "--proxy-url", "--token", "--as", "--as-group", "--as-uid", "--cluster", "--user",
    "--username", "--password", "--certificate-authority", "--client-certificate", "--client-key", "--insecure-skip-tls-verify",
    "--kube-context", "--kube-apiserver", "--kube-token", "--kube-as-user", "--kube-as-group", "--kube-ca-file",
];
/// How a flag names the files or folders it reads or writes; each must be inside the sandbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Names {
    /// One path.
    Path,
    /// Paths with a comma between them.
    Paths,
    /// One path or an https link.
    Source,
    /// Paths or https links with a comma between them.
    Sources,
    /// `key=path` or a path alone, with a comma between them.
    Keyed,
    /// `key=path` in helm's `--set` words.
    SetFile,
}

/// The flags of the pinned kubectl and helm that name a file of the PC; those of a cluster or a
/// login are [`REFUSED_FLAGS`]. A new version of either tool can bring more.
const PATH_FLAGS: [(&str, Names); 27] = [
    ("-f", Names::Sources), ("--filename", Names::Sources), ("--values", Names::Sources),
    ("-k", Names::Source), ("--kustomize", Names::Source),
    // Read into the cluster, where anyone who may look at it finds the file's words.
    ("--from-file", Names::Keyed), ("--from-env-file", Names::Paths), ("--set-file", Names::SetFile),
    ("--cert", Names::Path), ("--key", Names::Path), ("--ca-file", Names::Path), ("--cert-file", Names::Path), ("--key-file", Names::Path), ("--keyring", Names::Path),
    // Written.
    ("-d", Names::Path), ("--destination", Names::Path), ("--untardir", Names::Path), ("--output-dir", Names::Path), ("--merge", Names::Path),
    ("--cache-dir", Names::Path), ("--profile-output", Names::Path), ("--log-dir", Names::Path), ("--log-file", Names::Path),
    ("--registry-config", Names::Path), ("--repository-config", Names::Path), ("--repository-cache", Names::Path), ("--content-cache", Names::Path),
];
/// Where a letter of [`PATH_FLAGS`] means something else: `logs -f` follows, `list -d` sorts by
/// date and `list -f` filters.
const NO_FILES: [(&str, &str, &str); 3] = [("kubectl", "logs", "-f"), ("helm", "list", "-d"), ("helm", "list", "-f")];
/// `-o` formats that read their template from a file and print it when it is none.
const FILE_FORMATS: [&str; 4] = ["go-template-file", "templatefile", "jsonpath-file", "custom-columns-file"];
/// Flags without a value, the only ones that may stand right before `--`.
const BEFORE_DASHES: [&str; 9] = ["-i", "-t", "-it", "-ti", "--stdin", "--tty", "-q", "--quiet", "--dry-run"];
/// Helm's flags whose value is the next word, so that word is no chart. One that is missing here
/// only has its value looked at like a chart.
const HELM_VALUES: [&str; 41] = [
    "-n", "--namespace", "--burst-limit", "--qps", "--color", "--colour", "--kube-tls-server-name", "--registry-config", "--repository-config", "--repository-cache",
    "--content-cache", "--set", "--set-string", "--set-file", "--set-json", "--set-literal", "-f", "--values", "--version", "--keyring", "--repo", "--cert-file",
    "--key-file", "--ca-file", "--timeout", "--name-template", "--description", "-l", "--labels", "--post-renderer", "--post-renderer-args", "-o", "--output",
    "--history-max", "-d", "--destination", "--untardir", "--output-dir", "--kube-version", "--url", "--merge",
];
/// Kinds whose deletion destroys kept data (S7.15): a person deletes those from the Sandbox tab.
const DATA_KINDS: [&str; 6] = ["pvc", "persistentvolumeclaim", "persistentvolumeclaims", "pv", "persistentvolume", "persistentvolumes"];
pub const COMMAND_TIMEOUT_SECS: u64 = 120;

/// Split `line` like a shell (single and double quotes), without running one: no `;`, `|`,
/// `&`, redirects, `$` or backticks are accepted. A backslash escapes only a quote, a space or
/// another backslash, so Windows paths keep theirs.
pub fn split_command(line: &str) -> Result<Vec<String>, String> {
    let (mut words, mut word, mut started) = (Vec::new(), String::new(), false);
    let mut chars = line.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        let escaped = c == '\\' && quote != Some('\'') && chars.peek().is_some_and(|n| matches!(n, '"' | '\'' | '\\' | ' ' | '\t'));
        if escaped {
            word.extend(chars.next());
            started = true;
            continue;
        }
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '$' | '`') => return Err("$ and ` are not expanded here; write the value out".into()),
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => (quote, started) = (Some(c), true),
            (None, ';' | '|' | '&' | '<' | '>' | '$' | '`' | '(' | ')') => {
                return Err(format!("`{c}` is shell syntax: sandbox_k8s runs one kubectl or helm command, without a shell"));
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (None, c) => (word, started) = (word + &c.to_string(), true),
        }
    }
    if quote.is_some() {
        return Err("a quote is not closed".into());
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

/// `flag=value` or `flag value`: the flag's name.
fn flag_name(word: &str) -> &str {
    word.split_once('=').map_or(word, |(name, _)| name)
}

/// [`flag_name`] as kubectl reads it: `--cache_dir` is `--cache-dir` to it.
fn known_name(word: &str) -> String {
    flag_name(word).replace('_', "-")
}

/// `-fapp.yaml`, `-Rf app.yaml` or `-shttps://…`: a file or server flag joined to another word,
/// which kubectl and helm take and [`PATH_FLAGS`] and [`REFUSED_FLAGS`] don't see. `free` are the
/// letters that name no file in this command ([`NO_FILES`]).
fn joined_short(word: &str, free: &str) -> bool {
    let Some(rest) = word.strip_prefix('-').filter(|rest| rest.len() > 1 && !rest.starts_with('-')) else { return false };
    for (at, c) in rest.char_indices() {
        match c {
            c if free.contains(c) => {}
            // `-f=app.yaml` is read like `--filename=app.yaml`.
            'd' | 'f' | 'k' | 's' => return at > 0 || !rest[1..].starts_with('='),
            // Flags without a value: the next letter is a flag too.
            'A' | 'R' | 'a' | 'g' | 'h' | 'i' | 'q' | 't' | 'w' => {}
            _ => return false,
        }
    }
    false
}

/// A local path given to the command must stay inside `sandbox` (relative paths resolve
/// there). Ok is the value to pass on: the full path, or an https link as given.
pub fn inside_sandbox(value: &str, sandbox: &Path) -> Result<String, String> {
    if value.starts_with("https://") || value == "-" {
        return Ok(value.to_string());
    }
    if value.contains("://") {
        return Err(format!("{value} is not a file in this sandbox (only https:// links are fetched)"));
    }
    path_inside(value, sandbox)
}

/// [`inside_sandbox`] for a path only: a link or `-` would be a file's name here.
fn path_inside(value: &str, sandbox: &Path) -> Result<String, String> {
    if value.contains("://") {
        return Err(format!("{value} is not a file or folder in this sandbox"));
    }
    let path = Path::new(value);
    let rooted = path.is_absolute() || value.starts_with('/') || value.starts_with('\\') || value.contains(':');
    // Relative paths resolve in the sandbox; links are followed by `paths::norm`, so a link
    // inside the sandbox that points out is refused too.
    let full = if rooted { path.to_path_buf() } else { sandbox.join(path) };
    if paths::is_inside(&full, sandbox) {
        Ok(full.to_string_lossy().into_owned())
    } else {
        Err(format!("{value} is outside this sandbox"))
    }
}

/// How many files a given folder may hold for its links to be looked at.
const MOST_LOOKED_AT: usize = 100_000;

/// Err when a link somewhere in `given` leads out of `sandbox`: kubectl and helm follow it with
/// Ducky's own rights and would read what it points at into the cluster. A file, a link of the web
/// and a folder that isn't there have nothing to look at.
#[allow(clippy::disallowed_methods)]
fn links_stay_inside(given: &str, sandbox: &Path) -> Result<(), String> {
    let base = paths::norm(sandbox);
    let mut waiting = vec![PathBuf::from(given)];
    let mut seen = std::collections::HashSet::new();
    let mut looked_at = 0;
    while let Some(folder) = waiting.pop() {
        if !seen.insert(paths::norm(&folder)) {
            continue;
        }
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            looked_at += 1;
            if looked_at > MOST_LOOKED_AT {
                return Err(format!("{given} holds too many files to look through; name the folder the files are in"));
            }
            let path = entry.path();
            // We don't lean on `is_symlink` to spot a link out (on Windows std does flag a
            // junction as one, but a `..` or a symlink chain could still resolve past the wall):
            // the real target decides. `norm` resolves the entry, and anything that lands outside
            // the sandbox is refused. Links that stay inside are followed, so one hidden behind
            // them is still found.
            if !paths::norm(&path).starts_with(&base) {
                return Err(format!("{} is a link that leads outside this sandbox", path.display()));
            }
            if path.is_dir() {
                waiting.push(path);
            }
        }
    }
    Ok(())
}

/// The value of a flag that names files, each made full and inside `sandbox`.
fn files_inside(names: Names, value: &str, sandbox: &Path) -> Result<String, String> {
    let one = |part: &str| {
        let made = if matches!(names, Names::Source | Names::Sources | Names::SetFile) { inside_sandbox(part, sandbox) } else { path_inside(part, sandbox) }?;
        // Those that may be a folder the tool reads.
        if matches!(names, Names::Source | Names::Sources | Names::Keyed) {
            links_stay_inside(&made, sandbox)?;
        }
        Ok::<_, String>(made)
    };
    if matches!(names, Names::Path | Names::Source) {
        return one(value);
    }
    let apart = || format!("write {value} with one flag for each file, without quotes or commas in a name");
    // The tools read such a list as CSV, where a quoted comma belongs to a name.
    if value.contains(['"', '\n', '\r']) {
        return Err(apart());
    }
    let mut out = Vec::new();
    for part in value.split(',') {
        let made = match (names, part.split_once('=')) {
            (Names::Keyed, Some((key, path))) => format!("{key}={}", one(path)?),
            (Names::SetFile, Some((key, path))) => {
                // helm reads `\` and braces in these words itself; it takes `/` on Windows too.
                let full = one(path)?.replace('\\', "/");
                if key.contains(['\\', '{', '}']) || full.contains(['{', '}']) {
                    return Err(format!("{part} has a character that can't be used in --set-file"));
                }
                format!("{key}={full}")
            }
            (Names::SetFile, None) => return Err(format!("write {part} as key=file")),
            _ => one(part)?,
        };
        if made.contains(',') {
            return Err(apart());
        }
        out.push(made);
    }
    Ok(out.join(","))
}

/// Why a word of a kubectl or helm command is refused whatever its value is.
fn never(tool: &str, verb: &str, word: &str, name: &str) -> Option<String> {
    let low = word.to_lowercase();
    if tool == "kubectl" && FILE_FORMATS.iter().any(|format| low.contains(format)) {
        return Some(format!("{word} would read a file of the PC: write the template into the command, for example -o jsonpath='{{.metadata.name}}'"));
    }
    // kubectl looks for it in every word, another flag's value included.
    if low.contains("--kuberc") {
        return Some("--kuberc is not allowed: that file can set every other flag".into());
    }
    match name {
        "--raw" if verb == "delete" => Some("kubectl delete --raw is not allowed: it would delete kept data too; name what to delete".into()),
        "--prune" if verb == "apply" => Some("--prune is not allowed: it deletes whatever the files don't name, kept data too; delete those by name".into()),
        "--edit" | "edit-last-applied" => Some(format!("{name} is not allowed: it opens an editor on the PC; change the file and apply it")),
        _ => None,
    }
}

/// The words of a helm command that are neither a flag nor a flag's value, from `at` on.
fn helm_words(words: &[String], mut at: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut flags = true;
    while at < words.len() {
        let word = words[at].as_str();
        if flags && word == "--" {
            flags = false;
        } else if flags && word.starts_with('-') {
            at += usize::from(HELM_VALUES.contains(&word));
        } else {
            out.push(at);
        }
        at += 1;
    }
    out
}

/// A chart that helm may look for on the disk of the PC.
fn on_disk(chart: &str) -> bool {
    let local = chart.starts_with(['.', '/']) || chart.contains(['\\', ':']) || chart.ends_with(".tgz") || chart.split('/').any(|part| part == "..");
    local && !chart.starts_with("oci://")
}

/// Whether `flag` lists files with commas between them: `Some(true)` when each may have a key
/// before it (`key=path`).
pub fn lists_files(flag: &str) -> Option<bool> {
    let name = known_name(flag);
    let (_, names) = PATH_FLAGS.iter().find(|(known, _)| *known == name)?;
    match names {
        Names::Keyed | Names::SetFile => Some(true),
        Names::Paths | Names::Sources => Some(false),
        Names::Path | Names::Source => None,
    }
}

/// `flag` of `helm <verb>` names a folder helm writes new files into.
pub fn makes_folder(verb: &str, flag: &str) -> bool {
    matches!((verb, flag), ("pull", "-d" | "--destination" | "--untardir") | ("template", "--output-dir"))
}

/// The folders a checked `argv` writes into; helm doesn't make the one of a pull itself.
pub fn made_folders(argv: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if argv.len() < 3 || argv[0] != "helm" {
        return out;
    }
    for (at, word) in argv.iter().enumerate().skip(2).filter(|(_, word)| makes_folder(&argv[1], flag_name(word))) {
        let value = word.split_once('=').map(|(_, value)| value).or_else(|| argv.get(at + 1).map(String::as_str));
        out.extend(value.map(PathBuf::from));
    }
    out
}

/// Helm's charts and folders: every one inside `sandbox`, and a pull that says no folder gets the
/// sandbox's own.
fn helm_files(words: &mut Vec<String>, verb: &str, sandbox: &Path) -> Result<(), String> {
    let given = helm_words(words, 2);
    match verb {
        "install" | "upgrade" | "template" | "pull" => {
            let last = given.last().copied();
            for at in given {
                // `work/chart` reads like a repository's chart: a folder there comes first, as in
                // helm. The word before the chart is the release's name.
                let there = (verb == "pull" || Some(at) == last) && !words[at].contains("://") && sandbox.join(&words[at]).exists();
                if there || on_disk(&words[at]) {
                    words[at] = inside_sandbox(&words[at], sandbox)?;
                    links_stay_inside(&words[at], sandbox)?;
                }
            }
        }
        "repo" => {
            let index = given.first().is_some_and(|&at| words[at] == "index");
            for &at in given.iter().skip(1) {
                if index {
                    // Reads the charts of this folder and writes `index.yaml` into it.
                    words[at] = path_inside(&words[at], sandbox)?;
                    links_stay_inside(&words[at], sandbox)?;
                } else if !words[at].contains("://") && (words[at].contains('\\') || words[at].contains("..")) {
                    // A repository's name is the start of its files' names in helm's cache.
                    return Err(format!("{} is not a repository's name", words[at]));
                }
            }
        }
        _ => {}
    }
    // Helm writes a pulled chart where it runs: the folder Ducky was started in, or the cluster VM.
    if verb == "pull" && !words.iter().any(|word| matches!(flag_name(word), "-d" | "--destination")) {
        words.splice(2..2, ["--destination".to_string(), sandbox.to_string_lossy().into_owned()]);
    }
    Ok(())
}

/// Check one `sandbox_k8s` command: kubectl or helm, an allowed verb, no flag that picks
/// another cluster or identity, every file it reads or writes inside `sandbox`, and no delete of
/// kept data or of everything at once. Ok is the argv without Ducky's `--kubeconfig`, local paths
/// made full (the command doesn't run in the sandbox folder).
pub fn check_command(line: &str, sandbox: &Path) -> Result<Vec<String>, String> {
    let mut words = split_command(line)?;
    let (tool, verb) = match (words.first().map(String::as_str), words.get(1).map(String::as_str)) {
        (Some(tool @ ("kubectl" | "helm")), Some(verb)) => (tool.to_string(), verb.to_string()),
        (Some("kubectl" | "helm"), None) => return Err("name what to do, e.g. kubectl get pods".into()),
        _ => return Err("sandbox_k8s runs kubectl or helm: start the command with one of them".into()),
    };
    let elsewhere = |name: &str| format!("{name} is not allowed: sandbox_k8s always talks to this sandbox's own cluster");
    if verb.starts_with('-') {
        let name = known_name(&verb);
        return Err(if REFUSED_FLAGS.contains(&name.as_str()) { elsewhere(&name) } else { format!("write {verb} after what {tool} should do, for example: {tool} version {verb}") });
    }
    let allowed: &[&str] = if tool == "kubectl" { &KUBECTL_VERBS } else { &HELM_VERBS };
    if verb == "port-forward" || verb == "proxy" {
        return Err(format!("{tool} {verb} would open the cluster to this PC; use sandbox_k8s_port for one port of a Service instead"));
    }
    if !allowed.contains(&verb.as_str()) {
        return Err(format!("{tool} {verb} is not allowed here. Allowed: {}", allowed.join(", ")));
    }
    // After `--` stand the words of a pod's own command (`-- tar -xf a.tar`), unless a flag before
    // it takes `--` as its value: then more of the tool's own flags follow.
    let end = words.iter().position(|word| word == "--").unwrap_or(words.len());
    if end < words.len() && words[end - 1].starts_with('-') && !words[end - 1].contains('=') && !BEFORE_DASHES.contains(&words[end - 1].as_str()) {
        return Err(format!("write the value of {} before --", words[end - 1]));
    }
    let free: Vec<&str> = NO_FILES.iter().filter(|(of, does, _)| *of == tool && *does == verb).map(|(.., flag)| *flag).collect();
    let letters = free.concat().replace('-', "");
    if let Some(word) = words[2..end].iter().find(|word| joined_short(word, &letters)) {
        return Err(format!("write {word} as separate words, for example: -f app.yaml"));
    }
    let names: Vec<String> = words[..end].iter().map(|word| known_name(word)).collect();
    if let Some(why) = words[2..end].iter().zip(&names[2..]).find_map(|(word, name)| never(&tool, &verb, word, name)) {
        return Err(why);
    }
    let mut at = 2;
    while at < end {
        let (word, name) = (words[at].clone(), names[at].as_str());
        if REFUSED_FLAGS.contains(&name) {
            return Err(elsewhere(name));
        }
        if let Some((_, takes)) = PATH_FLAGS.iter().find(|(flag, _)| *flag == name && !free.contains(flag)) {
            match word.split_once('=') {
                Some((flag, value)) => words[at] = format!("{flag}={}", files_inside(*takes, value, sandbox)?),
                None => {
                    at += 1;
                    let value = words.get(at).cloned().ok_or_else(|| format!("{name} needs a file"))?;
                    words[at] = files_inside(*takes, &value, sandbox)?;
                }
            }
        }
        at += 1;
    }
    // Without its own flag the profile goes to a file in the folder the tool runs in.
    if names.iter().any(|name| name == "--profile") && !names.iter().any(|name| name == "--profile-output") {
        return Err("--profile needs --profile-output with a file in this sandbox".into());
    }
    if tool == "kubectl" && verb == "delete" {
        let rest: Vec<String> = words[2..].iter().map(|w| w.to_lowercase()).collect();
        if rest.iter().any(|w| ["--all", "-a", "--all-namespaces"].contains(&known_name(w).as_str())) {
            return Err("kubectl delete of everything at once is not allowed here; name what to delete".into());
        }
        let targets = rest.iter().filter(|w| !w.starts_with('-')).flat_map(|w| w.split([',', '/']).map(str::to_string).collect::<Vec<_>>());
        // `persistentvolumeclaims.v1.` is the same kind with its version and group.
        let holds_data = |target: &String| {
            let kind = target.split('.').next().unwrap_or_default();
            DATA_KINDS.contains(&kind) || matches!(kind, "namespace" | "namespaces" | "ns")
        };
        if let Some(kind) = targets.into_iter().find(holds_data) {
            return Err(format!("deleting {kind} would delete kept data; a person does that from the Sandbox tab"));
        }
    }
    if tool == "helm" {
        helm_files(&mut words, &verb, sandbox)?;
    }
    Ok(words)
}

// ---- the project's network rule ----

/// Why a project with a network rule gets no cluster, or None when its network is open: a
/// cluster brings its own network, so its pods would not pass the project's gate. `cluster` is
/// the one it has from before the rule.
pub fn network_refusal(network: &BuildNetwork, project: &str, cluster: Option<&str>) -> Option<String> {
    let rule = match network {
        BuildNetwork::Open => return None,
        BuildNetwork::None => "allows no network",
        BuildNetwork::Helper(_) => "allows only some addresses",
    };
    let name = Path::new(project).file_name().map_or_else(|| "This project".into(), |name| name.to_string_lossy());
    let stop = cluster.map(|cluster| format!(" Its cluster {cluster} is from before the rule: remove it with sandbox_k8s_stop(remove=true).")).unwrap_or_default();
    Some(format!("{name} {rule}. A cluster needs the open rule.{stop}"))
}

/// A checked `argv` that only reads this cluster: it starts nothing, runs nothing in a pod and
/// fetches no link.
pub fn only_looks(argv: &[String]) -> bool {
    let verb = (argv.first().map(String::as_str), argv.get(1).map(String::as_str));
    let reads = matches!(verb, (Some("kubectl"), Some("get" | "describe" | "logs" | "top" | "wait" | "version")) | (Some("helm"), Some("list" | "status" | "history" | "version")));
    reads && !argv.iter().any(|word| word.contains("://"))
}

/// A checked `argv` that only deletes from this cluster. Not `helm uninstall`: a chart's delete
/// hooks start pods.
pub fn only_removes(argv: &[String]) -> bool {
    argv.len() > 1 && argv[0] == "kubectl" && argv[1] == "delete" && !argv.iter().any(|word| word.contains("://"))
}

/// The command that shows what a checked `argv` would make in the cluster and makes none of it;
/// None when `argv` brings no image into the cluster. What a file, folder, link or chart holds is
/// read by kubectl and helm themselves, so nothing is found here that they would read differently.
pub fn shown_first(argv: &[String]) -> Option<Vec<String>> {
    let end = argv.iter().position(|word| word == "--").unwrap_or(argv.len());
    // The last one of a repeated flag counts, so these come after the command's own words. `-o`
    // goes first: a flag left without its value would swallow that one, never the dry run.
    let shown = |how: &str| {
        let mut out = argv.to_vec();
        out.splice(end..end, ["-o", "json", how].map(String::from));
        out
    };
    match (argv.first()?.as_str(), argv.get(1)?.as_str()) {
        // `server` reads the cluster as the real call does (`lookup` in a chart), and writes nothing.
        ("helm", "install" | "upgrade") => Some(shown("--dry-run=server")),
        ("kubectl", verb @ ("apply" | "create")) => {
            let files = file_words(&argv[2..end]);
            if !files.is_empty() {
                // `create` for an apply too: a client dry run of `apply` prints what is in the
                // cluster already, not what the file asks for.
                let head = ["kubectl", "create"].map(String::from).into_iter();
                return Some(head.chain(files).chain(["-o", "json", "--dry-run=client"].map(String::from)).collect());
            }
            let runs = argv[2..end].iter().any(|word| ["deployment", "deploy", "job", "cronjob", "cj"].contains(&word.as_str()));
            (verb == "create" && runs).then(|| shown("--dry-run=client"))
        }
        _ => None,
    }
}

/// For a checked `kubectl delete` of files: the command that shows what they hold, and the delete
/// without them, for the objects of them that may go. None when it names no file.
pub fn delete_of_files(argv: &[String]) -> Option<(Vec<String>, Vec<String>)> {
    if argv.len() < 2 || argv[0] != "kubectl" || argv[1] != "delete" {
        return None;
    }
    let end = argv.iter().position(|word| word == "--").unwrap_or(argv.len());
    let (files, rest) = split_files(&argv[2..end]);
    if files.is_empty() {
        return None;
    }
    // What decides which objects are meant: the namespace of those that name none, and a selector.
    let mut meant = Vec::new();
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        if ["-n", "--namespace", "-l", "--selector"].contains(&known_name(word).as_str()) {
            meant.push(word.clone());
            if !word.contains('=') {
                meant.extend(words.next().cloned());
            }
        } else if word.starts_with("-n") || word.starts_with("-l") {
            meant.push(word.clone());
        }
    }
    let head = |verb: &str| ["kubectl", verb].map(String::from).into_iter();
    // A file that is no longer valid can still be deleted by.
    let shown = ["--validate=false", "-o", "json", "--dry-run=client"].map(String::from);
    Some((head("create").chain(files).chain(meant).chain(shown).collect(), head("delete").chain(rest).chain(argv[end..].iter().cloned()).collect()))
}

/// A flag without a value is on: `flag`, or `flag=` anything but false.
fn is_on(words: &[String], flag: &str) -> bool {
    words.iter().any(|word| known_name(word) == flag && !word.split_once('=').is_some_and(|(_, value)| matches!(value, "false" | "False" | "FALSE" | "f" | "F" | "0")))
}

/// A checked `kubectl apply` that may delete an object to make it again.
pub fn is_forced_apply(argv: &[String]) -> bool {
    argv.len() > 1 && argv[0] == "kubectl" && argv[1] == "apply" && is_on(&argv[2..], "--force")
}

/// For a checked `kubectl apply` or `create` of files: the command that prints what they hold,
/// a kind the cluster doesn't know yet too. It never asks the cluster.
pub fn files_read(argv: &[String]) -> Option<Vec<String>> {
    if argv.len() < 2 || argv[0] != "kubectl" || !matches!(argv[1].as_str(), "apply" | "create") {
        return None;
    }
    let end = argv.iter().position(|word| word == "--").unwrap_or(argv.len());
    let files = file_words(&argv[2..end]);
    // `label` wants a label to set; `--local` only prints the objects with it.
    let head = ["kubectl", "label", "--local"].map(String::from).into_iter();
    (!files.is_empty()).then(|| head.chain(files).chain(["ducky-look=1", "--overwrite", "-o", "json", "--dry-run=client"].map(String::from)).collect())
}

/// The web addresses a checked `argv` makes kubectl or helm fetch by themselves: those of its own
/// words, of a kustomization in `sandbox`, and of a chart there whose dependencies are updated.
/// What a value only carries (`--set url=…`) is no such address.
pub fn links_given(argv: &[String], sandbox: &Path) -> Result<Vec<String>, String> {
    let end = argv.iter().position(|word| word == "--").unwrap_or(argv.len());
    let mut out = Vec::new();
    for (at, word) in argv[..end].iter().enumerate().skip(2) {
        let name = known_name(word);
        let fetched = PATH_FLAGS.iter().any(|(flag, names)| *flag == name && matches!(names, Names::Source | Names::Sources | Names::SetFile));
        if !fetched && name != "--repo" {
            continue;
        }
        let value = word.split_once('=').map(|(_, value)| value).or_else(|| argv.get(at + 1).map(String::as_str)).unwrap_or_default();
        out.extend(value.split(',').map(String::from));
        if matches!(name.as_str(), "-k" | "--kustomize") {
            kustomize_links(PathBuf::from(value), &mut out);
        }
    }
    if argv.first().is_some_and(|tool| tool == "helm") {
        for at in helm_words(argv, 2) {
            out.push(argv[at].clone());
            if is_on(argv, "--dependency-update") {
                chart_links(Path::new(&argv[at]), sandbox, &mut out)?;
            }
        }
    }
    out.retain(|link| link.contains("://"));
    Ok(out)
}

/// The addresses the kustomization in `given` names, and those of the folders it builds on. One
/// that can't be read is told by kubectl itself.
#[allow(clippy::disallowed_methods)]
fn kustomize_links(given: PathBuf, out: &mut Vec<String>) {
    /// Words that are carried into the cluster, never fetched.
    const CARRIED: [&str; 8] = ["literals", "commonAnnotations", "commonLabels", "labels", "annotations", "patch", "metadata", "options"];
    fn named(node: &serde_json::Value, out: &mut Vec<String>) {
        match node {
            serde_json::Value::String(text) if text.contains("://") && !text.contains(char::is_whitespace) => out.push(text.clone()),
            serde_json::Value::Array(items) => items.iter().for_each(|item| named(item, out)),
            serde_json::Value::Object(map) => map.iter().filter(|(key, _)| !CARRIED.contains(&key.as_str())).for_each(|(_, item)| named(item, out)),
            _ => {}
        }
    }
    let mut waiting = vec![given];
    let mut seen = std::collections::HashSet::new();
    while let Some(folder) = waiting.pop() {
        if !seen.insert(paths::norm(&folder)) {
            continue;
        }
        for file in ["kustomization.yaml", "kustomization.yml", "Kustomization"] {
            let Ok(text) = std::fs::read_to_string(folder.join(file)) else { continue };
            for doc in crate::sandbox::kube_check::documents(&text).unwrap_or_default() {
                named(&doc, out);
                let bases = ["resources", "bases", "components"].into_iter().filter_map(|list| doc[list].as_array()).flatten();
                for base in bases.filter_map(|base| base.as_str()).filter(|base| !base.contains("://")) {
                    let there = folder.join(base);
                    if there.is_dir() {
                        waiting.push(there);
                    } else if !there.exists() {
                        // `git@host:org/repo` or `host/org/repo`: cloned with git.
                        let host = base.split_once('@').map_or(base, |(_, rest)| rest).split([':', '/']).next().unwrap_or_default();
                        if !host.is_empty() && !host.starts_with('.') && !host.contains(char::is_whitespace) {
                            out.push(format!("git://{host}"));
                        }
                    }
                }
            }
        }
    }
}

/// The repositories the dependencies of the chart folder `chart` come from; Err for one that is a
/// folder outside `sandbox`.
#[allow(clippy::disallowed_methods)]
fn chart_links(chart: &Path, sandbox: &Path, out: &mut Vec<String>) -> Result<(), String> {
    if !chart.is_absolute() {
        return Ok(());
    }
    for file in ["Chart.yaml", "requirements.yaml"] {
        let Ok(text) = std::fs::read_to_string(chart.join(file)) else { continue };
        for doc in crate::sandbox::kube_check::documents(&text).unwrap_or_default() {
            for from in doc["dependencies"].as_array().into_iter().flatten().filter_map(|one| one["repository"].as_str()) {
                match from.strip_prefix("file://") {
                    Some(folder) if !paths::is_inside(&chart.join(folder), sandbox) => return Err(format!("{from} is outside this sandbox")),
                    Some(_) => {}
                    None => out.push(from.to_string()),
                }
            }
        }
    }
    Ok(())
}

/// A checked helm command that takes over what is there already and deletes it again when it fails.
pub fn may_drop_adopted(argv: &[String]) -> bool {
    is_on(argv, "--take-ownership") && ["--atomic", "--rollback-on-failure", "--cleanup-on-fail"].iter().any(|flag| is_on(argv, flag))
}

/// A checked helm command that replaces objects instead of changing them.
pub fn is_forced_helm(argv: &[String]) -> bool {
    ["--force", "--force-replace"].iter().any(|flag| is_on(argv, flag))
}

/// The names a checked `helm uninstall` or `helm rollback` was given (a rollback's second one is
/// its revision), and its own words for the namespace, to ask helm about the same releases.
pub fn helm_releases(argv: &[String]) -> (Vec<String>, Vec<String>) {
    let names = helm_words(argv, 2).into_iter().map(|at| argv[at].clone()).collect();
    let mut space = Vec::new();
    let mut words = argv.iter().skip(2);
    while let Some(word) = words.next() {
        if word == "-n" || word == "--namespace" {
            space.push(word.clone());
            space.extend(words.next().cloned());
        } else if word.starts_with("--namespace=") || (word.starts_with("-n") && !word.starts_with("--")) {
            space.push(word.clone());
        }
    }
    (names, space)
}

/// The file and folder flags of a checked kubectl command, each with its value.
fn file_words(words: &[String]) -> Vec<String> {
    split_files(words).0
}

/// [`file_words`], and all the other words.
fn split_files(words: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut out, mut rest) = (Vec::new(), Vec::new());
    let mut at = 0;
    while at < words.len() {
        let word = &words[at];
        match flag_name(word) {
            "-f" | "--filename" | "-k" | "--kustomize" => {
                out.push(word.clone());
                if !word.contains('=') {
                    at += 1;
                    out.extend(words.get(at).cloned());
                }
            }
            "-R" | "--recursive" => out.push(word.clone()),
            _ => rest.push(word.clone()),
        }
        at += 1;
    }
    (out, rest)
}

/// The argv to run: the checked command with Ducky's kubeconfig added last.
pub fn with_kubeconfig(mut argv: Vec<String>, kubeconfig: &Path) -> Vec<String> {
    // Right after the tool, before the verb: kubectl and helm read global flags there, and at
    // the end `kubectl exec pod -- sh` handed it to the pod's command, so kubectl itself read
    // the PC's own ~/.kube/config (Docker Desktop's cluster).
    argv.splice(1..1, ["--kubeconfig".to_string(), kubeconfig.to_string_lossy().into_owned()]);
    argv
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn sandbox() -> PathBuf {
        if cfg!(windows) { PathBuf::from(r"C:\sandboxes\chat-1\work") } else { PathBuf::from("/sandboxes/chat-1/work") }
    }

    #[test]
    fn permitted_verbs_only() {
        for verb in KUBECTL_VERBS {
            assert!(check_command(&format!("kubectl {verb} pods"), &sandbox()).is_ok(), "{verb}");
        }
        for verb in HELM_VERBS {
            assert!(check_command(&format!("helm {verb} x"), &sandbox()).is_ok(), "{verb}");
        }
        for bad in ["kubectl port-forward svc/web 8080:80", "kubectl proxy", "kubectl cp a b", "kubectl config view", "helm plugin install x", "podman ps", "sh -c ls", "kubectl"] {
            assert!(check_command(bad, &sandbox()).is_err(), "{bad}");
        }
        assert!(check_command("kubectl port-forward svc/web 8080", &sandbox()).unwrap_err().contains("sandbox_k8s_port"));
    }

    #[test]
    fn applied_files_are_read_without_the_cluster() {
        let read = |line: &str| files_read(&check_command(line, &sandbox()).unwrap()).map(|argv| argv.join(" "));
        let url = "https://example.test/a.yaml";
        assert_eq!(read(&format!("kubectl apply --server-side -n shop -R -f {url}")).unwrap(), format!("kubectl label --local -R -f {url} ducky-look=1 --overwrite -o json --dry-run=client"));
        assert!(read(&format!("kubectl create --raw /apis/apps/v1/namespaces/default/statefulsets -f {url}")).is_some());
        for none in ["kubectl create namespace shop", "kubectl get pods", "kubectl delete -f https://example.test/a.yaml", "helm install web ./web"] {
            assert!(read(none).is_none(), "{none}");
        }
        for (line, drops) in [("--take-ownership --atomic", true), ("--take-ownership --rollback-on-failure", true), ("--take-ownership --cleanup-on-fail=true", true), ("--take-ownership", false), ("--atomic", false), ("--take-ownership --atomic=false", false)] {
            assert_eq!(may_drop_adopted(&check_command(&format!("helm upgrade web shop/web {line}"), &sandbox()).unwrap()), drops, "{line}");
        }
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn every_address_the_tools_fetch_is_found() {
        let root = std::env::temp_dir().join(format!("ducky-links-{}", crate::api::uuid4()));
        for (file, text) in [
            ("k/kustomization.yaml", "resources: [web.yaml, ../base, 'http://10.0.0.1/a.yaml', 'git@10.0.0.2:org/repo']\nconfigMapGenerator:\n- name: c\n  literals: ['url=http://localhost:8080']\n  files: ['key=https://10.0.0.3/f']\n"),
            ("k/web.yaml", "kind: Pod\n"),
            ("base/kustomization.yml", "resources: ['https://10.0.0.4/b.yaml']\n"),
            ("chart/Chart.yaml", "name: web\nhome: http://localhost\ndependencies:\n- {name: a, repository: 'http://10.0.0.5/charts'}\n- {name: b, repository: 'file://../base'}\n"),
            ("away/Chart.yaml", "name: web\ndependencies:\n- {name: b, repository: 'file://../../other'}\n"),
        ] {
            let file = root.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        let links = |line: &str| links_given(&check_command(line, &root).unwrap(), &root).map(|mut links| { links.sort(); links });
        assert_eq!(links("kubectl apply -k k").unwrap(), ["git://10.0.0.2", "http://10.0.0.1/a.yaml", "https://10.0.0.4/b.yaml", "key=https://10.0.0.3/f"]);
        assert_eq!(links("helm install web ./chart --dependency-update").unwrap(), ["http://10.0.0.5/charts"]);
        assert!(links("helm install web ./chart").unwrap().is_empty() && links("kubectl apply -f k/web.yaml").unwrap().is_empty());
        assert!(links("helm template web ./away --dependency-update").unwrap_err().contains("outside this sandbox"));
        for (line, link) in [
            ("helm repo add mine http://10.0.0.1/charts", "http://10.0.0.1/charts"),
            ("helm install web web --repo http://10.0.0.1", "http://10.0.0.1"),
            ("helm install web web --repo=http://10.0.0.1", "http://10.0.0.1"),
            ("helm pull oci://10.0.0.1:5000/web --plain-http", "oci://10.0.0.1:5000/web"),
            ("helm install web -- oci://10.0.0.1/web", "oci://10.0.0.1/web"),
            ("kubectl apply -f https://10.0.0.1/a.yaml", "https://10.0.0.1/a.yaml"),
            ("helm template web ./chart --values=https://10.0.0.1/v.yaml", "https://10.0.0.1/v.yaml"),
        ] {
            assert_eq!(links(line).unwrap(), [link], "{line}");
        }
        for carried in ["helm install web ./chart --set url=http://localhost:8080", "kubectl create configmap c --from-literal=url=http://localhost", "kubectl exec web -- wget http://localhost"] {
            assert!(links(carried).unwrap().is_empty(), "{carried}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rollback_is_allowed_plugin_is_not() {
        assert_eq!(check_command("helm rollback web 2 -n shop", &sandbox()).unwrap(), ["helm", "rollback", "web", "2", "-n", "shop"]);
        assert!(check_command("helm history web -o json", &sandbox()).is_ok());
        for bad in ["helm plugin install https://example.test/x", "helm plugin list"] {
            assert!(check_command(bad, &sandbox()).unwrap_err().contains("helm plugin is not allowed"), "{bad}");
        }
        assert!(check_command("helm rollback web 2 --kube-context prod", &sandbox()).is_err(), "its own cluster only");
    }

    #[test]
    fn commands_stay_in_their_own_context() {
        for bad in [
            "kubectl get pods --kubeconfig /tmp/other",
            "kubectl get pods --context=prod",
            "kubectl get pods --server https://10.0.0.1:6443",
            "kubectl get pods -s https://x",
            "kubectl get pods --token abc",
            "kubectl get pods --as=admin",
            "helm list --kube-context prod",
        ] {
            assert!(check_command(bad, &sandbox()).unwrap_err().contains("is not allowed"), "{bad}");
        }
        let applied = check_command("kubectl apply -f k8s/app.yaml --filename=b.yaml", &sandbox()).unwrap();
        assert_eq!(Path::new(&applied[3]), sandbox().join("k8s").join("app.yaml"), "made full: kubectl doesn't run in the sandbox");
        assert!(applied[4].starts_with("--filename=") && applied[4].ends_with("b.yaml") && applied[4].len() > "--filename=b.yaml".len());
        let argv = with_kubeconfig(check_command("kubectl get pods -n web", &sandbox()).unwrap(), Path::new("K"));
        assert_eq!(argv, ["kubectl", "--kubeconfig", "K", "get", "pods", "-n", "web"]);
        assert_eq!(argv.iter().filter(|w| *w == "--kubeconfig").count(), 1);
    }

    #[test]
    fn every_verb_talks_to_the_sandboxs_cluster_only() {
        // The cluster's kubeconfig comes before the verb, so nothing after `--` (the pod's own
        // command) can take it and kubectl never falls back to the PC's ~/.kube/config.
        for line in ["kubectl get pods", "kubectl exec walls-mnt -- sh -c 'ls /host'", "kubectl logs walls-mnt --tail=5", "kubectl describe pod walls-mnt", "helm install web ./chart", "helm list"] {
            let argv = with_kubeconfig(check_command(line, &sandbox()).unwrap(), Path::new("K"));
            assert_eq!(&argv[1..3], ["--kubeconfig", "K"], "{line}: {argv:?}");
            let end = argv.iter().position(|w| w == "--").unwrap_or(argv.len());
            assert_eq!(argv[..end].iter().filter(|w| *w == "--kubeconfig").count(), 1, "{line}");
        }
        // Copying and forwarding stay refused, and so does pointing kubectl or helm elsewhere.
        for line in ["kubectl cp walls-mnt:/etc/hosts h", "kubectl port-forward pod/walls-mnt 8080:80"] {
            assert!(check_command(line, &sandbox()).is_err(), "{line}");
        }
        for flag in ["--kubeconfig /tmp/other", "--server https://127.0.0.1:6443", "--context docker-desktop"] {
            for line in [format!("kubectl get pods {flag}"), format!("kubectl exec walls-mnt {flag} -- ls"), format!("helm list {flag}")] {
                assert!(check_command(&line, &sandbox()).unwrap_err().contains("is not allowed"), "{line}");
            }
        }
    }

    #[test]
    fn files_outside_the_sandbox_are_refused() {
        let inside = sandbox().join("k8s").join("app.yaml");
        assert!(check_command(&format!("kubectl apply -f \"{}\"", inside.display()), &sandbox()).is_ok());
        assert!(check_command("kubectl apply -f k8s/app.yaml", &sandbox()).is_ok());
        assert!(check_command("kubectl apply -f https://example.test/app.yaml", &sandbox()).is_ok());
        let outside = if cfg!(windows) { r"C:\Users\me\.ssh\id_rsa" } else { "/home/me/.ssh/id_rsa" };
        for bad in [
            format!("kubectl apply -f \"{outside}\""),
            "kubectl apply -f ../../other/app.yaml".to_string(),
            "kubectl apply --filename=../x.yaml".to_string(),
            "kubectl apply -k ../base".to_string(),
            "kubectl apply -f file:///etc/passwd".to_string(),
            "helm install web ../charts/web".to_string(),
            format!("helm install web ./web --values \"{outside}\""),
        ] {
            assert!(check_command(&bad, &sandbox()).is_err(), "{bad}");
        }
        assert!(check_command("helm install web ./charts/web --values values.yaml", &sandbox()).is_ok());
        assert!(check_command("helm install web oci://registry.example/charts/web", &sandbox()).is_ok());
    }

    #[test]
    fn a_file_flag_joined_to_its_file_is_refused() {
        for bad in [
            "kubectl apply -f/etc/passwd", "kubectl apply -Rf ../other", "kubectl apply -k../base", "kubectl get pods -shttps://10.0.0.1:6443",
            "helm install web ./web -f../values.yaml",
        ] {
            assert!(check_command(bad, &sandbox()).unwrap_err().contains("separate words"), "{bad}");
        }
        for good in [
            "kubectl apply -f=k8s/app.yaml", "kubectl apply -R -f k8s", "kubectl get pods -owide -nshop -lapp=web -A", "kubectl exec web -it -- tar -xf a.tar",
            "kubectl logs web -cfront",
        ] {
            assert!(check_command(good, &sandbox()).is_ok(), "{good}");
        }
        assert!(check_command("kubectl apply -f=../app.yaml", &sandbox()).unwrap_err().contains("outside"));
    }

    /// Each flag that names one path, in a command it belongs to.
    const ONE_PATH: [(&str, &str); 21] = [
        ("helm pull shop/web", "-d"), ("helm pull shop/web", "--destination"), ("helm pull shop/web --untar", "--untardir"), ("helm template web shop/web", "--output-dir"),
        ("kubectl get pods", "--cache-dir"), ("kubectl get pods", "--cache_dir"), ("kubectl get pods --profile=cpu", "--profile-output"),
        ("helm list", "--log-dir"), ("helm list", "--log-file"), ("helm list", "--registry-config"), ("helm list", "--repository-config"), ("helm list", "--repository-cache"),
        ("helm list", "--content-cache"), ("helm repo index charts", "--merge"), ("helm pull shop/web", "--keyring"), ("helm pull shop/web", "--ca-file"),
        ("helm pull shop/web", "--cert-file"), ("helm pull shop/web", "--key-file"), ("kubectl create secret tls web", "--cert"), ("kubectl create secret tls web", "--key"),
        ("kubectl create configmap web", "--from-env-file"),
    ];

    #[test]
    fn a_flag_that_writes_outside_the_sandbox_is_refused() {
        let root = std::env::temp_dir().join(format!("ducky-k8s-{}", crate::api::uuid4()));
        let (work, beside) = (root.join("work"), root.join("beside"));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&beside).unwrap();
        // A link in the sandbox to a folder outside it.
        paths::tests::link_folder(&beside, &work.join("link"));
        let outside = if cfg!(windows) { r"C:\Users\me" } else { "/etc" };
        for (line, flag) in ONE_PATH {
            for path in [outside, "../beside", "a/../../beside", "link/x", "https://example.test/x"] {
                for asked in [format!("{line} {flag} '{path}'"), format!("{line} {flag}='{path}'")] {
                    assert!(check_command(&asked, &work).is_err(), "{asked}");
                }
            }
        }
        // Joined to its flag a path is refused whatever it is.
        for path in [outside, "../beside", "charts"] {
            assert!(check_command(&format!("helm pull shop/web '-d{path}'"), &work).unwrap_err().contains("separate words"), "{path}");
        }
        let _ = std::fs::remove_dir(work.join("link"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_same_flags_work_inside_the_sandbox() {
        for (line, flag) in ONE_PATH {
            let apart = check_command(&format!("{line} {flag} out/x"), &sandbox()).unwrap_or_else(|why| panic!("{line} {flag}: {why}"));
            assert_eq!(Path::new(apart.last().unwrap()), sandbox().join("out/x"), "{line} {flag}");
            let joined = check_command(&format!("{line} {flag}=out/x"), &sandbox()).unwrap();
            assert_eq!(Path::new(joined.last().unwrap().strip_prefix(&format!("{flag}=")).unwrap()), sandbox().join("out/x"), "{line} {flag}");
        }
    }

    #[test]
    fn a_file_read_into_the_cluster_is_one_of_the_sandbox() {
        let outside = if cfg!(windows) { r"C:\Users\me\.ssh\id_rsa" } else { "/home/me/.ssh/id_rsa" };
        for flags in [
            format!("kubectl create configmap x '--from-file={outside}'"),
            format!("kubectl create configmap x --from-file 'key={outside}'"),
            format!("kubectl create configmap x '--from_file=key={outside}'"),
            format!("kubectl create configmap x '--from-file=a.txt,key={outside}'"),
            format!("kubectl apply -f 'a.yaml,{outside}'"),
            format!("helm install web shop/web --values 'a.yaml,{outside}'"),
            format!("helm install web shop/web --set-file 'key={outside}'"),
            format!("helm install web shop/web --set-file 'a=a.txt,key={outside}'"),
            format!("kubectl get pods -o 'go-template-file={outside}'"),
            format!("kubectl get pods '-Aojsonpath-file={outside}'"),
            format!("kubectl get pods -o templatefile --template '{outside}'"),
            "kubectl get pods --kuberc=rc.yaml".into(),
            "kubectl get pods -lapp=x--kuberc=rc.yaml".into(),
            "kubectl get pods --cache-dir --kuberc=rc.yaml".into(),
            "kubectl create -f a.yaml --edit".into(),
            "kubectl get pods --profile=cpu".into(),
            r#"kubectl apply -f '"a,b.yaml"'"#.into(),
        ] {
            assert!(check_command(&flags, &sandbox()).is_err(), "{flags}");
        }
        let full = |file: &str| sandbox().join(file).to_string_lossy().into_owned();
        let last = |line: &str| check_command(line, &sandbox()).unwrap().pop().unwrap();
        assert_eq!(last("kubectl create configmap x --from-file=key=a.txt,b.txt"), format!("--from-file=key={},{}", full("a.txt"), full("b.txt")));
        assert_eq!(last("kubectl apply -f a.yaml,https://example.test/b.yaml"), format!("{},https://example.test/b.yaml", full("a.yaml")));
        assert_eq!(last("helm install web shop/web --set-file script=run.sh"), format!("script={}", full("run.sh").replace('\\', "/")));
        assert_eq!(last("kubectl get pods -o jsonpath='{.items}'"), "jsonpath={.items}");
    }

    #[test]
    fn a_chart_folder_of_the_sandbox_comes_before_a_repository() {
        let dir = std::env::temp_dir().join(format!("ducky-chart-{}", crate::api::uuid4()));
        std::fs::create_dir_all(dir.join("work/chart")).unwrap();
        let chart = |line: &str| check_command(line, &dir).unwrap();
        assert_eq!(Path::new(&chart("helm template web work/chart")[3]), dir.join("work/chart"));
        assert_eq!(chart("helm template web work/other")[3], "work/other", "nothing there: a repository's");
        assert_eq!(chart("helm install work work/chart")[2], "work", "a release's name is no folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pods_own_command_is_left_alone() {
        for line in ["kubectl exec web -- date -d yesterday", "kubectl exec -it web -- psql --cluster main -f /x.sql", "kubectl exec web -i -- sh -c 'cat --edit'"] {
            assert_eq!(check_command(line, &sandbox()).unwrap(), split_command(line).unwrap(), "{line}");
        }
        // A flag that takes `--` as its value would hide the flags behind it.
        for bad in ["kubectl get pods -n -- --server https://10.0.0.1", "kubectl create cm x --from-literal -- --from-file=/etc/passwd"] {
            assert!(check_command(bad, &sandbox()).unwrap_err().contains("before --"), "{bad}");
        }
    }

    #[test]
    fn a_chart_is_found_wherever_it_stands() {
        for bad in [
            "helm install -n shop web ../chart", "helm install --generate-name ../chart", "helm template ../chart", "helm pull shop/web ../../x.tgz", "helm install web charts/../../x",
            "helm install web -- ../chart", "helm repo index ..", "helm repo index /etc", r"helm repo add '..\x' https://example.test",
        ] {
            assert!(check_command(bad, &sandbox()).is_err(), "{bad}");
        }
        for good in ["helm install web shop/web --set image=nginx:1.27 --version 1.2.3", "helm repo add shop https://example.test/charts", "helm repo index charts", "helm repo index --url https://example.test/charts charts"] {
            assert!(check_command(good, &sandbox()).is_ok(), "{good}");
        }
        // A pull without a folder never lands where Ducky runs.
        assert_eq!(made_folders(&check_command("helm pull shop/web", &sandbox()).unwrap()), [sandbox()]);
        assert_eq!(made_folders(&check_command("helm pull shop/web -d charts", &sandbox()).unwrap()), [sandbox().join("charts")], "its own folder stays the only one");
        assert_eq!(made_folders(&check_command("helm template web shop/web --output-dir=out", &sandbox()).unwrap()), [sandbox().join("out")]);
        assert!(made_folders(&check_command("helm list -d", &sandbox()).unwrap()).is_empty());
    }

    #[test]
    fn a_proxy_for_the_clusters_calls_is_refused() {
        for bad in [
            "kubectl --proxy-url=http://1.2.3.4 get pods", "kubectl get pods --proxy-url=http://1.2.3.4", "kubectl get pods --proxy-url http://1.2.3.4",
            "kubectl get pods --proxy_url=http://1.2.3.4", "kubectl --server https://10.0.0.1 get pods",
        ] {
            assert!(check_command(bad, &sandbox()).unwrap_err().contains("this sandbox's own cluster"), "{bad}");
        }
        assert!(check_command("kubectl -n shop get pods", &sandbox()).unwrap_err().contains("write -n after"));
    }

    #[test]
    fn a_letter_that_names_no_file_is_left_alone() {
        for line in ["kubectl logs -f web", "kubectl logs web -fc front --tail=5", "helm list -d -A", "helm list -f web", "helm list -Ad"] {
            assert_eq!(check_command(line, &sandbox()).unwrap(), split_command(line).unwrap(), "{line}");
        }
    }

    #[test]
    fn what_a_command_would_make_is_shown_without_making_it() {
        let shown = |line: &str| shown_first(&check_command(line, &sandbox()).unwrap()).map(|argv| argv.join(" "));
        // Only the file words are taken along, whatever else an apply was given.
        assert_eq!(shown("kubectl apply --server-side -n shop -R -f https://example.test/a.yaml --dry-run=none").unwrap(), "kubectl create -R -f https://example.test/a.yaml -o json --dry-run=client");
        assert_eq!(shown("kubectl create --raw /api/v1/pods -f https://example.test/a.json").unwrap(), "kubectl create -f https://example.test/a.json -o json --dry-run=client");
        // Before the pod's own command, after every flag of the caller's.
        assert_eq!(shown("kubectl create job x --image=busybox --dry-run=none -- date").unwrap(), "kubectl create job x --image=busybox --dry-run=none -o json --dry-run=client -- date");
        assert_eq!(shown("helm upgrade web oci://registry.example/web --install --set").unwrap(), "helm upgrade web oci://registry.example/web --install --set -o json --dry-run=server");
        for none in ["kubectl get pods", "kubectl create namespace shop", "kubectl scale deploy web --replicas=2", "kubectl delete -f https://example.test/a.yaml", "helm list", "helm template web ./web", "helm uninstall web"] {
            assert_eq!(shown(none), None, "{none}");
        }
    }

    #[test]
    fn kept_data_is_never_deleted_by_a_command() {
        for bad in [
            "kubectl delete pvc data-db-0",
            "kubectl delete persistentvolumeclaim/data",
            "kubectl delete pv,svc x",
            "kubectl delete namespace web",
            "kubectl delete persistentvolumeclaims.v1. data",
            "kubectl delete --raw /api/v1/namespaces/default/persistentvolumeclaims/data",
            "kubectl apply -f a.yaml --prune --all",
            "kubectl delete pods --all",
            "kubectl delete deploy web -A",
        ] {
            assert!(check_command(bad, &sandbox()).is_err(), "{bad}");
        }
        assert!(check_command("kubectl delete deploy web", &sandbox()).is_ok());
    }

    #[test]
    fn a_delete_of_files_is_split_into_a_look_and_the_rest() {
        let split = |line: &str| delete_of_files(&check_command(line, &sandbox()).unwrap()).map(|(look, rest)| (look.join(" "), rest.join(" ")));
        let url = "https://example.test/a.yaml";
        assert_eq!(
            split(&format!("kubectl delete -n shop -f {url} --selector=app=web --wait=false")).unwrap(),
            (format!("kubectl create -f {url} -n shop --selector=app=web --validate=false -o json --dry-run=client"), "kubectl delete -n shop --selector=app=web --wait=false".into())
        );
        assert_eq!(split(&format!("kubectl delete -R --filename={url} -nshop")).unwrap().1, "kubectl delete -nshop");
        assert!(split("kubectl delete deploy web").is_none() && split(&format!("kubectl apply -f {url}")).is_none());
    }

    #[test]
    fn a_link_in_a_given_folder_never_leads_out() {
        let root = std::env::temp_dir().join(format!("ducky-k8s-{}", crate::api::uuid4()));
        let (work, beside) = (root.join("work"), root.join("beside"));
        std::fs::create_dir_all(work.join("k8s").join("deep")).unwrap();
        std::fs::create_dir_all(work.join("other")).unwrap();
        std::fs::create_dir_all(&beside).unwrap();
        let lines = ["kubectl apply -f k8s", "kubectl apply -k k8s", "kubectl create configmap x --from-file=k8s", "kubectl create configmap x --from-file=key=k8s", "helm install web ./k8s", "helm template web ./k8s", "helm repo index k8s"];
        // A link that stays in the sandbox is fine, also one that goes round in a circle.
        paths::tests::link_folder(&work.join("k8s"), &work.join("other").join("round"));
        paths::tests::link_folder(&work.join("other"), &work.join("k8s").join("near"));
        for line in lines {
            assert!(check_command(line, &work).is_ok(), "{line}");
        }
        // One that leads out is found however deep, and behind a link that stays inside.
        for at in [work.join("k8s").join("deep").join("out"), work.join("other").join("out")] {
            paths::tests::link_folder(&beside, &at);
            for line in lines {
                assert!(check_command(line, &work).unwrap_err().contains("leads outside this sandbox"), "{line}");
            }
            std::fs::remove_dir(&at).or_else(|_| std::fs::remove_file(&at)).unwrap();
        }
        for link in [work.join("other").join("round"), work.join("k8s").join("near")] {
            std::fs::remove_dir(&link).or_else(|_| std::fs::remove_file(&link)).unwrap();
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_leading_out_is_refused_like_a_symlink() {
        // A junction (mklink /J) leading out of the sandbox must be refused. std's `is_symlink()`
        // does flag a junction too, but the escape check resolves the real target instead of
        // leaning on any reparse classification, so it also catches a `..` or a symlink chain.
        let root = std::env::temp_dir().join(format!("ducky-k8s-{}", crate::api::uuid4()));
        let (work, beside) = (root.join("work"), root.join("beside"));
        std::fs::create_dir_all(work.join("k8s")).unwrap();
        std::fs::create_dir_all(&beside).unwrap();
        paths::tests::link_folder(&beside, &work.join("k8s").join("out"));
        for line in ["kubectl apply -f k8s", "helm install web ./k8s"] {
            assert!(check_command(line, &work).unwrap_err().contains("leads outside this sandbox"), "{line}");
        }
        let _ = std::fs::remove_dir(work.join("k8s").join("out"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn what_a_helm_command_names_is_read_from_it() {
        let read = |line: &str| helm_releases(&check_command(line, &sandbox()).unwrap());
        let words = |list: &[&str]| list.iter().map(|word| word.to_string()).collect::<Vec<_>>();
        assert_eq!(read("helm uninstall web -n shop api --wait"), (words(&["web", "api"]), words(&["-n", "shop"])));
        assert_eq!(read("helm rollback --namespace=shop web 2"), (words(&["web", "2"]), words(&["--namespace=shop"])));
        assert_eq!(read("helm uninstall -nshop web"), (words(&["web"]), words(&["-nshop"])));
        let argv = |line: &str| check_command(line, &sandbox()).unwrap();
        for (line, forced) in [("kubectl apply -f a.yaml --force", true), ("kubectl apply -f a.yaml --force=true", true), ("kubectl apply -f a.yaml --force=false", false), ("kubectl apply -f a.yaml --force-conflicts --server-side", false), ("kubectl delete pod web --force", false)] {
            assert_eq!(is_forced_apply(&argv(line)), forced, "{line}");
        }
    }

    #[test]
    fn a_network_rule_is_named_in_one_sentence() {
        assert_eq!(network_refusal(&BuildNetwork::Open, "/projects/shop", Some("ducky-c1")), None);
        assert_eq!(network_refusal(&BuildNetwork::None, "/projects/shop", None).unwrap(), "shop allows no network. A cluster needs the open rule.");
        assert_eq!(network_refusal(&BuildNetwork::Helper("container:x".into()), "", None).unwrap(), "This project allows only some addresses. A cluster needs the open rule.");
        assert!(network_refusal(&BuildNetwork::None, "shop", Some("ducky-c1")).unwrap().ends_with("Its cluster ducky-c1 is from before the rule: remove it with sandbox_k8s_stop(remove=true)."));
    }

    #[test]
    fn looking_and_removing_never_start_run_or_fetch_anything() {
        let argv = |line: &str| check_command(line, &sandbox()).unwrap();
        for line in ["kubectl get pods -A", "kubectl logs web", "helm list", "helm history web"] {
            assert!(only_looks(&argv(line)) && !only_removes(&argv(line)), "{line}");
        }
        assert!(only_removes(&argv("kubectl delete deploy web")) && !only_looks(&argv("kubectl delete deploy web")));
        for line in [
            "kubectl apply -f a.yaml", "kubectl create deployment web --image=nginx", "kubectl scale deploy web --replicas=3", "kubectl rollout restart deploy web",
            "kubectl exec web -- wget https://example.test", "kubectl get -f https://example.test/a.yaml", "kubectl delete -f https://example.test/a.yaml",
            "helm install web ./web", "helm upgrade web ./web", "helm uninstall web", "helm rollback web 1", "helm pull oci://registry.example/web", "helm template web ./web",
        ] {
            assert!(!only_looks(&argv(line)) && !only_removes(&argv(line)), "{line}");
        }
    }

    #[test]
    fn a_command_is_split_without_a_shell() {
        assert_eq!(split_command(r#"kubectl exec web -- echo "a b" 'c d' e\ f"#).unwrap(), ["kubectl", "exec", "web", "--", "echo", "a b", "c d", "e f"]);
        assert_eq!(split_command("kubectl  get   pods ''").unwrap(), ["kubectl", "get", "pods", ""]);
        assert_eq!(split_command(r#"kubectl apply -f "C:\sandboxes\a b\x.yaml" -f C:\s\y.yaml"#).unwrap()[3..], [r"C:\sandboxes\a b\x.yaml", "-f", r"C:\s\y.yaml"]);
        for bad in ["kubectl get pods; rm -rf /", "kubectl get pods | sh", "kubectl get $(x)", "kubectl get `x`", "kubectl get > f", "kubectl get \"unclosed"] {
            assert!(split_command(bad).is_err(), "{bad}");
        }
    }

    const ALL: [(Os, Arch); 6] =
        [(Os::Windows, Arch::X64), (Os::Windows, Arch::Arm64), (Os::Macos, Arch::X64), (Os::Macos, Arch::Arm64), (Os::Linux, Arch::X64), (Os::Linux, Arch::Arm64)];

    #[test]
    fn each_k8s_tool_has_a_url_and_a_sha256_per_os_and_arch() {
        let base = std::env::temp_dir().join(format!("ducky-k8s-{}", crate::api::uuid4()));
        for name in NAMES {
            for (os, arch) in ALL {
                let rows: Vec<_> = TOOLS.iter().filter(|row| row.name == name && row.os == os && row.arch == arch).collect();
                if (name, os, arch) == ("kind", Os::Windows, Arch::Arm64) {
                    assert!(rows.is_empty(), "kind publishes no windows-arm64 asset (S1.5)");
                    assert_eq!(missing_build(Some(Target { os, arch })).as_deref(), Some("kind has no Windows on Arm build"));
                    continue;
                }
                assert_eq!(rows.len(), 1, "{name} {os:?} {arch:?}");
                let row = rows[0];
                assert!(row.url.starts_with("https://") && row.url.contains(row.version), "{}", row.url);
                assert!(row.sha256.len() == 64 && row.sha256.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{name} {os:?} {arch:?}");
                assert_eq!(row.check.ends_with(".exe"), os == Os::Windows, "{name} {os:?}");
                assert_eq!(row.folder, format!("{name}-{}", row.version));
                assert!(matches!(runtimes::select_in(TOOLS.iter(), name, Some(Target { os, arch }), &base), Ok(Selection::Setup(_))));
            }
        }
        let shas: std::collections::HashSet<_> = TOOLS.iter().map(|row| row.sha256).collect();
        assert_eq!(shas.len(), TOOLS.len(), "every asset has its own checksum");
        for (os, arch) in ALL.into_iter().filter(|pair| *pair != (Os::Windows, Arch::Arm64)) {
            assert_eq!(missing_build(Some(Target { os, arch })), None);
        }
    }

    #[test]
    fn the_tools_live_in_their_own_folder() {
        assert_eq!(k8s_root(), paths::tools_root().join("k8s"));
        assert!(TOOLS.iter().all(|row| row.kind != Kind::File || row.strip.is_empty()));
    }

    #[test]
    fn a_ready_tool_is_used_without_a_download() {
        let base = std::env::temp_dir().join(format!("ducky-k8s-{}", crate::api::uuid4()));
        let target = Some(Target { os: Os::Linux, arch: Arch::X64 });
        std::fs::create_dir_all(base.join("kubectl-1.37.4")).unwrap();
        std::fs::write(base.join("kubectl-1.37.4").join("kubectl"), "").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let found = runtime.block_on(ensure_one("kubectl", target, &base)).unwrap();
        assert_eq!(found, base.join("kubectl-1.37.4").join("kubectl"));
        let _ = std::fs::remove_dir_all(base);
    }
}
