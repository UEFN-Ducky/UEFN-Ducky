//! One stream of the logs of containers, services, apps and builds.
//!
//! `sandbox_all_logs(cursor, limit, filter)`: `{ok, items, sources, next_cursor}`. No cursor:
//! each source's last `limit` lines, merged by time; with one: what came after. `filter`:
//! `{sources: [id], since, until}`, no `sources` for all of them. An item is a log line with
//! its source's id and plain name; `sources` lists everything that can be picked, a stopped
//! one too, with an `error` where one could not be read. The cursor holds a place per source.
//!
//! The tab only: `panel` refuses a remote caller, an asking chat gets its own rows, and no
//! agent tool leads here. A sleeping machine is never woken.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use super::builds::{self, Record};
use super::logs::{self, Line, Part, Span};
use super::panel::{refusal, unsupported};
use super::vm::logs::ContainerRow;
use super::vm::{self, Engine, Machine};
use super::{inventory, paths, platform_notice, programs, rows, text};
use crate::api::Api;

type Fields = Map<String, Value>;

/// The most lines one answer holds; the oldest go first.
pub const HELD: usize = 100_000;
/// Containers read at the same time: each read is one `podman logs`.
const READERS: usize = 4;
const BAD_CURSOR: &str = "This cursor was not issued by this view; ask again without one.";
/// Marks a stopped container's place: its log was read to the end, so it is not read again.
const ENDED: char = 'e';

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if let Some(later) = platform_notice::later_here("all_logs") {
        return later;
    }
    let asking = [text(&args, "chat_id"), text(&args, "conv_id")].into_iter().find(|chat| !chat.is_empty()).unwrap_or_default();
    let inv = inventory::shared();
    match name {
        "sandbox_log_save" => logs::save(inv, &asking, &text(&args, "row_id"), args.get("options").unwrap_or(&Value::Null)).await,
        "sandbox_all_logs" => {
            let limit = args.get("limit").and_then(Value::as_u64).map_or(logs::PANEL_LIMIT_DEFAULT, |n| n as usize);
            let containers = inv.as_deref().map(rows::container_rows).unwrap_or_default();
            let listed = tokio::task::spawn_blocking(move || {
                let listed = sources(containers, &asking);
                (engines_for(&listed), listed)
            });
            let (engines, listed) = match listed.await {
                Ok(listed) => listed,
                Err(error) => return refusal("unknown", error.to_string(), None),
            };
            read(engines, listed, &text(&args, "cursor"), limit, args.get("filter").unwrap_or(&Value::Null)).await
        }
        _ => unsupported(name),
    }
}

/// An agent's call; `who` says which chat asks. This view is the person's: agents read one
/// row of their own chat at a time.
pub async fn agent(_args: Value, _who: Value) -> Value {
    unsupported(module_path!())
}

/// Something with a log.
#[derive(Clone, Debug)]
struct Source {
    /// The row id `sandbox_logs` and `sandbox_log_save` take; a build's job id.
    id: String,
    /// The name its chat gave it.
    name: String,
    /// Its stack, pod or cluster; "" for one on its own.
    group: String,
    chat: String,
    running: bool,
    log: Log,
}

#[derive(Clone, Debug)]
enum Log {
    Container(ContainerRow),
    App,
    Build(Box<Record>),
}

impl Source {
    fn json(&self) -> Value {
        let kind = match &self.log {
            Log::Container(_) => "container",
            Log::App => "app",
            Log::Build(_) => "build",
        };
        json!({"id": self.id, "name": self.name, "group": self.group, "kind": kind, "chat": self.chat, "running": self.running})
    }
}

/// `name` without the `ducky-<chat>-` Ducky puts in front of it (the tab's `plainName`).
fn plain(name: &str, chat: &str) -> String {
    if let Some(own) = name.strip_prefix(&format!("ducky-{chat}-")).filter(|own| !own.is_empty()) {
        return own.into();
    }
    let short = name.strip_prefix("ducky-").and_then(|rest| rest.split_once('-'));
    match short {
        Some((mark, own)) if mark.len() == 8 && mark.bytes().all(|b| b.is_ascii_hexdigit()) && !own.is_empty() => own.into(),
        _ => name.into(),
    }
}

fn container_source(row: ContainerRow) -> Source {
    let group = if row.service.is_empty() { String::new() } else { plain(&row.name, &row.conv_id) };
    let name = if row.service.is_empty() { plain(&row.name, &row.conv_id) } else { row.service.clone() };
    Source { id: row.container.clone(), name, group, chat: row.conv_id.clone(), running: row.running, log: Log::Container(row) }
}

fn build_source(chat: &str, record: Record) -> Source {
    // `ducky-<short>/<tag>`: the tag is what the chat wrote.
    let name = record.target.rsplit('/').next().filter(|tag| !tag.is_empty()).unwrap_or("image").to_string();
    Source { id: record.job.clone(), name: format!("build {name}"), group: String::new(), chat: chat.into(), running: record.result == "running", log: Log::Build(Box::new(record)) }
}

/// Everything with a log that `asking` may see ("": the person's tab, every chat). Blocks.
fn sources(containers: Vec<ContainerRow>, asking: &str) -> Vec<Source> {
    let apps = programs::all().into_iter().map(|app| Source {
        id: format!("app:{}/{}", app.conv_id, app.name),
        name: app.name.clone(),
        group: String::new(),
        chat: app.conv_id.clone(),
        running: app.alive(),
        log: Log::App,
    });
    let chats = if asking.is_empty() { builds::chats() } else { vec![asking.to_string()] };
    let built = chats.iter().flat_map(|chat| {
        // Only the newest builds keep their log.
        let kept = builds::history(chat).records.into_iter().filter(|r| r.result == "running" || r.stages.iter().any(|s| !s.log.is_empty()));
        kept.map(|record| build_source(chat, record)).collect::<Vec<_>>()
    });
    visible(containers.into_iter().map(container_source).chain(apps).chain(built).collect(), asking)
}

fn visible(mut all: Vec<Source>, asking: &str) -> Vec<Source> {
    all.retain(|s| asking.is_empty() || s.chat == asking);
    all
}

/// The place per source a cursor holds; None: not one of ours.
fn places(cursor: &str) -> Option<BTreeMap<String, String>> {
    if cursor.is_empty() {
        return Some(BTreeMap::new());
    }
    let places: BTreeMap<String, String> = serde_json::from_str(cursor).ok()?;
    let ours = |place: &String| {
        let digits = place.strip_suffix(ENDED).unwrap_or(place);
        !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
    };
    places.values().all(ours).then_some(places)
}

/// A build's lines from the `seen`th on. Its log keeps no times: each has the build's start.
fn read_build(record: &Record, seen: usize, span: Span) -> Part {
    let ends = record.started + record.seconds;
    let inside = span.since.is_none_or(|since| ends >= since) && span.until.is_none_or(|until| record.started <= until);
    let all: Vec<&str> = record.stages.iter().flat_map(|stage| stage.log.lines()).collect();
    let new = if inside { all.get(seen..).unwrap_or_default() } else { &[] };
    let lines = new.iter().map(|line| Line { at: record.started, timed: false, stream: "stdout", text: logs::shown(line) }).collect();
    Part { lines, next: all.len().to_string(), restarted: false, running: record.result == "running" }
}

/// The engines of the machines the sources are in, each once.
type Engines = Vec<(Machine, Box<dyn Engine>)>;

fn engines_for(listed: &[Source]) -> Engines {
    let mut engines = Engines::new();
    for source in listed {
        let machine = vm::machine_of(&source.chat);
        if !engines.iter().any(|(known, _)| *known == machine) {
            engines.extend(vm::production_of(&machine).map(|engine| (machine, engine)));
        }
    }
    engines
}

/// Reads the containers among `picked`, a few at a time. Blocks.
fn read_containers(engines: &Engines, picked: &[Source], places: &BTreeMap<String, String>, limit: usize, span: Span) -> Vec<(usize, Result<Part, String>)> {
    let engine_of = |chat: &str| {
        let machine = vm::machine_of(chat);
        engines.iter().find(|(there, _)| *there == machine).map(|(_, engine)| engine.as_ref())
    };
    let jobs: Vec<(usize, &ContainerRow, Option<&str>, Option<&dyn Engine>)> = picked
        .iter()
        .enumerate()
        .filter_map(|(i, source)| match &source.log {
            Log::Container(row) => Some((i, row, places.get(&source.id).map(String::as_str), engine_of(&source.chat))),
            _ => None,
        })
        .filter(|(_, row, place, _)| row.running || !place.is_some_and(|p| p.ends_with(ENDED)))
        .collect();
    let (next, done) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
    std::thread::scope(|scope| {
        for _ in 0..READERS.min(jobs.len()) {
            scope.spawn(|| {
                while let Some((i, row, place, engine)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let place = place.map(|p| p.trim_end_matches(ENDED));
                    let mut part = logs::read_row(*engine, row, place, limit, span);
                    if let (Ok(part), false) = (&mut part, row.running) {
                        part.next.push(ENDED);
                    }
                    done.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push((*i, part));
                }
            });
        }
    });
    done.into_inner().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Lines of several sources (`usize`: which) in time order; those of one moment stay in the
/// order given. At most `held`, the oldest dropped first.
fn merge(mut lines: Vec<(usize, Line)>, held: usize) -> Vec<(usize, Line)> {
    lines.sort_by(|a, b| a.1.at.total_cmp(&b.1.at));
    lines.drain(..lines.len().saturating_sub(held));
    lines
}

/// The whole call over `listed`, what the caller may see.
async fn read(engines: Engines, listed: Vec<Source>, cursor: &str, limit: usize, filter: &Value) -> Value {
    let word = |key: &str| filter[key].as_str().unwrap_or_default().to_string();
    let span = match Span::checked(&word("since"), &word("until"), paths::now()) {
        Ok(span) => span,
        Err(error) => return refusal("invalid", error, None),
    };
    let Some(mut places) = places(cursor) else { return refusal("invalid", BAD_CURSOR.into(), None) };
    let limit = if limit == 0 { logs::PANEL_LIMIT_DEFAULT } else { limit.min(logs::PANEL_LIMIT_MAX) };
    let wanted = filter["sources"].as_array();
    let picked: Vec<Source> = listed.iter().filter(|s| wanted.is_none_or(|ids| ids.iter().any(|id| *id == *s.id))).cloned().collect();

    let (sent, at) = (picked.clone(), places.clone());
    let read = tokio::task::spawn_blocking(move || read_containers(&engines, &sent, &at, limit, span)).await;
    let mut parts = match read {
        Ok(parts) => parts,
        Err(error) => return refusal("unknown", error.to_string(), None),
    };
    for (i, source) in picked.iter().enumerate() {
        let place = places.get(&source.id).map(String::as_str);
        match &source.log {
            Log::Container(_) => {}
            Log::App => parts.push((i, logs::read_program(&source.chat, "app", &source.name, place, span).await)),
            Log::Build(record) => parts.push((i, Ok(read_build(record, place.and_then(|p| p.parse().ok()).unwrap_or(0), span)))),
        }
    }
    parts.sort_by_key(|(i, _)| *i);

    let mut shown: Vec<Value> = listed.iter().map(Source::json).collect();
    let mut lines = Vec::new();
    for (i, part) in parts {
        let id = &picked[i].id;
        let Some(entry) = shown.iter_mut().find(|s| s["id"] == id.as_str()) else { continue };
        match part {
            Ok(mut part) => {
                if !places.contains_key(id) {
                    part.lines.drain(..part.lines.len().saturating_sub(limit));
                }
                if part.restarted {
                    entry["restarted"] = true.into();
                }
                places.insert(id.clone(), part.next);
                lines.extend(part.lines.into_iter().map(|line| (i, line)));
            }
            // Its place stays: the next read goes on where this one could not.
            Err(error) => entry["error"] = error.into(),
        }
    }
    let items: Vec<Value> = merge(lines, HELD)
        .into_iter()
        .map(|(i, line)| {
            let mut item = line.json();
            item["source"] = picked[i].id.as_str().into();
            item["name"] = picked[i].name.as_str().into();
            item
        })
        .collect();
    json!({"ok": true, "generation": 0, "items": items, "sources": shown, "next_cursor": json!(places).to_string()})
}

#[cfg(test)]
mod tests {
    use super::super::vm::contracts::{Capacity, Commands, EngineState, Health, Installer, JobResult, JobSpec, OperationKey, OwnerKey, Recovery, Services, Storage, VmResult};
    use super::*;

    /// Each container's log as podman prints it; the jobs that ran.
    struct Logs(&'static [(&'static str, &'static str)], Arc<Mutex<Vec<String>>>);

    impl Commands for Logs {
        fn run(&self, _: &OperationKey, _: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            self.1.lock().unwrap().push(job.args.join(" "));
            let container = job.args.last().unwrap();
            let log = self.0.iter().find(|(name, _)| name == container).map_or("", |found| found.1);
            Ok(JobResult { exit_code: 0, stdout: log.as_bytes().to_vec(), stderr: Vec::new() })
        }
    }
    impl Health for Logs {
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
    }
    impl Storage for Logs {}
    impl Capacity for Logs {}
    impl Services for Logs {}
    impl Recovery for Logs {}
    impl Installer for Logs {}

    const SHOP: &[(&str, &str)] = &[
        ("shop-web-1", "2023-11-14T22:13:20.1Z GET /cart\n2023-11-14T22:13:22Z GET /pay\n"),
        ("shop-db-1", "2023-11-14T22:13:20.5Z slow query\n"),
    ];

    fn service(chat: &str, service: &str, running: bool) -> Source {
        container_source(ContainerRow { conv_id: chat.into(), kind: "stack".into(), name: "ducky-0a1b2c3d-shop".into(), service: service.into(), container: format!("shop-{service}-1"), running })
    }

    fn build(chat: &str, started: f64) -> Source {
        let stages = vec![builds::StageRecord { name: "app".into(), log: "STEP 1\nSTEP 2".into(), ..Default::default() }];
        build_source(chat, Record { job: format!("image-build-{chat}-1"), target: "ducky-0a1b2c3d/api:1".into(), started, seconds: 1.0, result: "succeeded".into(), stages, ..Default::default() })
    }

    fn engine() -> (Engines, Arc<Mutex<Vec<String>>>) {
        let ran = Arc::new(Mutex::new(Vec::new()));
        let logs: Box<dyn Engine> = Box::new(Logs(SHOP, ran.clone()));
        (vec![(Machine::Shared, logs)], ran)
    }

    fn texts(out: &Value) -> Vec<String> {
        out["items"].as_array().unwrap().iter().map(|l| format!("{}: {}", l["name"].as_str().unwrap(), l["text"].as_str().unwrap())).collect()
    }

    #[tokio::test]
    async fn lines_of_three_sources_come_in_time_order() {
        let listed = vec![service("a", "web", true), service("a", "db", false), build("a", 1_700_000_001.0)];
        let (vm, ran) = engine();
        let first = read(vm, listed.clone(), "", 500, &Value::Null).await;
        assert_eq!(texts(&first), ["web: GET /cart", "db: slow query", "build api:1: STEP 1", "build api:1: STEP 2", "web: GET /pay"], "{first}");
        assert_eq!((first["items"][0]["source"].clone(), first["items"][2]["timed"].clone()), (json!("shop-web-1"), json!(false)));
        assert_eq!((first["sources"][1]["group"].clone(), first["sources"][1]["running"].clone()), (json!("shop"), json!(false)), "a stopped source stays");
        assert_eq!(ran.lock().unwrap().len(), 2);

        // The next read gives only what is new, and leaves the stopped one's log alone.
        let (vm, ran) = engine();
        let next = read(vm, listed, first["next_cursor"].as_str().unwrap(), 500, &Value::Null).await;
        assert_eq!(texts(&next), Vec::<String>::new(), "{next}");
        assert_eq!(next["sources"].as_array().unwrap().len(), 3);
        let ran = ran.lock().unwrap();
        assert!(ran.len() == 1 && ran[0].contains("--since 1700000001.999 ") && ran[0].ends_with("shop-web-1"), "{ran:?}");
    }

    #[tokio::test]
    async fn another_chats_rows_are_left_out() {
        let all = vec![service("a", "web", true), service("b", "db", true), build("b", 5.0)];
        let mine = visible(all.clone(), "a");
        assert_eq!(mine.len(), 1);
        assert_eq!(visible(all, "").len(), 3, "the person's own tab sees every chat");
        // Naming another chat's row picks nothing: it is not in the list to pick from.
        let (vm, ran) = engine();
        let out = read(vm, mine, "", 500, &json!({"sources": ["shop-db-1", "image-build-b-1"]})).await;
        assert_eq!((texts(&out).len(), out["sources"].as_array().unwrap().len(), ran.lock().unwrap().len()), (0, 1, 0), "{out}");
    }

    #[tokio::test]
    async fn picked_sources_a_span_and_a_wrong_cursor() {
        let listed = vec![service("a", "web", true), service("a", "db", true), build("a", 5.0)];
        let (vm, ran) = engine();
        let out = read(vm, listed.clone(), "", 500, &json!({"sources": ["shop-db-1", "image-build-a-1"], "since": "2023-11-14T22:13:20Z"})).await;
        assert_eq!(texts(&out), ["db: slow query"], "the build ended before the span: {out}");
        assert!(ran.lock().unwrap()[0].contains("--since 1700000000.000"));
        for (cursor, filter) in [("nonsense", json!(null)), (r#"{"shop-web-1":"--all"}"#, json!(null)), ("", json!({"until": "42x"}))] {
            let (vm, ran) = engine();
            assert_eq!(read(vm, listed.clone(), cursor, 500, &filter).await["code"], "invalid", "{cursor} {filter}");
            assert!(ran.lock().unwrap().is_empty());
        }
        // No machine: the list still comes, each container with its reason.
        let asleep = read(Engines::new(), listed, "", 500, &Value::Null).await;
        assert_eq!((asleep["ok"].clone(), asleep["sources"][0]["error"].clone()), (json!(true), json!(super::super::vm::logs::STOPPED)));
        assert_eq!(texts(&asleep).len(), 2, "the build's lines need no machine");
    }

    #[test]
    fn the_oldest_lines_go_first_past_the_cap() {
        let line = |at: f64| (0, Line { at, timed: true, stream: "stdout", text: String::new() });
        let kept: Vec<f64> = merge(vec![line(3.0), line(1.0), line(2.0)], 2).into_iter().map(|(_, l)| l.at).collect();
        assert_eq!(kept, [2.0, 3.0]);
    }

    #[test]
    fn names_are_as_the_chat_gave_them() {
        assert_eq!(plain("ducky-chat-a-shop", "chat-a"), "shop");
        assert_eq!(plain("ducky-0a1b2c3d-my-shop", "x"), "my-shop");
        assert_eq!((plain("ducky-box", "x"), plain("redis", "x")), ("ducky-box".into(), "redis".into()));
    }
}
