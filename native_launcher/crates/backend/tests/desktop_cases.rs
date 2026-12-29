//! The desktop test project (S8.50): the pinned web, API and database fixture, checked with
//! no container engine. `fixture_cold_setup_*` (ignored) is the one case that pulls images.
// Plain test threads: nothing async to hold up.
#![allow(clippy::disallowed_methods)]

#[path = "desktop_cases/support.rs"]
mod support;
// The four case modules; each keeps its own case list, `SUITES` below indexes them.
#[path = "desktop_cases/data.rs"]
mod data;
#[path = "desktop_cases/image.rs"]
mod image;
#[path = "desktop_cases/service.rs"]
mod service;
#[path = "desktop_cases/soak.rs"]
mod soak;
#[path = "desktop_cases/next_builds.rs"]
mod next_builds;
#[path = "desktop_cases/next_supply.rs"]
mod next_supply;
#[path = "desktop_cases/next_apps.rs"]
mod next_apps;
#[path = "desktop_cases/next_data.rs"]
mod next_data;
#[path = "desktop_cases/round_two.rs"]
mod round_two;
#[path = "walls_live/vm_teardown.rs"]
mod vm_teardown;
#[path = "walls_live/known.rs"]
mod known;
#[path = "walls_live/busy.rs"]
mod busy;
#[path = "walls_live/this_pc.rs"]
mod this_pc;

use serde_json::Value;
use support::*;

/// One family of cases: how the runner selects it and what it sets up and tears down.
struct Suite {
    prefix: &'static str,
    /// libtest filter for the plain run (engine-free cases; live ones stay ignored).
    plain: &'static str,
    /// filter with `--ignored` for the final, engine-backed run.
    live: &'static str,
    /// libtest `--skip` filters: what the substring filters would catch from other suites.
    skip: &'static [&'static str],
    /// The suite's own zero-match guard.
    discovery: &'static str,
    /// Setup: every case takes a `support::Run` (owned ns, port, folder); live cases also need
    /// `DUCKY_FIXTURE_ENGINE`. Teardown: the run's Drop, which removes only its own folder.
    live_needs_engine: bool,
}

const SUITES: &[Suite] = &[
    Suite { prefix: "fixture_", plain: "fixture_", live: "fixture_cold_setup_", skip: &["::"], discovery: "fixture_suites_cover_every_case_and_filters_match", live_needs_engine: true },
    Suite { prefix: "project_", plain: "service::project_", live: "service::project_live_", skip: &[], discovery: "service::project_filters_match_cases", live_needs_engine: true },
    Suite { prefix: "data_", plain: "data_", live: "data::live::data_", skip: &[], discovery: "data::data_cases_are_discovered_and_every_filter_matches", live_needs_engine: true },
    Suite { prefix: "images_", plain: "images_", live: "images_live_", skip: &[], discovery: "image::images_cases_are_discoverable", live_needs_engine: true },
    Suite { prefix: "soak_", plain: "soak_", live: "soak_live_", skip: &[], discovery: "soak::soak_filters_each_match_cases", live_needs_engine: true },
    Suite { prefix: "builds_", plain: "next_builds::builds_", live: "next_builds::builds_live_", skip: &[], discovery: "next_builds::builds_cases_are_discoverable", live_needs_engine: true },
    Suite { prefix: "supply_", plain: "next_supply::supply_", live: "next_supply::supply_live_", skip: &[], discovery: "next_supply::supply_cases_are_discoverable", live_needs_engine: true },
    Suite { prefix: "apps_", plain: "next_apps::apps_", live: "next_apps::apps_live_", skip: &[], discovery: "next_apps::apps_cases_are_discoverable", live_needs_engine: true },
    // Not `data_`: that is the filter of the older data suite.
    Suite { prefix: "kept_", plain: "next_data::kept_", live: "next_data::kept_live_", skip: &[], discovery: "next_data::kept_cases_are_discoverable", live_needs_engine: true },
];

/// `fn <prefix>…` names in a source file (for modules that keep no case list of their own).
/// A name quoted in a string (a case that reads its own source) is no test.
fn fns(src: &str, prefix: &str) -> Vec<String> {
    src.lines().filter_map(|line| line.split_once("fn ")).filter(|(before, _)| !before.contains('"')).filter_map(|(_, s)| s.split('(').next()).filter(|n| n.starts_with(prefix) && !n.contains(char::is_whitespace)).map(str::to_owned).collect()
}

/// Every test path in this binary as libtest names it: (path, is live/ignored).
fn all_cases() -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for n in fns(include_str!("desktop_cases.rs"), "fixture_") {
        let live = n.starts_with("fixture_cold_setup_");
        out.push((n, live));
    }
    for c in service::CASES {
        out.push((format!("service::{c}"), c.starts_with("project_live_")));
    }
    for (c, _, _) in data::CASES {
        out.push((format!("data::model::{c}"), false));
        out.push((format!("data::live::{c}"), true));
    }
    for n in fns(include_str!("desktop_cases/data.rs"), "data_") {
        out.push((format!("data::{n}"), false));
    }
    for c in image::CASES {
        out.push((format!("image::{c}"), c.starts_with("images_live_")));
    }
    for n in fns(include_str!("desktop_cases/soak.rs"), "soak_") {
        let live = n.starts_with("soak_live_");
        out.push((format!("soak::{n}"), live));
    }
    for (module, prefix, source) in [
        ("next_builds", "builds_", include_str!("desktop_cases/next_builds.rs")),
        ("next_supply", "supply_", include_str!("desktop_cases/next_supply.rs")),
        ("next_apps", "apps_", include_str!("desktop_cases/next_apps.rs")),
        ("next_data", "kept_", include_str!("desktop_cases/next_data.rs")),
    ] {
        for n in fns(source, prefix) {
            let live = n.starts_with(&format!("{prefix}live_"));
            out.push((format!("{module}::{n}"), live));
        }
    }
    out
}

const COMPOSE_FILES: &[&str] = &["compose.yaml", "compose.api-v2.yaml", "compose.unhealthy.yaml", "compose.shell-free.yaml"];

fn is_digest(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
}

fn seed() -> Vec<Value> {
    json_file("seed/orders.json").as_array().unwrap().clone()
}

fn order(rows: &[Value], id: i64) -> &Value {
    rows.iter().find(|r| r["id"].as_i64() == Some(id)).unwrap()
}

#[test]
fn fixture_revision_is_pinned_and_lock_is_consistent() {
    let lock = lock();
    assert_eq!(lock["revision"].as_u64(), Some(FIXTURE_REVISION));
    let images = lock["images"].as_object().unwrap();
    assert!(!images.is_empty());
    for (var, e) in images {
        let r = e["ref"].as_str().unwrap();
        assert!(r.contains(':') && !r.contains('@') && !r.ends_with(":latest"), "{var}: {r}");
        assert!(is_digest(e["index"].as_str().unwrap()), "{var}");
        for p in ["linux/amd64", "linux/arm64"] {
            assert!(is_digest(e["platforms"][p].as_str().unwrap_or_default()), "{var} {p}");
        }
    }
    let mut used = std::collections::BTreeSet::new();
    for f in COMPOSE_FILES.iter().chain(&["unsupported/compose.yaml"]) {
        let text = read(f);
        assert!(!text.contains("image: ") || text.lines().filter(|l| l.contains("image: ")).all(|l| l.contains("${")), "{f}: an image not from the lock");
        used.extend(image_vars(&text));
    }
    let locked: std::collections::BTreeSet<_> = images.keys().cloned().collect();
    assert_eq!(used, locked, "every locked image used, every used image locked");
}

#[test]
fn fixture_native_architecture_is_selected() {
    let lock = lock();
    assert_eq!(platform_for("x86_64"), Some("linux/amd64"));
    assert_eq!(platform_for("aarch64"), Some("linux/arm64"));
    assert_eq!(platform_for("riscv64"), None);
    let native = native_platform().expect("Ducky builds only for x86_64 and aarch64");
    let run = Run::new();
    let env = run.env(&lock, native);
    let python = &env.iter().find(|(k, _)| k == "PYTHON_IMAGE").unwrap().1;
    assert!(python.ends_with(lock["images"]["PYTHON_IMAGE"]["platforms"][native].as_str().unwrap()), "{python}");
    assert_ne!(pinned(&lock, "PYTHON_IMAGE", Some("linux/amd64")), pinned(&lock, "PYTHON_IMAGE", Some("linux/arm64")));
}

#[test]
fn fixture_compose_has_one_localhost_endpoint_private_dns_and_named_volume() {
    let c = read("compose.yaml");
    let ports: Vec<_> = c.lines().filter(|l| l.contains("ports:")).collect();
    assert_eq!(ports.len(), 1, "one published endpoint");
    assert!(ports[0].contains("\"127.0.0.1:${DUCKY_FIXTURE_PORT:?}:8080\""), "{}", ports[0]);
    assert!(c.contains("name: ${DUCKY_FIXTURE_NS:?}\n"), "the project is named for its run");
    assert!(c.contains("private: {internal: true}"));
    assert!(c.contains("DB_URL: http://db:7000") && read("web/default.conf").contains("set $api http://api:8080;"), "services find each other by name");
    // Ducky refuses a custom volume name: compose's own `{project}_data`, which Ducky owns per chat and stack.
    assert!(c.contains("\n  data: {}") && !c.contains("-data"), "the volume keeps compose's own name");
    assert_eq!(c.matches("healthcheck:").count(), 3, "db, api and web");
    assert!(c.contains("profiles: [\"seed\"]"));
    for f in COMPOSE_FILES {
        assert!(!read(f).contains("CMD-SHELL"), "{f}: health checks run with no shell");
    }
    // The second version changes only the API.
    let v2 = read("compose.api-v2.yaml");
    assert!(v2.contains("API_VERSION: \"2\"") && !v2.contains("db:") && !v2.contains("volumes"));
    assert!(read("compose.unhealthy.yaml").contains("FAIL_HEALTH: \"1\""));
    assert!(read("api/app.py").contains("os.environ.get(\"FAIL_HEALTH\") == \"1\""));
}

#[test]
fn fixture_order_42_reads_back_the_same_after_api_update_and_restore() {
    let expected = json_file("expected.json");
    let rows = seed();
    let hash = data_hash(&rows);
    assert_eq!(hash, expected["data_hash"].as_str().unwrap());
    assert_eq!(data_hash(&rows), hash, "deterministic");

    let v1 = order_json(order(&rows, 42), 1);
    let v2 = order_json(order(&rows, 42), 2);
    assert_eq!(v1, expected["order_42"]["v1"].as_str().unwrap());
    assert_eq!(v2, expected["order_42"]["v2"].as_str().unwrap());
    let core = |s: &str| {
        let mut v: Value = serde_json::from_str(s).unwrap();
        let m = v.as_object_mut().unwrap();
        m.remove("api");
        m.remove("currency");
        v
    };
    assert_eq!(core(&v1), core(&v2), "updating only the API keeps order 42");

    // A fresh volume restored from the recovery backup holds the same data and order 42.
    let restored = json_file("seed/recovery/orders.json").as_array().unwrap().clone();
    assert_eq!(data_hash(&restored), hash);
    assert_eq!(order_json(order(&restored, 42), 1), v1);
}

#[test]
fn fixture_simultaneous_projects_are_independent() {
    let lock = lock();
    let platform = native_platform().unwrap();
    let runs: Vec<_> = (0..4)
        .map(|i| {
            let lock = lock.clone();
            std::thread::spawn(move || {
                let mut run = Run::new();
                run.select_profile("seed");
                run.note("service_ids", "api", format!("{}-api-1", run.ns).into());
                run.note("digests", "PYTHON_IMAGE", pinned(&lock, "PYTHON_IMAGE", Some(platform)).unwrap().into());
                run.note("restarts", "api", i.into());
                run.note("responses", "order_42", order_json(order(&seed(), 42), 1).into());
                run.note("data_hashes", "seeded", data_hash(&seed()).into());
                let saved: Value = serde_json::from_str(&std::fs::read_to_string(run.save()).unwrap()).unwrap();
                assert_eq!(saved["restarts"]["api"], i);
                assert_eq!(saved["profiles"][0], "seed");
                (run.ns.clone(), run.port, run.root.clone(), run.env(&lock, platform))
            })
        })
        .collect();
    let done: Vec<_> = runs.into_iter().map(|t| t.join().unwrap()).collect();
    let ns: std::collections::BTreeSet<_> = done.iter().map(|d| &d.0).collect();
    let roots: std::collections::BTreeSet<_> = done.iter().map(|d| &d.2).collect();
    assert_eq!((ns.len(), roots.len()), (4, 4), "each run owns its namespace and folder");
    for (ns, port, root, env) in &done {
        assert!(!root.exists(), "{ns} cleaned up when it ended");
        assert!(env.contains(&("DUCKY_FIXTURE_NS".into(), ns.clone())) && env.contains(&("DUCKY_FIXTURE_PORT".into(), port.to_string())));
        assert_ne!(*port, 0);
    }
}

#[test]
fn fixture_preflight_refuses_each_error_and_cleans_up() {
    let lock = lock();
    let platform = native_platform().unwrap();
    let compose = read("compose.yaml");
    let ok = Host { registry_up: true, free_bytes: NEED_BYTES, ..Host::default() };
    let changed = {
        let mut h = Host::offline(&lock, platform);
        h.preloaded.insert("WEB_IMAGE".into(), "docker.io/nginxinc/nginx-unprivileged:1.27.3-alpine@sha256:0000".into());
        h
    };
    type Case<'a> = (&'a str, Box<dyn Fn(&Run) -> Result<(), Refusal> + 'a>);
    let cases: Vec<Case> = vec![
        ("unsupported", Box::new(|r: &Run| preflight(&read("unsupported/compose.yaml"), r.port, &lock, platform, &ok))),
        ("occupied port", Box::new(|r: &Run| {
            let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let _ = r;
            preflight(&compose, held.local_addr().unwrap().port(), &lock, platform, &ok)
        })),
        ("registry", Box::new(|r: &Run| preflight(&compose, r.port, &lock, platform, &Host { free_bytes: NEED_BYTES, ..Host::default() }))),
        ("changed image", Box::new(|r: &Run| preflight(&compose, r.port, &lock, platform, &changed))),
        ("disk", Box::new(|r: &Run| preflight(&compose, r.port, &lock, platform, &Host { registry_up: true, free_bytes: NEED_BYTES - 1, ..Host::default() }))),
    ];
    for (name, check) in cases {
        let run = Run::new();
        let root = run.root.clone();
        let refusal = check(&run).expect_err(name);
        match (name, &refusal) {
            ("unsupported", Refusal::Unsupported(o)) => assert_eq!(o, "privileged: true"),
            ("occupied port", Refusal::PortTaken(_)) => {}
            ("registry", Refusal::RegistryUnavailable(host)) => assert_eq!(host, "docker.io"),
            ("changed image", Refusal::ImageChanged { var, .. }) => assert_eq!(var, "WEB_IMAGE"),
            ("disk", Refusal::DiskLow { need, free }) => assert!(free < need),
            _ => panic!("{name}: {refusal:?}"),
        }
        drop(run);
        assert!(!root.exists(), "{name}: cleaned up after the error");
    }
    // And a failed assert inside a run still cleans up (Drop runs while unwinding).
    let root = std::panic::catch_unwind(|| {
        let run = Run::new();
        std::fs::write(run.root.join("root"), run.root.display().to_string()).unwrap();
        panic!("{}", run.root.display());
    })
    .unwrap_err();
    let root = std::path::PathBuf::from(root.downcast_ref::<String>().unwrap());
    assert!(!root.exists());
    assert_eq!(preflight(&compose, Run::new().port, &lock, platform, &ok), Ok(()));
}

#[test]
fn fixture_offline_path_needs_no_registry() {
    let lock = lock();
    let platform = native_platform().unwrap();
    let host = Host::offline(&lock, platform);
    assert!(!host.registry_up);
    for f in COMPOSE_FILES {
        let mut text = read("compose.yaml");
        text.push_str(&read(f));
        assert_eq!(preflight(&text, Run::new().port, &lock, platform, &host), Ok(()), "{f}");
    }
}

#[test]
fn fixture_cleanup_refuses_a_foreign_sentinel() {
    let run = Run::new();
    let foreign = run.root.with_file_name(format!("{}-not-ours", run.ns));
    std::fs::create_dir_all(&foreign).unwrap();
    std::fs::write(foreign.join(OWNER_FILE), "someone-else").unwrap();
    std::fs::write(foreign.join("sentinel"), "keep").unwrap();
    assert!(remove_owned(&foreign, &run.ns).unwrap_err().contains("someone-else"));
    std::fs::remove_file(foreign.join(OWNER_FILE)).unwrap();
    assert!(remove_owned(&foreign, &run.ns).is_err(), "an unmarked folder is foreign too");
    assert_eq!(std::fs::read_to_string(foreign.join("sentinel")).unwrap(), "keep");
    drop(run);
    assert!(foreign.join("sentinel").exists(), "the run's own cleanup left it alone");
    std::fs::remove_dir_all(&foreign).unwrap();
}

#[test]
fn fixture_permanent_removal_needs_confirmation() {
    let run = Run::new();
    let data = run.root.join("data");
    std::fs::write(data.join("orders.db"), "x").unwrap();
    assert!(run.purge_data("yes").is_err());
    assert!(run.purge_data("delete fixture data ducky-fx-other").is_err());
    assert!(data.join("orders.db").exists());
    run.purge_data(&format!("delete fixture data {}", run.ns)).unwrap();
    assert!(!data.exists());
}

#[test]
fn fixture_clean_up_removes_its_chats_volumes_and_names_what_stays() {
    use serde_json::json;
    // Three volumes: two of this case's chat (one the page refuses), one of another chat.
    let mut vols = vec![("v1", "mine"), ("v2", "mine"), ("v3", "theirs")];
    let mut removed = Vec::new();
    let left = remove_volumes(&["mine"], |method, args| match method {
        "sandbox_volumes" => Ok(json!({"generation": vols.len(), "volumes": vols.iter().map(|(id, c)| json!({"id": id, "identity": id, "owner": {"conv_id": c}})).collect::<Vec<_>>()})),
        _ if args["volume_id"] == "v2" => Err("in use".into()),
        _ => {
            assert_eq!(args["generation"], vols.len(), "the page's own generation");
            vols.retain(|(id, _)| args["volume_id"] != *id);
            removed.push(args["volume_id"].clone());
            Ok(json!({"ok": true}))
        }
    });
    assert_eq!(removed, [json!("v1")], "only this chat's, never another's");
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].starts_with("v2 (\"mine\"): in use"), "{left:?}");
    // A page that doesn't answer is a leftover, never "nothing left" (a cut one, HTTP 504, is
    // loaded again for minutes first: `page_again`'s own test).
    let left = remove_volumes(&["mine"], |_, _| Err("connection refused".into()));
    assert!(left[0].contains("didn't answer: connection refused"), "{left:?}");
    assert!(remove_volumes(&["mine"], |_, _| Ok(json!({"generation": 0, "volumes": []}))).is_empty());
}

#[test]
fn fixture_clean_up_looks_again_after_another_cases_change_made_it_stale() {
    use serde_json::json;
    // Another case's volume changes twice between this case's look and its remove.
    let (mut generation, mut changes, mut removed) = (1, 2, false);
    let left = remove_volumes(&["mine"], |method, args| match method {
        "sandbox_volumes" => Ok(json!({"generation": generation, "volumes": if removed { json!([]) } else { json!([{"id": "v1", "identity": "v1", "owner": {"conv_id": "mine"}}]) }})),
        _ if changes > 0 => {
            changes -= 1;
            generation += 1;
            Err("sandbox_volume_remove refused (stale_generation): The volumes changed since the page loaded; nothing was deleted".into())
        }
        _ => {
            assert_eq!(args["generation"], generation, "the page it looked at last");
            removed = true;
            Ok(json!({"ok": true}))
        }
    });
    assert!(left.is_empty() && removed, "{left:?}");
    // A page that is stale every time is still a leftover, named with its refusal.
    let left = remove_volumes(&["mine"], |method, _| match method {
        "sandbox_volumes" => Ok(json!({"generation": 1, "volumes": [{"id": "v1", "identity": "v1", "owner": {"conv_id": "mine"}}]})),
        _ => Err("sandbox_volume_remove refused (stale_generation): changed".into()),
    });
    assert!(left.len() == 1 && left[0].contains("stale_generation"), "{left:?}");
}

#[test]
fn fixture_suites_cover_every_case_and_filters_match() {
    let cases = all_cases();
    let mut seen = std::collections::BTreeSet::new();
    for (path, _) in &cases {
        assert!(seen.insert(path), "{path} listed twice");
        let owners: Vec<_> = SUITES.iter().filter(|s| path.rsplit("::").next().unwrap().starts_with(s.prefix)).collect();
        assert_eq!(owners.len(), 1, "{path} belongs to exactly one suite");
    }
    for s in SUITES {
        let own = |p: &str| p.rsplit("::").next().unwrap().starts_with(s.prefix);
        let picks = |p: &str, f: &str| p.contains(f) && !s.skip.iter().any(|k| p.contains(k));
        let plain: Vec<_> = cases.iter().filter(|(p, live)| !live && picks(p, s.plain)).collect();
        let live: Vec<_> = cases.iter().filter(|(p, live)| *live && picks(p, s.live)).collect();
        assert!(!plain.is_empty(), "{}: plain filter matches nothing", s.plain);
        assert!(!live.is_empty() && s.live_needs_engine, "{}: live filter matches nothing", s.live);
        for (p, _) in plain.iter().chain(&live) {
            assert!(own(p), "{} picks up {p} from another suite", s.prefix);
        }
        assert!(cases.iter().any(|(p, live)| !live && p == s.discovery), "{}: discovery case {} missing", s.prefix, s.discovery);
        // Every live case of the suite is behind the live filter, so the plain run never needs an engine.
        assert!(cases.iter().filter(|(p, l)| *l && own(p)).all(|(p, _)| p.contains(s.live)), "{}: a live case escapes {}", s.prefix, s.live);
    }
    // The example: selecting data_ finds the restore case, engine-free.
    assert!(cases.iter().any(|(p, live)| !live && p.contains("data_") && p.contains("restore")));
}

#[test]
fn fixture_each_suite_gets_an_isolated_pair_and_cleans_up_on_failure() {
    let lock = lock();
    let platform = native_platform().unwrap();
    let mut ns = std::collections::BTreeSet::new();
    let mut ports = std::collections::BTreeSet::new();
    for s in SUITES {
        let pair = [Run::new(), Run::new()];
        for run in &pair {
            assert!(ns.insert(run.ns.clone()) && ports.insert(run.port), "{}: shared namespace or port", s.prefix);
            assert_eq!(run.record["revision"], FIXTURE_REVISION);
            assert_eq!(run.record["lock"], lock_hash());
            assert!(run.record["engine"].is_string() && run.record["platform"] == platform);
        }
        assert_ne!(pair[0].env(&lock, platform), pair[1].env(&lock, platform));
        let roots: Vec<_> = pair.iter().map(|r| r.root.clone()).collect();
        // A case that fails mid-setup still tears down both of its runs.
        let caught = std::panic::catch_unwind(move || {
            let _pair = pair;
            panic!("{} case failed", s.prefix);
        });
        assert!(caught.is_err());
        assert!(roots.iter().all(|r| !r.exists()), "{}: left run folders behind", s.prefix);
    }
}

/// The cold setup case: pulls each pinned image for this PC with a real engine and checks
/// it arrived by digest. Needs `DUCKY_FIXTURE_ENGINE` (docker or podman) and the network.
#[test]
#[ignore = "cold setup: pulls images with a real engine"]
fn fixture_cold_setup_pulls_pinned_images() {
    let engine = std::env::var("DUCKY_FIXTURE_ENGINE").expect("DUCKY_FIXTURE_ENGINE=docker|podman");
    let lock = lock();
    let platform = native_platform().unwrap();
    for var in lock["images"].as_object().unwrap().keys() {
        let image = pinned(&lock, var, Some(platform)).unwrap();
        let out = std::process::Command::new(&engine).args(["pull", "--platform", platform, &image]).output().unwrap();
        assert!(out.status.success(), "{image}: {}", String::from_utf8_lossy(&out.stderr));
    }
}
