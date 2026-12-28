//! Variables that belong to a project's sandbox.
//!
//! Kept beside the sandboxes (`sandbox-env.json`), never inside one, so no walled program can
//! read or write the file. Every value is sealed for this OS user; an answer holds names only.
//! A project of `""` is the whole sandbox: its variables go to every run, and a named
//! project's own go on top.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use super::panel::refusal;
use super::walls::environment::secret_name;
use super::walls::level::{level_for, Level};
use super::{paths, platform_notice};
use crate::api::Api;
use crate::store::seal;

type Fields = Map<String, Value>;

const ENTROPY: &[u8] = b"sandbox-env";
const MAX_NAMES: usize = 100;
const MAX_VALUE: usize = 32 * 1024;
const MAX_FILE: u64 = 256 * 1024;
/// The work folder inside a Linux box (`box.Containerfile`'s WORKDIR).
const BOX_WORK: &str = "/sandbox/work";

/// Set by Ducky in a Linux sandbox; nobody changes them.
const OURS: [&str; 3] = ["IS_SANDBOX", "WORKSPACE_DIR", "TZ"];
/// They point at the person's engine, cluster, agents or logins: the walls clear them.
const CLOSED: [&str; 11] = [
    "DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_CONFIG", "CONTAINER_HOST", "KUBECONFIG", "SSH_AUTH_SOCK", "SSH_AGENT_PID", "GPG_AGENT_INFO", "GNUPGHOME", "NETRC", "PGPASSFILE",
];
/// The sandbox's own folders (`paths::sandbox_env`): another value only breaks its tools.
const FOLDERS: [&str; 10] = ["PATH", "HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP", "TMP", "TMPDIR", "CARGO_HOME", "CARGO_TARGET_DIR"];
const DUCKYS_PREFIXES: [&str; 3] = ["DUCKY_", "UEFN_DUCKY_", "GIT_CONFIG_"];

static FILE: Mutex<()> = Mutex::new(());

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let inner = args.get("args").and_then(Value::as_object).cloned().unwrap_or_default();
    answer(text("chat_id"), text("action"), inner).await
}

/// An agent's call; `who` says which chat asks.
pub async fn agent(args: Value, who: Value) -> Value {
    let chat = who["conv_id"].as_str().unwrap_or_default().to_string();
    let action = args["action"].as_str().unwrap_or_default().to_string();
    answer(chat, action, args.as_object().cloned().unwrap_or_default()).await
}

async fn answer(chat: String, action: String, args: Fields) -> Value {
    if let Some(later) = platform_notice::later_here("env_store") {
        return later;
    }
    tokio::task::spawn_blocking(move || act(&store_path(), &chat, &action, &args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// The variables each run, launch and new container of this project gets: the saved ones, then
/// Ducky's own in a Linux sandbox. Blocks (a file, the walls' level).
pub fn for_run(chat: &str, project: &str) -> Vec<(String, String)> {
    let mut out = saved_in(&store_path(), chat, project);
    if let Some(work) = linux_work(chat) {
        out.extend(own(&work, pc_zone()));
    }
    out
}

/// [`for_run`] for a container, which is Linux on every PC. `workspace` is the folder the
/// project is mounted at inside it, "" when none is.
pub fn for_container(chat: &str, project: &str, workspace: &str) -> Vec<(String, String)> {
    let mut out = saved_in(&store_path(), chat, project);
    out.extend(own(workspace, pc_zone()));
    out
}

/// Adds `vars` ([`for_run`], [`for_container`]) to what a command brings itself: the command's
/// own value wins, except over Ducky's three.
pub fn add_to(given: &mut Fields, vars: Vec<(String, String)>) {
    let same = |a: &str, b: &str| if cfg!(windows) { a.eq_ignore_ascii_case(b) } else { a == b };
    for (name, value) in vars {
        if OURS.contains(&name.as_str()) {
            given.retain(|own, _| !same(own, &name));
        } else if given.keys().any(|own| same(own, &name)) {
            continue;
        }
        given.insert(name, value.into());
    }
}

/// A cleared or deleted sandbox takes its variables with it.
pub fn forget(chat: &str) -> Result<(), String> {
    let file = store_path();
    let _held = FILE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut all = read(&file)?;
    if all.remove(chat).is_none() {
        return Ok(());
    }
    write(&file, all)
}

fn store_path() -> PathBuf {
    paths::os_choices_path().with_file_name("sandbox-env.json")
}

fn act(file: &Path, chat: &str, action: &str, args: &Fields) -> Value {
    let chat = match paths::valid_conv(chat) {
        Ok(chat) => chat,
        Err(why) => return refusal("invalid", why, None),
    };
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default();
    let (project, name) = (text("project"), text("name").trim());
    let done = match action {
        "list" => Ok(Vec::new()),
        "set" => match args.get("value").and_then(Value::as_str) {
            Some(value) => save(file, &chat, project, vec![(name.to_string(), value.to_string())]),
            None => Err(format!("'{name}' needs a value, as text.")),
        },
        "from_file" => read_env_file(&chat, text("path")).and_then(|pairs| save(file, &chat, project, pairs)),
        "remove" => remove(file, &chat, project, name).map(|()| Vec::new()),
        _ => Err("action is list, set, from_file or remove.".into()),
    };
    match done.and_then(|refused| Ok((refused, names(file, &chat, project)?))) {
        Ok((refused, variables)) => {
            let mut out = json!({"ok": true, "project": project, "variables": variables});
            if !refused.is_empty() {
                out["refused"] = json!(refused);
            }
            out
        }
        Err(why) => refusal("invalid", why, None),
    }
}

/// Why `name` can't be a saved variable.
fn refused(name: &str) -> Option<String> {
    let upper = name.to_ascii_uppercase();
    let is = |list: &[&str]| list.contains(&upper.as_str());
    let plain = name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && name.bytes().next().is_some_and(|b| !b.is_ascii_digit());
    if !plain || name.len() > 200 {
        return Some("A variable's name is letters, digits and _, and starts with no digit.".into());
    }
    if is(&OURS) {
        return Some(format!("Ducky sets {upper} itself in a Linux sandbox; it can't be changed."));
    }
    if is(&CLOSED) {
        return Some(format!("{upper} leads out of the sandbox to this PC's engine, cluster or logins, so the walls keep it empty."));
    }
    if is(&FOLDERS) || DUCKYS_PREFIXES.iter().any(|prefix| upper.starts_with(prefix)) {
        return Some(format!("{upper} is one Ducky sets for the sandbox's own tools; it can't be changed."));
    }
    None
}

/// Shown with a lock: a name or a value that looks like a key. (Every value is sealed.)
fn key_like(name: &str, value: &str) -> bool {
    const STARTS: [&str; 9] = ["sk-", "sk_", "ghp_", "gho_", "github_pat_", "glpat-", "xox", "AKIA", "eyJ"];
    let login_in_url = value.split_once("://").is_some_and(|(_, rest)| rest.split('/').next().is_some_and(|host| host.contains('@')));
    secret_name(name) || STARTS.iter().any(|start| value.starts_with(start)) || value.contains("PRIVATE KEY-----") || login_in_url
}

/// Saves the pairs that may be saved; answers why the others were not. One pair alone that is
/// refused is the call's refusal.
fn save(file: &Path, chat: &str, project: &str, pairs: Vec<(String, String)>) -> Result<Vec<String>, String> {
    let _held = FILE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut all = read(file)?;
    let mut vars = all.get(chat).and_then(|c| c.get(project)).and_then(Value::as_object).cloned().unwrap_or_default();
    let (total, mut not_saved) = (pairs.len(), Vec::new());
    for (name, value) in pairs {
        let why = refused(&name)
            .or_else(|| value.contains('\0').then(|| format!("{name}'s value holds a zero byte.")))
            .or_else(|| (value.len() > MAX_VALUE).then(|| format!("{name}'s value is longer than {} KB.", MAX_VALUE / 1024)))
            .or_else(|| (vars.len() >= MAX_NAMES && !vars.contains_key(&name)).then(|| format!("{name}: a project keeps at most {MAX_NAMES} variables.")));
        if let Some(why) = why {
            not_saved.push(why);
            continue;
        }
        let sealed = seal::seal_text(&value, ENTROPY).map_err(|error| format!("{name} could not be sealed: {error:?}"))?;
        vars.insert(name.clone(), json!({"sealed": sealed, "secret": key_like(&name, &value)}));
    }
    if total > 0 && not_saved.len() == total {
        return Err(not_saved.join(" "));
    }
    let entry = all.entry(chat.to_string()).or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    entry[project] = Value::Object(vars);
    write(file, all)?;
    Ok(not_saved)
}

fn remove(file: &Path, chat: &str, project: &str, name: &str) -> Result<(), String> {
    let _held = FILE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut all = read(file)?;
    let gone = all.get_mut(chat).and_then(|c| c.get_mut(project)).and_then(Value::as_object_mut).and_then(|vars| vars.remove(name));
    if gone.is_none() {
        return Err(format!("No variable '{name}' is saved here."));
    }
    write(file, all)
}

/// Names, and whether each is kept as a secret; never a value.
fn names(file: &Path, chat: &str, project: &str) -> Result<Vec<Value>, String> {
    let all = read(file)?;
    let vars = all.get(chat).and_then(|c| c.get(project)).and_then(Value::as_object);
    Ok(vars.into_iter().flatten().map(|(name, kept)| json!({"name": name, "secret": kept["secret"] == true})).collect())
}

fn saved_in(file: &Path, chat: &str, project: &str) -> Vec<(String, String)> {
    let all = read(file).unwrap_or_else(|why| {
        tracing::warn!("sandbox variables: {why}");
        Map::new()
    });
    let mut out = Fields::new();
    let levels = if project.is_empty() { vec![""] } else { vec!["", project] };
    for level in levels {
        for (name, kept) in all.get(chat).and_then(|c| c.get(level)).and_then(Value::as_object).into_iter().flatten() {
            // A name an older Ducky still allowed is not handed on either.
            if refused(name).is_some() {
                continue;
            }
            match seal::open_text(kept["sealed"].as_str().unwrap_or_default(), ENTROPY) {
                Ok(value) => drop(out.insert(name.clone(), value.into())),
                Err(_) => tracing::warn!("a sandbox variable could not be opened: it was sealed by another user of this PC"),
            }
        }
    }
    out.into_iter().filter_map(|(name, value)| Some((name, value.as_str()?.to_string()))).collect()
}

/// A file that can't be read is an error, never an empty store: a save would wipe it.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn read(file: &Path) -> Result<Fields, String> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(format!("The saved variables can't be read: {error}")),
    };
    serde_json::from_str::<Fields>(&text).map_err(|error| format!("The saved variables in {} are damaged: {error}", file.display()))
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn write(file: &Path, all: Fields) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("The variables could not be saved: {error}");
    if let Some(dir) = file.parent() {
        paths::private_base_first(dir)?;
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let part = file.with_extension("json.part");
    let text = serde_json::to_string_pretty(&Value::Object(all)).map_err(|error| error.to_string())?;
    std::fs::write(&part, text).and_then(|()| std::fs::rename(&part, file)).map_err(failed)
}

// ── a file of variables inside the sandbox ──────────────────────────────────

/// `path` in the sandbox: relative to its work folder, a box path (`/sandbox/work/.env`) or
/// this PC's path of it. Never a file outside, also not through a link.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn read_env_file(chat: &str, path: &str) -> Result<Vec<(String, String)>, String> {
    let sandbox = paths::sandbox_dir(chat, false)?;
    let asked = match path.strip_prefix("/sandbox/") {
        Some(rel) => sandbox.join(rel),
        None => sandbox.join("work").join(path),
    };
    let inside = || Some(paths::resolved(&asked)).filter(|real| paths::is_sandbox_path(real, chat));
    let outside = || format!("The file must be inside this chat's sandbox: {path}");
    let real = inside().ok_or_else(outside)?;
    let meta = std::fs::metadata(&real).map_err(|error| format!("{path} can't be read: {error}"))?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return Err(format!("{path} is not a file of variables (a text file up to {} KB).", MAX_FILE / 1024));
    }
    let text = std::fs::read_to_string(&real).map_err(|error| format!("{path} can't be read: {error}"))?;
    // ponytail: looked at again after the read, so a folder swapped for a link meanwhile is
    // refused; one swapped back in between is not seen. Open by handle if that ever matters.
    if inside().as_ref() != Some(&real) {
        return Err(outside());
    }
    let pairs = parse_env_file(&text);
    if pairs.is_empty() { Err(format!("{path} holds no NAME=value line.")) } else { Ok(pairs) }
}

/// `NAME=value` lines; `#` lines, a leading `export` and quotes around a whole value go.
fn parse_env_file(text: &str) -> Vec<(String, String)> {
    let unquoted = |value: &str| {
        let inner = ['"', '\''].iter().find_map(|quote| value.strip_prefix(*quote)?.strip_suffix(*quote));
        inner.unwrap_or(value).to_string()
    };
    text.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.strip_prefix("export ").unwrap_or(line).split_once('='))
        .map(|(name, value)| (name.trim().to_string(), unquoted(value.trim())))
        .collect()
}

// ── Ducky's own three ───────────────────────────────────────────────────────

/// The work folder as programs of this chat see it, when they run on Linux.
fn linux_work(chat: &str) -> Option<String> {
    match level_for(chat) {
        Level::Vm => Some(BOX_WORK.into()),
        _ if cfg!(target_os = "linux") => paths::sandbox_dir(chat, false).ok().map(|dir| dir.join("work").to_string_lossy().into_owned()),
        _ => None,
    }
}

fn own(work: &str, zone: Option<String>) -> Vec<(String, String)> {
    let work = Some(work.to_string()).filter(|work| !work.is_empty());
    [("IS_SANDBOX", Some("1".to_string())), ("WORKSPACE_DIR", work), ("TZ", zone)].into_iter().filter_map(|(name, value)| Some((name.to_string(), value?))).collect()
}

/// A zone's name as Linux takes it (`Europe/Berlin`, `UTC`), never an offset or a path.
fn zone_name(text: &str) -> Option<String> {
    let text = text.trim().trim_start_matches(':');
    let plain = !text.is_empty() && !text.starts_with('/') && !text.contains("..") && text.bytes().all(|b| b.is_ascii_alphanumeric() || b"/_+-".contains(&b));
    (plain && (text.contains('/') || text == "UTC")).then(|| text.to_string())
}

/// The PC's zone by name, so summer time is right; None when it has no name Linux knows.
#[cfg(windows)]
fn pc_zone() -> Option<String> {
    use windows_sys::Win32::System::Time::{GetDynamicTimeZoneInformation, DYNAMIC_TIME_ZONE_INFORMATION, TIME_ZONE_ID_INVALID};
    // SAFETY: a plain struct of numbers, for which all zeros is valid; the call only fills it.
    let mut info: DYNAMIC_TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetDynamicTimeZoneInformation(&mut info) } == TIME_ZONE_ID_INVALID {
        return None;
    }
    let key = info.TimeZoneKeyName;
    let end = key.iter().position(|unit| *unit == 0).unwrap_or(key.len());
    linux_zone(&String::from_utf16_lossy(&key[..end])).and_then(zone_name)
}

#[cfg(not(windows))]
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn pc_zone() -> Option<String> {
    let set = std::env::var("TZ").ok().and_then(|text| zone_name(&text));
    let link = || zone_of_link(&std::fs::canonicalize("/etc/localtime").ok()?.to_string_lossy());
    set.or_else(link).or_else(|| zone_name(&std::fs::read_to_string("/etc/timezone").ok()?))
}

/// `/usr/share/zoneinfo/Europe/Berlin` names its zone.
#[cfg(any(not(windows), test))]
fn zone_of_link(target: &str) -> Option<String> {
    let name = target.split_once("zoneinfo/")?.1;
    zone_name(name.strip_prefix("posix/").unwrap_or(name))
}

/// Windows' name of a zone as Linux names it.
#[cfg(any(windows, test))]
fn linux_zone(windows: &str) -> Option<&'static str> {
    ZONES.iter().find(|(name, _)| name.eq_ignore_ascii_case(windows)).map(|(_, zone)| *zone)
}

/// Unicode CLDR's `windowsZones` (each zone's default territory, "001").
#[cfg(any(windows, test))]
const ZONES: &[(&str, &str)] = &[
    ("Dateline Standard Time", "Etc/GMT+12"),
    ("UTC-11", "Etc/GMT+11"),
    ("Aleutian Standard Time", "America/Adak"),
    ("Hawaiian Standard Time", "Pacific/Honolulu"),
    ("Marquesas Standard Time", "Pacific/Marquesas"),
    ("Alaskan Standard Time", "America/Anchorage"),
    ("UTC-09", "Etc/GMT+9"),
    ("Pacific Standard Time (Mexico)", "America/Tijuana"),
    ("UTC-08", "Etc/GMT+8"),
    ("Pacific Standard Time", "America/Los_Angeles"),
    ("US Mountain Standard Time", "America/Phoenix"),
    ("Mountain Standard Time (Mexico)", "America/Mazatlan"),
    ("Mountain Standard Time", "America/Denver"),
    ("Yukon Standard Time", "America/Whitehorse"),
    ("Central America Standard Time", "America/Guatemala"),
    ("Central Standard Time", "America/Chicago"),
    ("Easter Island Standard Time", "Pacific/Easter"),
    ("Central Standard Time (Mexico)", "America/Mexico_City"),
    ("Canada Central Standard Time", "America/Regina"),
    ("SA Pacific Standard Time", "America/Bogota"),
    ("Eastern Standard Time (Mexico)", "America/Cancun"),
    ("Eastern Standard Time", "America/New_York"),
    ("Haiti Standard Time", "America/Port-au-Prince"),
    ("Cuba Standard Time", "America/Havana"),
    ("US Eastern Standard Time", "America/Indiana/Indianapolis"),
    ("Turks And Caicos Standard Time", "America/Grand_Turk"),
    ("Paraguay Standard Time", "America/Asuncion"),
    ("Atlantic Standard Time", "America/Halifax"),
    ("Venezuela Standard Time", "America/Caracas"),
    ("Central Brazilian Standard Time", "America/Cuiaba"),
    ("SA Western Standard Time", "America/La_Paz"),
    ("Pacific SA Standard Time", "America/Santiago"),
    ("Newfoundland Standard Time", "America/St_Johns"),
    ("Tocantins Standard Time", "America/Araguaina"),
    ("E. South America Standard Time", "America/Sao_Paulo"),
    ("SA Eastern Standard Time", "America/Cayenne"),
    ("Argentina Standard Time", "America/Argentina/Buenos_Aires"),
    ("Greenland Standard Time", "America/Nuuk"),
    ("Montevideo Standard Time", "America/Montevideo"),
    ("Magallanes Standard Time", "America/Punta_Arenas"),
    ("Saint Pierre Standard Time", "America/Miquelon"),
    ("Bahia Standard Time", "America/Bahia"),
    ("UTC-02", "Etc/GMT+2"),
    ("Azores Standard Time", "Atlantic/Azores"),
    ("Cape Verde Standard Time", "Atlantic/Cape_Verde"),
    ("UTC", "UTC"),
    ("GMT Standard Time", "Europe/London"),
    ("Greenwich Standard Time", "Atlantic/Reykjavik"),
    ("Sao Tome Standard Time", "Africa/Sao_Tome"),
    ("Morocco Standard Time", "Africa/Casablanca"),
    ("W. Europe Standard Time", "Europe/Berlin"),
    ("Central Europe Standard Time", "Europe/Budapest"),
    ("Romance Standard Time", "Europe/Paris"),
    ("Central European Standard Time", "Europe/Warsaw"),
    ("W. Central Africa Standard Time", "Africa/Lagos"),
    ("Jordan Standard Time", "Asia/Amman"),
    ("GTB Standard Time", "Europe/Bucharest"),
    ("Middle East Standard Time", "Asia/Beirut"),
    ("Egypt Standard Time", "Africa/Cairo"),
    ("E. Europe Standard Time", "Europe/Chisinau"),
    ("Syria Standard Time", "Asia/Damascus"),
    ("West Bank Standard Time", "Asia/Hebron"),
    ("South Africa Standard Time", "Africa/Johannesburg"),
    ("FLE Standard Time", "Europe/Kiev"),
    ("Israel Standard Time", "Asia/Jerusalem"),
    ("South Sudan Standard Time", "Africa/Juba"),
    ("Kaliningrad Standard Time", "Europe/Kaliningrad"),
    ("Sudan Standard Time", "Africa/Khartoum"),
    ("Libya Standard Time", "Africa/Tripoli"),
    ("Namibia Standard Time", "Africa/Windhoek"),
    ("Arabic Standard Time", "Asia/Baghdad"),
    ("Turkey Standard Time", "Europe/Istanbul"),
    ("Arab Standard Time", "Asia/Riyadh"),
    ("Belarus Standard Time", "Europe/Minsk"),
    ("Russian Standard Time", "Europe/Moscow"),
    ("E. Africa Standard Time", "Africa/Nairobi"),
    ("Volgograd Standard Time", "Europe/Volgograd"),
    ("Iran Standard Time", "Asia/Tehran"),
    ("Arabian Standard Time", "Asia/Dubai"),
    ("Astrakhan Standard Time", "Europe/Astrakhan"),
    ("Azerbaijan Standard Time", "Asia/Baku"),
    ("Russia Time Zone 3", "Europe/Samara"),
    ("Mauritius Standard Time", "Indian/Mauritius"),
    ("Saratov Standard Time", "Europe/Saratov"),
    ("Georgian Standard Time", "Asia/Tbilisi"),
    ("Caucasus Standard Time", "Asia/Yerevan"),
    ("Afghanistan Standard Time", "Asia/Kabul"),
    ("West Asia Standard Time", "Asia/Tashkent"),
    ("Qyzylorda Standard Time", "Asia/Qyzylorda"),
    ("Ekaterinburg Standard Time", "Asia/Yekaterinburg"),
    ("Pakistan Standard Time", "Asia/Karachi"),
    ("India Standard Time", "Asia/Kolkata"),
    ("Sri Lanka Standard Time", "Asia/Colombo"),
    ("Nepal Standard Time", "Asia/Kathmandu"),
    ("Central Asia Standard Time", "Asia/Bishkek"),
    ("Bangladesh Standard Time", "Asia/Dhaka"),
    ("Omsk Standard Time", "Asia/Omsk"),
    ("Myanmar Standard Time", "Asia/Yangon"),
    ("SE Asia Standard Time", "Asia/Bangkok"),
    ("Altai Standard Time", "Asia/Barnaul"),
    ("W. Mongolia Standard Time", "Asia/Hovd"),
    ("North Asia Standard Time", "Asia/Krasnoyarsk"),
    ("N. Central Asia Standard Time", "Asia/Novosibirsk"),
    ("Tomsk Standard Time", "Asia/Tomsk"),
    ("China Standard Time", "Asia/Shanghai"),
    ("North Asia East Standard Time", "Asia/Irkutsk"),
    ("Singapore Standard Time", "Asia/Singapore"),
    ("W. Australia Standard Time", "Australia/Perth"),
    ("Taipei Standard Time", "Asia/Taipei"),
    ("Ulaanbaatar Standard Time", "Asia/Ulaanbaatar"),
    ("Aus Central W. Standard Time", "Australia/Eucla"),
    ("Transbaikal Standard Time", "Asia/Chita"),
    ("Tokyo Standard Time", "Asia/Tokyo"),
    ("North Korea Standard Time", "Asia/Pyongyang"),
    ("Korea Standard Time", "Asia/Seoul"),
    ("Yakutsk Standard Time", "Asia/Yakutsk"),
    ("Cen. Australia Standard Time", "Australia/Adelaide"),
    ("AUS Central Standard Time", "Australia/Darwin"),
    ("E. Australia Standard Time", "Australia/Brisbane"),
    ("AUS Eastern Standard Time", "Australia/Sydney"),
    ("West Pacific Standard Time", "Pacific/Port_Moresby"),
    ("Tasmania Standard Time", "Australia/Hobart"),
    ("Vladivostok Standard Time", "Asia/Vladivostok"),
    ("Lord Howe Standard Time", "Australia/Lord_Howe"),
    ("Bougainville Standard Time", "Pacific/Bougainville"),
    ("Russia Time Zone 10", "Asia/Srednekolymsk"),
    ("Magadan Standard Time", "Asia/Magadan"),
    ("Norfolk Standard Time", "Pacific/Norfolk"),
    ("Sakhalin Standard Time", "Asia/Sakhalin"),
    ("Central Pacific Standard Time", "Pacific/Guadalcanal"),
    ("Russia Time Zone 11", "Asia/Kamchatka"),
    ("New Zealand Standard Time", "Pacific/Auckland"),
    ("UTC+12", "Etc/GMT-12"),
    ("Fiji Standard Time", "Pacific/Fiji"),
    ("Chatham Islands Standard Time", "Pacific/Chatham"),
    ("UTC+13", "Etc/GMT-13"),
    ("Tonga Standard Time", "Pacific/Tongatapu"),
    ("Samoa Standard Time", "Pacific/Apia"),
    ("Line Islands Standard Time", "Pacific/Kiritimati"),
];

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    struct Store(PathBuf);

    impl Store {
        fn new() -> Self {
            Store(std::env::temp_dir().join(format!("ducky-env-{}", crate::api::uuid4())))
        }
        fn file(&self) -> PathBuf {
            self.0.join("sandbox-env.json")
        }
        fn act(&self, action: &str, args: Value) -> Value {
            act(&self.file(), "chat-1", action, args.as_object().unwrap())
        }
        fn saved(&self, project: &str) -> Vec<(String, String)> {
            saved_in(&self.file(), "chat-1", project)
        }
    }

    impl Drop for Store {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn pair(name: &str, value: &str) -> (String, String) {
        (name.into(), value.into())
    }

    #[test]
    fn the_commands_value_wins() {
        let store = Store::new();
        assert_eq!(store.act("set", json!({"project": "shop", "name": "LOG_LEVEL", "value": "debug"}))["ok"], true);
        assert_eq!(store.act("set", json!({"name": "REGION", "value": "eu"}))["ok"], true);
        let mut given = json!({"LOG_LEVEL": "trace", "IS_SANDBOX": "0"}).as_object().unwrap().clone();
        let mut vars = store.saved("shop");
        vars.extend(own(BOX_WORK, Some("Europe/Berlin".into())));
        add_to(&mut given, vars);
        assert_eq!(given["LOG_LEVEL"], "trace");
        assert_eq!(given["REGION"], "eu", "the whole sandbox's go to each project");
        assert_eq!((&given["IS_SANDBOX"], &given["WORKSPACE_DIR"]), (&json!("1"), &json!("/sandbox/work")), "Ducky's own can't be changed");
    }

    #[test]
    fn a_projects_value_goes_over_the_sandboxes_and_stays_in_it() {
        let store = Store::new();
        store.act("set", json!({"name": "MODE", "value": "all"}));
        store.act("set", json!({"project": "shop", "name": "MODE", "value": "shop"}));
        assert_eq!(store.saved("shop"), [pair("MODE", "shop")]);
        assert_eq!(store.saved("other"), [pair("MODE", "all")]);
        assert!(saved_in(&store.file(), "chat-2", "shop").is_empty(), "never another chat's");
        store.act("remove", json!({"project": "shop", "name": "MODE"}));
        assert_eq!(store.saved("shop"), [pair("MODE", "all")]);
    }

    #[test]
    fn a_cleared_name_is_refused() {
        let store = Store::new();
        for name in ["DOCKER_HOST", "KUBECONFIG", "SSH_AUTH_SOCK", "docker_host", "TZ", "IS_SANDBOX", "WORKSPACE_DIR", "PATH", "DUCKY_RUN_ID", "GIT_CONFIG_COUNT", "", "1A", "A B"] {
            let out = store.act("set", json!({"name": name, "value": "x"}));
            assert_eq!((&out["ok"], &out["code"]), (&json!(false), &json!("invalid")), "{name}: {out}");
        }
        assert!(store.saved("").is_empty());
        // From a file: the good lines are kept, the closed ones named.
        let left = save(&store.file(), "chat-1", "", parse_env_file("A=1\nDOCKER_HOST=tcp://x\n")).unwrap();
        assert!(left.len() == 1 && left[0].starts_with("DOCKER_HOST"), "{left:?}");
        assert_eq!(store.saved(""), [pair("A", "1")]);
    }

    #[test]
    fn values_are_never_listed() {
        let store = Store::new();
        store.act("set", json!({"name": "STRIPE_SECRET", "value": "very-hidden-1"}));
        store.act("set", json!({"name": "DB", "value": "postgres://me:very-hidden-2@db/x"}));
        store.act("set", json!({"name": "LOG_LEVEL", "value": "very-hidden-3"}));
        let out = store.act("list", json!({}));
        assert!(!out.to_string().contains("very-hidden"), "{out}");
        assert_eq!(out["variables"], json!([{"name": "STRIPE_SECRET", "secret": true}, {"name": "DB", "secret": true}, {"name": "LOG_LEVEL", "secret": false}]));
        assert!(!std::fs::read_to_string(store.file()).unwrap().contains("very-hidden"), "sealed on disk");
        assert_eq!(store.saved("").len(), 3);
    }

    #[test]
    fn a_damaged_file_is_never_overwritten() {
        let store = Store::new();
        std::fs::create_dir_all(&store.0).unwrap();
        std::fs::write(store.file(), "{half").unwrap();
        assert_eq!(store.act("set", json!({"name": "A", "value": "1"}))["ok"], false);
        assert_eq!(std::fs::read_to_string(store.file()).unwrap(), "{half");
    }

    #[test]
    fn a_file_of_variables_reads_as_docker_and_dotenv_write_it() {
        let text = "\u{feff}# note\nA=1\r\nexport B = \"two words\"\nC='x=y'\nD=\nno line\n";
        assert_eq!(parse_env_file(text), [pair("A", "1"), pair("B", "two words"), pair("C", "x=y"), pair("D", "")]);
    }

    #[test]
    fn a_file_outside_the_sandbox_is_refused() {
        let outside = std::env::temp_dir().join("person.env").to_string_lossy().into_owned();
        for path in ["../../other-chat/work/.env", "/sandbox/../../x.env", outside.as_str()] {
            let said = read_env_file("chat-env-outside", path).unwrap_err();
            assert!(said.contains("inside this chat's sandbox"), "{path}: {said}");
        }
    }

    #[test]
    fn the_time_zone_is_the_pcs() {
        assert_eq!(linux_zone("W. Europe Standard Time"), Some("Europe/Berlin"));
        assert_eq!(linux_zone("Mars Standard Time"), None, "unknown: no TZ rather than a wrong one");
        assert_eq!(zone_of_link("/usr/share/zoneinfo/Europe/Berlin").as_deref(), Some("Europe/Berlin"));
        for not_a_name in ["CET-1CEST", "+02:00", "/etc/localtime", "../x/y", ""] {
            assert_eq!(zone_name(not_a_name), None, "{not_a_name}");
        }
        assert!(ZONES.iter().all(|(_, zone)| zone_name(zone).as_deref() == Some(*zone)));
        let own = own("", Some("Europe/Berlin".into()));
        assert_eq!(own, [pair("IS_SANDBOX", "1"), pair("TZ", "Europe/Berlin")]);
        #[cfg(windows)]
        assert!(pc_zone().is_some(), "this PC's zone has a Linux name");
    }
}
