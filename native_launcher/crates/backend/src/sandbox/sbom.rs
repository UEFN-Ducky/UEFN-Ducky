//! Lists an image's packages and their licenses, and saves the list as SPDX.
//!
//! The scanner is `scan::scanner()`'s pinned image (Grype), run as the scan runs it: the image
//! saved into a throwaway volume of the VM, that volume read only, no network, nothing of the
//! person's mounted. Grype's CycloneDX report names every package it read, not only the ones
//! with findings; it can't write SPDX, so [`spdx`] makes that document here. Grype doesn't
//! start without its vulnerability database: the scan's is used however old it is, and fetched
//! only when there is none ([`update_args`]: a network, and no image).
//!
//! Licenses are shown as the packages declare them, never judged. Listing takes up to minutes,
//! so a call answers `running` after [`WAIT`]; the same call again waits on for the answer.

#![allow(clippy::disallowed_methods)] // the file and podman work is sync; `tab` and `agent` wrap it in spawn_blocking

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::watch;

use super::panel::refusal;
use super::registry::Runner;
use super::tools::{agent_actions, agent_reads};
use super::vm::caps::{limit_flags, CapsLevel};
use super::vm::{self, run_image};
use super::{builds, containers, inventory, paths, platform_notice, registry, scan};
use crate::api::Api;

type Fields = Map<String, Value>;

/// What a package without a license says.
pub const UNKNOWN: &str = "unknown";
/// The scan's database volume (`scan::DB_VOLUME`).
const DB_VOLUME: &str = "ducky-scan-db";
/// Holds the saved image while one list is made; not the scan's, so both may run.
const IMAGE_VOLUME: &str = "ducky-sbom-image";
const MEMORY_MB: u64 = 2048;
const CPUS: f64 = 2.0;
const PIDS: u32 = 512;
const QUICK: Duration = Duration::from_secs(60);
/// The first one also pulls the scanner.
const STATUS_LIMIT: Duration = Duration::from_secs(5 * 60);
const UPDATE_LIMIT: Duration = Duration::from_secs(15 * 60);
const SAVE_LIMIT: Duration = Duration::from_secs(10 * 60);
const LIST_LIMIT: Duration = Duration::from_secs(10 * 60);
/// The client outlives the container's own time cap by this, so Podman's answer is heard.
const GRACE: Duration = Duration::from_secs(30);
/// How long one call waits before it answers `running`.
const WAIT: Duration = Duration::from_secs(20);
/// Rows the tab gets; the saved file always has all of them.
const MAX_ROWS: usize = 5000;
/// Lists kept in memory by image id, so Save doesn't read the image again.
const KEPT: usize = 4;

static PARTS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Package {
    name: String,
    version: String,
    /// The package manager it came with (`apk`, `deb`, `npm`, ...).
    kind: String,
    /// As people read it.
    license: String,
    /// As an SPDX expression; empty = none declared.
    expression: String,
    purl: String,
}

/// One image's list and the file made of it.
#[derive(Clone, Debug)]
struct List {
    id: String,
    name: String,
    rows: Arc<Vec<Package>>,
    document: Arc<String>,
}

// ---------------------------------------------------------------- the scanner's report

/// The name a license outside SPDX's own list has in the document; `texts` keeps what it stands for.
fn license_ref(text: &str, texts: &mut BTreeMap<String, String>) -> String {
    let plain: String = text.trim_start_matches("LicenseRef-").chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '-' }).take(80).collect();
    let base = format!("LicenseRef-{plain}");
    let mut name = base.clone();
    let mut n = 1;
    // Two texts that look alike once cleaned stay two licenses.
    while texts.get(&name).is_some_and(|held| held != text) {
        n += 1;
        name = format!("{base}-{n}");
    }
    texts.insert(name.clone(), text.to_string());
    name
}

/// A component's licenses: what people read, and the SPDX expression.
fn licenses(component: &Value, texts: &mut BTreeMap<String, String>) -> (String, String) {
    let (mut shown, mut parts) = (Vec::<String>::new(), Vec::<String>::new());
    for choice in component["licenses"].as_array().into_iter().flatten() {
        let text = |v: &Value| v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        let (read, part) = if let Some(id) = text(&choice["license"]["id"]) {
            (id.clone(), id)
        } else if let Some(expression) = text(&choice["expression"]) {
            for word in expression.split(|c: char| c.is_whitespace() || c == '(' || c == ')').filter(|w| w.starts_with("LicenseRef-")) {
                texts.entry(word.to_string()).or_insert_with(|| word.to_string());
            }
            let part = if expression.contains(' ') { format!("({expression})") } else { expression.clone() };
            (expression, part)
        } else if let Some(name) = text(&choice["license"]["name"]) {
            // Grype cuts an expression it can't read into its words: the joining ones are no license.
            if ["AND", "OR", "WITH"].contains(&name.to_ascii_uppercase().as_str()) {
                continue;
            }
            let part = license_ref(&name, texts);
            (name, part)
        } else {
            continue;
        };
        if !parts.contains(&part) {
            shown.push(read);
            parts.push(part);
        }
    }
    if parts.is_empty() { (UNKNOWN.into(), String::new()) } else { (shown.join(" AND "), parts.join(" AND ")) }
}

/// The packages of Grype's CycloneDX report, by name. The system itself and plain files have no
/// package type and are left out.
fn read_report(text: &str) -> Result<(Vec<Package>, BTreeMap<String, String>), String> {
    let report: Value = serde_json::from_str(text).map_err(|_| "the scanner's answer came back incomplete".to_string())?;
    if report["bomFormat"] != "CycloneDX" {
        return Err("the scanner's answer is not a package list".into());
    }
    let mut texts = BTreeMap::new();
    let mut rows = Vec::new();
    // An image without packages (a scratch one) has no `components` at all.
    for component in report["components"].as_array().into_iter().flatten() {
        let Some(kind) = component["properties"].as_array().into_iter().flatten().find(|p| p["name"] == "syft:package:type").and_then(|p| p["value"].as_str()) else { continue };
        let Some(name) = component["name"].as_str() else { continue };
        let (license, expression) = licenses(component, &mut texts);
        rows.push(Package {
            name: name.into(),
            version: component["version"].as_str().unwrap_or_default().into(),
            kind: kind.into(),
            license,
            expression,
            purl: component["purl"].as_str().unwrap_or_default().into(),
        });
    }
    rows.sort_by(|a, b| (&a.name, &a.version, &a.kind, &a.purl).cmp(&(&b.name, &b.version, &b.kind, &b.purl)));
    rows.dedup();
    Ok((rows, texts))
}

// ---------------------------------------------------------------- the document

/// `2026-12-24T12:00:00Z`, the one form SPDX takes.
fn utc(secs: u64) -> String {
    // Days to a date (Howard Hinnant's `civil_from_days`), for dates after 1970.
    let days = secs / 86_400 + 719_468;
    let (era, of_era) = (days / 146_097, days % 146_097);
    let year = (of_era - of_era / 1_460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let shifted = (5 * of_year + 2) / 153;
    let (day, month) = (of_year - (153 * shifted + 2) / 5 + 1, if shifted < 10 { shifted + 3 } else { shifted - 9 });
    let year = year + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", secs / 3_600 % 24, secs / 60 % 60, secs % 60)
}

/// The SPDX 2.3 document of one image. `name` never carries a chat's part of an image name.
fn spdx(name: &str, id: &str, rows: &[Package], texts: &BTreeMap<String, String>, created: &str) -> String {
    let none = "NOASSERTION";
    let image = "SPDXRef-Image";
    let mut packages = vec![json!({
        "SPDXID": image, "name": name, "versionInfo": format!("sha256:{id}"), "downloadLocation": none, "filesAnalyzed": false,
        "licenseConcluded": none, "licenseDeclared": none, "copyrightText": none, "primaryPackagePurpose": "CONTAINER",
    })];
    let mut relations = vec![json!({"spdxElementId": "SPDXRef-DOCUMENT", "relationshipType": "DESCRIBES", "relatedSpdxElement": image})];
    for (n, row) in rows.iter().enumerate() {
        let package = format!("SPDXRef-Package-{}", n + 1);
        let mut entry = json!({
            "SPDXID": package, "name": row.name, "versionInfo": row.version, "downloadLocation": none, "filesAnalyzed": false,
            "licenseConcluded": none, "licenseDeclared": if row.expression.is_empty() { none } else { row.expression.as_str() }, "copyrightText": none,
        });
        if !row.purl.is_empty() {
            entry["externalRefs"] = json!([{"referenceCategory": "PACKAGE-MANAGER", "referenceType": "purl", "referenceLocator": row.purl}]);
        }
        packages.push(entry);
        relations.push(json!({"spdxElementId": image, "relationshipType": "CONTAINS", "relatedSpdxElement": package}));
    }
    let space: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '-' }).collect();
    let mut document = json!({
        "spdxVersion": "SPDX-2.3", "dataLicense": "CC0-1.0", "SPDXID": "SPDXRef-DOCUMENT", "name": name,
        "documentNamespace": format!("https://spdx.org/spdxdocs/{space}-{id}-{created}"),
        "creationInfo": {"created": created, "creators": ["Tool: UEFN-Ducky", "Tool: grype"]},
        "packages": packages, "relationships": relations,
    });
    if !texts.is_empty() {
        document["hasExtractedLicensingInfos"] = texts.iter().map(|(name, text)| json!({"licenseId": name, "extractedText": text, "name": text})).collect();
    }
    document.to_string()
}

/// How often each value comes, the most frequent first.
fn counts<'a>(key: &str, values: impl Iterator<Item = &'a str>) -> Vec<Value> {
    let mut seen = BTreeMap::<&str, usize>::new();
    for value in values {
        *seen.entry(value).or_default() += 1;
    }
    let mut out: Vec<_> = seen.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    out.into_iter().map(|(value, count)| json!({key: value, "count": count})).collect()
}

// ---------------------------------------------------------------- the file

/// Writes the whole document beside `dest` first and then gives it its name: a full disk or a
/// stop leaves no half file. A file that is already there stays as it is.
fn write_whole(dest: &Path, text: &str) -> Result<(), Value> {
    let whole = serde_json::from_str::<Value>(text).is_ok_and(|document| document["spdxVersion"].is_string() && document["packages"].is_array());
    if !whole {
        return Err(refusal("unknown", "The package list is incomplete; nothing was saved.".into(), None));
    }
    let folder = dest.parent().filter(|folder| folder.is_dir()).ok_or_else(|| refusal("invalid", format!("There is no folder for {}.", dest.display()), Some("Pick a folder that exists.")))?;
    let taken = || {
        let mut out = refusal("conflict", format!("A file is already at {}; it was left alone.", dest.display()), Some("Choose another name."));
        out["exists"] = true.into();
        out
    };
    if std::fs::symlink_metadata(dest).is_ok() {
        return Err(taken());
    }
    let failed = |error: std::io::Error| refusal("unknown", format!("Could not write {}: {error}", dest.display()), None);
    let part = folder.join(format!(".ducky-sbom-{}-{}.part", std::process::id(), PARTS.fetch_add(1, Ordering::Relaxed)));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .and_then(|mut file| file.write_all(text.as_bytes()).and_then(|()| file.sync_all()))
        .map_err(failed)
        .and_then(|()| if std::fs::symlink_metadata(dest).is_ok() { Err(taken()) } else { std::fs::rename(&part, dest).map_err(failed) });
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written
}

/// Where an agent's file goes: inside its sandbox's work folder (links resolved), nowhere else.
fn agent_dest(sandbox: &Path, given: &str) -> Result<PathBuf, Value> {
    let work = sandbox.join("work");
    let path = Path::new(given);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else if path.starts_with("work") {
        sandbox.join(path)
    } else {
        work.join(path)
    };
    if paths::norm(&path) == paths::norm(&work) || !paths::is_inside(&path, &work) {
        return Err(refusal("forbidden", format!("'{given}' is outside this chat's sandbox; nothing was saved."), Some("Give a file name inside the sandbox's work folder.")));
    }
    Ok(path)
}

/// The file the person picked in the tab.
fn person_dest(given: &str) -> Result<PathBuf, Value> {
    let path = PathBuf::from(given);
    if !path.is_absolute() || path.file_name().is_none() {
        return Err(refusal("invalid", format!("'{given}' is not a full file path."), Some("Give the folder and the file name, like D:\\lists\\shop.spdx.json.")));
    }
    Ok(path)
}

// ---------------------------------------------------------------- the list run

fn words(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// What each of the scanner's containers has: caps, no rights, gone when it ends.
fn contained(name: &str, level: CapsLevel, limit: Duration) -> Vec<String> {
    let mut args = words(&["run", "--rm", "--replace", "--name", name, "--cap-drop=all", "--security-opt", "no-new-privileges"]);
    args.push(format!("--timeout={}", limit.as_secs()));
    args.extend(limit_flags(level, MEMORY_MB, CPUS, PIDS));
    args.push(format!("--env=GOMEMLIMIT={}MiB", MEMORY_MB * 9 / 10));
    args.extend(words(&["--env=GRYPE_DB_CACHE_DIR=/db", "--env=GRYPE_CHECK_FOR_APP_UPDATE=false", "--env=GRYPE_DB_AUTO_UPDATE=false", "--env=GRYPE_DB_VALIDATE_AGE=false"]));
    args
}

/// Is there a database at all? Exit 0 = yes. It also pulls the scanner once.
fn status_args(level: CapsLevel, scanner: &str) -> Vec<String> {
    let mut args = contained("ducky-sbom-status", level, STATUS_LIMIT);
    args.extend(words(&["--pull=missing", "--network", "none", "-v", &format!("{DB_VOLUME}:/db:ro"), scanner, "db", "status", "-o", "json"]));
    args
}

/// The database: the network, and no image.
fn update_args(level: CapsLevel, scanner: &str) -> Vec<String> {
    let mut args = contained("ducky-sbom-update", level, UPDATE_LIMIT);
    args.extend(words(&["--pull=missing", "-v", &format!("{DB_VOLUME}:/db"), scanner, "db", "update", "-q"]));
    args
}

/// The list: the image and the database read only, and no network.
fn list_args(level: CapsLevel, scanner: &str) -> Vec<String> {
    let mut args = contained("ducky-sbom-run", level, LIST_LIMIT);
    args.extend(words(&["--pull=never", "--network", "none", "-v", &format!("{IMAGE_VOLUME}:/image:ro"), "-v", &format!("{DB_VOLUME}:/db:ro")]));
    args.extend(words(&[scanner, "-q", "-o", "cyclonedx-json", "docker-archive:/image/image.tar"]));
    args
}

/// `podman save` inside the VM. `machine`: Windows, whose Podman is a remote client that would
/// write the file on the PC, so it goes through the machine's shell. `folder` and `id` are
/// checked by the caller: plain characters only.
fn save_args(machine: Option<&str>, folder: &str, id: &str) -> Vec<String> {
    let file = format!("{folder}/image.tar");
    let save = ["save", "-q", "--format", "docker-archive", "-o", &file, id];
    match machine {
        None => words(&save),
        Some(machine) => words(&["machine", "ssh", machine, &format!("podman {}", save.join(" "))]),
    }
}

/// One podman call's stdout, or the last line it said.
fn podman(run: &Runner, args: Vec<String>, limit: Duration) -> Result<String, String> {
    match run(&args, limit) {
        Ok((true, out, _)) => Ok(out),
        Ok((false, _, said)) => Err(said.lines().map(str::trim).rfind(|line| !line.is_empty()).unwrap_or("it gave no reason").to_string()),
        Err(why) => Err(why),
    }
}

/// The image's id in the VM's store and the name its document carries: its first tag, without
/// the chat's part of a name Ducky gave (`localhost/ducky-1a2b3c4d/shop:1` is `shop:1`).
fn look_up(run: &Runner, image: &str) -> Result<(String, String), Value> {
    run_image::image_ok(image).map_err(|why| refusal("invalid", why, None))?;
    let out = podman(run, words(&["image", "inspect", "--format", "{{.Id}}|{{range .RepoTags}}{{.}} {{end}}", image]), QUICK)
        .map_err(|why| refusal("not_found", format!("{image} isn't in Ducky's VM: {why}"), Some("Pull or build it first.")))?;
    let (id, tags) = out.trim().split_once('|').unwrap_or((out.trim(), ""));
    let id = id.trim_start_matches("sha256:").to_string();
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(refusal("unknown", format!("The VM gave no id for {image}."), None));
    }
    let tag = tags.split_whitespace().next().unwrap_or(&id);
    let name = tag.strip_prefix("localhost/ducky-").and_then(|rest| rest.split_once('/')).map_or(tag, |(_, own)| own).to_string();
    Ok((id, name))
}

/// The image saved into a fresh volume in the VM and listed there: the scanner's report.
fn save_and_list(run: &Runner, machine: Option<&str>, level: CapsLevel, scanner: &str, id: &str) -> Result<String, String> {
    podman(run, words(&["volume", "create", IMAGE_VOLUME]), QUICK)?;
    let folder = podman(run, words(&["volume", "inspect", "--format", "{{.Mountpoint}}", IMAGE_VOLUME]), QUICK)?.trim().to_string();
    if !folder.starts_with('/') || !folder.chars().all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c)) {
        return Err(format!("the VM gave no usable folder for the image ({folder:?})"));
    }
    podman(run, save_args(machine, &folder, id), SAVE_LIMIT).map_err(|why| format!("the image could not be saved: {why}"))?;
    podman(run, list_args(level, scanner), LIST_LIMIT + GRACE)
}

static LISTS: Mutex<Vec<List>> = Mutex::new(Vec::new());

/// The image's list, from memory when this image was listed before.
fn list(run: &Runner, machine: Option<&str>, level: CapsLevel, scanner: &str, image: &str) -> Result<List, Value> {
    // One at a time: each takes up to 2 GB in the VM, and they share the image volume.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let (id, name) = look_up(run, image)?;
    let held = || LISTS.lock().unwrap_or_else(PoisonError::into_inner);
    let known = held().iter().find(|list| list.id == id).cloned();
    if let Some(list) = known {
        return Ok(list);
    }
    if !scanner.contains("grype") {
        return Err(refusal("unsupported", "This Ducky has no scanner that can list an image's packages; nothing ran.".into(), None));
    }
    let failed = |why: String, fix: &str| refusal("unknown", format!("Could not list the packages of {image}: {why}"), Some(fix));
    // Grype doesn't start without a database, and an old one is as good for a list.
    if podman(run, status_args(level, scanner), STATUS_LIMIT + GRACE).is_err() {
        podman(run, update_args(level, scanner), UPDATE_LIMIT + GRACE)
            .map_err(|why| failed(why, "The first list needs the internet once, for the scanner and its database. Check the connection, then try again."))?;
    }
    let drop_image = || podman(run, words(&["volume", "rm", "-f", IMAGE_VOLUME]), QUICK);
    let _ = drop_image(); // one an ended Ducky left
    let report = save_and_list(run, machine, level, scanner, &id);
    let _ = drop_image();
    let (rows, texts) = report.and_then(|text| read_report(&text)).map_err(|why| failed(why, "Try again."))?;
    let document = spdx(&name, &id, &rows, &texts, &utc(paths::now() as u64));
    let list = List { id, name, rows: Arc::new(rows), document: Arc::new(document) };
    let mut lists = held();
    if lists.len() >= KEPT {
        lists.remove(0);
    }
    lists.push(list.clone());
    Ok(list)
}

// ---------------------------------------------------------------- the answers

/// The answer both callers share: totals per kind and license, never a package's own text.
fn summary(image: &str, list: &List) -> Value {
    json!({
        "ok": true, "image": image, "image_id": list.id, "name": list.name, "total": list.rows.len(),
        "kinds": counts("kind", list.rows.iter().map(|p| p.kind.as_str())),
        "licenses": counts("license", list.rows.iter().map(|p| p.license.as_str())),
    })
}

fn with_rows(mut out: Value, rows: &[Package]) -> Value {
    out["packages"] = rows.iter().take(MAX_ROWS).map(|p| json!({"name": p.name, "version": p.version, "kind": p.kind, "license": p.license})).collect();
    out["truncated"] = (rows.len() > MAX_ROWS).into();
    out
}

/// Lists `image` in the machine that has it, awake and held up until it is done, and saves it to
/// `dest`. `chat`: who asks; "" is the person's tab.
fn list_live(image: &str, chat: &str, dest: Option<&Path>, allowed: impl FnOnce() -> Result<(), Value>) -> Result<(Value, List), Value> {
    let (name, which) = inventory::find_image(image, chat);
    let engine = vm::production_of(&which);
    let engine = run_image::ensure_ready(engine.as_deref()).map_err(|why| refusal("disconnected", why, None))?;
    let _held = engine.hold();
    engine.wake().map_err(|error| refusal("disconnected", error.to_string(), None))?;
    allowed()?;
    let machine = vm::vm_of(&which);
    let ssh = (!machine.engine().os().lima()).then(|| machine.engine().machine().to_string());
    let level = vm::caps_for_run(which.chat().unwrap_or_default());
    let list = list(&registry::podman_runner(which), ssh.as_deref(), level, scan::scanner(), &name)?;
    let mut out = summary(image, &list);
    if let Some(dest) = dest {
        write_whole(dest, &list.document)?;
        out["saved"] = dest.to_string_lossy().into();
    }
    Ok((out, list))
}

type Running = Mutex<HashMap<String, watch::Receiver<Option<Value>>>>;
/// Lists being made, and finished ones nobody has read yet, by who asked for what.
// ponytail: an answer nobody comes back for stays until Ducky closes; one per question.
static RUNNING: LazyLock<Running> = LazyLock::new(Default::default);

/// Joins the same question that runs, or starts `work`, and waits up to `wait` for its answer,
/// which is handed out once.
async fn answer_within(running: &Running, key: &str, wait: Duration, work: impl FnOnce() -> Value + Send + 'static) -> Value {
    let mut answer = {
        let mut held = running.lock().unwrap_or_else(PoisonError::into_inner);
        held.entry(key.to_string())
            .or_insert_with(|| {
                let (tx, rx) = watch::channel(None);
                tokio::task::spawn_blocking(move || {
                    let _ = tx.send(Some(work()));
                });
                rx
            })
            .clone()
    };
    let done = match tokio::time::timeout(wait, answer.wait_for(Option::is_some)).await {
        Err(_) => return json!({"ok": true, "running": true}),
        Ok(done) => done.ok().and_then(|answer| answer.clone()),
    };
    running.lock().unwrap_or_else(PoisonError::into_inner).remove(key);
    done.unwrap_or_else(|| refusal("unknown", "Listing the packages stopped unexpectedly.".into(), Some("Try again.")))
}

fn text(args: &Value, key: &str) -> String {
    args[key].as_str().unwrap_or_default().trim().to_string()
}

/// The tab's calls; `name` is the panel method. `sandbox_image_sbom(image, save_to='')`
/// answers the packages; with `save_to` (a full path the person picked) the file is written too.
/// `{ok, running: true}`: not done yet, ask the same again.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = platform_notice::later_here("sbom") {
        return later;
    }
    let args = Value::Object(args);
    let (image, save_to) = (text(&args, "image"), text(&args, "save_to"));
    let dest = match (!save_to.is_empty()).then(|| person_dest(&save_to)).transpose() {
        Ok(dest) => dest,
        Err(refused) => return refused,
    };
    answer_within(&RUNNING, &format!("\n{image}\n{save_to}"), WAIT, move || {
        list_live(&image, "", dest.as_deref(), || Ok(())).map_or_else(|refused| refused, |(out, list)| with_rows(out, &list.rows))
    })
    .await
}

/// An agent's call; `who` says which chat asks. Counts per kind and license; `save_to` puts
/// the file in the chat's own sandbox. Another chat's image is refused.
pub async fn agent(args: Value, who: Value) -> Value {
    if let Some(later) = platform_notice::later_here("sbom") {
        return later;
    }
    let Some(me) = agent_reads::caller(&who) else { return agent_reads::failed(agent_reads::NO_CHAT, "no_chat") };
    let (image, save_to) = (text(&args, "image"), text(&args, "save_to"));
    answer_within(&RUNNING, &format!("{}\n{image}\n{save_to}", me.chat), WAIT, move || {
        let dest = (!save_to.is_empty()).then(|| paths::sandbox_dir(&me.chat, false).map_err(|why| refusal("invalid", why, None)).and_then(|dir| agent_dest(&dir, &save_to)));
        let dest = match dest.transpose() {
            Ok(dest) => dest,
            Err(refused) => return refused,
        };
        let owner = agent_actions::owner(&me);
        let full = match containers::run_name(&owner, &image, &builds::history(&me.chat)) {
            Ok(full) => full,
            Err(why) => return refusal("not_found", why, None),
        };
        // The store only, and a private image only with this project's grant.
        let allowed = || registry::shared().peek(&owner, &full).map(drop).map_err(|why| refusal("not_found", run_image::unresolved_message(&image, &why), None));
        list_live(&full, &me.chat, dest.as_deref(), allowed).map_or_else(|refused| refused, |(out, _)| out)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRYPE: &str = "ghcr.io/anchore/grype@sha256:abc";

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn dir(tag: &str) -> Dir {
        let path = std::env::temp_dir().join(format!("ducky-sbom-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("work")).unwrap();
        Dir(path)
    }

    fn component(name: &str, kind: &str, licenses: Value) -> Value {
        json!({"type": "library", "name": name, "version": "1.0", "purl": format!("pkg:{kind}/{name}@1.0"), "licenses": licenses,
            "properties": [{"name": "syft:location:0:path", "value": "/lib"}, {"name": "syft:package:type", "value": kind}]})
    }

    /// As Grype 0.124.0 writes it (`-o cyclonedx-json`).
    fn report() -> String {
        json!({"bomFormat": "CycloneDX", "specVersion": "1.7", "metadata": {"component": {"type": "container", "name": "/image/image.tar"}}, "components": [
            {"type": "operating-system", "name": "alpine", "version": "3.25.0", "properties": [{"name": "syft:distro:id", "value": "alpine"}]},
            component("zlib", "apk", json!([{"license": {"id": "Zlib"}}])),
            component("musl", "apk", json!([{"license": {"id": "MIT"}}])),
            component("left-pad", "npm", Value::Null),
            component("busybox", "apk", json!([{"license": {"id": "MIT"}}, {"license": {"name": "My Own (v2)"}}])),
            component("ssl", "apk", json!([{"expression": "MIT OR LicenseRef-old"}])),
        ], "vulnerabilities": [{"id": "CVE-1"}]})
        .to_string()
    }

    fn document() -> String {
        let (rows, texts) = read_report(&report()).unwrap();
        spdx("alpine:3.25", "ab12", &rows, &texts, "2026-12-24T12:00:00Z")
    }

    /// Podman with one image (`id`); `database` = there is one already. Every argv is kept.
    fn podman_with(id: &'static str, database: bool, printed: String) -> (Runner, Arc<Mutex<Vec<Vec<String>>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let run: Runner = Box::new(move |args: &[String], _| {
            seen.lock().unwrap().push(args.to_vec());
            let has = |word: &str| args.iter().any(|a| a == word);
            Ok(match args[0].as_str() {
                "image" => (true, format!("sha256:{id}|localhost/ducky-1a2b3c4d/shop:1 \n"), String::new()),
                "volume" if has("inspect") => (true, "/v/ducky-sbom-image/_data\n".into(), String::new()),
                "run" if has("status") => (database, "{}".into(), String::new()),
                "run" if has("cyclonedx-json") => (true, printed.clone(), String::new()),
                _ => (true, String::new(), String::new()),
            })
        });
        (run, calls)
    }

    #[test]
    fn a_package_without_a_license_says_unknown() {
        let (rows, _) = read_report(&report()).unwrap();
        let shown: Vec<(&str, &str, &str)> = rows.iter().map(|p| (p.name.as_str(), p.kind.as_str(), p.license.as_str())).collect();
        assert_eq!(
            shown,
            [("busybox", "apk", "MIT AND My Own (v2)"), ("left-pad", "npm", UNKNOWN), ("musl", "apk", "MIT"), ("ssl", "apk", "MIT OR LicenseRef-old"), ("zlib", "apk", "Zlib")],
            "the system itself is no package"
        );
        let list = List { id: "ab12".into(), name: "shop:1".into(), rows: Arc::new(rows), document: Arc::default() };
        let out = summary("alpine:3.25", &list);
        assert_eq!(out["kinds"], json!([{"kind": "apk", "count": 4}, {"kind": "npm", "count": 1}]));
        assert!(out["licenses"].as_array().unwrap().contains(&json!({"license": "unknown", "count": 1})));
        assert_eq!(with_rows(out, &list.rows)["packages"][1], json!({"name": "left-pad", "version": "1.0", "kind": "npm", "license": "unknown"}));
        assert!(read_report(r#"{"bomFormat": "CycloneDX"}"#).unwrap().0.is_empty(), "an image without packages");
    }

    #[test]
    fn the_words_between_licenses_are_no_licenses() {
        // Alpine's "BSD-2-Clause AND custom" and the like, as Grype gives them: word by word.
        let cut = component("pcre2", "apk", json!([{"license": {"id": "BSD-2-Clause"}}, {"license": {"name": "AND"}}, {"license": {"name": "and"}}, {"license": {"name": "custom"}}]));
        let mut texts = BTreeMap::new();
        assert_eq!(licenses(&cut, &mut texts), ("BSD-2-Clause AND custom".into(), "BSD-2-Clause AND LicenseRef-custom".into()));
        assert_eq!(texts.len(), 1, "no text called AND in the document");
    }

    #[test]
    fn the_document_is_spdx_with_every_license_it_names() {
        let document: Value = serde_json::from_str(&document()).unwrap();
        assert_eq!((document["spdxVersion"].as_str(), document["dataLicense"].as_str()), (Some("SPDX-2.3"), Some("CC0-1.0")));
        let packages = document["packages"].as_array().unwrap();
        assert_eq!(packages.len(), 6, "the image and its five packages");
        let declared: Vec<&str> = packages.iter().map(|p| p["licenseDeclared"].as_str().unwrap()).collect();
        assert_eq!(declared, ["NOASSERTION", "MIT AND LicenseRef-My-Own--v2-", "NOASSERTION", "MIT", "(MIT OR LicenseRef-old)", "Zlib"]);
        // A license outside SPDX's list is explained in the document, or a reader refuses it.
        let explained: Vec<&str> = document["hasExtractedLicensingInfos"].as_array().unwrap().iter().filter_map(|l| l["licenseId"].as_str()).collect();
        assert_eq!(explained, ["LicenseRef-My-Own--v2-", "LicenseRef-old"]);
        assert_eq!(packages[1]["externalRefs"][0]["referenceLocator"], "pkg:apk/busybox@1.0");
        assert_eq!(document["relationships"].as_array().unwrap().len(), 6);
        // Two names that clean to the same word stay two.
        let mut texts = BTreeMap::new();
        assert_ne!(license_ref("a b", &mut texts), license_ref("a/b", &mut texts));
        assert_eq!((utc(0), utc(951_782_400), utc(1_798_113_600)), ("1970-01-01T00:00:00Z".into(), "2000-02-29T00:00:00Z".into(), "2026-12-24T12:00:00Z".into()));
    }

    #[test]
    fn an_spdx_file_is_written_whole_or_not_at_all() {
        let d = dir("whole");
        let dest = d.0.join("alpine.spdx.json");
        let names = || std::fs::read_dir(&d.0).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n != "work").collect::<Vec<_>>();
        // Cut off in the middle: no file, and nothing left beside it.
        let whole = document();
        assert_eq!(write_whole(&dest, &whole[..whole.len() / 2]).unwrap_err()["ok"], false);
        assert_eq!(write_whole(&dest, "{}").unwrap_err()["ok"], false);
        assert!(names().is_empty(), "{:?}", names());
        write_whole(&dest, &whole).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), whole);
        assert_eq!(names(), ["alpine.spdx.json"]);
        // A file that is there is never replaced.
        std::fs::write(&dest, "mine").unwrap();
        let refused = write_whole(&dest, &whole).unwrap_err();
        assert_eq!((refused["code"].as_str(), refused["exists"].as_bool()), (Some("conflict"), Some(true)));
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "mine");
        assert_eq!(write_whole(&d.0.join("gone").join("a.json"), &whole).unwrap_err()["code"], "invalid");
        assert_eq!(person_dest("shop.spdx.json").unwrap_err()["code"], "invalid");
        assert_eq!(person_dest(&dest.to_string_lossy()).unwrap(), dest);
    }

    #[test]
    fn an_agent_saves_only_in_its_sandbox() {
        let d = dir("agent");
        let work = d.0.join("work");
        for (given, want) in [("a.spdx.json", work.join("a.spdx.json")), ("work/a.spdx.json", work.join("a.spdx.json"))] {
            assert_eq!(agent_dest(&d.0, given).unwrap(), want, "{given}");
        }
        let inside = work.join("b.json");
        assert_eq!(agent_dest(&d.0, &inside.to_string_lossy()).unwrap(), inside);
        let outside = std::env::temp_dir().join("b.json");
        for given in ["../a.json", "work/../../a.json", "work", &outside.to_string_lossy()] {
            assert_eq!(agent_dest(&d.0, given).unwrap_err()["code"], "forbidden", "{given}");
        }
    }

    #[test]
    fn the_list_run_has_no_network_and_reads_the_image_only() {
        let (run, calls) = podman_with("a1", true, report());
        let made = list(&run, Some("ducky-1"), CapsLevel::Total, GRYPE, "shop:1").unwrap();
        assert_eq!((made.id.as_str(), made.name.as_str(), made.rows.len()), ("a1", "shop:1", 5), "the chat's part of the name stays out of the file");
        let seen = calls.lock().unwrap().clone();
        let args = seen.iter().find(|args| args.iter().any(|a| a == "cyclonedx-json")).unwrap();
        assert!(args.windows(2).any(|w| w == ["--network", "none"]) && args.contains(&"--memory=2048m".to_string()), "{args:?}");
        let mounts: Vec<&str> = args.windows(2).filter(|w| w[0] == "-v").map(|w| w[1].as_str()).collect();
        assert_eq!(mounts, ["ducky-sbom-image:/image:ro", "ducky-scan-db:/db:ro"], "Ducky's own volumes only");
        assert!(seen.contains(&words(&["machine", "ssh", "ducky-1", "podman save -q --format docker-archive -o /v/ducky-sbom-image/_data/image.tar a1"])), "saved in the VM: {seen:?}");
        assert!(!seen.iter().any(|args| args.iter().any(|a| a == "update")), "a database that is there is used as it is");
        assert_eq!(seen.last().unwrap(), &words(&["volume", "rm", "-f", IMAGE_VOLUME]));
        // The same image again (Save after Contents): only looked up.
        list(&run, None, CapsLevel::Total, GRYPE, "shop:1").unwrap();
        assert_eq!(calls.lock().unwrap().len(), seen.len() + 1);
        assert_eq!(save_args(None, "/v", "a1")[0], "save", "on Lima Podman runs in the VM already");
    }

    #[test]
    fn a_missing_database_is_fetched_by_a_run_that_sees_no_image() {
        let (run, calls) = podman_with("a2", false, report());
        list(&run, None, CapsLevel::Watched, GRYPE, "shop:1").unwrap();
        let seen = calls.lock().unwrap().clone();
        let update = seen.iter().position(|args| args.iter().any(|a| a == "update")).unwrap();
        assert!(!seen[update].iter().any(|a| a.contains(IMAGE_VOLUME)), "{:?}", seen[update]);
        assert!(update < seen.iter().position(|args| args[0] == "save").unwrap());
    }

    #[test]
    fn without_a_scanner_or_with_a_broken_answer_nothing_is_kept() {
        let (run, calls) = podman_with("a3", true, report());
        assert_eq!(list(&run, None, CapsLevel::Total, "", "shop:1").unwrap_err()["code"], "unsupported");
        assert!(calls.lock().unwrap().iter().all(|args| args[0] == "image"));
        let (broken, calls) = podman_with("a4", true, report()[..100].to_string());
        assert_eq!(list(&broken, None, CapsLevel::Total, GRYPE, "shop:1").unwrap_err()["ok"], false);
        assert_eq!(calls.lock().unwrap().last().unwrap(), &words(&["volume", "rm", "-f", IMAGE_VOLUME]), "the saved image goes too");
        assert!(LISTS.lock().unwrap().iter().all(|list| list.id != "a4"));
        assert_eq!(list(&run, None, CapsLevel::Total, GRYPE, "--privileged").unwrap_err()["code"], "invalid");
    }

    #[tokio::test]
    async fn a_long_list_answers_running_then_its_result() {
        let running = Running::default();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let first = answer_within(&running, "shop", Duration::from_millis(20), move || {
            let _ = wait.recv();
            json!({"ok": true, "total": 5})
        })
        .await;
        assert_eq!(first["running"], true);
        go.send(()).unwrap();
        let again = answer_within(&running, "shop", Duration::from_secs(10), || json!({"ok": false})).await;
        assert_eq!(again["total"], 5, "the running one is joined, not started again");
        assert!(running.lock().unwrap().is_empty());
    }
}
