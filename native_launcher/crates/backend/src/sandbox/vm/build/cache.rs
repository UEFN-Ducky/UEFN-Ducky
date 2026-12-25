//! A build cache in a registry repository: a fresh PC takes the layers another one built.
//!
//! Checked in Podman v6.2.1's own builder (`imagebuildah/stage_executor.go`):
//! - Cached layers are pulled with a policy of their own, so the build's `--pull=never` (base
//!   images) doesn't block them.
//! - A cache that can't be reached never fails a build: the step runs instead, and only a debug
//!   line says so. [`notes`] tells the person from what the output does show.
//! - Podman makes the tags itself and refuses a repository that already has one.
//! - A cache that can't be written fails the whole build ([`push_failed`], [`without_write`]).
//!
//! Written layers leave this PC and may hold source code. So a write needs the person's own
//! build and their saved yes for that one repository; an agent only reads. The yes belongs to
//! the chat, as a device's does (`sandbox::devices`), in a file the walls deny to every sandbox.

#![allow(clippy::disallowed_methods)] // disk work is sync code only: `tab` wraps it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use serde_json::{json, Map, Value};

use super::Options;
use crate::api::Api;
use crate::sandbox::panel::refusal;
use crate::sandbox::platform_notice;

type Fields = Map<String, Value>;
/// Chat id to the repositories its builds may write.
type Allowed = BTreeMap<String, BTreeSet<String>>;

const MAX_REPO: usize = 255;
/// What the builder prints for each layer it took from the repository.
const PULLED: &str = "--> Cache pulled from remote ";
/// What it prints before each layer it sends.
const PUSHING: &str = "--> Pushing cache ";
/// Its error when a layer can't be sent.
const PUSH_FAILED: &str = "failed pushing cache to";

pub const AGENT_READS: &str = "An agent's build only reads the cache; writing it is the person's own build in the Sandbox tab. Nothing was built.";
const NO_REPO: &str = "Name the cache repository to write to, like ghcr.io/me/shop-cache.";

/// Who asked for the build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asker {
    /// A click in the Sandbox tab.
    Person,
    Agent,
}

/// One writer at a time: read, change, replace.
static LOCK: Mutex<()> = Mutex::new(());

/// `host/path`, the host with a dot or a port: a short name would mean Docker Hub unsaid.
static REPO: LazyLock<Regex> = LazyLock::new(|| {
    let part = "[a-z0-9]+(?:(?:[._]|__|-+)[a-z0-9]+)*";
    let label = "[a-z0-9](?:[a-z0-9-]*[a-z0-9])?";
    Regex::new(&format!(r"^(?:{label}(?:\.{label})+(?::[0-9]{{1,5}})?|{label}:[0-9]{{1,5}})(?:/{part})+$")).expect("repo")
});

/// `repo` is a bare repository with its registry, or the sentence that says what to change.
pub fn check_repo(repo: &str) -> Result<(), String> {
    let name = repo.rsplit('/').next().unwrap_or_default();
    if repo.contains('@') || (repo.contains('/') && name.contains(':')) {
        return Err(format!("'{repo}' has a tag or a digest. Name the cache repository alone, like ghcr.io/me/shop-cache: the build makes its own tags in it."));
    }
    if repo.len() > MAX_REPO || !REPO.is_match(repo) {
        return Err(format!("'{repo}' is not a cache repository. Give the registry and the name in lowercase, like ghcr.io/me/shop-cache."));
    }
    Ok(())
}

/// The arguments for `podman build`; none when nothing of this group is set. Reading only: a
/// build that writes is refused here, its arguments come from [`for_build`].
#[cfg(test)]
pub fn args(options: &Options) -> Result<Vec<String>, String> {
    if options.cache_write {
        return Err("This build can't write a cache; nothing was built.".into());
    }
    read_args(options)
}

/// Everything this build says about the cache: reading, the login file, and writing when the
/// person asked for this build and allowed `chat` to write to exactly this repository.
pub fn for_build(options: &Options, chat: &str, asker: Asker, login: &Path) -> Result<Vec<String>, String> {
    if options.cache_repo.is_some() || options.cache_write {
        if let Some(later) = platform_notice::later_here("build_cache") {
            return Err(later["error"].as_str().unwrap_or_default().to_string());
        }
    }
    for_build_at(&file(), options, chat, asker, login)
}

fn for_build_at(path: &Path, options: &Options, chat: &str, asker: Asker, login: &Path) -> Result<Vec<String>, String> {
    let mut out = read_args(options)?;
    if let Some(repo) = &options.cache_repo {
        out.extend(login_args(login));
        if options.cache_write {
            if asker == Asker::Agent {
                return Err(AGENT_READS.into());
            }
            if !allowed_at(path, chat).contains(repo) {
                return Err(format!("This project may not write to the cache {repo} yet; nothing was built. Choose 'read and write' for it in the build form."));
            }
            out.extend(["--cache-to".to_string(), repo.clone()]);
        }
    } else if options.cache_write {
        return Err(NO_REPO.into());
    }
    Ok(out)
}

/// The build failed only because the registry didn't take a layer: run it again [`without_write`].
pub fn push_failed(output: &str) -> bool {
    output.contains(PUSH_FAILED)
}

/// The same build arguments without the write.
pub fn without_write(args: &[String]) -> Vec<String> {
    let mut out = args.to_vec();
    while let Some(at) = out.iter().position(|arg| arg == "--cache-to") {
        out.drain(at..(at + 2).min(out.len()));
    }
    out
}

fn read_args(options: &Options) -> Result<Vec<String>, String> {
    let Some(repo) = &options.cache_repo else { return Ok(Vec::new()) };
    check_repo(repo)?;
    Ok(vec!["--layers".into(), "--cache-from".into(), repo.clone()])
}

/// The project's connected registry login for this build. Always given with a cache, an empty
/// one (`{"auths":{}}`) when nothing is connected: without it Podman reads the person's own logins.
pub fn login_args(file: &Path) -> Vec<String> {
    vec!["--authfile".into(), file.to_string_lossy().into_owned()]
}

/// What the build's record says about the cache. `output` is the builder's whole output (of
/// both runs, after a failed write). The builder doesn't say why nothing came, so neither does
/// the note.
pub fn notes(options: &Options, output: &str) -> Vec<String> {
    let Some(repo) = &options.cache_repo else { return Vec::new() };
    // Each line ends in the layer's own key: a second run of the same build counts none twice.
    let layers = |what: &str| output.lines().map(str::trim).filter(|line| line.starts_with(what)).collect::<BTreeSet<_>>().len();
    let mut out = vec![match layers(PULLED) {
        0 => format!("No step came from the cache {repo}: it is empty, has nothing for this build, needs a login or can't be reached. The build went on without it."),
        1 => format!("1 step came from the cache {repo}."),
        n => format!("{n} steps came from the cache {repo}."),
    }];
    if options.cache_write {
        out.push(if push_failed(output) {
            format!("cache not written to {repo}: the registry didn't take it. Check the login and that it may write there.")
        } else if layers(PUSHING) > 0 {
            format!("cache written to {repo}")
        } else {
            format!("nothing new to write to the cache {repo}")
        });
    }
    out
}

// ---------------------------------------------------------------- the person's yes

fn file() -> PathBuf {
    crate::app_data_dir().join("sandbox-build-cache.json")
}

/// The saved yeses; a missing or damaged file is none, so damage never opens anything.
fn read(path: &Path) -> Allowed {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let repos = |v: &Value| -> BTreeSet<String> { v.as_array().into_iter().flatten().filter_map(Value::as_str).filter(|r| check_repo(r).is_ok()).map(String::from).collect() };
    value["write"].as_object().into_iter().flatten().map(|(chat, v)| (chat.clone(), repos(v))).collect()
}

/// Replace `path` with `allowed`: a temp file beside it, then a rename.
fn write(path: &Path, allowed: &Allowed) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("The cache choice could not be saved: {e}");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json!({"v": 1, "write": allowed}).to_string()).map_err(failed)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        failed(e)
    })
}

/// The repositories `chat` may write; none without a chat.
fn allowed_at(path: &Path, chat: &str) -> BTreeSet<String> {
    if chat.is_empty() {
        return BTreeSet::new();
    }
    read(path).remove(chat).unwrap_or_default()
}

fn set_at(path: &Path, chat: &str, repo: &str, on: bool) -> Result<(), String> {
    let _lock = LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut allowed = read(path);
    let mine = allowed.entry(chat.to_string()).or_default();
    if on {
        mine.insert(repo.to_string());
    } else {
        mine.remove(repo);
    }
    allowed.retain(|_, repos| !repos.is_empty());
    write(path, &allowed)
}

/// `sandbox_build_cache(action, repo, chat_id)`: `list`, `allow` or `take_back`; each answers
/// `{write: [repository]}`, what this project's builds may write.
fn answer(path: &Path, args: &Fields) -> Value {
    let said = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim();
    let (action, repo, chat) = (said("action"), said("repo"), said("chat_id"));
    if chat.is_empty() {
        return refusal("invalid", "Name the project's chat (chat_id); nothing was changed.".into(), None);
    }
    if action != "list" {
        if !matches!(action, "allow" | "take_back") {
            return refusal("invalid", format!("'{action}' is not list, allow or take_back; nothing was changed."), None);
        }
        if let Err(why) = check_repo(repo) {
            return refusal("invalid", why, None);
        }
        if let Err(why) = set_at(path, chat, repo, action == "allow") {
            return refusal("unknown", why, None);
        }
    }
    json!({"ok": true, "write": allowed_at(path, chat)})
}

/// The tab's calls: the person's own clicks. No agent tool reaches the allowance.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = platform_notice::later_here("build_cache") {
        return later;
    }
    tokio::task::spawn_blocking(move || answer(&file(), &args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPO_NAME: &str = "ghcr.io/me/shop-cache";

    fn reading(repo: &str) -> Options {
        Options { cache_repo: Some(repo.into()), ..Options::default() }
    }

    #[test]
    fn a_repository_becomes_cache_from_and_nothing_set_adds_nothing() {
        assert_eq!(args(&reading(REPO_NAME)).unwrap(), ["--layers", "--cache-from", REPO_NAME]);
        assert_eq!(args(&Options::default()), Ok(Vec::new()));
        assert_eq!(login_args(Path::new("auth.json")), ["--authfile", "auth.json"]);
        for good in ["docker.io/me/shop", "registry.example.com:5000/a/b_c/d-e.f", "nas:5000/cache"] {
            assert_eq!(check_repo(good), Ok(()), "{good}");
        }
    }

    #[test]
    fn a_repo_with_a_tag_is_refused() {
        for bad in ["ghcr.io/me/shop-cache:v1", "nas:5000/cache:v1", "ghcr.io/me/shop-cache@sha256:abc"] {
            let why = args(&reading(bad)).unwrap_err();
            assert!(why.contains("tag or a digest") && why.contains(bad), "{why}");
        }
    }

    #[test]
    fn a_name_that_is_no_repository_is_refused() {
        let long = format!("ghcr.io/{}", "a".repeat(MAX_REPO));
        for bad in ["", "shop-cache", "me/shop-cache", "localhost/shop", "ghcr.io", "ghcr.io/", "ghcr.io/Me/Shop", "https://ghcr.io/me/x", "ghcr.io/me/../x", "ghcr.io/me/x y", "--tls-verify=false", "-x.io/me/x", "ghcr.io/me/x\n", &long] {
            assert!(args(&reading(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_unreachable_cache_still_builds() {
        // The builder's output when the registry doesn't answer: the steps simply run.
        let offline = "STEP 1/2: FROM alpine\nSTEP 2/2: RUN make\n--> 1a2b3c4d5e6f\n";
        let said = notes(&reading(REPO_NAME), offline);
        assert_eq!(said.len(), 1);
        assert!(said[0].contains(REPO_NAME) && said[0].contains("can't be reached") && said[0].contains("went on without it"), "{said:?}");

        let hit = format!("STEP 1/2: FROM alpine\nSTEP 2/2: RUN make\n{PULLED}{REPO_NAME}:0123abcd\n--> Using cache 1a2b3c4d\n");
        assert_eq!(notes(&reading(REPO_NAME), &hit), ["1 step came from the cache ghcr.io/me/shop-cache."]);
        // A pulled layer counts as a cached step, as one from this PC does.
        assert_eq!(super::super::parse_stages(&hit)[0].cache(), (1, 0, 1));
        assert!(notes(&Options::default(), offline).is_empty());
    }

    // ------------------------------------------------------------ writing

    const LOGIN: &str = "auth.json";

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-build-cache-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("sandbox-build-cache.json")
    }

    fn ask(path: &Path, action: &str, repo: &str, chat: &str) -> Value {
        answer(path, json!({"action": action, "repo": repo, "chat_id": chat}).as_object().unwrap())
    }

    fn writing(repo: &str) -> Options {
        Options { cache_write: true, ..reading(repo) }
    }

    fn asked(path: &Path, options: &Options, chat: &str, asker: Asker) -> Result<Vec<String>, String> {
        for_build_at(path, options, chat, asker, Path::new(LOGIN))
    }

    #[test]
    fn an_agent_never_writes_a_cache() {
        let path = scratch("agent");
        assert_eq!(ask(&path, "allow", REPO_NAME, "shop")["ok"], true);
        // Also not where the person's own builds may.
        assert_eq!(asked(&path, &writing(REPO_NAME), "shop", Asker::Agent), Err(AGENT_READS.into()));
        let read = asked(&path, &reading(REPO_NAME), "shop", Asker::Agent).unwrap();
        assert_eq!(read, ["--layers", "--cache-from", REPO_NAME, "--authfile", LOGIN]);
        // The plain arguments know neither the chat nor who asked: they never write.
        assert!(args(&writing(REPO_NAME)).is_err());
    }

    #[test]
    fn the_allowance_is_for_one_repository() {
        let path = scratch("one");
        assert!(asked(&path, &writing(REPO_NAME), "shop", Asker::Person).unwrap_err().contains("may not write"), "off at first");
        assert_eq!(ask(&path, "list", "", "shop")["write"], json!([]));
        assert!(!path.exists(), "a look writes nothing");

        assert_eq!(ask(&path, "allow", REPO_NAME, "shop")["write"], json!([REPO_NAME]));
        let written = asked(&path, &writing(REPO_NAME), "shop", Asker::Person).unwrap();
        assert_eq!(written, ["--layers", "--cache-from", REPO_NAME, "--authfile", LOGIN, "--cache-to", REPO_NAME]);
        for (repo, chat) in [("ghcr.io/me/other-cache", "shop"), ("ghcr.io/me/shop-cache/x", "shop"), ("ghcr.io/me/shop", "shop"), (REPO_NAME, "blog"), (REPO_NAME, "")] {
            assert!(asked(&path, &writing(repo), chat, Asker::Person).is_err(), "{repo} for {chat:?}");
        }
        assert!(asked(&path, &reading("ghcr.io/me/other-cache"), "shop", Asker::Person).is_ok(), "reading needs no yes");

        assert_eq!(ask(&path, "take_back", REPO_NAME, "shop")["write"], json!([]));
        assert!(asked(&path, &writing(REPO_NAME), "shop", Asker::Person).is_err());
    }

    #[test]
    fn a_bad_allowance_changes_nothing_and_a_damaged_file_allows_nothing() {
        let path = scratch("bad");
        for (action, repo, chat) in [("allow", "ghcr.io/me/shop:v1", "shop"), ("allow", "", "shop"), ("allow", REPO_NAME, ""), ("open", REPO_NAME, "shop")] {
            assert_eq!(ask(&path, action, repo, chat)["code"], "invalid", "{action} {repo} {chat}");
        }
        assert!(!path.exists(), "nothing written");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("{{\"write\": {{\"shop\": [\"{REPO_NAME}\"")).unwrap();
        assert!(asked(&path, &writing(REPO_NAME), "shop", Asker::Person).is_err());
        assert_eq!(asked(&path, &Options { cache_write: true, ..Options::default() }, "shop", Asker::Person), Err(NO_REPO.into()));
        assert_eq!(asked(&path, &Options::default(), "shop", Asker::Person), Ok(Vec::new()), "nothing set adds nothing");
    }

    #[test]
    fn the_history_says_where_the_cache_went() {
        let sent = format!("STEP 1/1: RUN make\n{PUSHING}[{REPO_NAME}]:0123abcd\n--> 1a2b3c4d5e6f\n");
        assert_eq!(notes(&writing(REPO_NAME), &sent)[1], "cache written to ghcr.io/me/shop-cache");
        assert_eq!(notes(&reading(REPO_NAME), &sent).len(), 1, "a build that only reads says nothing of writing");
        assert!(notes(&writing(REPO_NAME), "")[1].starts_with("nothing new to write"));

        // The registry refused: the build runs again without the write, and the record says so.
        let refused = format!("{sent}Error: {PUSH_FAILED} \"//{REPO_NAME}:0123abcd\": denied\n");
        assert!(push_failed(&refused) && !push_failed(&sent));
        assert!(notes(&writing(REPO_NAME), &refused)[1].starts_with("cache not written to ghcr.io/me/shop-cache"));
        let argv: Vec<String> = ["build", "--cache-from", REPO_NAME, "--cache-to", REPO_NAME, "."].map(String::from).to_vec();
        assert_eq!(without_write(&argv), ["build", "--cache-from", REPO_NAME, "."]);
    }

    #[test]
    fn the_file_is_outside_the_sandbox() {
        assert_eq!(file().parent(), Some(crate::app_data_dir().as_path()), "the folder the walls deny");
        assert!(!file().starts_with(crate::sandbox::paths::root()));
    }
}
