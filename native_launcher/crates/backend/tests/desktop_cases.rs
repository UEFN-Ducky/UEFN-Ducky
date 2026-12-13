//! The desktop test project (S8.50): the pinned web, API and database fixture, checked with
//! no container engine. `fixture_cold_setup_*` (ignored) is the one case that pulls images.
// Plain test threads: nothing async to hold up.
#![allow(clippy::disallowed_methods)]

#[path = "desktop_cases/support.rs"]
mod support;

use serde_json::Value;
use support::*;

const COMPOSE_FILES: &[&str] = &["compose.yaml", "compose.api-v2.yaml", "compose.unhealthy.yaml", "compose.shell-free.yaml"];

fn is_digest(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
}

fn seed() -> Vec<Value> {
    json_file("seed/orders.json").as_array().unwrap().clone()
}

fn order<'a>(rows: &'a [Value], id: i64) -> &'a Value {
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
    assert!(c.contains("DB_URL: http://db:7000") && read("web/default.conf").contains("http://api:8080/"), "services find each other by name");
    assert!(c.contains("name: ${DUCKY_FIXTURE_NS:?}-data"), "the volume is named and owned by the run");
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
    let cases: Vec<(&str, Box<dyn Fn(&Run) -> Result<(), Refusal> + '_>)> = vec![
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
