//! Live: scan, contents, signature, base and search (`supply_live_*`).
//!
//!   cargo test -p backend --test desktop_cases -- --ignored next_supply::
//!
//! Docker Hub limits pulls, so the cases share few images: one old Alpine, the fixture's own
//! Python image, and one signed image from another registry.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::next_builds::*;
use crate::support::*;
use crate::this_pc::SLOWER;

/// Released in June 2019 and never changed since; its musl has a known critical hole.
const OLD_ALPINE: &str = "docker.io/library/alpine:3.10.0";
/// Signed without a key by its publisher's GitHub workflow.
const SIGNED: &str = "cgr.dev/chainguard/busybox:latest";

/// Asks until the work behind the answer is done. Any refusal ends the case at once, but for
/// two that only mean "ask again": the page's 30 s cut, and an image just made that the list
/// of this chat's images doesn't hold yet (a minute at most, longer on a slow PC).
#[track_caller]
fn finished(what: &str, mut ask: impl FnMut() -> R<Value>) -> Value {
    let began = Instant::now();
    wait_for(what, UP, || match ask() {
        Ok(out) if out["running"] == true => Err("still running".into()),
        // Plain words are no report: the gate's "STOP: ..." after three equal refusals.
        Ok(out) if out["text"].is_string() => panic!("{what}: {}", out["text"]),
        Ok(out) => Ok(out),
        Err(why) if why.contains("timed out after ") || (why.contains("not_found") && began.elapsed() < Duration::from_secs(60 * SLOWER)) => Err(why),
        Err(why) => panic!("{what}: {why}"),
    })
}

/// `sandbox_image_report(image, kind)`, asked again while its scan still runs.
#[track_caller]
fn report(b: &Bench, image: &str, kind: &str) -> Value {
    finished(&format!("the {kind} report of {image}"), || b.tool("sandbox_image_report", json!({"image": image, "kind": kind})))
}

/// An image reference without its digest and tag: `registry/name`.
fn repository(image: &str) -> &str {
    let name = image.split('@').next().unwrap_or(image);
    match name.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => repo,
        _ => name,
    }
}

/// What `sandbox_base_updates` says of the base of this bench's image `tag`.
fn base_state<'a>(b: &Bench, page: &'a Value, tag: &str) -> &'a str {
    let mine = page["items"].as_array().into_iter().flatten().find(|i| i["chat"] == b.conv.as_str() && i["image"].as_str().is_some_and(|n| n.ends_with(&format!("/{tag}"))));
    mine.and_then(|i| i["state"].as_str()).unwrap_or("not listed")
}

#[test]
fn supply_cases_are_discoverable() {
    check_cases(include_str!("next_supply.rs"), "supply_", 5);
    assert_eq!(repository("ghcr.io/a/b:1.2@sha256:00"), "ghcr.io/a/b");
    assert_eq!(repository("localhost:5000/b"), "localhost:5000/b", "a port is no tag");
    assert_eq!(repository("docker.io/library/python"), "docker.io/library/python");
}

#[test]
#[ignore = "live: Ducky's backend and image VM, and the network"]
fn supply_live_an_old_alpine_has_findings_and_the_scan_no_network() {
    let Some(mut b) = Bench::start("supply_live_an_old_alpine_has_findings_and_the_scan_no_network") else { return };
    // An image of its own, so no earlier run's kept result answers instead of a scan.
    let built = b.build("fx-old-alpine:1", &format!("FROM {OLD_ALPINE}\nRUN echo {} > /run-of\n", b.run.ns), json!({})).unwrap();
    let image = built["image"].as_str().expect("the built image's name").to_string();

    // Notes every container there is while the scan works: its image, network and mounts.
    let stop = format!("/tmp/{}.stop", b.run.ns);
    b.undo_in_vm(format!("touch {stop}; sleep 2; rm -f {stop}"));
    let watch = format!(
        "end=$(( $(date +%s) + 14400 )); while [ ! -e {stop} ] && [ $(date +%s) -lt $end ]; do for c in $(podman ps -aq); do podman inspect --format '{{{{.ImageName}}}}|{{{{.HostConfig.NetworkMode}}}}|{{{{range .Mounts}}}}{{{{.Name}}}}:{{{{.RW}}}},{{{{end}}}}' $c; done; sleep 0.2; done 2>/dev/null | sort -u"
    );
    let watcher = b.vm_background(&watch).unwrap();
    let found = report(&b, &image, "vulnerabilities");
    b.vm(&format!("touch {stop}")).unwrap();
    let seen = String::from_utf8_lossy(&watcher.wait_with_output().unwrap().stdout).into_owned();

    let count = |level: &str| found["summary"][level].as_u64().unwrap_or(0);
    assert!(count("critical") + count("high") > 0, "an Alpine of 2019 has no serious finding: {found}");
    assert!(found["findings"][0]["id"].as_str().is_some_and(|id| id.starts_with("CVE-")), "no finding is named: {found}");
    assert!(["critical", "high"].iter().any(|s| found["findings"][0]["severity"] == *s), "the worst comes first: {found}");

    let scanner = repository(backend::sandbox::scan::scanner());
    assert!(!scanner.is_empty(), "this build names no scanner");
    let runs: Vec<&str> = seen.lines().filter(|l| l.contains(scanner)).collect();
    // The run that reads the image (it lies in a volume of its own) has no network and can't
    // write it. Only the database's own download may have a network, and it never sees the image.
    let (reads, rest): (Vec<&str>, Vec<&str>) = runs.into_iter().partition(|l| l.contains("scan-image:"));
    assert!(!reads.is_empty(), "no scan of the image was seen: {seen}");
    assert!(reads.iter().all(|l| l.contains("|none|") && l.contains("scan-image:false")), "the scan had a network or could write the image: {reads:?}");
    eprintln!("desktop-next: the scanner's other runs: {rest:?}");
}

#[test]
#[ignore = "live: Ducky's backend and image VM, and the network"]
fn supply_live_the_contents_list_names_musl() {
    let Some(b) = Bench::start("supply_live_the_contents_list_names_musl") else { return };
    assert!(b.run_in(OLD_ALPINE, "cat /etc/alpine-release").unwrap().starts_with("3.10"));
    let list = finished("the contents list", || b.panel("sandbox_image_sbom", json!({"image": OLD_ALPINE})));
    let packages = list["packages"].as_array().cloned().unwrap_or_default();
    let musl = packages.iter().find(|p| p["name"] == "musl").unwrap_or_else(|| panic!("no musl in {list}"));
    assert!(musl["version"].as_str().is_some_and(|v| v.starts_with("1.1.")) && musl["license"] == "MIT", "{musl}");
    assert!(packages.iter().any(|p| p["name"] == "busybox"), "{list}");
}

#[test]
#[ignore = "live: Ducky's backend and image VM, and the network"]
fn supply_live_a_signed_image_names_its_signer_and_a_plain_one_does_not() {
    let Some(b) = Bench::start("supply_live_a_signed_image_names_its_signer_and_a_plain_one_does_not") else { return };
    b.run_in(SIGNED, "true").unwrap();
    let signed = report(&b, SIGNED, "signature");
    assert_eq!(signed["state"], "signed", "{signed}");
    let who = signed["identity"].as_str().unwrap_or_default();
    assert!(who.starts_with("https://github.com/chainguard-images/"), "the signer isn't named: {signed}");
    assert!(signed["issuer"].as_str().is_some_and(|i| i.contains("token.actions.githubusercontent.com")), "{signed}");

    let plain = b.image("PYTHON_IMAGE");
    b.run_in(&plain, "true").unwrap();
    // Not signed is a fact, not an alarm: never `wrong`, and never `unknown` with the network up.
    let answer = report(&b, &plain, "signature");
    assert_eq!(answer["state"], "unsigned", "{answer}");
}

/// The tag `python:3.12-alpine` moved on long ago. Here it still points at the fixture's
/// pinned build, as on a PC that pulled it back then.
#[test]
#[ignore = "live: Ducky's backend and image VM, and the network"]
fn supply_live_a_moved_tag_shows_a_newer_base() {
    let Some(mut b) = Bench::start("supply_live_a_moved_tag_shows_a_newer_base") else { return };
    // The index's digest: what a registry answers for a tag.
    let (tag, old) = ("docker.io/library/python:3.12-alpine", pinned(&lock(), "PYTHON_IMAGE", None).unwrap());
    b.podman(&["pull", "-q", &old]).unwrap();
    b.undo_in_vm(format!("podman untag {tag} {tag} 2>/dev/null || true"));
    b.podman(&["tag", &old, tag]).unwrap();
    b.build("fx-moved:1", &format!("FROM {tag}\nRUN echo moved > /which\n"), json!({})).unwrap();
    b.build("fx-fixed:1", &format!("FROM {old}\nRUN echo fixed > /which\n"), json!({})).unwrap();
    // Pulled this minute, so nothing newer can be there: "update" has to mean something.
    let now = "docker.io/library/alpine:3";
    b.podman(&["pull", "-q", now]).unwrap();
    b.build("fx-now:1", &format!("FROM {now}\nRUN echo now > /which\n"), json!({})).unwrap();

    let page = finished("the check of the bases", || b.panel("sandbox_base_updates", json!({})));
    assert_eq!(base_state(&b, &page, "fx-moved:1"), "update", "{page}");
    assert_eq!(base_state(&b, &page, "fx-fixed:1"), "pinned", "a base named by its digest is left alone: {page}");
    assert_eq!(base_state(&b, &page, "fx-now:1"), "current", "{page}");
    // Looking is never pulling: the local tag still holds the old build.
    let id = |image: &str| b.podman(&["image", "inspect", "--format", "{{.Id}}", image]).unwrap();
    assert_eq!(id(tag), id(&old), "the check pulled the newer base");
}

#[test]
#[ignore = "live: Ducky's backend and image VM, and the network"]
fn supply_live_search_finds_postgres() {
    let Some(b) = Bench::start("supply_live_search_finds_postgres") else { return };
    // Docker Hub's search has hiccups of its own: asked again for a minute.
    let found = wait_for("Docker Hub's search", Duration::from_secs(60), || b.tool("sandbox_image_search", json!({"query": "postgres"})));
    let first = &found["rows"][0];
    assert!(first["name"].as_str().is_some_and(|n| n.ends_with("postgres")) && first["official"] == true, "the official image isn't first: {found}");
    let page = wait_for("the page's search", Duration::from_secs(60), || b.panel("sandbox_image_search", json!({"query": "postgres"})));
    assert_eq!(page["rows"][0]["name"], first["name"], "the page and the agent see the same first row");
}
