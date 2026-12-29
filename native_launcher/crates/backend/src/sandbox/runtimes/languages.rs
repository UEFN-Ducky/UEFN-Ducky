//! The languages a walled program can use: which builds there are, the one a sandbox uses, and
//! the PATH folders and variables it needs. Builds are shared and read-only inside the walls;
//! every cache is in the sandbox. All but the default Node, uv's default Python and Rust live
//! in `<tools>/languages/<name>-<version>`, side by side.
#![allow(clippy::disallowed_methods)] // called in spawn_blocking

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::pins::BUILDS;
use super::{paths, versions, Manifest, Os, Target, PORTABLE, PYTHON_VERSION};
use crate::sandbox::terms::{self, Terms};

/// The folder under the tools root. `paths::tool_bins` doesn't look inside: a version is on a
/// sandbox's PATH only when that sandbox uses it.
pub const FOLDER: &str = "languages";
/// A sandbox's choices, `{"node": "22.24.0"}`, in its own folder.
const CHOICES: &str = "languages.json";
/// The Pythons on offer, the default first. uv downloads them and checks each against the
/// SHA-256 list built into the pinned uv.
pub const PYTHONS: [&str; 3] = [PYTHON_VERSION, "3.13", "3.14"];

#[derive(Debug)]
pub struct Language {
    pub id: &'static str,
    pub title: &'static str,
    /// What `sandbox_run(image=...)` takes where there is no build for this PC.
    pub image: &'static str,
    /// Other names agents use for it.
    also: &'static [&'static str],
}

pub static LANGUAGES: [Language; 9] = [
    Language { id: "node", title: "Node", image: "node:24", also: &["nodejs", "npm"] },
    Language { id: "python", title: "Python", image: "python:3.12", also: &[] },
    Language { id: "go", title: "Go", image: "golang:1.27", also: &["golang"] },
    Language { id: "java", title: "Java", image: "eclipse-temurin:25", also: &["jdk", "openjdk", "temurin"] },
    Language { id: "dotnet", title: ".NET", image: "mcr.microsoft.com/dotnet/sdk:10.0", also: &[".net", "csharp", "c#"] },
    Language { id: "bun", title: "Bun", image: "oven/bun:1", also: &[] },
    Language { id: "deno", title: "Deno", image: "denoland/deno:2.9.10", also: &[] },
    // PHP publishes builds for Windows x64 only.
    Language { id: "php", title: "PHP", image: "php:8.5-cli", also: &[] },
    // Ruby publishes source only; RubyInstaller is an installer or a 7z.
    Language { id: "ruby", title: "Ruby", image: "ruby:3", also: &[] },
];

/// `go`, `golang` or `go@1.26`: the language and the version asked for.
pub fn named(runtime: &str) -> Option<(&'static Language, Option<String>)> {
    let text = runtime.trim().to_lowercase();
    let (name, version) = match text.split_once(['@', ' ', ':']) {
        Some((name, version)) => (name.to_string(), Some(version.trim().to_string()).filter(|v| !v.is_empty())),
        None => (text, None),
    };
    LANGUAGES.iter().find(|l| l.id == name || l.also.contains(&name.as_str())).map(|l| (l, version))
}

/// The pinned builds of `id` for `target`, the default first.
pub fn builds(id: &str, target: Target) -> Vec<&'static Manifest> {
    PORTABLE.iter().chain(BUILDS).filter(|spec| spec.name == id && spec.os == target.os && spec.arch == target.arch).collect()
}

/// The versions on offer for `target`, the default first.
pub fn offered(id: &str, target: Target) -> Vec<&'static str> {
    match id {
        // As before, Ducky's own Python is for Windows; elsewhere a program uses the PC's.
        "python" if target.os == Os::Windows => PYTHONS.to_vec(),
        "python" => Vec::new(),
        _ => builds(id, target).iter().map(|spec| spec.version).collect(),
    }
}

/// The sentence for a language with no build for this PC.
pub fn use_image(language: &Language) -> Value {
    json!({
        "ok": false, "code": "use_image", "image": language.image,
        "error": format!("{} isn't available outside a container here: run {} instead", language.title, language.image),
        "fix": format!("sandbox_run(image='{}', command=...)", language.image),
    })
}

fn is_portable(spec: &Manifest) -> bool {
    PORTABLE.iter().any(|other| other.url == spec.url)
}

/// Where `spec` is unpacked under `root`.
pub fn folder_of(root: &Path, spec: &Manifest) -> PathBuf {
    if is_portable(spec) { root.join(spec.folder) } else { root.join(FOLDER).join(spec.folder) }
}

/// A folder uv installs a Python into: the default beside the other tools, the rest apart, so
/// no sandbox gets a newer one unasked.
pub fn python_home(root: &Path, version: &str) -> PathBuf {
    if version == PYTHON_VERSION { root.join("uv-python") } else { root.join(FOLDER).join(format!("uv-python-{version}")) }
}

/// The folder of an installed `version`, pinned now or replaced since; None when it isn't here.
pub fn installed_at(root: &Path, id: &str, version: &str) -> Option<PathBuf> {
    // The choice stands in a file the sandbox's programs can write: only a plain version.
    if version.is_empty() || version.contains("..") || !version.chars().all(|c| c.is_ascii_alphanumeric() || ".+_-".contains(c)) {
        return None;
    }
    if id == "python" {
        return super::python_in(&python_home(root, version)).and_then(|exe| exe.parent().map(Path::to_path_buf));
    }
    let name = format!("{id}-{}", version.replace('+', "_"));
    [root.join(FOLDER).join(&name), root.join(name)].into_iter().find(|folder| folder.is_dir())
}

// ── the sandbox's choices ───────────────────────────────────────────────────

/// The version of each language `sandbox` uses: what it was last set up with. A sandbox from
/// before the choices file has them in its setup events.
pub fn uses(sandbox: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for event in paths::events(sandbox).iter().filter(|event| event["kind"] == "setup" && event["in_box"] != true) {
        let runtime = event["runtime"].as_str().unwrap_or_default();
        if runtime == "rust" {
            out.insert("rust".to_string(), super::RUST_VERSION.to_string());
        } else if let Some((language, asked)) = named(runtime) {
            let version = event["version"].as_str().map(String::from).or(asked).or_else(|| (language.id == "python").then(|| PYTHON_VERSION.to_string()));
            if let Some(version) = version {
                out.insert(language.id.to_string(), version);
            }
        }
    }
    out.extend(chosen(sandbox));
    out
}

fn chosen(sandbox: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(sandbox.join(CHOICES)).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

/// `sandbox` uses `version` of `id` from now on. Never makes a sandbox.
pub fn remember(sandbox: &Path, id: &str, version: &str) -> Result<(), String> {
    if !sandbox.is_dir() {
        return Ok(());
    }
    let mut all = chosen(sandbox);
    all.insert(id.into(), version.into());
    let (file, part) = (sandbox.join(CHOICES), sandbox.join(format!("{CHOICES}.part")));
    let text = serde_json::to_vec_pretty(&all).map_err(|error| error.to_string())?;
    std::fs::write(&part, text).and_then(|()| std::fs::rename(&part, &file)).map_err(|error| format!("could not save the choice: {error}"))
}

/// What a sandbox's languages add to its environment.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Added {
    /// For the front of PATH.
    pub bins: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// The PATH folders and variables of the languages `sandbox` uses. `tools_as` and `sandbox_as`
/// are the two folders as the program sees them (their drive letters inside Windows' walls,
/// else the folders themselves).
pub fn added(sandbox: &Path, tools_as: &Path, sandbox_as: &Path) -> Added {
    added_in(&paths::tools_root(), &uses(sandbox), tools_as, sandbox_as)
}

fn added_in(root: &Path, uses: &BTreeMap<String, String>, tools_as: &Path, sandbox_as: &Path) -> Added {
    let mut out = Added::default();
    for (id, version) in uses {
        let Some(folder) = installed_at(root, id, version) else { continue };
        let Ok(inside) = folder.strip_prefix(root) else { continue };
        let seen: PathBuf = tools_as.join(inside);
        let bin = if folder.join("bin").is_dir() && id != "dotnet" && id != "php" { seen.join("bin") } else { seen.clone() };
        out.bins.push(text(&bin));
        if id == "python" && cfg!(windows) {
            out.bins.push(text(&seen.join("Scripts")));
        }
        out.env.extend(variables(id, &seen, sandbox_as));
    }
    out
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// What `id` needs to find its own folder and to keep every cache in the sandbox.
fn variables(id: &str, home: &Path, sandbox: &Path) -> Vec<(String, String)> {
    let at = |rel: &str| text(&rel.split('/').fold(sandbox.to_path_buf(), |path, part| path.join(part)));
    let list: Vec<(&str, String)> = match id {
        "go" => vec![("GOPATH", at("home/go")), ("GOMODCACHE", at("home/go/pkg/mod")), ("GOCACHE", at("appdata/Local/go-build"))],
        "java" => vec![
            ("JAVA_HOME", text(home)),
            // Java asks the system for the home folder, never HOME or USERPROFILE: without this
            // Maven and Gradle look for the person's real one, which the walls keep closed.
            ("JAVA_TOOL_OPTIONS", format!("\"-Duser.home={}\" \"-Djava.io.tmpdir={}\"", at("home"), at("temp"))),
            ("GRADLE_USER_HOME", at("home/.gradle")),
        ],
        "dotnet" => vec![
            ("DOTNET_ROOT", text(home)),
            ("DOTNET_CLI_HOME", at("home")),
            ("NUGET_PACKAGES", at("home/.nuget/packages")),
            ("NUGET_HTTP_CACHE_PATH", at("appdata/Local/nuget-cache")),
            ("DOTNET_CLI_TELEMETRY_OPTOUT", "1".into()),
            ("DOTNET_NOLOGO", "1".into()),
            ("DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "1".into()),
            // Would write a certificate into the person's own store.
            ("DOTNET_GENERATE_ASPNET_CERTIFICATE", "false".into()),
            ("DOTNET_ADD_GLOBAL_TOOLS_TO_PATH", "false".into()),
            ("DOTNET_CLI_WORKLOAD_UPDATE_NOTIFY_DISABLE", "1".into()),
        ],
        "bun" => vec![("BUN_INSTALL", at("home/.bun")), ("BUN_INSTALL_CACHE_DIR", at("appdata/Local/bun-cache"))],
        "deno" => vec![("DENO_DIR", at("appdata/Local/deno")), ("DENO_INSTALL_ROOT", at("home/.deno")), ("DENO_NO_UPDATE_CHECK", "1".into())],
        "php" => vec![("COMPOSER_HOME", at("home/.composer")), ("COMPOSER_CACHE_DIR", at("appdata/Local/composer-cache"))],
        _ => Vec::new(),
    };
    list.into_iter().map(|(key, value)| (key.to_string(), value)).collect()
}

/// [`variables`] as lines of a shell script, for a language unpacked at `home` in a Linux box whose
/// sandbox is at `sandbox`. A variable that is set already stays.
pub fn box_lines(id: &str, home: &str, sandbox: &str) -> String {
    let mut all = variables(id, Path::new(home), Path::new(sandbox));
    if id == "dotnet" {
        // The box images have no ICU, and without it .NET stops at once.
        all.push(("DOTNET_SYSTEM_GLOBALIZATION_INVARIANT".into(), "1".into()));
    }
    // Joined on this PC: Windows writes its own separator.
    all.iter().map(|(key, value)| format!("[ -n \"${{{key}+set}}\" ] || export {key}={}", crate::sandbox::vm::names::sh_quote(&value.replace('\\', "/")))).collect::<Vec<_>>().join("\n")
}

// ── setting one up ──────────────────────────────────────────────────────────

/// What [`pick`] decided, with the sentence that says why.
#[derive(Debug, PartialEq, Eq)]
pub struct Pick {
    pub version: &'static str,
    pub note: Option<String>,
}

/// The version of `language` to use: the one named in the call, else what a project file says,
/// else the default. None: no build for this PC.
pub fn pick(language: &Language, target: Target, named: Option<&str>, asked: Option<&versions::Asked>) -> Option<Pick> {
    let offered = offered(language.id, target);
    let (range, who) = match (named, asked) {
        (Some(version), _) => (version.to_string(), None),
        (None, Some(asked)) => (asked.range.clone(), Some(asked)),
        (None, None) => ("*".into(), None),
    };
    let (at, fits) = versions::choose(&offered, &range)?;
    let version = offered[at];
    let title = language.title;
    let note = match (who, fits) {
        (Some(asked), true) => Some(format!("{} says {}: {title} {version} is used in this sandbox", asked.file, asked.says)),
        (Some(asked), false) => Some(format!("{} says {}, which Ducky doesn't have: {title} {version} is the nearest and is used in this sandbox", asked.file, asked.says)),
        (None, true) => None,
        (None, false) => Some(format!("Ducky doesn't have {title} {range}: {title} {version} is the nearest and is used in this sandbox (there are {})", offered.join(", "))),
    };
    Some(Pick { version, note })
}

/// The publisher's terms that using this language's build accepts. Only .NET's for Windows: for
/// Linux (in Ducky's VM too) and the Mac, Microsoft gives it under the MIT license.
pub fn terms_of(id: &str, target: Target) -> Option<&'static Terms> {
    (id == "dotnet" && target.os == Os::Windows).then_some(&terms::DOTNET)
}

/// Those terms while `version` is not here yet and nobody on this PC agreed (`agreed` keeps it).
fn due_in(root: &Path, agreed: &Path, id: &str, target: Target, version: &str) -> Option<&'static Terms> {
    let terms = terms_of(id, target)?;
    let spec = builds(id, target).into_iter().find(|spec| spec.version == version)?;
    (!folder_of(root, spec).join(spec.check).is_file() && !terms.agreed_in(agreed)).then_some(terms)
}

/// [`due_in`] on this PC.
pub async fn due(id: &'static str, target: Target, version: &str) -> Option<&'static Terms> {
    let version = version.to_string();
    tokio::task::spawn_blocking(move || due_in(&paths::tools_root(), &terms::file(), id, target, &version)).await.ok().flatten()
}

/// The terms to agree to before [`setup`] downloads what `runtime` means for `sandbox`.
pub fn terms_due(sandbox: Option<&Path>, runtime: &str) -> Option<&'static Terms> {
    let target = Target::current()?;
    let (language, version) = named(runtime)?;
    terms_of(language.id, target)?;
    let asked = sandbox.filter(|_| version.is_none()).and_then(|dir| versions::asked_in(language.id, dir));
    let picked = pick(language, target, version.as_deref(), asked.as_ref())?;
    due_in(&paths::tools_root(), &terms::file(), language.id, target, picked.version)
}

/// Makes `language` ready and `sandbox` use it (None: only makes it ready).
pub async fn setup(sandbox: Option<PathBuf>, language: &'static Language, version: Option<String>) -> Value {
    let Some(target) = Target::current() else { return use_image(language) };
    let look = sandbox.clone();
    let picked = tokio::task::spawn_blocking(move || {
        let asked = look.filter(|_| version.is_none()).and_then(|dir| versions::asked_in(language.id, &dir));
        pick(language, target, version.as_deref(), asked.as_ref())
    })
    .await
    .ok()
    .flatten();
    let Some(picked) = picked else {
        // Not on this system before either: the old answers stay.
        return match language.id {
            "node" => super::setup_pinned("node").await,
            "python" => super::setup_python(PYTHON_VERSION).await,
            _ => use_image(language),
        };
    };
    let mut out = install(language.id, target, picked.version).await;
    if out["ok"] != true {
        return out;
    }
    if let Some(sandbox) = sandbox {
        let (id, version) = (language.id, picked.version);
        let saved = tokio::task::spawn_blocking(move || remember(&sandbox, id, version)).await.map_err(|error| error.to_string()).and_then(|done| done);
        if let Err(error) = saved {
            return json!({"ok": false, "error": error});
        }
    }
    if let Some(note) = picked.note {
        out["note"] = json!(note);
    }
    out
}

/// Downloads one version on offer, or says it is ready.
pub async fn install(id: &'static str, target: Target, version: &str) -> Value {
    if id == "python" {
        return super::setup_python(version).await;
    }
    let Some(spec) = builds(id, target).into_iter().find(|spec| spec.version == version) else {
        return json!({"ok": false, "error": format!("{id} {version} is not on offer for this PC")});
    };
    if is_portable(spec) {
        return super::setup_pinned(id).await;
    }
    let _held = super::LOCK.lock().await;
    let folder = folder_of(&paths::tools_root(), spec);
    let there = folder.join(spec.check);
    if tokio::task::spawn_blocking(move || there.is_file()).await.unwrap_or(false) {
        return json!({"ok": true, "runtime": id, "path": folder.to_string_lossy(), "version": spec.version, "already": true});
    }
    // Whoever asks, a kit and a template too: no download without the person's yes.
    if let Some(terms) = due(id, target, spec.version).await {
        return terms.refusal();
    }
    super::place(spec, paths::tools_root().join(FOLDER), None).await
}

/// Each installed language, by id: the default version when it is here, else the newest.
pub fn ready(root: &Path, target: Target) -> Map<String, Value> {
    let mut out = Map::new();
    for language in LANGUAGES.iter().filter(|l| !matches!(l.id, "node" | "python")) {
        let here: Vec<&Manifest> = builds(language.id, target).into_iter().filter(|spec| folder_of(root, spec).join(spec.check).is_file()).collect();
        let versions: Vec<&str> = here.iter().map(|spec| spec.version).collect();
        if let Some((at, _)) = versions::choose(&versions, "*") {
            out.insert(language.id.into(), json!(folder_of(root, here[at]).to_string_lossy()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::{Arch, Kind};
    use super::*;

    const WINDOWS: Target = Target { os: Os::Windows, arch: Arch::X64 };
    const TARGETS: [Target; 6] = [
        WINDOWS,
        Target { os: Os::Windows, arch: Arch::Arm64 },
        Target { os: Os::Linux, arch: Arch::X64 },
        Target { os: Os::Linux, arch: Arch::Arm64 },
        Target { os: Os::Macos, arch: Arch::X64 },
        Target { os: Os::Macos, arch: Arch::Arm64 },
    ];

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-languages-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn language(id: &str) -> &'static Language {
        named(id).unwrap().0
    }

    fn put(file: PathBuf) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "x").unwrap();
    }

    #[test]
    fn each_has_a_hash_for_every_target() {
        for spec in BUILDS {
            assert!(super::super::pinned(spec), "{spec:?}");
            assert_eq!(spec.folder, format!("{}-{}", spec.name, spec.version.replace('+', "_")), "{spec:?}");
            assert_eq!(spec.kind == Kind::Zip, spec.url.ends_with(".zip"), "{spec:?}");
            assert_eq!(spec.os == Os::Windows, spec.check.ends_with(".exe"), "{spec:?}");
            assert!(spec.version.split('+').all(|part| spec.url.contains(part)), "{spec:?}");
        }
        let mut hashes: Vec<&str> = BUILDS.iter().map(|spec| spec.sha256).collect();
        hashes.sort_unstable();
        hashes.dedup();
        assert_eq!(hashes.len(), BUILDS.len(), "every build has its own hash");
        for language in LANGUAGES.iter().filter(|l| l.id != "python") {
            for target in TARGETS {
                let count = builds(language.id, target).len();
                let none = match language.id {
                    "ruby" => true,
                    "php" => target != WINDOWS,
                    // Temurin's newest Windows ARM64 builds lag behind: the image there.
                    "java" => target == TARGETS[1],
                    _ => false,
                };
                assert_eq!(count, if none { 0 } else { count.clamp(2, 3) }, "{} {target:?}", language.id);
            }
        }
    }

    /// The wrong processor's build would run emulated or not at all.
    #[test]
    fn each_build_is_for_the_processor_it_is_listed_under() {
        for spec in BUILDS {
            let file = spec.url.rsplit('/').next().unwrap().to_lowercase();
            let arm = file.contains("arm64") || file.contains("aarch64");
            assert_eq!(arm, spec.arch == Arch::Arm64, "{file}");
            let mac = ["darwin", "_mac_", "-osx-"].iter().any(|word| file.contains(word));
            assert_eq!(mac, spec.os == Os::Macos, "{file}");
        }
        // The same versions, the default first, whatever the Mac; a JDK's own home, not its bundle.
        for language in LANGUAGES.iter().filter(|l| !matches!(l.id, "node" | "python")) {
            assert_eq!(offered(language.id, TARGETS[4]), offered(language.id, TARGETS[2]), "{}", language.id);
            assert_eq!(offered(language.id, TARGETS[5]), offered(language.id, TARGETS[4]), "{}", language.id);
        }
        assert_eq!(offered("node", TARGETS[5])[0], PORTABLE[0].version);
        assert!(TARGETS[4..].iter().all(|mac| builds("java", *mac).iter().all(|spec| spec.strip.ends_with("/Contents/Home"))));
    }

    #[test]
    fn the_terms_are_shown_once_before_the_first_download() {
        let root = scratch();
        let agreed = root.join("terms.json");
        let due = |id: &str, target: Target, version: &str| due_in(&root, &agreed, id, target, version);
        let versions: Vec<&str> = builds("dotnet", WINDOWS).iter().map(|spec| spec.version).collect();
        assert_eq!(versions.len(), 2);
        for version in &versions {
            let asked = due("dotnet", WINDOWS, version).expect("asked before the download");
            assert!(asked.sentence().contains("Microsoft's .NET SDK") && asked.sentence().ends_with(asked.url));
        }
        // Microsoft's Linux build, which a sandbox in the VM gets, and the Mac's are MIT; no other
        // language has any.
        for version in &versions {
            assert!(TARGETS[2..].iter().all(|target| due("dotnet", *target, version).is_none()));
        }
        for language in LANGUAGES.iter().filter(|l| l.id != "dotnet") {
            assert!(offered(language.id, WINDOWS).iter().all(|version| due(language.id, WINDOWS, version).is_none()), "{}", language.id);
        }
        // One that is here is used without a word.
        let here = builds("dotnet", WINDOWS)[0];
        put(folder_of(&root, here).join(here.check));
        assert!(due("dotnet", WINDOWS, here.version).is_none() && due("dotnet", WINDOWS, versions[1]).is_some());
        // After one yes nothing asks: no other version, no other sandbox, no other processor.
        terms::DOTNET.agree_in(&agreed).unwrap();
        for version in &versions {
            assert!(due("dotnet", WINDOWS, version).is_none() && due("dotnet", TARGETS[1], version).is_none());
        }
        // The download asks it too, before it fetches anything.
        let product = include_str!("languages.rs").split("mod tests {").next().unwrap();
        let install = &product[product.find("pub async fn install(").unwrap()..];
        assert!(install.find("due(id, target, spec.version)").unwrap() < install.find("super::place(").unwrap());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_missing_build_names_the_image() {
        let ruby = use_image(language("ruby"));
        assert_eq!(ruby["error"], "Ruby isn't available outside a container here: run ruby:3 instead");
        assert_eq!((ruby["ok"].clone(), ruby["image"].clone()), (json!(false), json!("ruby:3")));
        for target in TARGETS {
            assert_eq!(pick(language("ruby"), target, None, None), None);
        }
        assert_eq!(pick(language("php"), TARGETS[2], None, None), None);
        assert!(LANGUAGES.iter().all(|l| l.image.contains(':')), "an exact image, never latest");
    }

    #[test]
    fn a_name_may_carry_its_version() {
        assert_eq!(named("go").map(|(l, v)| (l.id, v)), Some(("go", None)));
        assert_eq!(named(" Golang@1.26 ").map(|(l, v)| (l.id, v)), Some(("go", Some("1.26".into()))));
        assert_eq!(named("java 21").map(|(l, v)| (l.id, v)), Some(("java", Some("21".into()))));
        assert_eq!(named(".NET").map(|(l, v)| (l.id, v)), Some(("dotnet", None)));
        assert!(named("cobol").is_none() && named("").is_none() && named("rust").is_none());
    }

    #[test]
    fn the_projects_file_picks_and_the_answer_says_so() {
        let node = language("node");
        let says = |text: &str| versions::Asked { file: ".nvmrc", says: text.into(), range: text.into() };
        let picked = pick(node, WINDOWS, None, Some(&says("22"))).unwrap();
        assert_eq!(picked.note.unwrap(), format!(".nvmrc says 22: Node {} is used in this sandbox", picked.version));
        assert!(picked.version.starts_with("22."));
        // One Ducky doesn't have: the nearest, by name.
        let near = pick(node, WINDOWS, None, Some(&says("22.1.0"))).unwrap();
        assert!(near.version.starts_with("22.") && near.note.unwrap().contains("which Ducky doesn't have"));
        // The call goes before the file; nothing asked is the default, without a word.
        assert!(pick(node, WINDOWS, Some("26"), Some(&says("22"))).unwrap().version.starts_with("26."));
        assert_eq!(pick(node, WINDOWS, None, None), Some(Pick { version: PORTABLE[0].version, note: None }));
        assert_eq!(pick(language("python"), WINDOWS, None, None).unwrap().version, PYTHON_VERSION);
    }

    #[test]
    fn the_cache_is_in_the_sandbox() {
        let (home, sandbox) = (Path::new("tools-seen"), Path::new("sandbox-seen"));
        // Values that are no path.
        let plain = ["1", "false"];
        for language in LANGUAGES.iter().filter(|l| !matches!(l.id, "node" | "python" | "ruby")) {
            let env = variables(language.id, home, sandbox);
            let caches = env.iter().filter(|(_, value)| value.contains("sandbox-seen")).count();
            assert!(caches >= 1, "{}: {env:?}", language.id);
            for (key, value) in &env {
                let own = matches!(key.as_str(), "JAVA_HOME" | "DOTNET_ROOT") && value == "tools-seen";
                assert!(own || plain.contains(&value.as_str()) || value.contains("sandbox-seen"), "{key}={value}");
            }
        }
        let has = |id: &str, key: &str| variables(id, home, sandbox).iter().any(|(k, _)| k == key);
        assert!(has("go", "GOPATH") && has("java", "JAVA_HOME") && has("dotnet", "DOTNET_ROOT") && has("dotnet", "DOTNET_CLI_TELEMETRY_OPTOUT"));
    }

    #[test]
    fn each_sandbox_gets_the_version_it_uses() {
        let dir = scratch();
        let (root, one, two) = (dir.join("tools"), dir.join("one"), dir.join("two"));
        put(root.join("languages/node-22.24.0/bin/node"));
        put(root.join("languages/node-26.15.1/bin/node"));
        for (sandbox, version) in [(&one, "22.24.0"), (&two, "26.15.1")] {
            std::fs::create_dir_all(sandbox).unwrap();
            remember(sandbox, "node", version).unwrap();
            let got = added_in(&root, &uses(sandbox), Path::new("T"), Path::new("S"));
            assert_eq!(got.bins, [text(&Path::new("T").join("languages").join(format!("node-{version}")).join("bin"))]);
        }
        // Set up again: the newest choice counts, the other languages stay.
        remember(&one, "go", "1.27.5").unwrap();
        remember(&one, "node", "26.15.1").unwrap();
        assert_eq!(uses(&one), BTreeMap::from([("go".to_string(), "1.27.5".to_string()), ("node".to_string(), "26.15.1".to_string())]));
        // Nothing chosen adds nothing, and a chat without a sandbox gets none made.
        assert_eq!(added_in(&root, &BTreeMap::new(), Path::new("T"), Path::new("S")), Added::default());
        remember(&dir.join("gone"), "node", "22.24.0").unwrap();
        assert!(!dir.join("gone").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_choice_written_from_inside_never_leaves_the_tools() {
        let dir = scratch();
        put(dir.join("elsewhere/bin/node"));
        put(dir.join("tools/languages/node-1/bin/node"));
        let root = dir.join("tools");
        for bad in ["1/../../../elsewhere", "1\\..", "..", "", "/etc"] {
            assert_eq!(installed_at(&root, "node", bad), None, "{bad:?}");
        }
        assert!(installed_at(&root, "node", "1").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
}
