//! Live: Compose keys, watch mode, Kubernetes and Helm (`apps_live_*`).
//!
//!   cargo test -p backend --test desktop_cases -- --ignored next_apps::
//!
//! `fixtures/desktop/public/` holds two files of <https://github.com/docker/awesome-compose>
//! (`gitea-postgres` and `prometheus-grafana`, CC0) as they stand there: what a person pastes
//! has to start as it is.

use std::time::Duration;

use serde_json::{json, Value};

use crate::next_builds::*;
use crate::support::*;
use crate::this_pc::SLOWER;

/// A fixture file with this PC's Python image and, for a stack, its port filled in.
fn filled(b: &Bench, rel: &str, port: u16) -> String {
    read(rel).replace("${PYTHON_IMAGE:?}", &b.image("PYTHON_IMAGE")).replace("${DUCKY_FIXTURE_PORT:?}", &port.to_string())
}

/// The public files name their own ports, so those have to be free here.
fn free(port: u16) {
    assert!(std::net::TcpListener::bind(("127.0.0.1", port)).is_ok(), "port {port} is in use on this PC; the public Compose file needs it");
}

fn answers(what: &str, port: u16, path: &str, holds: &str) {
    wait_for(what, READY, || match http_get(port, path)? {
        (200, body) if body.contains(holds) => Ok(()),
        (status, body) => Err(format!("HTTP {status}: {}", body.chars().take(200).collect::<String>())),
    });
}

#[test]
fn apps_cases_are_discoverable() {
    check_cases(include_str!("next_apps.rs"), "apps_", 5);
    // The keys these files are here for: a later "tidy" copy without them would prove nothing.
    let (gitea, grafana) = (read("public/gitea-postgres.yaml"), read("public/prometheus-grafana.yaml"));
    assert!(gitea.contains("restart: always") && gitea.contains("- 3000:3000") && gitea.contains("expose:"));
    assert!(grafana.contains("container_name: grafana") && grafana.contains("restart: unless-stopped") && grafana.contains("- ./prometheus:/etc/prometheus"));
    assert!(privileged(&gitea).contains("    privileged: true\n"));
    for rel in ["watch/compose.yaml", "watch/web/Dockerfile", "cluster/shop.yaml", "chart/values.yaml"] {
        assert!(read(rel).contains("${PYTHON_IMAGE:?}"), "{rel}: an image not from the lock");
    }
}

/// The public Gitea file with one key more.
fn privileged(gitea: &str) -> String {
    gitea.replacen("    restart: always\n", "    restart: always\n    privileged: true\n", 1)
}

#[test]
#[ignore = "live: Ducky's backend and image VM, ports 3000 and 9090, and the network"]
fn apps_live_two_public_compose_files_start_unchanged_and_privileged_is_refused() {
    let Some(b) = Bench::start("apps_live_two_public_compose_files_start_unchanged_and_privileged_is_refused") else { return };
    let (gitea, grafana) = (read("public/gitea-postgres.yaml"), read("public/prometheus-grafana.yaml"));

    // Refused before anything runs, naming the key.
    b.folder("bad", &[("compose.yaml", &privileged(&gitea))]);
    let why = b.stack_up("fx-bad", &sandbox_rel(&b.work, "bad/compose.yaml")).expect_err("a privileged service was started");
    assert!(why.contains("privileged"), "the refusal doesn't name the key: {why}");
    assert!(b.service("fx-bad", "gitea").is_err(), "a refused stack left a container running");

    free(3000);
    free(9090);
    b.folder("gitea", &[("compose.yaml", &gitea)]);
    b.stack_up("fx-gitea", &sandbox_rel(&b.work, "gitea/compose.yaml")).unwrap();
    answers("Gitea's page", 3000, "/", "Gitea");
    b.service("fx-gitea", "db").unwrap();
    // Both files want port 3000.
    b.stack_down("fx-gitea").unwrap();

    b.folder(
        "grafana",
        &[
            ("compose.yaml", &grafana),
            ("prometheus/prometheus.yml", "global:\n  scrape_interval: 15s\nscrape_configs:\n  - job_name: prometheus\n    static_configs:\n      - targets: [\"localhost:9090\"]\n"),
            ("grafana/datasource.yml", "apiVersion: 1\ndatasources:\n  - name: Prometheus\n    type: prometheus\n    url: http://prometheus:9090\n    isDefault: true\n    access: proxy\n"),
        ],
    );
    b.stack_up("fx-grafana", &sandbox_rel(&b.work, "grafana/compose.yaml")).unwrap();
    answers("Prometheus", 9090, "/-/ready", "Ready");
    answers("Grafana", 3000, "/api/health", "ok");
    b.stack_down("fx-grafana").unwrap();

    // Started as they are: Ducky wrote nothing into the person's files.
    for (name, text) in [("gitea", &gitea), ("grafana", &grafana)] {
        assert_eq!(&std::fs::read_to_string(b.work.join(name).join("compose.yaml")).unwrap(), text, "{name}: the file was changed");
    }
}

#[test]
#[ignore = "live: Ducky's backend and image VM"]
fn apps_live_an_edit_is_synced_and_package_json_rebuilds_only_its_service() {
    let Some(b) = Bench::start("apps_live_an_edit_is_synced_and_package_json_rebuilds_only_its_service") else { return };
    let port = stack_port().unwrap();
    let compose = format!("name: fx-watch\n{}", filled(&b, "watch/compose.yaml", port));
    let dockerfile = filled(&b, "watch/web/Dockerfile", port);
    b.folder("watch", &[("compose.yaml", &compose), ("web/Dockerfile", &dockerfile), ("web/package.json", "{\"version\": \"1.0.0\"}\n"), ("web/src/page.txt", "first page\n")]);
    // From the Compose page: only a stack started there keeps its `build`, which a rebuild needs.
    let inputs = json!({"files": [sandbox_rel(&b.work, "watch/compose.yaml")], "profiles": []});
    // docker-compose may still download: the page then says to preview again.
    let preview = wait_for("the preview", READY, || b.panel("sandbox_compose_preview", json!({"inputs": inputs, "chat_id": b.conv})));
    let token = preview["token"].as_str().filter(|t| !t.is_empty()).unwrap_or_else(|| panic!("no token: {preview}"));
    b.panel("sandbox_compose_apply", json!({"token": token, "chat_id": b.conv})).unwrap();
    // Web's image is built first, and the page's answer doesn't wait for that.
    let (web, db) = wait_for("both services", Duration::from_secs(10 * 60 * SLOWER), || Ok((b.service("fx-watch", "web")?, b.service("fx-watch", "db")?)));
    answers("the first page", port, "/src/page.txt", "first page");

    // Without a watch a saved file stays on the PC: the next step proves the watch, not a mount.
    let page = b.work.join("watch/web/src/page.txt");
    std::fs::write(&page, "saved unwatched\n").unwrap();
    std::thread::sleep(Duration::from_secs(5));
    assert!(http_get(port, "/src/page.txt").unwrap().1.contains("first page"), "the file reached web without a watch");

    let on = b.panel("sandbox_watch", json!({"project": "fx-watch", "on": true, "chat_id": b.conv})).unwrap();
    assert_eq!(on["projects"][0]["on"], true, "{on}");
    std::fs::write(&page, "second page\n").unwrap();
    answers("the edited page in web", port, "/src/page.txt", "second page");
    assert_eq!(b.service("fx-watch", "web").unwrap(), web, "a sync made a new container");

    std::fs::write(b.work.join("watch/web/package.json"), "{\"version\": \"2.0.0\"}\n").unwrap();
    // A build and a new container: longer than an answer takes.
    wait_for("web rebuilt from the new package.json", Duration::from_secs(10 * 60 * SLOWER), || match http_get(port, "/package.json")? {
        (200, body) if body.contains("2.0.0") => Ok(()),
        (status, body) => Err(format!("HTTP {status}: {body}")),
    });
    assert_ne!(b.service("fx-watch", "web").unwrap().0, web.0, "web still runs the old container");
    assert_eq!(b.service("fx-watch", "db").unwrap(), db, "db was started again while only web was rebuilt");
    assert!(http_get(port, "/src/page.txt").unwrap().1.contains("second page"), "the rebuild lost the synced page");

    let off = b.panel("sandbox_watch", json!({"project": "fx-watch", "on": false, "chat_id": b.conv})).unwrap();
    assert_eq!(off["projects"][0]["on"], false, "{off}");
    b.stack_down("fx-watch").unwrap();
}

#[test]
#[ignore = "live: Ducky's backend and its cluster VM, and the network"]
fn apps_live_a_deployment_a_service_and_an_event_show() {
    if no_cluster("apps_live_a_deployment_a_service_and_an_event_show") {
        return;
    }
    let Some(mut b) = Bench::start("apps_live_a_deployment_a_service_and_an_event_show") else { return };
    b.start_cluster();
    b.folder("k8s", &[("shop.yaml", &filled(&b, "cluster/shop.yaml", 0))]);
    b.k8s("kubectl apply -f work/k8s/shop.yaml").unwrap();
    wait_for("the overview of the cluster", READY, || {
        let page = b.panel("sandbox_kube_overview", json!({"project": "", "chat_id": b.conv}))?;
        let all = |list: &str| -> Vec<Value> { under(&page, list).into_iter().flat_map(|l| l.as_array().cloned().unwrap_or_default()).collect() };
        let ready = |name: &str| all("workloads").iter().find(|w| w["name"] == name && w["kind"] == "Deployment").map(|w| (w["rollout"]["desired"].as_u64(), w["rollout"]["ready"].as_u64()));
        let service = all("services").into_iter().find(|s| s["name"] == "web");
        let failed = all("events").iter().any(|e| e["type"] == "Warning" && e["about"].as_str().is_some_and(|a| a.starts_with("Pod/broken-")));
        let shown = ready("web") == Some((Some(1), Some(1))) && ready("broken") == Some((Some(1), Some(0))) && failed;
        if shown && service.is_some_and(|s| s["ports"][0]["port"] == 80 && s["ports"][0]["target"] == 8080) { Ok(()) } else { Err(page.to_string()) }
    });
}

#[test]
#[ignore = "live: Ducky's backend and its cluster VM, and the network"]
fn apps_live_a_chart_installs_upgrades_and_rolls_back() {
    if no_cluster("apps_live_a_chart_installs_upgrades_and_rolls_back") {
        return;
    }
    let Some(mut b) = Bench::start("apps_live_a_chart_installs_upgrades_and_rolls_back") else { return };
    b.start_cluster();
    let (chart, values, template) = (read("chart/Chart.yaml"), filled(&b, "chart/values.yaml", 0), read("chart/templates/web.yaml"));
    let folder = b.folder("chart", &[("Chart.yaml", &chart), ("values.yaml", &values), ("templates/web.yaml", &template)]);
    let helm = |action: &str, args: Value| b.panel("sandbox_helm", json!({"action": action, "args": args, "chat_id": b.conv}));
    // What the cluster itself holds, and the release as the card lists it.
    let shows = |text: &str, version: &str, revision: u64| {
        wait_for(&format!("revision {revision}"), READY, || {
            let page: Value = serde_json::from_str(&b.k8s("kubectl get configmap web-page -o json")?).map_err(|e| e.to_string())?;
            let deploy: Value = serde_json::from_str(&b.k8s("kubectl get deployment web -o json")?).map_err(|e| e.to_string())?;
            let listed = helm("list", json!({}))?;
            let row = listed["releases"].as_array().into_iter().flatten().find(|r| r["name"] == "web").cloned().unwrap_or_default();
            let running = deploy["status"]["readyReplicas"] == 1 && deploy["status"]["observedGeneration"] == deploy["metadata"]["generation"];
            let right = page["data"]["page.txt"] == text && row["version"] == version && row["revision"] == revision && row["state"] == "deployed";
            if running && right { Ok(()) } else { Err(format!("{} · {row} · {}", page["data"], deploy["status"])) }
        });
    };
    helm("install", json!({"name": "web", "chart": folder})).unwrap();
    shows("first", "1.0.0", 1);

    b.folder("chart", &[("Chart.yaml", &chart.replace("version: 1.0.0", "version: 1.1.0")), ("values.yaml", &values.replace("text: first", "text: second"))]);
    helm("upgrade", json!({"name": "web", "namespace": "default", "chart": folder})).unwrap();
    shows("second", "1.1.0", 2);

    // Helm makes going back a revision of its own.
    helm("rollback", json!({"name": "web", "namespace": "default", "revision": 1})).unwrap();
    shows("first", "1.0.0", 3);

    helm("uninstall", json!({"name": "web", "namespace": "default"})).unwrap();
    assert!(b.k8s("kubectl get configmap web-page -o name").is_err(), "the uninstalled release left its ConfigMap");
}

/// kubectl and helm run in the cluster's VM on Linux and Mac: a file a flag names goes there, and
/// what helm writes comes back.
#[test]
#[ignore = "live: Ducky's backend and its cluster VM, and the network"]
fn apps_live_files_go_to_the_cluster_tools_and_what_helm_writes_comes_back() {
    if no_cluster("apps_live_files_go_to_the_cluster_tools_and_what_helm_writes_comes_back") {
        return;
    }
    let Some(mut b) = Bench::start("apps_live_files_go_to_the_cluster_tools_and_what_helm_writes_comes_back") else { return };
    b.start_cluster();
    let work = b.work.clone();
    let there = |rel: &str| assert!(work.join(rel).is_file(), "{rel} is not in the sandbox");
    let pull = "helm pull oci://ghcr.io/stefanprodan/charts/podinfo --version 6.7.1";
    b.k8s(&format!("{pull} -d work/charts")).unwrap();
    there("charts/podinfo-6.7.1.tgz");
    b.k8s(&format!("{pull} -d work/charts --untar --untardir work/open")).unwrap();
    there("open/podinfo/Chart.yaml");

    let (chart, values, template) = (read("chart/Chart.yaml"), filled(&b, "chart/values.yaml", 0), read("chart/templates/web.yaml"));
    b.folder("chart", &[("Chart.yaml", &chart), ("values.yaml", &values), ("templates/web.yaml", &template)]);
    b.k8s("helm template web work/chart --output-dir work/out").unwrap();
    let made: Vec<_> = std::fs::read_dir(work.join("out")).unwrap().flatten().map(|e| e.path().join("templates/web.yaml")).collect();
    assert!(made.iter().any(|file| file.is_file()), "helm template wrote no web.yaml: {made:?}");

    b.folder("files", &[("one.txt", "one"), ("two.txt", "two")]);
    b.k8s("kubectl create configmap files --from-file key=work/files/one.txt,work/files/two.txt").unwrap();
    let map: Value = serde_json::from_str(&b.k8s("kubectl get configmap files -o json").unwrap()).unwrap();
    assert_eq!(map["data"], json!({"key": "one", "two.txt": "two"}));

    let dry = b.k8s("helm install dry work/chart --dry-run=server -o json").unwrap();
    let release: Value = serde_json::from_str(&dry).unwrap_or_else(|e| panic!("no JSON ({e}): {dry}"));
    assert_eq!(release["name"], "dry", "{dry}");

    b.k8s("helm install web work/chart --set-file text=work/files/one.txt").unwrap();
    let page: Value = serde_json::from_str(&b.k8s("kubectl get configmap web-page -o json").unwrap()).unwrap();
    assert_eq!(page["data"]["page.txt"], "one");
}
