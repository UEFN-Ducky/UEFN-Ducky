//! Jobs by a clock a file names at its top (`jobs`).
//!
//! The pinned Compose (5.8.1) knows the key, but gives its times to an extension of Docker's
//! engine that Podman doesn't have, and refuses `service:` and a job without `triggers`. Ducky
//! keeps the times itself (`stack_jobs`), so [`resolve`] hands Compose a copy without the key:
//! each job stands there as a service, so its variables, paths and volumes are read exactly
//! like a service's. A job of an included file comes back as Compose read it ([`included`]).
//! The answer has them all under `jobs`, and [`check`] judges each one with every check a
//! service gets, then takes the key out: no start ever hands Compose a job.
//!
//! The schedule is read as Docker writes it: `cron`, `timezone` (UTC without one, `local` for
//! this PC's clock), `missed_fires` (`one`: once after a missed time). `service: api` runs
//! that service's image and settings with the job's own `command`.

#![allow(clippy::disallowed_methods)] // sync code only: callers use spawn_blocking

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::{check_with, host_binds, Ctx};
use crate::workflows::scheduler::{cron_due, local_clock, Clock};

/// `docker-compose config --format json` of a file, for a project (`stacks::Runner::resolve`).
pub type Resolve<'a> = &'a dyn Fn(&Path, &str) -> Result<String, String>;

/// What a service has that its job must not: it runs once, beside the service.
const NOT_FOR_A_JOB: [&str; 11] = ["ports", "depends_on", "profiles", "healthcheck", "restart", "container_name", "scale", "post_start", "pre_stop", "develop", "deploy"];
const MOST_JOBS: usize = 20;

/// One time of a job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct When {
    pub cron: String,
    /// This PC's clock; false = UTC, as Docker reads a time without a zone.
    pub local: bool,
    /// A time missed while Ducky was closed runs once at the next start.
    pub missed_one: bool,
}

/// One job, checked like a service.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub name: String,
    pub times: Vec<When>,
    /// The person may run it by hand.
    pub manual: bool,
    /// The services it depends on.
    pub needs: Vec<String>,
    /// The checked model with this job as its only service.
    pub model: Value,
    /// Its host folders, to look at again right before a run (`still_inside`).
    pub binds: Vec<String>,
}

// ---------------------------------------------------------------- reading the file

/// The file as Compose resolves it, with `jobs` and `models` (which its answer leaves out)
/// back in. A file with neither goes to Compose untouched.
pub fn resolve(run: Resolve, file: &Path, project: &str) -> Result<Value, String> {
    resolve_edited(run, file, project, None).map(|(model, _)| model)
}

/// [`resolve`] with `service` in it even when its profile isn't active; also the names of
/// the services it depends on.
pub fn resolve_service(run: Resolve, file: &Path, project: &str, service: &str) -> Result<(Value, Vec<String>), String> {
    resolve_edited(run, file, project, Some(service))
}

fn resolve_edited(run: Resolve, file: &Path, project: &str, service: Option<&str>) -> Result<(Value, Vec<String>), String> {
    let parse = |text: String| serde_json::from_str::<Value>(&text).map_err(|error| error.to_string());
    // A file this reader can't take (a syntax error, a tag of Compose's own) gets Compose's answer.
    let Some(mut doc) = std::fs::read_to_string(file).ok().and_then(|text| read_yaml(&text)) else {
        let mut model = run(file, project).and_then(parse)?;
        let jobs = included(&mut model)?;
        put_back(&mut model, jobs)?;
        return Ok((model, Vec::new()));
    };
    let models = doc.get("models").filter(|m| m.is_object()).cloned();
    let needs = service.map(|name| always_there(&mut doc, name)).transpose()?;
    let jobs = jobs_to_services(&mut doc)?;
    let mut model = if needs.is_none() && jobs.is_none() {
        run(file, project).and_then(parse)?
    } else {
        let copy = Copy::beside(file, &doc)?;
        // The copy's name means nothing to the person: the answer names their file.
        run(&copy.0, project).map_err(|why| why.replace(&name_of(&copy.0), &name_of(file))).and_then(parse)?
    };
    let mut back = included(&mut model)?;
    for (name, mut about) in jobs.unwrap_or_default() {
        let service = model.get_mut("services").and_then(Value::as_object_mut).and_then(|all| all.remove(&name));
        about["service"] = service.ok_or_else(|| format!("the job {name} was not resolved"))?;
        back.insert(name, about);
    }
    put_back(&mut model, back)?;
    if let Some(models) = models {
        model["models"] = models;
    }
    Ok((model, needs.unwrap_or_default()))
}

/// The jobs Compose itself answered (those of an included file), taken out of its answer and
/// written as [`jobs_to_services`] and its caller write the file's own.
fn included(model: &mut Value) -> Result<Map<String, Value>, String> {
    let jobs = match model.as_object_mut().and_then(|top| top.remove("jobs")) {
        None | Some(Value::Null) => return Ok(Map::new()),
        Some(Value::Object(jobs)) => jobs,
        Some(_) => return Err("compose key not allowed: jobs".into()),
    };
    let mut out = Map::new();
    for (name, def) in jobs {
        let Value::Object(mut def) = def else { return Err(format!("job {name} has no settings")) };
        let (times, manual) = triggers(&name, def.remove("triggers").as_ref())?;
        let needed = needs(&Value::Object(def.clone()));
        // `deploy` holds its limits; the rest is a service's alone.
        def.retain(|key, _| key == "deploy" || !NOT_FOR_A_JOB.contains(&key.as_str()));
        out.insert(name, json!({"times": times, "manual": manual, "needs": needed, "service": def}));
    }
    Ok(out)
}

fn put_back(model: &mut Value, jobs: Map<String, Value>) -> Result<(), String> {
    if jobs.len() > MOST_JOBS {
        return Err(too_many(jobs.len()));
    }
    if !jobs.is_empty() {
        model["jobs"] = Value::Object(jobs);
    }
    Ok(())
}

fn too_many(jobs: usize) -> String {
    format!("too many jobs: {jobs} (at most {MOST_JOBS})")
}

fn read_yaml(text: &str) -> Option<Value> {
    let mut doc: serde_norway::Value = serde_norway::from_str(text).ok()?;
    doc.apply_merge().ok()?;
    serde_json::to_value(doc).ok().filter(Value::is_object)
}

fn name_of(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The changed file beside the person's own, so relative paths and `.env` stay right. Gone
/// when dropped.
struct Copy(PathBuf);

impl Copy {
    fn beside(file: &Path, doc: &Value) -> Result<Copy, String> {
        let path = file.with_file_name(format!(".ducky-{}.compose.json", crate::api::uuid4()));
        // `create_new`: never through a link someone put there.
        let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(|error| format!("a copy of the compose file could not be written: {error}"))?;
        let copy = Copy(path);
        out.write_all(doc.to_string().as_bytes()).map_err(|error| format!("a copy of the compose file could not be written: {error}"))?;
        Ok(copy)
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// `depends_on`, short or long, as names.
fn needs(def: &Value) -> Vec<String> {
    match def.get("depends_on") {
        Some(Value::Object(map)) => map.keys().cloned().collect(),
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(String::from).collect(),
        _ => Vec::new(),
    }
}

/// Takes the profile off `name`, and what it depends on (whose profiles may be off too).
fn always_there(doc: &mut Value, name: &str) -> Result<Vec<String>, String> {
    // A name that is a job is found by the jobs' own reading.
    if doc.pointer("/jobs").and_then(|jobs| jobs.get(name)).is_some() {
        return Ok(Vec::new());
    }
    let has_more = doc.get("include").is_some_and(|files| !files.is_null());
    let service = match doc.get_mut("services").and_then(|all| all.get_mut(name)).and_then(Value::as_object_mut) {
        Some(service) => service,
        // It may be a job of an included file: Compose's answer says.
        None if has_more => return Ok(Vec::new()),
        None => return Err(format!("the compose file has no service '{name}'")),
    };
    let needed = needs(&Value::Object(service.clone()));
    service.remove("profiles");
    service.remove("depends_on");
    Ok(needed)
}

/// Moves each job to the services; what only a job has comes back by its name.
fn jobs_to_services(doc: &mut Value) -> Result<Option<Map<String, Value>>, String> {
    let jobs = match doc.as_object_mut().and_then(|top| top.remove("jobs")) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Object(jobs)) => jobs,
        Some(_) => return Err("jobs must be a list of names, each with its settings".into()),
    };
    if jobs.len() > MOST_JOBS {
        return Err(too_many(jobs.len()));
    }
    let services = doc.get("services").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut out = Map::new();
    for (name, def) in jobs {
        let Value::Object(mut def) = def else { return Err(format!("job {name} has no settings")) };
        if services.contains_key(&name) {
            return Err(format!("{name} is the name of a service and of a job; give the job another name"));
        }
        let (times, manual) = triggers(&name, def.remove("triggers").as_ref())?;
        let needed = needs(&Value::Object(def.clone()));
        let mut service = match def.remove("service") {
            None => Map::new(),
            Some(of) => {
                let of = of.as_str().unwrap_or_default().to_string();
                services.get(&of).and_then(Value::as_object).cloned().ok_or_else(|| format!("job {name} runs the service '{of}', which the file doesn't have"))?
            }
        };
        for key in NOT_FOR_A_JOB {
            // `deploy` of the job itself stays: it holds its limits.
            service.remove(key);
            if key != "deploy" {
                def.remove(key);
            }
        }
        service.extend(def);
        doc["services"][&name] = Value::Object(service);
        out.insert(name, json!({"times": times, "manual": manual, "needs": needed}));
    }
    Ok(Some(out))
}

/// `triggers`: the times, and whether the person may run it by hand.
fn triggers(job: &str, value: Option<&Value>) -> Result<(Vec<When>, bool), String> {
    let Some(value) = value.filter(|v| !v.is_null()) else { return Ok((Vec::new(), true)) };
    super::keys(value, &["schedule", "manual"], &format!("jobs.{job}.triggers."))?;
    let manual = value.get("manual").and_then(Value::as_bool).unwrap_or(true);
    let times = match value.get("schedule") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().map(|item| when(job, item)).collect::<Result<_, _>>()?,
        Some(one) => vec![when(job, one)?],
    };
    Ok((times, manual))
}

fn when(job: &str, value: &Value) -> Result<When, String> {
    if let Some(cron) = value.as_str() {
        return Ok(When { cron: cron_ok(job, cron)?, local: false, missed_one: false });
    }
    let at = format!("jobs.{job}.triggers.schedule.");
    super::keys(value, &["cron", "timezone", "missed_fires", "concurrency"], &at)?;
    let word = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
    let local = match word("timezone").to_ascii_lowercase().as_str() {
        "" | "utc" | "etc/utc" => false,
        "local" => true,
        _ => return Err(format!("{at}timezone '{}' is not supported here: leave it out for UTC, or write local for this PC's clock", word("timezone"))),
    };
    if !matches!(word("concurrency"), "" | "forbid") {
        return Err(format!("{at}concurrency can only be forbid: a job never runs twice at the same time"));
    }
    Ok(When { cron: cron_ok(job, word("cron"))?, local, missed_one: word("missed_fires") == "one" })
}

// ---------------------------------------------------------------- times

/// Five fields of `*`, `*/n`, `a`, `a-b` and `a,b` (what `scheduler::cron_due` reads), each
/// number in its field's range.
fn cron_ok(job: &str, expr: &str) -> Result<String, String> {
    let expr = match expr.trim() {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        other => other,
    };
    let bad = |why: &str| format!("job {job}: '{expr}' is not a time Ducky can read: {why}");
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(bad("it needs five fields (minute, hour, day, month, weekday)"));
    }
    for (field, (what, low, high)) in fields.iter().zip([("minute", 0, 59), ("hour", 0, 23), ("day", 1, 31), ("month", 1, 12), ("weekday", 0, 6)]) {
        let number = |text: &str| text.bytes().all(|b| b.is_ascii_digit()).then(|| text.parse::<i64>().ok()).flatten().filter(|n| (low..=high).contains(n));
        let part = |text: &str| match text.split_once('-') {
            Some((a, b)) => matches!((number(a), number(b)), (Some(a), Some(b)) if a <= b),
            None => number(text).is_some(),
        };
        let step = |text: &str| text.strip_prefix("*/").is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<i64>().is_ok_and(|n| (1..=high).contains(&n)));
        if !(*field == "*" || step(field) || field.split(',').all(part)) {
            return Err(bad(&format!("the {what} is '{field}' (numbers {low} to {high}, a-b, a,b or */n)")));
        }
    }
    Ok(fields.join(" "))
}

/// The face of a UTC clock at `at`.
fn utc_clock(at: u64) -> Clock {
    let days = (at / 86_400) as i64;
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    Clock { minute: (at / 60 % 60) as i64, hour: (at / 3_600 % 24) as i64, day, month, dow: (days + 4).rem_euclid(7) }
}

/// The first minute after `after` this time names; None when it names none within a year.
// ponytail: on the two days a year a local clock is moved, a time after the change is an hour off.
pub fn next_time(when: &When, after: u64) -> Option<u64> {
    let start = (after / 60 + 1) * 60;
    let fields: Vec<&str> = when.cron.split(' ').collect();
    let days_only = format!("* * {}", fields.get(2..)?.join(" "));
    for day in 0..=366 {
        let at = start + day * 86_400;
        let face = if when.local { local_clock(at as f64)? } else { utc_clock(at) };
        if !cron_due(&days_only, &face, at as f64, 0.0) {
            continue;
        }
        let shown = face.hour * 60 + face.minute;
        let from = if day == 0 { shown } else { 0 };
        for minute in from..1_440 {
            if cron_due(&when.cron, &Clock { minute: minute % 60, hour: minute / 60, ..face }, at as f64, 0.0) {
                return Some((at as i64 + (minute - shown) * 60) as u64);
            }
        }
    }
    None
}

/// The next of all a job's times.
pub fn next_of(times: &[When], after: u64) -> Option<u64> {
    times.iter().filter_map(|when| next_time(when, after)).min()
}

/// 'every day 03:00 UTC'; a time with no short words shows its five fields.
pub fn in_words(when: &When) -> String {
    let fields: Vec<&str> = when.cron.split(' ').collect();
    let zone = if when.local { "" } else { " UTC" };
    match fields[..] {
        ["*", "*", "*", "*", "*"] => "every minute".into(),
        [step, "*", "*", "*", "*"] if step.starts_with("*/") => format!("every {} minutes", &step[2..]),
        [minute, hour, "*", "*", day] => match (minute.parse::<u8>(), hour.parse::<u8>(), day) {
            (Ok(minute), Ok(hour), "*") => format!("every day {hour:02}:{minute:02}{zone}"),
            (Ok(minute), Ok(hour), "1-5") => format!("Monday to Friday {hour:02}:{minute:02}{zone}"),
            (Ok(minute), _, "*") if hour == "*" => format!("every hour at :{minute:02}"),
            _ => format!("{}{zone}", when.cron),
        },
        _ => format!("{}{zone}", when.cron),
    }
}

// ---------------------------------------------------------------- the check

/// Each job of a model [`resolve`] made, checked like a service of the same file.
pub fn checked(model: &Value, ctx: &Ctx) -> Result<Vec<Job>, String> {
    let Some(jobs) = model.get("jobs").filter(|jobs| !jobs.is_null()) else { return Ok(Vec::new()) };
    let mut out = Vec::new();
    for (name, about) in jobs.as_object().into_iter().flatten() {
        // Only [`resolve`] writes `times`: anything else was never looked at.
        let (Some(service), Some(times)) = (about.get("service"), about.get("times")) else { return Err("compose key not allowed: jobs".into()) };
        let mut one = model.clone();
        if let Some(top) = one.as_object_mut() {
            top.remove("jobs");
            top.insert("services".into(), json!({name.as_str(): service}));
        }
        let in_job = |why: String| why.replacen("compose key not allowed: ", &format!("compose key not allowed: jobs.{name}."), 1);
        let binds = host_binds(&one, ctx.root)?;
        let (one, _) = check_with(&one, ctx).map_err(in_job)?;
        out.push(Job {
            name: name.clone(),
            times: serde_json::from_value(times.clone()).map_err(|error| error.to_string())?,
            manual: about["manual"] != false,
            needs: serde_json::from_value(about["needs"].clone()).unwrap_or_default(),
            model: one,
            binds,
        });
    }
    Ok(out)
}

/// Takes `jobs` out of the model: Compose never sees the key.
pub fn check(model: &mut Value, ctx: &Ctx, notes: &mut Vec<String>) -> Result<(), String> {
    if model.get("jobs").is_none() {
        return Ok(());
    }
    for job in checked(model, ctx)? {
        if job.times.is_empty() {
            notes.push(format!("Job {}: runs when you ask for it.", job.name));
        } else {
            let times: Vec<String> = job.times.iter().map(in_words).collect();
            notes.push(format!("Job {}: {}. It starts by itself only after you turn it on.", job.name, times.join(", ")));
        }
    }
    if let Some(top) = model.as_object_mut() {
        top.remove("jobs");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const FILE: &str = "services:\n  api:\n    image: api:1\n    ports: ['8080:80']\n    environment: {DB: db}\n  seed:\n    image: seed:1\n    profiles: [tools]\n    depends_on: [api]\njobs:\n  import:\n    service: api\n    command: npm run import\n    triggers: {schedule: '0 3 * * *'}\n";

    fn folder(tag: &str, text: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("ducky-jobs-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("compose.yaml");
        std::fs::write(&file, text).unwrap();
        (root, file)
    }

    /// Compose, as far as these files need it: refuses `jobs`, writes ports and commands long.
    fn compose(seen: &Mutex<Vec<Value>>) -> impl Fn(&Path, &str) -> Result<String, String> + '_ {
        move |file, project| {
            let mut doc = read_yaml(&std::fs::read_to_string(file).unwrap()).unwrap();
            seen.lock().unwrap().push(doc.clone());
            if doc.get("jobs").is_some() {
                return Err(format!("validating {}: additional properties 'jobs' not allowed", file.display()));
            }
            doc["name"] = json!(project);
            doc.as_object_mut().unwrap().remove("models");
            for service in doc["services"].as_object_mut().unwrap().values_mut() {
                if let Some(ports) = service.get_mut("ports") {
                    *ports = json!([{"target": 80, "published": "8080"}]);
                }
                if let Some(line) = service["command"].as_str().map(String::from) {
                    service["command"] = json!(line.split(' ').collect::<Vec<_>>());
                }
            }
            doc["services"].as_object_mut().unwrap().retain(|_, s| s.get("profiles").is_none());
            Ok(doc.to_string())
        }
    }

    fn ctx(root: &Path) -> Ctx<'_> {
        Ctx { root, joined: &[], volumes: &[] }
    }

    #[test]
    fn compose_never_sees_the_key() {
        let (root, file) = folder("key", FILE);
        let seen = Mutex::new(Vec::new());
        let model = resolve(&compose(&seen), &file, "shop").unwrap();
        assert!(seen.lock().unwrap().iter().all(|doc| doc.get("jobs").is_none()));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1, "the copy is gone");
        assert!(model["services"].get("import").is_none());
        let jobs = checked(&model, &ctx(&root)).unwrap();
        assert_eq!(jobs[0].times, vec![When { cron: "0 3 * * *".into(), local: false, missed_one: false }]);
        let import = &jobs[0].model["services"]["import"];
        assert_eq!((&import["image"], &import["command"], &import["environment"]["DB"]), (&json!("api:1"), &json!(["npm", "run", "import"]), &json!("db")));
        assert!(import.get("ports").is_none(), "the service's port stays the service's");
        let mut notes = Vec::new();
        let mut out = model.clone();
        check(&mut out, &ctx(&root), &mut notes).unwrap();
        assert!(out.get("jobs").is_none());
        assert_eq!(notes, ["Job import: every day 03:00 UTC. It starts by itself only after you turn it on."]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_without_jobs_goes_to_compose_as_it_is() {
        let (root, file) = folder("plain", "services:\n  api:\n    image: api:1\n    models: [llm]\nmodels:\n  llm: {model: ai/smollm2}\n");
        let asked = Mutex::new(Vec::new());
        let model = resolve(&|path, _| { asked.lock().unwrap().push(path.to_path_buf()); Ok(json!({"services": {"api": {"image": "api:1"}}}).to_string()) }, &file, "shop").unwrap();
        assert_eq!(*asked.lock().unwrap(), std::slice::from_ref(&file));
        assert_eq!(model["models"]["llm"]["model"], "ai/smollm2", "Compose's answer leaves it out");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_job_gets_a_services_checks() {
        let (root, file) = folder("walls", "services: {}\njobs:\n  bad:\n    image: a\n    privileged: true\n");
        let seen = Mutex::new(Vec::new());
        let model = resolve(&compose(&seen), &file, "shop").unwrap();
        assert_eq!(checked(&model, &ctx(&root)).unwrap_err(), "compose key not allowed: jobs.bad.privileged");
        // A `jobs` nobody read is never passed on.
        assert_eq!(checked(&json!({"jobs": {"x": {"image": "a"}}}), &ctx(&root)).unwrap_err(), "compose key not allowed: jobs");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What Compose 5.8.1 printed for a file that includes one with a job, but for its folder.
    fn with_included(root: &Path, job: Value) -> String {
        let mut model = json!({"name": "shop", "networks": {"default": {"name": "shop_default", "ipam": {}}}, "services": {
            "a": {"command": null, "entrypoint": null, "image": "x:1", "networks": {"default": null}}, "b": {"command": null, "entrypoint": null, "image": "y:1", "networks": {"default": null}}},
            "jobs": {"seed": {"triggers": {"manual": true, "schedule": [{"cron": "0 3 * * *", "concurrency": "forbid", "missed_fires": "one"}]}, "command": ["./seed", "--all"], "entrypoint": null, "image": "x:1", "networks": {"default": null},
                "volumes": [{"type": "bind", "source": root.to_string_lossy(), "target": "/c", "bind": {}}], "depends_on": {"a": {"condition": "service_started", "required": true}}}}});
        for (key, value) in job.as_object().unwrap() {
            model["jobs"]["seed"][key] = value.clone();
        }
        model.to_string()
    }

    #[test]
    fn a_job_of_an_included_file_is_checked_like_the_files_own() {
        let (root, file) = folder("include", "include: [more.yaml]\nservices:\n  b: {image: 'y:1'}\n");
        let answer = |job: Value| resolve(&|_, _| Ok(with_included(&root, job.clone())), &file, "shop");
        let model = answer(json!({"healthcheck": {"disable": true}, "ports": [{"target": 80}]})).unwrap();
        let seed = checked(&model, &ctx(&root)).unwrap().remove(0);
        assert_eq!((seed.name.as_str(), seed.manual, seed.needs.as_slice()), ("seed", true, ["a".to_string()].as_slice()));
        assert_eq!(seed.times, vec![When { cron: "0 3 * * *".into(), local: false, missed_one: true }]);
        assert_eq!(seed.binds.len(), 1, "looked at again before a run");
        let service = &seed.model["services"]["seed"];
        assert!(service["command"][0] == "./seed" && ["ports", "healthcheck", "depends_on", "triggers"].iter().all(|key| service.get(*key).is_none()), "{service}");
        // Compose gets no job, and the notes name this one.
        let (out, notes) = check_with(&model, &ctx(&root)).unwrap();
        assert!(out.get("jobs").is_none() && notes.iter().any(|n| n.starts_with("Job seed: every day 03:00 UTC")), "{notes:?}");
        // The walls and the times are the file's own jobs'.
        for (bad, says) in [(json!({"use_api_socket": true}), "compose key not allowed: jobs.seed.use_api_socket"), (json!({"privileged": true}), "compose key not allowed: jobs.seed.privileged"), (json!({"umask": 23}), "compose key not allowed: jobs.seed.umask")] {
            let why = checked(&answer(bad).unwrap(), &ctx(&root)).unwrap_err();
            assert!(why.starts_with(says), "{why}");
        }
        let zone = json!({"triggers": {"schedule": [{"cron": "0 3 * * *", "timezone": "Europe/Paris"}]}});
        assert!(answer(zone).unwrap_err().contains("timezone 'Europe/Paris' is not supported here"));
        // Beside a job of the file itself, neither takes the other's place.
        std::fs::write(&file, "include: [more.yaml]\nservices:\n  b: {image: 'y:1'}\njobs:\n  own: {image: 'y:1'}\n").unwrap();
        let answers_both = |_: &Path, _: &str| -> Result<String, String> {
            let mut model: Value = serde_json::from_str(&with_included(&root, json!({}))).unwrap();
            model["services"]["own"] = json!({"image": "y:1"});
            Ok(model.to_string())
        };
        let both = resolve(&answers_both, &file, "shop").unwrap();
        let mut names: Vec<String> = checked(&both, &ctx(&root)).unwrap().into_iter().map(|job| job.name).collect();
        names.sort();
        assert_eq!(names, ["own", "seed"]);
        // Asked for by its name, it is found though the file itself doesn't have it.
        let (asked, _) = resolve_service(&answers_both, &file, "shop", "seed").unwrap_or_else(|why| panic!("{why}"));
        assert!(asked["jobs"].get("seed").is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_inactive_service_is_there_when_asked_for() {
        let (root, file) = folder("profile", FILE);
        let seen = Mutex::new(Vec::new());
        let (model, needs) = resolve_service(&compose(&seen), &file, "shop", "seed").unwrap();
        assert_eq!(model["services"]["seed"]["image"], "seed:1");
        assert_eq!(needs, ["api"]);
        assert!(resolve_service(&compose(&seen), &file, "shop", "nope").unwrap_err().contains("no service 'nope'"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn times_are_read_as_docker_writes_them() {
        let read = |v: Value| triggers("j", Some(&v));
        let (times, manual) = read(json!({"manual": false, "schedule": [{"cron": "30 2 1 * *", "timezone": "local", "missed_fires": "one"}]})).unwrap();
        assert_eq!((times, manual), (vec![When { cron: "30 2 1 * *".into(), local: true, missed_one: true }], false));
        for bad in ["* * * *", "60 * * * *", "0 24 * * *", "0 3 * * 7", "*/0 * * * *", "1-5/2 * * * *", "0 3 * * MON", ""] {
            assert!(read(json!({"schedule": bad})).is_err(), "{bad}");
        }
        assert!(read(json!({"schedule": [{"cron": "0 3 * * *", "timezone": "Europe/Paris"}]})).unwrap_err().contains("timezone"));
        assert!(read(json!({"schedule": [{"cron": "0 3 * * *", "concurrency": "allow"}]})).is_err());
    }

    #[test]
    fn the_next_time_is_found() {
        let when = |cron: &str| When { cron: cron.into(), local: false, missed_one: false };
        // 2023-11-14 22:13:20 UTC, a Tuesday.
        let now = 1_700_000_000;
        assert_eq!(utc_clock(now), Clock { minute: 13, hour: 22, day: 14, month: 11, dow: 2 });
        assert_eq!(next_time(&when("* * * * *"), now), Some(1_700_000_040));
        assert_eq!(next_time(&when("0 3 * * *"), now), Some(1_700_017_200), "03:00 the next day");
        assert_eq!(next_time(&when("0 23 * * *"), now), Some(1_700_002_800), "23:00 the same day");
        assert_eq!(next_time(&when("0 0 29 2 *"), now), Some(1_709_164_800), "a leap day");
        assert_eq!(next_time(&when("0 0 31 2 *"), now), None);
        assert!(next_time(&When { local: true, ..when("0 3 * * *") }, now).is_some_and(|at| at > now && at <= now + 90_000));
    }

    #[test]
    fn a_time_in_words() {
        let words = |cron: &str, local| in_words(&When { cron: cron.into(), local, missed_one: false });
        assert_eq!(words("0 3 * * *", true), "every day 03:00");
        assert_eq!(words("*/15 * * * *", false), "every 15 minutes");
        assert_eq!(words("5 * * * *", false), "every hour at :05");
        assert_eq!(words("0 6 * * 1-5", false), "Monday to Friday 06:00 UTC");
        assert_eq!(words("30 2 1 * *", false), "30 2 1 * * UTC");
    }
}
