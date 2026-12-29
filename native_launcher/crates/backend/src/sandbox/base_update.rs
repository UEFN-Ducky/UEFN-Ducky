//! Notices when a newer version of an image's base exists.
//!
//! For every image Ducky built, the bases in its Dockerfile (`build::base_images`) are compared
//! with what the registry serves under the same tag now. Only the manifest is read, never a
//! layer: nothing is pulled. A base pinned by digest is left alone, and a registry that doesn't
//! answer says `unknown`, never "up to date".
//!
//! The tab asks as often as it likes: the answer is kept for a day (an hour when something was
//! unknown) and checked again only on `refresh`, or when a build made an image the answer
//! doesn't know. The check on its own never wakes a sleeping VM; the person's click does.

#![allow(clippy::disallowed_methods)] // the file and podman work is sync; `tab` and `agent` wrap it in spawn_blocking

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::panel::refusal;
use super::registry::{host_platform, podman_runner, Reference, Runner};
use super::tools::{agent_actions, agent_reads};
use super::vm::build::base_images;
use super::vm::{self, run_image, EngineState, OwnerKey};
use super::{builds, containers, paths, platform_notice};
use crate::api::Api;

type Fields = Map<String, Value>;

const DAY_S: f64 = 86_400.0;
/// An answer with something unknown in it is asked again sooner.
const RETRY_S: f64 = 3_600.0;
const LOOKUP: Duration = Duration::from_secs(30);
/// Bases looked up in one check: each is a request to its registry.
const MAX_LOOKUPS: usize = 40;

/// One at a time: two open tabs make one check.
static CHECKING: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    /// The registry serves another build under this tag.
    Update,
    Current,
    /// Named by digest: it never moves, on purpose.
    Pinned,
    Unknown,
}

/// An image Ducky built and the bases its Dockerfile names.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Built {
    chat: String,
    /// `localhost/ducky-<short>/shop:1`, as the image list shows it.
    image: String,
    job: String,
    /// As written, and the full name the registry knows.
    bases: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Item {
    chat: String,
    image: String,
    /// The build to do again (`sandbox_build_history`'s id).
    job: String,
    base: String,
    state: State,
    /// The sentence the tab shows.
    said: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Kept {
    /// Unix seconds.
    at: f64,
    items: Vec<Item>,
    /// The builds the check covered: another set of builds needs a new check.
    jobs: Vec<String>,
}

impl Kept {
    fn fresh(&self, now: f64, built: &[Built]) -> bool {
        let keep = if self.items.iter().any(|item| item.state == State::Unknown) { RETRY_S } else { DAY_S };
        self.at > 0.0 && (0.0..keep).contains(&(now - self.at)) && self.jobs == jobs(built)
    }
}

fn jobs(built: &[Built]) -> Vec<String> {
    let mut out: Vec<String> = built.iter().map(|b| b.job.clone()).collect();
    out.sort();
    out
}

// ---------------------------------------------------------------- what was built

/// The image's name with its tag (`latest` when the build named none), as Podman lists it.
fn listed_name(target: &str) -> String {
    let tagged = target.rsplit('/').next().is_some_and(|name| name.contains(':'));
    format!("localhost/{target}{}", if tagged { "" } else { ":latest" })
}

/// The Dockerfile `chat`'s recorded build read: the one it named, else the context's own.
fn dockerfile(chat: &str, record: &builds::Record) -> Option<String> {
    let sandbox = paths::sandbox_dir(chat, false).ok();
    // Named from the sandbox on; a build from before that was kept has none.
    let named = record.asked.get("dockerfile").zip(sandbox).map(|(name, sandbox)| sandbox.join(name)).filter(|file| paths::is_sandbox_path(file, chat));
    let usual = ["Containerfile", "Dockerfile"].map(|name| Path::new(&record.context).join(name));
    named.into_iter().chain(usual).find_map(|file| std::fs::read_to_string(file).ok())
}

/// The newest good build of each of the chat's images, with the bases that come from a registry.
fn built_by(chat: &str, hist: &builds::History, read: &dyn Fn(&builds::Record) -> Option<String>) -> Vec<Built> {
    let owner = OwnerKey::new(chat, chat);
    let mut newest = BTreeMap::new();
    for record in hist.records.iter().filter(|r| r.result == "succeeded") {
        newest.insert(record.target.clone(), record);
    }
    newest
        .into_iter()
        .filter_map(|(target, record)| {
            // A base from an argument is the builder's to fill in; the chat's own builds have no registry.
            let bases: Vec<(String, String)> = base_images(&read(record)?)
                .into_iter()
                .filter(|base| !base.contains('$'))
                .filter_map(|base| containers::run_name(&owner, &base, hist).ok().map(|full| (base, full)))
                .filter(|(_, full)| !Reference::parse(full).is_local())
                .collect();
            (!bases.is_empty()).then(|| Built { chat: chat.into(), image: listed_name(&target), job: record.job.clone(), bases })
        })
        .collect()
}

fn all_built() -> Vec<Built> {
    builds::chats().iter().flat_map(|chat| built_by(chat, &builds::history(chat), &|record| dockerfile(chat, record))).collect()
}

// ---------------------------------------------------------------- the comparison

/// What the VM's store knows of a base: its id and every manifest digest it was pulled under.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Local {
    id: String,
    digests: Vec<String>,
}

fn bare(digest: &str) -> &str {
    digest.trim().trim_start_matches("sha256:")
}

/// `{{.Id}}|{{.Digest}}|<name>@<digest> …`
fn parse_local(out: &str) -> Option<Local> {
    let mut fields = out.trim().split('|');
    let id = bare(fields.next()?).to_string();
    let mut digests = vec![bare(fields.next()?).to_string()];
    digests.extend(fields.next().unwrap_or_default().split_whitespace().filter_map(|named| named.split_once('@')).map(|(_, digest)| bare(digest).to_string()));
    digests.retain(|digest| !digest.is_empty());
    (!id.is_empty()).then_some(Local { id, digests })
}

/// Whether the registry's manifest names another image than `local`; None = it can't be told.
fn moved(local: &Local, manifest: &Value, platform: &str) -> Option<bool> {
    if let Some(list) = manifest["manifests"].as_array() {
        // An index: the entry for this PC's platform is what a pull would bring.
        let ours = list.iter().find(|m| format!("{}/{}", m["platform"]["os"].as_str().unwrap_or_default(), m["platform"]["architecture"].as_str().unwrap_or_default()) == platform)?;
        let digest = bare(ours["digest"].as_str()?);
        return (!local.digests.is_empty()).then(|| !local.digests.iter().any(|have| have == digest));
    }
    // One image: its config's digest is the image id.
    manifest["config"]["digest"].as_str().map(|config| bare(config) != local.id)
}

/// `shop:1` out of `localhost/ducky-1a2b3c4d/shop:1`.
fn short_name(image: &str) -> &str {
    image.rsplit('/').next().unwrap_or(image)
}

fn is_offline(said: &str) -> bool {
    let said = said.to_lowercase();
    ["no such host", "network is unreachable", "dial tcp", "connection refused", "i/o timeout", "timed out"].iter().any(|word| said.contains(word))
}

/// One base looked up: its state and, when unknown, why.
fn look_up(run: &Runner, auth: &str, full: &str, platform: &str) -> (State, String) {
    let local: Vec<String> = ["image", "inspect", "--format", "{{.Id}}|{{.Digest}}|{{range .RepoDigests}}{{.}} {{end}}", full].map(String::from).into();
    let local = match run(&local, LOOKUP) {
        Ok((true, out, _)) => parse_local(&out),
        _ => None,
    };
    let Some(local) = local else { return (State::Unknown, "it is no longer on this PC".into()) };
    // Ducky's own empty login file: the person's Podman logins are never read.
    let remote: Vec<String> = ["manifest", "inspect", "--authfile", auth, full].map(String::from).into();
    match run(&remote, LOOKUP) {
        Ok((true, out, _)) => match serde_json::from_str::<Value>(&out).ok().and_then(|manifest| moved(&local, &manifest, platform)) {
            Some(true) => (State::Update, String::new()),
            Some(false) => (State::Current, String::new()),
            None => (State::Unknown, "the registry's answer doesn't name this PC's platform".into()),
        },
        Ok((false, _, said)) if is_offline(&said) => (State::Unknown, OFFLINE.into()),
        Err(why) if is_offline(&why) => (State::Unknown, OFFLINE.into()),
        _ => (State::Unknown, "the registry didn't show it (it may be private)".into()),
    }
}

const OFFLINE: &str = "the registry isn't answering";

/// Every base of `built` once, whatever number of images use it. After one lookup that found
/// no network the rest are unknown too, without waiting for each.
fn check(run: &Runner, auth: &str, platform: &str, built: &[Built]) -> Vec<Item> {
    let mut known = BTreeMap::<String, (State, String)>::new();
    let (mut offline, mut lookups) = (false, 0);
    let mut out = Vec::new();
    for image in built {
        for (base, full) in &image.bases {
            let (state, why) = known
                .entry(full.clone())
                .or_insert_with(|| {
                    if Reference::parse(full).digest.is_some() {
                        return (State::Pinned, String::new());
                    }
                    if offline {
                        return (State::Unknown, OFFLINE.into());
                    }
                    if lookups >= MAX_LOOKUPS {
                        return (State::Unknown, "too many bases for one check".into());
                    }
                    lookups += 1;
                    let answer = look_up(run, auth, full, platform);
                    offline = answer.1 == OFFLINE;
                    answer
                })
                .clone();
            let name = short_name(&image.image);
            let said = match state {
                State::Update => format!("{base} has a newer build than {name} uses."),
                State::Current => format!("{base} is the newest build."),
                State::Pinned => format!("{base} is pinned by its digest."),
                State::Unknown => format!("Can't tell if {base} has a newer build: {why}."),
            };
            out.push(Item { chat: image.chat.clone(), image: image.image.clone(), job: image.job.clone(), base: base.clone(), state, said });
        }
    }
    out
}

// ---------------------------------------------------------------- the kept answer

fn kept_path() -> std::path::PathBuf {
    crate::app_data_dir().join("sandbox-base-updates.json")
}

fn load(path: &Path) -> Kept {
    std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

fn save(path: &Path, kept: &Kept) -> Result<(), String> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    }
    let part = path.with_extension("json.tmp");
    std::fs::write(&part, serde_json::to_vec(kept).map_err(|error| error.to_string())?).map_err(|error| error.to_string())?;
    std::fs::rename(&part, path).map_err(|error| error.to_string())
}

/// An empty login file for the lookups.
fn no_login() -> Result<String, String> {
    let folder = crate::app_data_dir().join("sandbox").join("registry");
    std::fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
    let path = folder.join("no-login.json");
    std::fs::write(&path, r#"{"auths":{}}"#).map_err(|error| error.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

fn answer(kept: &Kept, stale: bool) -> Value {
    json!({"ok": true, "checked": kept.at, "stale": stale, "items": kept.items})
}

/// Checks `built`, each image in the machine its chat builds in. `wake`: the person asked, so a
/// sleeping machine may start. None = one of them is not up and nobody asked to start it.
fn check_live(built: &[Built], wake: bool) -> Result<Option<Vec<Item>>, Value> {
    let mut by_machine: Vec<(vm::Machine, Vec<Built>)> = Vec::new();
    for image in built {
        let machine = vm::machine_of(&image.chat);
        match by_machine.iter_mut().find(|(known, _)| *known == machine) {
            Some((_, images)) => images.push(image.clone()),
            None => by_machine.push((machine, vec![image.clone()])),
        }
    }
    let mut items = Vec::new();
    for (machine, images) in by_machine {
        match check_in(&machine, &images, wake)? {
            Some(found) => items.extend(found),
            None => return Ok(None),
        }
    }
    Ok(Some(items))
}

/// [`check_live`] for the images of one machine.
fn check_in(machine: &vm::Machine, built: &[Built], wake: bool) -> Result<Option<Vec<Item>>, Value> {
    let engine = vm::production_of(machine);
    let engine = match run_image::ensure_ready(engine.as_deref()) {
        Ok(engine) => engine,
        Err(_) if !wake => return Ok(None),
        Err(why) => return Err(refusal("disconnected", why, None)),
    };
    if !wake && !matches!(engine.state(), EngineState::Ready) {
        return Ok(None);
    }
    let _held = engine.hold();
    if wake {
        engine.wake().map_err(|error| refusal("disconnected", error.to_string(), None))?;
    }
    let auth = no_login().map_err(|why| refusal("unknown", why, None))?;
    Ok(Some(check(&podman_runner(machine.clone()), &auth, &host_platform(), built)))
}

fn updates(refresh: bool) -> Value {
    let _one = CHECKING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (path, built) = (kept_path(), all_built());
    let kept = load(&path);
    if !refresh && kept.fresh(paths::now(), &built) {
        return answer(&kept, false);
    }
    if built.is_empty() {
        return answer(&Kept { at: paths::now(), ..Kept::default() }, false);
    }
    match check_live(&built, refresh) {
        Ok(Some(items)) => {
            let now = Kept { at: paths::now(), items, jobs: jobs(&built) };
            if let Err(why) = save(&path, &now) {
                tracing::warn!("the base image check could not be kept: {why}");
            }
            answer(&now, false)
        }
        // What an image's older build used says nothing about its newer one.
        Ok(None) => {
            let live = jobs(&built);
            answer(&Kept { items: kept.items.into_iter().filter(|item| live.contains(&item.job)).collect(), ..kept }, true)
        }
        Err(refused) => refused,
    }
}

/// The tab's calls; `name` is the panel method. `sandbox_base_updates(refresh=False)` answers
/// `{checked, stale, items: [{image, job, base, state, said}]}`.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = platform_notice::later_here("base_update") {
        return later;
    }
    let refresh = args.get("refresh").and_then(Value::as_bool).unwrap_or(false);
    tokio::task::spawn_blocking(move || updates(refresh)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// An agent's call; `who` says which chat asks: the bases of one image this chat built.
pub async fn agent(args: Value, who: Value) -> Value {
    if let Some(later) = platform_notice::later_here("base_update") {
        return later;
    }
    let Some(me) = agent_reads::caller(&who) else {
        return agent_reads::failed("This tool needs a chat: call it from one.", "no_chat");
    };
    let image = args["image"].as_str().unwrap_or_default().trim().to_string();
    tokio::task::spawn_blocking(move || {
        let hist = builds::history(&me.chat);
        let full = match containers::run_name(&agent_actions::owner(&me), &image, &hist) {
            Ok(full) => full,
            Err(why) => return refusal("not_found", why, None),
        };
        let full = listed_name(full.strip_prefix("localhost/").unwrap_or(&full));
        let mine: Vec<Built> = built_by(&me.chat, &hist, &|record| dockerfile(&me.chat, record)).into_iter().filter(|b| b.image == full).collect();
        if mine.is_empty() {
            return refusal("not_found", format!("No build of {image} with a base from a registry is known in this chat."), Some("Give the tag of an image this chat built."));
        }
        match check_live(&mine, false) {
            Ok(Some(items)) => json!({"ok": true, "image": image, "bases": items.iter().map(|i| json!({"base": i.base, "state": i.state, "said": i.said})).collect::<Vec<_>>()}),
            Ok(None) => refusal("disconnected", "Ducky's Linux VM isn't running, so the base can't be compared.".into(), Some("Run or build something first; that starts the VM.")),
            Err(refused) => refused,
        }
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: &str = "docker.io/library/node:24-slim";

    fn image(name: &str, job: &str, bases: &[&str]) -> Built {
        let bases = bases.iter().map(|b| (b.to_string(), super::super::vm::names::with_registry(b))).collect();
        Built { chat: "c1".into(), image: format!("localhost/ducky-c1/{name}"), job: job.into(), bases }
    }

    /// The store holds every base as id `aaa` under manifest `m-old`; `remote` answers the registry.
    fn podman(remote: Result<Value, &'static str>) -> (Runner, Arc<Mutex<Vec<Vec<String>>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let run: Runner = Box::new(move |args: &[String], _| {
            seen.lock().unwrap().push(args.to_vec());
            Ok(match (args[0].as_str(), &remote) {
                ("image", _) => (true, format!("aaa|sha256:m-old|{NODE}@sha256:m-old {NODE}@sha256:list-old \n"), String::new()),
                (_, Ok(manifest)) => (true, manifest.to_string(), String::new()),
                (_, Err(said)) => (false, String::new(), said.to_string()),
            })
        });
        (run, calls)
    }

    fn index(digest: &str) -> Value {
        json!({"manifests": [
            {"digest": "sha256:other", "platform": {"os": "linux", "architecture": "s390x"}},
            {"digest": format!("sha256:{digest}"), "platform": {"os": "linux", "architecture": "amd64"}},
        ]})
    }

    fn states(items: &[Item]) -> Vec<State> {
        items.iter().map(|i| i.state).collect()
    }

    #[test]
    fn a_moved_tag_is_an_update() {
        let shop = [image("shop:1", "j1", &["node:24-slim"])];
        let (run, calls) = podman(Ok(index("m-new")));
        let items = check(&run, "none.json", "linux/amd64", &shop);
        assert_eq!(states(&items), [State::Update]);
        assert_eq!(items[0].said, "node:24-slim has a newer build than shop:1 uses.");
        assert_eq!((items[0].image.as_str(), items[0].job.as_str()), ("localhost/ducky-c1/shop:1", "j1"));
        // Only the manifest is read: no pull, and the person's own logins stay out of it.
        let calls = calls.lock().unwrap();
        assert!(calls.iter().all(|args| args[0] != "pull"), "{calls:?}");
        assert_eq!(calls[1], ["manifest", "inspect", "--authfile", "none.json", NODE]);
        // The same build under the tag: up to date.
        assert_eq!(states(&check(&podman(Ok(index("m-old"))).0, "", "linux/amd64", &shop)), [State::Current]);
        // A tag with one image and no index is compared by its config.
        for (config, want) in [("sha256:aaa", State::Current), ("sha256:bbb", State::Update)] {
            assert_eq!(states(&check(&podman(Ok(json!({"config": {"digest": config}}))).0, "", "linux/amd64", &shop)), [want]);
        }
    }

    #[test]
    fn a_pinned_base_never_is() {
        let (run, calls) = podman(Ok(index("m-new")));
        let items = check(&run, "", "linux/amd64", &[image("shop:1", "j1", &["node:24-slim@sha256:m-old"])]);
        assert_eq!(states(&items), [State::Pinned]);
        assert!(calls.lock().unwrap().is_empty(), "nothing is asked for it");
    }

    #[test]
    fn offline_says_unknown() {
        let (run, calls) = podman(Err("dial tcp: lookup registry-1.docker.io: no such host"));
        let built = [image("shop:1", "j1", &["node:24-slim", "alpine:3.25"]), image("api:1", "j2", &["node:24-slim"])];
        let items = check(&run, "", "linux/amd64", &built);
        assert_eq!(states(&items), [State::Unknown; 3]);
        assert!(items[0].said.contains("isn't answering"), "{}", items[0].said);
        assert_eq!(calls.lock().unwrap().iter().filter(|a| a[0] == "manifest").count(), 1, "one failed dial is enough");
        // A platform the registry doesn't list, or a private base, is unknown and no update.
        assert_eq!(states(&check(&podman(Ok(index("m-new"))).0, "", "linux/arm64", &built[1..])), [State::Unknown]);
        let private = check(&podman(Err("unauthorized: authentication required")).0, "", "linux/amd64", &built[1..]);
        assert!(private[0].state == State::Unknown && private[0].said.contains("private"));
    }

    #[test]
    fn the_newest_good_build_of_each_image_counts() {
        let record = |target: &str, job: &str, result: &str, context: &str| builds::Record { target: target.into(), job: job.into(), result: result.into(), context: context.into(), ..Default::default() };
        let hist = builds::History {
            last_id: 5,
            records: vec![
                record("ducky-c1/shop:1", "j1", "succeeded", "old"),
                record("ducky-c1/shop:1", "j2", "succeeded", "shop"),
                record("ducky-c1/shop:1", "j3", "failed", "old"),
                record("ducky-c1/own", "j4", "succeeded", "own"),
                record("ducky-c1/gone:1", "j5", "succeeded", "gone"),
            ],
        };
        let read = |record: &builds::Record| match record.context.as_str() {
            "shop" => Some("FROM node:24-slim AS build\nFROM $BASE\nFROM build\n".to_string()),
            "own" => Some("FROM ducky-c1/shop:1\nFROM alpine\n".to_string()),
            "old" => Some("FROM debian:12\n".to_string()),
            _ => None,
        };
        let built = built_by("c1", &hist, &read);
        let shown: Vec<(&str, &str, Vec<&str>)> = built.iter().map(|b| (b.image.as_str(), b.job.as_str(), b.bases.iter().map(|(_, full)| full.as_str()).collect())).collect();
        assert_eq!(shown, [("localhost/ducky-c1/own:latest", "j4", vec!["docker.io/library/alpine"]), ("localhost/ducky-c1/shop:1", "j2", vec![NODE])]);
    }

    #[test]
    fn a_build_with_a_file_of_another_name_is_read_from_that_file() {
        let chat = format!("c1-base-{}", crate::api::uuid4());
        let app = paths::root().join(&chat).join("work").join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("Dockerfile"), "FROM alpine:3\n").unwrap();
        std::fs::write(app.join("prod.Dockerfile"), "FROM debian:12\n").unwrap();
        let mut record = builds::Record { context: app.to_string_lossy().into_owned(), ..Default::default() };
        let first = |record: &builds::Record| dockerfile(&chat, record).unwrap();
        assert_eq!(first(&record), "FROM alpine:3\n", "a record from before the name was kept");
        record.asked.insert("dockerfile".into(), "work/app/prod.Dockerfile".into());
        assert_eq!(first(&record), "FROM debian:12\n");
        record.asked.insert("dockerfile".into(), "../elsewhere/Dockerfile".into());
        assert_eq!(first(&record), "FROM alpine:3\n", "never a file outside the sandbox");
        let _ = std::fs::remove_dir_all(paths::root().join(&chat));
    }

    #[test]
    fn the_answer_is_kept_for_a_day_and_until_the_next_build() {
        let shop = [image("shop:1", "j1", &["node:24-slim"])];
        let item = |state| Item { chat: "c1".into(), image: "i".into(), job: "j1".into(), base: "b".into(), state, said: String::new() };
        let kept = |state| Kept { at: 1000.0, items: vec![item(state)], jobs: vec!["j1".into()] };
        assert!(kept(State::Current).fresh(1000.0 + DAY_S - 1.0, &shop));
        assert!(!kept(State::Current).fresh(1000.0 + DAY_S, &shop));
        assert!(!kept(State::Unknown).fresh(1000.0 + RETRY_S, &shop), "an unknown one is asked again sooner");
        assert!(!kept(State::Update).fresh(1001.0, &[image("shop:1", "j2", &["node:24-slim"])]), "rebuilt: the old answer is gone");
        assert!(!Kept::default().fresh(5.0, &[]), "never checked");
        let path = std::env::temp_dir().join(format!("ducky-base-test-{}", std::process::id())).join("kept.json");
        save(&path, &kept(State::Update)).unwrap();
        assert_eq!(load(&path), kept(State::Update));
        assert_eq!(answer(&load(&path), false)["items"][0]["state"], "update");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
