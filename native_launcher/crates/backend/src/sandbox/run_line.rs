//! Reads a pasted 'docker run' line and an env file into the run form's fields.
//!
//! Nothing is run and no shell is asked: the line is split here, `$VAR`, `$(pwd)` and
//! backticks stay as they are and are named as open values. Every flag of `docker run` ends in
//! one of the answer's lists (taken over, refused, left out, a question), an unknown one too.
//! Values of variables are in the answer for the form alone, never in a reason or a log.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use serde::Serialize;
use serde_json::{json, Map, Value};

use super::panel::{refusal, unsupported};
use super::platform_notice;
use super::run_options::{self, Health, RunOptions, Tmpfs, Ulimit};
use super::walls::environment::secret_name;
use crate::api::Api;

type Fields = Map<String, Value>;

const MAX_LINE: usize = 64 * 1024;
const MAX_ENV_FILE: u64 = 1024 * 1024;
const MAX_PORTS: usize = 20;
const MIN_MEMORY_MB: u64 = 64;
const MAX_NAME: usize = 40;
/// A host port below this needs rights the form doesn't ask for.
const FIRST_HOST_PORT: u16 = 1024;

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if let Some(later) = platform_notice::later_here("run_line") {
        return later;
    }
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    match name {
        "sandbox_run_line" => line_answer(text("line")).await,
        "sandbox_env_file" => {
            let paths = text("path");
            tokio::task::spawn_blocking(move || env_answer(&paths)).await.unwrap_or_else(|_| refusal("unknown", "The file could not be read.".into(), None))
        }
        _ => unsupported(name),
    }
}

/// An agent's call; `who` says which chat asks. The line only: an env file is a file of the PC.
pub async fn agent(args: Value, _who: Value) -> Value {
    if let Some(later) = platform_notice::later_here("run_line") {
        return later;
    }
    line_answer(args["line"].as_str().unwrap_or_default().to_string()).await
}

async fn line_answer(line: String) -> Value {
    let read = tokio::task::spawn_blocking(move || {
        let room = super::resource_control::budgets().containers;
        read_line(&line, Room { memory_mb: room.memory_mb, cpus: f64::from(room.cpus) })
    });
    match read.await {
        Ok(Ok(reading)) => json!({"ok": true, "reading": reading}),
        Ok(Err(why)) => refusal("invalid", why, None),
        Err(_) => refusal("unknown", "The line could not be read.".into(), None),
    }
}

// ── the answer ──────────────────────────────────────────────────────────────

/// What Ducky's containers may use at most.
#[derive(Clone, Copy, Debug)]
pub struct Room {
    pub memory_mb: u64,
    pub cpus: f64,
}

/// A flag and one sentence about it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Said {
    pub flag: String,
    pub why: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LinePort {
    pub host_ip: &'static str,
    /// 0 = a free one.
    pub host_port: u16,
    pub guest_port: u16,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LineVolume {
    pub name: String,
    pub guest: String,
}

/// Something only the person can answer: a folder or a file of their PC.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Question {
    pub flag: String,
    /// `folder`, `env_file` or `label_file`.
    pub kind: &'static str,
    pub source: String,
    pub guest: String,
    pub ask: String,
}

/// A value the line leaves to a shell (`$TAG`, `$(pwd)`) or to the reader (`<your-key>`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Open {
    pub flag: String,
    /// The variable it belongs to, for `--env`.
    pub name: String,
    pub text: String,
}

/// The line as the form's fields, and what became of each flag.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Reading {
    pub image: String,
    pub name: String,
    /// What follows the image; None keeps the image's own command.
    pub args: Option<Vec<String>>,
    pub workdir: String,
    pub ports: Vec<LinePort>,
    /// `-P`: every port the image exposes, on free ones.
    pub publish_all: bool,
    pub volumes: Vec<LineVolume>,
    pub env: BTreeMap<String, String>,
    /// Names in `env` that look like keys: offer to save them as secrets.
    pub secret_names: Vec<String>,
    pub memory_mb: Option<u64>,
    pub cpus: Option<f64>,
    /// "", `on-failure`, `on-failure:<n>`, `always` or `unless-stopped`.
    pub restart: String,
    pub start_with_ducky: bool,
    pub options: RunOptions,
    pub taken: Vec<String>,
    pub refused: Vec<Said>,
    pub left_out: Vec<Said>,
    pub questions: Vec<Question>,
    pub open: Vec<Open>,
    pub notes: Vec<String>,
}

// ── splitting without a shell ───────────────────────────────────────────────

#[derive(Clone, Debug, Default, PartialEq)]
struct Word {
    text: String,
    /// The parts a shell or the reader would fill in, as written.
    open: Vec<String>,
}

#[derive(Debug, Default)]
struct Command {
    words: Vec<Word>,
    /// Ended by a line break, not by `;`, `|` or `&&`: the next line may belong to it.
    broken: bool,
}

/// The end of `$NAME`, `${…}`, `$(…)` or `$env:NAME` that starts at `at`; None = a plain `$`.
fn expression(chars: &[char], at: usize) -> Option<usize> {
    let ident = |from: usize| from + chars[from..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == '_').count();
    match chars.get(at + 1)? {
        '{' => chars[at..].iter().position(|c| *c == '}').map(|n| at + n + 1),
        '(' => {
            let mut depth = 0;
            for (i, c) in chars.iter().enumerate().skip(at + 1) {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            None
        }
        c if c.is_ascii_alphabetic() || *c == '_' => {
            let end = ident(at + 1);
            let powershell = chars[at + 1..end].iter().collect::<String>() == "env" && chars.get(end) == Some(&':');
            Some(if powershell { ident(end + 1) } else { end })
        }
        _ => None,
    }
}

/// The end of a readme's `<your-key>` that starts at `at`.
fn placeholder(chars: &[char], at: usize) -> Option<usize> {
    let inside = chars[at + 1..].iter().take_while(|c| c.is_ascii_alphanumeric() || " _-.".contains(**c)).count();
    let end = at + 1 + inside;
    (inside > 0 && chars[at + 1].is_ascii_alphabetic() && chars.get(end) == Some(&'>')).then_some(end + 1)
}

/// `%cd%` and the few others a Windows readme uses.
fn percent(chars: &[char], at: usize) -> Option<usize> {
    let name: String = chars[at + 1..].iter().take_while(|c| c.is_ascii_alphabetic()).collect();
    let end = at + 1 + name.len();
    let known = ["cd", "userprofile", "homepath", "appdata", "localappdata"].iter().any(|k| name.eq_ignore_ascii_case(k));
    (known && chars.get(end) == Some(&'%')).then_some(end + 1)
}

/// The character after a line continuation (`\`, PowerShell's `` ` ``, cmd's `^`) at `at`;
/// blanks behind it are forgiven.
fn continued(chars: &[char], at: usize) -> Option<usize> {
    let blanks = chars[at + 1..].iter().take_while(|c| matches!(c, ' ' | '\t')).count();
    (chars.get(at + 1 + blanks) == Some(&'\n')).then_some(at + blanks + 2)
}

/// The commands in `line`, each as its words.
fn split(line: &str) -> Result<Vec<Command>, String> {
    let line = line.replace("\r\n", "\n").replace(['“', '”'], "\"").replace(['‘', '’'], "'");
    let chars: Vec<char> = line.chars().collect();
    let mut out: Vec<Command> = Vec::new();
    let mut words: Vec<Word> = Vec::new();
    let mut word: Option<Word> = None;
    let mut quoted = false; // inside "…"
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let end = match c {
            '$' => expression(&chars, i),
            '`' if quoted || continued(&chars, i).is_none() => chars[i + 1..].iter().position(|c| *c == '`').map(|n| i + n + 2),
            '%' => percent(&chars, i),
            '<' if !quoted => placeholder(&chars, i),
            _ => None,
        };
        if let Some(end) = end {
            let text: String = chars[i..end].iter().collect();
            let w = word.get_or_insert_with(Word::default);
            w.text.push_str(&text);
            w.open.push(text);
            i = end;
            continue;
        }
        if quoted {
            match (c, chars.get(i + 1).copied()) {
                ('"', _) => quoted = false,
                ('\\', Some('\n')) => i += 1,
                ('\\', Some(next @ ('"' | '\\' | '$' | '`'))) => {
                    word.get_or_insert_with(Word::default).text.push(next);
                    i += 1;
                }
                _ => word.get_or_insert_with(Word::default).text.push(c),
            }
            i += 1;
            continue;
        }
        if matches!(c, '\\' | '`' | '^') {
            if let Some(next) = continued(&chars, i) {
                words.extend(word.take());
                i = next;
                continue;
            }
        }
        match c {
            '"' => {
                quoted = true;
                word.get_or_insert_with(Word::default);
            }
            '\'' => {
                let len = chars[i + 1..].iter().position(|c| *c == '\'').ok_or("A quote in the line is never closed.")?;
                word.get_or_insert_with(Word::default).text.extend(&chars[i + 1..i + 1 + len]);
                i += len + 1;
            }
            '\\' => {
                let w = word.get_or_insert_with(Word::default);
                match chars.get(i + 1) {
                    // Any other one stays: `C:\data` is a Windows path, not an escape.
                    Some(next) if " \"'\\$`&;|<>()#*~".contains(*next) => {
                        w.text.push(*next);
                        i += 1;
                    }
                    _ => w.text.push('\\'),
                }
            }
            '\n' | ';' | '|' | '&' | '<' | '>' => {
                // `2>file`: the number belongs to the redirection.
                if matches!(c, '<' | '>') && word.as_ref().is_some_and(|w| w.text.chars().all(|d| d.is_ascii_digit())) {
                    word = None;
                }
                words.extend(word.take());
                if !words.is_empty() {
                    out.push(Command { words: std::mem::take(&mut words), broken: c == '\n' });
                }
            }
            '#' if word.is_none() => {
                // A comment, unless it is a root prompt in front of the command.
                let rest: String = chars[i + 1..].iter().take(8).collect();
                let prompt = words.is_empty() && ["docker", "podman"].iter().any(|p| rest.trim_start().starts_with(p));
                if !prompt {
                    i += chars[i..].iter().take_while(|c| **c != '\n').count();
                    continue;
                }
            }
            c if c.is_whitespace() => words.extend(word.take()),
            c => word.get_or_insert_with(Word::default).text.push(c),
        }
        i += 1;
    }
    if quoted {
        return Err("A quote in the line is never closed.".into());
    }
    words.extend(word.take());
    if !words.is_empty() {
        out.push(Command { words, broken: false });
    }
    Ok(out)
}

/// The words after `docker run`, `podman create`, `docker container run`, …
fn after_run(words: &[Word]) -> Option<&[Word]> {
    let program = |w: &Word| {
        let name = w.text.rsplit(['/', '\\']).next().unwrap_or_default();
        matches!(name.trim_end_matches(".exe"), "docker" | "podman")
    };
    // `sudo`, `winpty`, a prompt or `NAME=value` may stand in front.
    let mut at = words.iter().take(6).position(program)? + 1;
    while let Some(word) = words.get(at) {
        match word.text.as_str() {
            "container" => at += 1,
            "run" | "create" => return Some(&words[at + 1..]),
            "--context" | "-c" | "--host" | "-H" | "--config" | "--log-level" | "-l" => at += 2,
            flag if flag.starts_with('-') => at += 1,
            _ => return None,
        }
    }
    None
}

// ── the flags ───────────────────────────────────────────────────────────────

/// Flags that take no value (`--rm`, `--rm=false`).
const SWITCHES: &[&str] = &[
    "detach", "disable-content-trust", "help", "init", "interactive", "no-healthcheck", "oom-kill-disable", "privileged", "publish-all",
    "quiet", "read-only", "rm", "sig-proxy", "tty", "use-api-socket",
];
const VALUES: &[&str] = &[
    "add-host", "annotation", "attach", "blkio-weight", "blkio-weight-device", "cap-add", "cap-drop", "cgroup-parent", "cgroupns", "cidfile",
    "cpu-count", "cpu-percent", "cpu-period", "cpu-quota", "cpu-rt-period", "cpu-rt-runtime", "cpu-shares", "cpus", "cpuset-cpus",
    "cpuset-mems", "detach-keys", "device", "device-cgroup-rule", "device-read-bps", "device-read-iops", "device-write-bps",
    "device-write-iops", "dns", "dns-option", "dns-search", "domainname", "entrypoint", "env", "env-file", "expose", "gpus", "group-add",
    "health-cmd", "health-interval", "health-retries", "health-start-interval", "health-start-period", "health-timeout", "hostname",
    "io-maxbandwidth", "io-maxiops", "ip", "ip6", "ipc", "isolation", "kernel-memory", "label", "label-file", "link", "link-local-ip",
    "log-driver", "log-opt", "mac-address", "memory", "memory-reservation", "memory-swap", "memory-swappiness", "mount", "name", "network",
    "network-alias", "oom-score-adj", "pid", "pids-limit", "platform", "publish", "pull", "restart", "runtime", "security-opt", "shm-size",
    "stop-signal", "stop-timeout", "storage-opt", "sysctl", "tmpfs", "ulimit", "umask", "user", "userns", "uts", "volume", "volume-driver",
    "volumes-from", "workdir",
];

fn long_name(name: &str) -> &str {
    match name {
        "net" => "network",
        "net-alias" => "network-alias",
        "dns-opt" => "dns-option",
        other => other,
    }
}

fn short_name(letter: char) -> Option<&'static str> {
    Some(match letter {
        'a' => "attach",
        'c' => "cpu-shares",
        'd' => "detach",
        'e' => "env",
        'h' => "hostname",
        'i' => "interactive",
        'l' => "label",
        'm' => "memory",
        'p' => "publish",
        'P' => "publish-all",
        'q' => "quiet",
        't' => "tty",
        'u' => "user",
        'v' => "volume",
        'w' => "workdir",
        _ => return None,
    })
}

/// Why a flag is never taken over.
fn never(name: &str) -> Option<&'static str> {
    Some(match name {
        "privileged" => "never allowed in Ducky: it would give the container the whole Linux VM",
        "cap-add" => "never allowed in Ducky: it adds rights over the Linux VM",
        "device-cgroup-rule" | "oom-kill-disable" | "oom-score-adj" | "cgroup-parent" => "never allowed in Ducky: it steps around the container's limits",
        "pid" | "ipc" | "uts" | "userns" | "cgroupns" => "never allowed in Ducky: it can open what the container is kept apart from",
        "runtime" => "never allowed in Ducky: containers run on Ducky's own runtime",
        "use-api-socket" => "never allowed in Ducky: the container could control the engine",
        "volume-driver" => "never allowed in Ducky: volumes live on Ducky's own disk",
        "device" => "not from a line: allow the device for this project on the Devices card",
        "gpus" => "not from a line: turn the GPU on for this project on the GPU card",
        _ => return None,
    })
}

/// Why a flag isn't needed here.
fn not_needed(name: &str) -> Option<&'static str> {
    Some(match name {
        "detach" => "Ducky always runs it in the background",
        "quiet" | "sig-proxy" | "attach" | "detach-keys" => "it is about the terminal docker runs in; open Logs or a shell here",
        "pull" => "Ducky pulls an image when it is missing",
        "log-driver" | "log-opt" => "Ducky keeps the logs itself",
        "cidfile" | "annotation" => "Ducky keeps track of its containers itself",
        "cpu-shares" | "cpu-quota" | "cpu-period" | "cpu-rt-period" | "cpu-rt-runtime" | "cpuset-cpus" | "cpuset-mems" | "blkio-weight"
        | "blkio-weight-device" | "device-read-bps" | "device-read-iops" | "device-write-bps" | "device-write-iops" | "memory-swappiness" => {
            "the caps do this"
        }
        "memory-swap" => "a container in Ducky gets no swap beyond its memory",
        "isolation" | "cpu-count" | "cpu-percent" | "io-maxbandwidth" | "io-maxiops" => "no effect here: it is for Windows containers",
        "kernel-memory" | "disable-content-trust" => "no effect here: Docker dropped it",
        "storage-opt" => "no effect here: the disk limit is set for all of Ducky's containers",
        "domainname" | "mac-address" | "link-local-ip" => "no effect here: Ducky's networks don't use it",
        "umask" => "Ducky keeps the image's own",
        "help" => "it only prints Docker's help",
        "link" => "old Docker: put both containers on a shared network, they reach each other by name",
        "volumes-from" => "old Docker: give both containers the same named volume",
        "network-alias" | "ip" | "ip6" => "networks are joined on the Networks page, where a container is reached by its name",
        _ => return None,
    })
}

/// `512m`, `1.5g`, `1073741824`, as bytes.
fn bytes(text: &str) -> Option<u64> {
    let text = text.trim().to_ascii_lowercase();
    let digits = text.chars().take_while(|c| c.is_ascii_digit() || *c == '.').count();
    let number: f64 = text[..digits].parse().ok()?;
    let unit = match text[digits..].trim_end_matches("ib").trim_end_matches('b') {
        "" => 1.0,
        "k" => 1024.0,
        "m" => 1024.0 * 1024.0,
        "g" => 1024.0 * 1024.0 * 1024.0,
        "t" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((number * unit) as u64)
}

/// The same in MB, rounded up.
fn mb(text: &str) -> Option<u64> {
    bytes(text).map(|b| b.div_ceil(1024 * 1024))
}

/// Docker's `1m30s` or `500ms` as whole seconds, rounded up.
fn seconds(text: &str) -> Option<u32> {
    let mut rest = text.trim();
    let mut total = 0.0;
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let digits = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').count();
        let number: f64 = rest[..digits].parse().ok()?;
        rest = &rest[digits..];
        let letters = rest.chars().take_while(|c| c.is_ascii_alphabetic()).count();
        total += number
            * match &rest[..letters] {
                "h" => 3600.0,
                "m" => 60.0,
                "s" => 1.0,
                "ms" => 0.001,
                "" if number == 0.0 => 0.0,
                _ => return None,
            };
        rest = &rest[letters..];
    }
    (total < 1e9).then(|| f64::ceil(total) as u32)
}

/// `8000` or `8000-8002`.
fn port_range(text: &str) -> Option<(u16, u16)> {
    let (first, last) = text.split_once('-').unwrap_or((text, text));
    let (first, last): (u16, u16) = (first.parse().ok()?, last.parse().ok()?);
    (first > 0 && first <= last).then_some((first, last))
}

fn env_name_ok(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A name as Ducky's containers and volumes have it: `my_App` to `my-app`.
fn plain_name(text: &str) -> String {
    let dashed: String = text.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
    dashed.trim_matches('-').chars().take(MAX_NAME).collect::<String>().trim_end_matches('-').to_string()
}

/// The PC folder and the rest of a `-v` value. A drive's colon and one inside `${…}` don't split.
fn split_volume(word: &Word) -> (Option<&str>, &str) {
    let text = word.text.as_str();
    let drive = text.len() > 2 && text.as_bytes()[0].is_ascii_alphabetic() && text.as_bytes()[1] == b':' && matches!(text.as_bytes()[2], b'\\' | b'/');
    // `C:/data:/data` has a second colon; `a:/data` is a volume called a.
    let skip = match word.open.first() {
        Some(open) if text.starts_with(open.as_str()) => open.len(),
        _ if drive && text[2..].contains(':') => 2,
        _ => 0,
    };
    match text[skip..].find(':') {
        Some(at) => (Some(&text[..skip + at]), &text[skip + at + 1..]),
        None => (None, text),
    }
}

fn is_folder(source: &str) -> bool {
    source.contains(['/', '\\', '$', '%', '`']) || source.starts_with(['.', '~'])
}

struct Reader {
    out: Reading,
    room: Room,
    health: Option<Health>,
    health_flags: Vec<String>,
}

impl Reader {
    fn take(&mut self, flag: &str) {
        if !self.out.taken.iter().any(|t| t == flag) {
            self.out.taken.push(flag.into());
        }
    }

    fn refuse(&mut self, flag: &str, why: impl Into<String>) {
        self.out.refused.push(Said { flag: flag.into(), why: why.into() });
    }

    fn leave(&mut self, flag: &str, why: impl Into<String>) {
        self.out.left_out.push(Said { flag: flag.into(), why: why.into() });
    }

    /// Changes the options if every check still passes; else the flag is refused with the reason.
    fn option(&mut self, flag: &str, change: impl FnOnce(&mut RunOptions) -> Result<(), String>) {
        let mut next = self.out.options.clone();
        match change(&mut next).and_then(|()| next.check()) {
            Ok(()) => {
                self.out.options = next;
                self.take(flag);
            }
            Err(why) => self.refuse(flag, why),
        }
    }

    fn switch(&mut self, name: &str, flag: &str, on: bool) {
        if let Some(why) = never(name) {
            if on {
                self.refuse(flag, why);
            } else {
                self.leave(flag, "it is off in Ducky anyway");
            }
            return;
        }
        if let Some(why) = not_needed(name) {
            return self.leave(flag, why);
        }
        if name == "publish-all" {
            self.out.publish_all = on;
            return self.take(flag);
        }
        self.option(flag, |o| {
            match name {
                "init" => o.init = on,
                "interactive" => o.stdin_open = on,
                "no-healthcheck" => o.no_healthcheck = on,
                "read-only" => o.read_only = on,
                "rm" => o.remove_after = on,
                "tty" => o.tty = on,
                _ => return Err("Ducky doesn't know this option".into()),
            }
            Ok(())
        });
    }

    fn value(&mut self, name: &str, flag: &str, word: &Word) {
        let v = word.text.as_str();
        if let Some(why) = never(name) {
            return self.refuse(flag, why);
        }
        if let Some(why) = not_needed(name) {
            return self.leave(flag, why);
        }
        match name {
            "env" => return self.env(flag, word),
            "volume" => return self.volume(flag, word),
            "mount" => return self.mount(flag, word),
            "env-file" | "label-file" => {
                let (kind, ask) = if name == "env-file" {
                    ("env_file", format!("The line reads variables from the file {v}. Pick that file to load them."))
                } else {
                    ("label_file", format!("The line reads labels from the file {v}. Copy its lines into Labels under More options."))
                };
                self.out.questions.push(Question { flag: flag.into(), kind, source: v.into(), guest: String::new(), ask });
                return;
            }
            _ => {}
        }
        if !word.open.is_empty() {
            self.out.open.extend(word.open.iter().map(|text| Open { flag: flag.into(), name: String::new(), text: text.clone() }));
            return;
        }
        let text = v.to_string();
        match name {
            "name" => {
                let plain = plain_name(v);
                if plain.is_empty() {
                    return self.refuse(flag, "no letters or digits in the name");
                }
                if plain != v {
                    self.out.notes.push(format!("The name {v} became {plain}: names here have small letters, digits and '-'."));
                }
                self.out.name = plain;
                self.take(flag);
            }
            "workdir" if v.starts_with('/') => {
                self.out.workdir = text;
                self.take(flag);
            }
            "workdir" => self.refuse(flag, "an absolute path in the container is needed"),
            "publish" => self.publish(flag, v),
            "network" => self.network(flag, v),
            "restart" => self.restart(flag, v),
            "memory" => match mb(v) {
                Some(asked) => {
                    let given = asked.clamp(MIN_MEMORY_MB, self.room.memory_mb.max(MIN_MEMORY_MB));
                    if given != asked {
                        self.out.notes.push(format!("Memory: {asked} MB asked, set to {given} MB, Ducky's own limit."));
                    }
                    self.out.memory_mb = Some(given);
                    self.take(flag);
                }
                None => self.refuse(flag, format!("not a size: {v}")),
            },
            "cpus" => match v.parse::<f64>().ok().filter(|c| c.is_finite() && *c > 0.0) {
                Some(asked) => {
                    let given = if self.room.cpus > 0.0 { asked.min(self.room.cpus) } else { asked };
                    if given < asked {
                        self.out.notes.push(format!("CPUs: {asked} asked, set to {given}, Ducky's own limit."));
                    }
                    self.out.cpus = Some(given);
                    self.take(flag);
                }
                None => self.refuse(flag, format!("not a number of CPUs: {v}")),
            },
            "pids-limit" => {
                let most = super::vm::run_image::PIDS_LIMIT;
                let more = v.parse::<i64>().map_or(true, |n| n <= 0 || n > i64::from(most));
                self.leave(flag, if more { format!("lowered: every container in Ducky may have {most} processes") } else { format!("the caps do this: at most {most} processes per container") });
            }
            "security-opt" if v.starts_with("no-new-privileges") && !v.ends_with("false") => self.leave(flag, "Ducky always does this"),
            "security-opt" => self.refuse(flag, "never allowed in Ducky: it can switch the container's protection off"),
            "health-cmd" | "health-interval" | "health-timeout" | "health-retries" | "health-start-period" | "health-start-interval" => self.health(name, flag, v),
            "platform" if v == super::registry::host_platform() => self.take(flag),
            "tmpfs" => {
                let (path, rest) = v.split_once(':').unwrap_or((v, ""));
                self.tmpfs(flag, path, rest);
            }
            "shm-size" => {
                let Some(asked) = mb(v) else { return self.refuse(flag, format!("not a size: {v}")) };
                let given = asked.min(run_options::MAX_SHM_MB);
                if given < asked {
                    self.out.notes.push(format!("Shared memory: {asked} MB asked, set to {given} MB, the most Ducky gives."));
                }
                self.option(flag, |o| {
                    o.shm_size = given;
                    Ok(())
                });
            }
            "ulimit" => {
                let limit = ulimit(v);
                self.option(flag, |o| {
                    let limit = limit?;
                    o.ulimits.retain(|other| other.name != limit.name);
                    o.ulimits.push(limit);
                    Ok(())
                });
            }
            _ => self.option(flag, |o| plain_option(o, name, text)),
        }
    }

    fn env(&mut self, flag: &str, word: &Word) {
        let (name, value) = match word.text.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (word.text.as_str(), None),
        };
        if !env_name_ok(name) {
            return self.refuse(flag, format!("{name}: a variable's name has letters, digits and '_' only"));
        }
        // What a shell would fill in is asked for, never set to the text `$KEY`.
        let open: Vec<String> = match value {
            None => vec![format!("${name}")],
            Some(_) => word.open.clone(),
        };
        self.out.env.insert(name.into(), if open.is_empty() { value.unwrap_or_default().into() } else { String::new() });
        self.out.open.retain(|o| o.name != name);
        self.out.open.extend(open.into_iter().map(|text| Open { flag: flag.into(), name: name.into(), text }));
        self.take(flag);
    }

    fn folder(&mut self, flag: &str, source: &str, guest: &str) {
        if source.ends_with(".sock") || source.to_ascii_lowercase().replace('\\', "/").contains("/pipe/") {
            return self.refuse(flag, format!("{source}: never allowed in Ducky, the container could control the engine or this PC through it"));
        }
        if matches!(source, "/etc/localtime" | "/etc/timezone") {
            return self.leave(flag, "set the variable TZ instead, like TZ=Europe/Berlin");
        }
        self.out.questions.push(Question {
            flag: flag.into(),
            kind: "folder",
            source: source.into(),
            guest: guest.into(),
            ask: format!("{source} is a folder of your PC. Copy it into the container at {guest}, or keep a volume there?"),
        });
    }

    fn named(&mut self, flag: &str, name: &str, guest: &str, read_only: bool) {
        if !guest.starts_with('/') || guest == "/" {
            return self.refuse(flag, "a volume needs an absolute path in the container");
        }
        if read_only {
            self.out.notes.push(format!("The volume {name} is writable here: read-only volumes aren't in the form."));
        }
        self.out.volumes.push(LineVolume { name: name.into(), guest: guest.into() });
        self.take(flag);
    }

    /// `-v /data` has no name in the line; here it gets one, so it is found again.
    fn unnamed(&mut self, flag: &str, guest: &str) {
        let name = Some(plain_name(guest)).filter(|n| !n.is_empty()).unwrap_or_else(|| "data".into());
        self.out.notes.push(format!("The volume for {guest} had no name; it is called {name}."));
        self.named(flag, &name, guest, false);
    }

    fn volume(&mut self, flag: &str, word: &Word) {
        let (source, rest) = split_volume(word);
        let Some(source) = source else { return self.unnamed(flag, rest) };
        let (guest, mode) = rest.split_once(':').unwrap_or((rest, ""));
        if is_folder(source) {
            self.folder(flag, source, guest);
        } else {
            self.named(flag, source, guest, mode.split(',').any(|m| m == "ro"));
        }
    }

    fn mount(&mut self, flag: &str, word: &Word) {
        let mut fields: BTreeMap<&str, &str> = BTreeMap::new();
        for part in word.text.split(',') {
            let (key, value) = part.split_once('=').unwrap_or((part, "true"));
            let key = match key.trim() {
                "src" => "source",
                "dst" | "destination" => "target",
                "ro" => "readonly",
                other => other,
            };
            fields.insert(key, value);
        }
        let get = |key: &str| fields.get(key).copied().unwrap_or_default();
        let (source, target) = (get("source"), get("target"));
        if fields.keys().any(|key| matches!(*key, "volume-driver" | "volume-opt")) {
            return self.refuse(flag, "never allowed in Ducky: volumes live on Ducky's own disk");
        }
        if !target.starts_with('/') {
            return self.refuse(flag, "a mount needs an absolute path in the container (target=/…)");
        }
        match get("type") {
            "bind" => self.folder(flag, source, target),
            "" | "volume" if source.is_empty() => self.unnamed(flag, target),
            "" | "volume" => self.named(flag, source, target, matches!(get("readonly"), "true" | "1")),
            "tmpfs" => {
                let size = Some(get("tmpfs-size")).filter(|s| !s.is_empty()).map(|s| format!("size={s}")).unwrap_or_default();
                self.tmpfs(flag, target, &size);
            }
            other => self.refuse(flag, format!("the mount type {other} isn't in Ducky")),
        }
    }

    fn tmpfs(&mut self, flag: &str, path: &str, rest: &str) {
        let mut size = 0;
        for part in rest.split(',').filter(|p| !p.is_empty()) {
            match part.split_once('=') {
                Some(("size", value)) => match mb(value) {
                    Some(value) => size = value,
                    None => return self.refuse(flag, format!("not a size: {value}")),
                },
                _ if part == "rw" => {}
                _ => self.out.notes.push(format!("The memory folder {path} is made without '{part}'.")),
            }
        }
        let path = path.to_string();
        self.option(flag, |o| {
            o.tmpfs.push(Tmpfs { path, size });
            Ok(())
        });
    }

    fn publish(&mut self, flag: &str, value: &str) {
        let (body, protocol) = value.split_once('/').unwrap_or((value, "tcp"));
        if protocol != "tcp" {
            return self.leave(flag, format!("{value}: only tcp ports are published to this PC; {protocol} works between containers"));
        }
        let (rest, guest) = body.rsplit_once(':').unwrap_or(("", body));
        let (address, host) = rest.rsplit_once(':').unwrap_or(("", rest));
        let Some((guest_first, guest_last)) = port_range(guest) else { return self.refuse(flag, format!("not a port: {value}")) };
        let host = match host {
            "" | "0" => None,
            host => match port_range(host) {
                // One port of the container on any of a range: a free one is as good.
                Some((a, b)) if b - a != guest_last - guest_first && guest_first == guest_last => None,
                Some((a, b)) if b - a == guest_last - guest_first => Some(a),
                _ => return self.refuse(flag, format!("not a port: {value}")),
            },
        };
        if self.out.ports.len() + usize::from(guest_last - guest_first) + 1 > MAX_PORTS {
            return self.refuse(flag, format!("{value}: at most {MAX_PORTS} ports per container"));
        }
        for guest_port in guest_first..=guest_last {
            let wanted = host.map_or(0, |first| first + (guest_port - guest_first));
            let host_port = if wanted < FIRST_HOST_PORT { 0 } else { wanted };
            if wanted > 0 && host_port == 0 {
                self.out.notes.push(format!("Port {wanted} of this PC is below {FIRST_HOST_PORT}: a free one is used for {guest_port}."));
            }
            self.out.ports.push(LinePort { host_ip: "127.0.0.1", host_port, guest_port });
        }
        let address = address.trim_start_matches('[').trim_end_matches(']');
        if !(address.starts_with("127.") || address == "::1" || address == "localhost") {
            self.out.notes.push(format!("Port {guest} is open on this PC only (127.0.0.1); Docker would open it to your network."));
        }
        self.take(flag);
    }

    fn network(&mut self, flag: &str, value: &str) {
        // `name=shop,alias=db`, the long form.
        let name = value.split(',').find_map(|part| part.strip_prefix("name=")).unwrap_or(value);
        match name {
            "bridge" | "default" => self.leave(flag, "every container in Ducky has its own network already"),
            "host" => self.refuse(flag, "never allowed in Ducky: it would open the Linux VM's own network; publish the ports instead"),
            "none" => self.leave(flag, "close the network for the project under Network rules"),
            other if other.starts_with("container:") => self.refuse(flag, "never allowed in Ducky: use a shared network instead"),
            other => self.leave(flag, format!("join the network {other} on the Networks page once the container is there")),
        }
    }

    fn restart(&mut self, flag: &str, value: &str) {
        match value {
            "no" => {
                self.out.restart = String::new();
                self.out.start_with_ducky = false;
            }
            "always" | "unless-stopped" => {
                self.out.restart = value.into();
                self.out.start_with_ducky = true;
                self.out.notes.push(format!("'{value}' became 'Start with Ducky'."));
            }
            _ if value == "on-failure" || value.strip_prefix("on-failure:").is_some_and(|n| n.parse::<u16>().is_ok()) => {
                self.out.restart = value.into();
                self.out.start_with_ducky = false;
            }
            _ => return self.refuse(flag, format!("not a restart rule: {value}")),
        }
        self.take(flag);
    }

    fn health(&mut self, name: &str, flag: &str, value: &str) {
        let health = self.health.get_or_insert_with(Health::default);
        let time = seconds(value);
        let ok = match (name, time) {
            ("health-cmd", _) => {
                health.command = value.into();
                true
            }
            ("health-retries", _) => value.parse().map(|n| health.retries = n).is_ok(),
            (_, None) => false,
            ("health-interval", Some(s)) => {
                health.interval = s;
                true
            }
            ("health-timeout", Some(s)) => {
                health.timeout = s;
                true
            }
            ("health-start-period", Some(s)) => {
                health.start_period = s;
                true
            }
            (_, Some(s)) => {
                health.start_interval = s;
                true
            }
        };
        if ok {
            self.health_flags.push(flag.into());
        } else {
            self.refuse(flag, format!("not a value it can have: {value}"));
        }
    }

    fn image(&mut self, words: &[Word]) {
        let Some((image, args)) = words.split_first() else { return };
        if image.open.is_empty() {
            self.out.image = image.text.clone();
        } else {
            self.out.open.extend(image.open.iter().map(|text| Open { flag: "image".into(), name: String::new(), text: text.clone() }));
        }
        if !args.is_empty() {
            self.out.args = Some(args.iter().map(|w| w.text.clone()).collect());
        }
        for word in args {
            self.out.open.extend(word.open.iter().map(|text| Open { flag: "command".into(), name: String::new(), text: text.clone() }));
        }
    }

    /// What can only be said once the whole line is read.
    fn finish(mut self) -> Reading {
        if let Some(health) = self.health.take() {
            let flags = std::mem::take(&mut self.health_flags);
            if health.command.is_empty() {
                for flag in flags {
                    self.leave(&flag, "it works together with --health-cmd only; the image's own check stays as it is");
                }
            } else {
                let mut next = self.out.options.clone();
                next.health = Some(health);
                match next.check() {
                    Ok(()) => {
                        self.out.options = next;
                        flags.iter().for_each(|flag| self.take(flag));
                    }
                    Err(why) => self.refuse("--health-cmd", why),
                }
            }
        }
        if let Err(why) = self.out.options.check_restart(&self.out.restart) {
            self.out.restart = String::new();
            self.out.start_with_ducky = false;
            self.out.taken.retain(|flag| flag != "--restart");
            self.out.notes.retain(|note| !note.contains("'Start with Ducky'"));
            self.refuse("--restart", why);
        }
        self.out.secret_names = self.out.env.keys().filter(|name| secret_name(name)).cloned().collect();
        self.out
    }
}

/// `nofile=1024:65536`, `core=-1`.
fn ulimit(value: &str) -> Result<Ulimit, String> {
    let wrong = || format!("Not a limit: {value} (like nofile=1024:65536)");
    let (name, numbers) = value.split_once('=').ok_or_else(wrong)?;
    let (soft, hard) = numbers.split_once(':').unwrap_or((numbers, numbers));
    let most = if name == "nofile" { run_options::MAX_NOFILE } else { run_options::MAX_CORE };
    let number = |text: &str| if text == "-1" { Ok(most) } else { text.parse().map_err(|_| wrong()) };
    Ok(Ulimit { name: name.into(), soft: number(soft)?, hard: number(hard)? })
}

/// The options that take their value as it is written.
fn plain_option(o: &mut RunOptions, name: &str, value: String) -> Result<(), String> {
    let pair = |value: &str| {
        let (key, text) = value.split_once('=').unwrap_or((value, ""));
        (key.to_string(), text.to_string())
    };
    match name {
        "add-host" => o.add_host.push(value),
        "cap-drop" => o.cap_drop.push(value),
        "dns" => o.dns.push(value),
        "dns-option" => o.dns_option.push(value),
        "dns-search" => o.dns_search.push(value),
        "entrypoint" => o.entrypoint = Some(if value.is_empty() { Vec::new() } else { vec![value] }),
        "expose" => o.expose.push(value),
        "group-add" => o.group_add.push(value),
        "hostname" => o.hostname = value,
        "label" => o.labels.extend([pair(&value)]),
        "memory-reservation" => o.memory_reservation = mb(&value).ok_or_else(|| format!("not a size: {value}"))?,
        "platform" => o.platform = value,
        "stop-signal" => o.stop_signal = value,
        "stop-timeout" => o.stop_timeout = Some(value.parse().map_err(|_| format!("not a number of seconds: {value}"))?),
        "sysctl" => o.sysctls.extend([pair(&value)]),
        "user" => o.user = value,
        _ => return Err("Ducky doesn't know this option".into()),
    }
    Ok(())
}

/// The words after `docker run` as the form's fields.
fn parse(words: &[Word], room: Room) -> Reading {
    let mut r = Reader { out: Reading::default(), room, health: None, health_flags: Vec::new() };
    let mut at = 0;
    while let Some(word) = words.get(at) {
        at += 1;
        let text = word.text.as_str();
        if text == "--" {
            break;
        }
        if !text.starts_with('-') || text == "-" {
            at -= 1;
            break;
        }
        // The value after `=` or a short flag keeps the open parts of the whole word.
        let part = |value: &str| Word { text: value.into(), open: word.open.clone() };
        if let Some(long) = text.strip_prefix("--") {
            let (name, joined) = long.split_once('=').map_or((long, None), |(n, v)| (n, Some(v)));
            let name = long_name(name);
            let flag = format!("--{name}");
            if SWITCHES.contains(&name) {
                r.switch(name, &flag, !matches!(joined, Some("false" | "0" | "f" | "F" | "False" | "FALSE")));
            } else if VALUES.contains(&name) {
                match joined.map(part).or_else(|| words.get(at).cloned().inspect(|_| at += 1)) {
                    Some(value) => r.value(name, &flag, &value),
                    None => r.refuse(&flag, "its value is missing"),
                }
            } else {
                r.refuse(&flag, "Ducky doesn't know this option; if it takes a value, write it as --option=value");
            }
            continue;
        }
        for (i, letter) in text.char_indices().skip(1) {
            let Some(name) = short_name(letter) else {
                r.refuse(&format!("-{letter}"), "Ducky doesn't know this option");
                continue;
            };
            let flag = format!("--{name}");
            if SWITCHES.contains(&name) {
                r.switch(name, &flag, true);
                continue;
            }
            // `-p8080:80`, `-p=8080:80` or `-p 8080:80`.
            let joined = &text[i + letter.len_utf8()..];
            let value = if joined.is_empty() { words.get(at).cloned().inspect(|_| at += 1) } else { Some(part(joined.strip_prefix('=').unwrap_or(joined))) };
            match value {
                Some(value) => r.value(name, &flag, &value),
                None => r.refuse(&flag, "its value is missing"),
            }
            break;
        }
    }
    r.image(words.get(at..).unwrap_or_default());
    r.finish()
}

/// A pasted `docker run` line as the run form's fields.
pub fn read_line(line: &str, room: Room) -> Result<Reading, String> {
    if line.len() > MAX_LINE {
        return Err("That is too long for one command.".into());
    }
    let commands = split(line)?;
    let found = commands.iter().enumerate().find_map(|(i, c)| after_run(&c.words).map(|rest| (i, rest)));
    let (start, rest) = found.ok_or("This isn't a docker run command. Paste a line that starts with 'docker run'.")?;
    let (mut end, mut words) = (start, rest.to_vec());
    let named = |reading: &Reading| !reading.image.is_empty() || reading.open.iter().any(|o| o.flag == "image");
    let mut reading = parse(&words, room);
    // A line break that lost its backslash: go on until the image is there.
    while !named(&reading) && commands[end].broken && end + 1 < commands.len() {
        end += 1;
        words.extend(commands[end].words.iter().cloned());
        reading = parse(&words, room);
    }
    if !named(&reading) {
        return Err("No image is named in this line.".into());
    }
    if commands.len() > end - start + 1 {
        reading.notes.push("Only the docker run command was read, not the other commands beside it.".into());
    }
    Ok(reading)
}

// ── env files ───────────────────────────────────────────────────────────────

/// `NAME=value` lines: comments, quotes and `export` as a `.env` has them. The second list
/// names the lines that say nothing usable, never a value.
pub fn read_env(text: &str) -> (Vec<(String, String)>, Vec<String>) {
    let (mut found, mut problems) = (Vec::new(), Vec::new());
    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut lines = text.split('\n').enumerate();
    while let Some((number, line)) = lines.next() {
        let line = line.trim();
        let line = line.strip_prefix("export ").map_or(line, str::trim_start);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            // The line itself isn't shown: it may be a key pasted alone.
            problems.push(format!("Line {}: not NAME=value.", number + 1));
            continue;
        };
        let (name, value) = (name.trim_end(), value.trim_start());
        if !env_name_ok(name) {
            problems.push(format!("Line {}: a variable's name has letters, digits and '_' only.", number + 1));
            continue;
        }
        let value = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => {
                // A quoted value may go on over the next lines (a certificate).
                let mut raw = value[1..].to_string();
                loop {
                    if let Some(value) = unquote(&raw, quote) {
                        break Some(value);
                    }
                    match lines.next() {
                        Some((_, more)) => {
                            raw.push('\n');
                            raw.push_str(more);
                        }
                        None => break None,
                    }
                }
            }
            _ => {
                let end = [" #", "\t#"].iter().filter_map(|c| value.find(c)).min().unwrap_or(value.len());
                Some(if value.starts_with('#') { String::new() } else { value[..end].trim_end().to_string() })
            }
        };
        match value {
            Some(value) => found.push((name.to_string(), value)),
            None => problems.push(format!("Line {}: the quote of {name} is never closed.", number + 1)),
        }
    }
    (found, problems)
}

/// The text up to the closing `quote`; None when it isn't there yet.
fn unquote(raw: &str, quote: char) -> Option<String> {
    let mut out = String::new();
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c == quote => return Some(out),
            '\\' if quote == '"' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                next @ ('"' | '\\' | '$') => out.push(next),
                other => out.extend(['\\', other]),
            },
            c => out.push(c),
        }
    }
    None
}

/// Several files as one set, in their order: a later one wins, as in Docker.
pub fn merge_env(texts: &[String]) -> (BTreeMap<String, String>, Vec<String>) {
    let (mut all, mut problems) = (BTreeMap::new(), Vec::new());
    for text in texts {
        let (found, wrong) = read_env(text);
        all.extend(found);
        problems.extend(wrong);
    }
    (all, problems)
}

/// One env file's text. The reason never says the path: it may end in a log.
#[allow(clippy::disallowed_methods)] // sync: the tab's call wraps it in spawn_blocking
fn env_text(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|_| "The file isn't there or can't be opened.".to_string())?;
    if !meta.is_file() {
        return Err("That isn't a file.".into());
    }
    if meta.len() > MAX_ENV_FILE {
        return Err("That file is too big for an env file (1 MB at most).".into());
    }
    let bytes = std::fs::read(path).map_err(|_| "The file can't be read.".to_string())?;
    String::from_utf8(bytes).map_err(|_| "That isn't a text file in UTF-8.".into())
}

/// A file dropped on the page has no path there: it comes as its text, `data:,A%3D1`.
fn dropped_text(escaped: &str) -> Result<String, String> {
    let (bytes, mut out, mut at) = (escaped.as_bytes(), Vec::new(), 0);
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let code = escaped.get(at + 1..at + 3).and_then(|hex| u8::from_str_radix(hex, 16).ok());
            out.push(code.ok_or("The dropped file could not be read.")?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    if out.len() as u64 > MAX_ENV_FILE {
        return Err("That file is too big for an env file (1 MB at most).".into());
    }
    String::from_utf8(out).map_err(|_| "That isn't a text file in UTF-8.".into())
}

/// `sandbox_env_file(path)`: one path (or `data:,` text) per line, a later file wins. The
/// values go to the form on this PC, which shows the names only.
fn env_answer(paths: &str) -> Value {
    let paths: Vec<&str> = paths.lines().map(str::trim).filter(|p| !p.is_empty()).collect();
    if paths.is_empty() {
        return refusal("invalid", "Pick an env file.".into(), None);
    }
    let texts: Result<Vec<String>, String> = paths.iter().map(|path| path.strip_prefix("data:,").map_or_else(|| env_text(Path::new(path)), dropped_text)).collect();
    match texts {
        Ok(texts) => {
            let (all, problems) = merge_env(&texts);
            let variables: Vec<Value> = all.iter().map(|(name, value)| json!({"name": name, "value": value, "secret": secret_name(name)})).collect();
            json!({"ok": true, "variables": variables, "problems": problems})
        }
        Err(why) => refusal("invalid", why, None),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    const ROOM: Room = Room { memory_mb: 4096, cpus: 4.0 };

    fn read(line: &str) -> Reading {
        read_line(line, ROOM).unwrap_or_else(|why| panic!("{line}: {why}"))
    }

    fn flags(said: &[Said]) -> Vec<&str> {
        said.iter().map(|s| s.flag.as_str()).collect()
    }

    /// The published ports as `host:guest`.
    fn ports(r: &Reading) -> Vec<String> {
        r.ports.iter().map(|p| format!("{}:{}", p.host_port, p.guest_port)).collect()
    }

    #[test]
    fn twenty_real_lines_fill_the_form() {
        // (line, image, ports, variables, volumes, questions, refused, words after the image)
        type Row = (&'static str, &'static str, &'static [&'static str], &'static [&'static str], usize, usize, &'static [&'static str], usize);
        let rows: &[Row] = &[
            ("docker run -d -p 5432:5432 -e POSTGRES_PASSWORD=x postgres:17", "postgres:17", &["5432:5432"], &["POSTGRES_PASSWORD"], 0, 0, &[], 0),
            ("docker run --name some-nginx -d -p 8080:80 nginx", "nginx", &["8080:80"], &[], 0, 0, &[], 0),
            ("docker run --name some-nginx -v /some/content:/usr/share/nginx/html:ro -d nginx", "nginx", &[], &[], 0, 1, &[], 0),
            ("docker run --name some-redis -d redis redis-server --save 60 1 --loglevel warning", "redis", &[], &[], 0, 0, &[], 6),
            ("docker run --name some-mysql -e MYSQL_ROOT_PASSWORD=my-secret-pw -d mysql:tag", "mysql:tag", &[], &["MYSQL_ROOT_PASSWORD"], 0, 0, &[], 0),
            (
                "$ docker run -d --network some-network --name some-mongo \\\n\t-e MONGO_INITDB_ROOT_USERNAME=mongoadmin \\\n\t-e MONGO_INITDB_ROOT_PASSWORD=secret \\\n\tmongo",
                "mongo", &[], &["MONGO_INITDB_ROOT_PASSWORD", "MONGO_INITDB_ROOT_USERNAME"], 0, 0, &[], 0,
            ),
            ("docker run -d --hostname my-rabbit --name some-rabbit -p 15672:15672 rabbitmq:3-management", "rabbitmq:3-management", &["15672:15672"], &[], 0, 0, &[], 0),
            ("docker run -d -p 8000:8000 -p 9443:9443 --name portainer --restart=always -v /var/run/docker.sock:/var/run/docker.sock -v portainer_data:/data portainer/portainer-ce:lts", "portainer/portainer-ce:lts", &["8000:8000", "9443:9443"], &[], 1, 0, &["--volume"], 0),
            ("docker run -d --name=grafana -p 3000:3000 grafana/grafana-enterprise", "grafana/grafana-enterprise", &["3000:3000"], &[], 0, 0, &[], 0),
            ("docker run -p 9090:9090 -v /path/to/prometheus.yml:/etc/prometheus/prometheus.yml prom/prometheus", "prom/prometheus", &["9090:9090"], &[], 0, 1, &[], 0),
            ("docker run -it --rm --name my-running-script -v \"$PWD\":/usr/src/myapp -w /usr/src/myapp python:3 python your-daemon-or-script.py", "python:3", &[], &[], 0, 1, &[], 2),
            ("docker run -it --rm --name n8n -p 5678:5678 -v n8n_data:/home/node/.n8n docker.n8n.io/n8nio/n8n", "docker.n8n.io/n8nio/n8n", &["5678:5678"], &[], 1, 0, &[], 0),
            ("docker run -d -v ollama:/root/.ollama -p 11434:11434 --name ollama ollama/ollama", "ollama/ollama", &["11434:11434"], &[], 1, 0, &[], 0),
            ("docker run -d --gpus=all -v ollama:/root/.ollama -p 11434:11434 --name ollama ollama/ollama", "ollama/ollama", &["11434:11434"], &[], 1, 0, &["--gpus"], 0),
            (
                "docker run -d -p 3000:8080 --add-host=host.docker.internal:host-gateway -v open-webui:/app/backend/data --name open-webui --restart always ghcr.io/open-webui/open-webui:main",
                "ghcr.io/open-webui/open-webui:main", &["3000:8080"], &[], 1, 0, &["--add-host"], 0,
            ),
            ("docker run -p 9000:9000 -p 9001:9001 quay.io/minio/minio server /data --console-address \":9001\"", "quay.io/minio/minio", &["9000:9000", "9001:9001"], &[], 0, 0, &[], 4),
            ("docker run -p 127.0.0.1:8080:8080 -e KC_BOOTSTRAP_ADMIN_USERNAME=admin -e KC_BOOTSTRAP_ADMIN_PASSWORD=admin quay.io/keycloak/keycloak:26.0 start-dev", "quay.io/keycloak/keycloak:26.0", &["8080:8080"], &["KC_BOOTSTRAP_ADMIN_PASSWORD", "KC_BOOTSTRAP_ADMIN_USERNAME"], 0, 0, &[], 1),
            ("docker run -d --restart=unless-stopped -p 3001:3001 -v uptime-kuma:/app/data --name uptime-kuma louislam/uptime-kuma:1", "louislam/uptime-kuma:1", &["3001:3001"], &[], 1, 0, &[], 0),
            ("sudo docker run --privileged --name some-docker -d -e DOCKER_TLS_CERTDIR=/certs -v some-docker-certs-ca:/certs/ca docker:dind", "docker:dind", &[], &["DOCKER_TLS_CERTDIR"], 1, 0, &["--privileged"], 0),
            ("podman run -dt -p 8080:80/tcp docker.io/library/httpd", "docker.io/library/httpd", &["8080:80"], &[], 0, 0, &[], 0),
        ];
        assert_eq!(rows.len(), 20);
        for (line, image, want_ports, env, volumes, questions, refused, args) in rows {
            let r = read(line);
            assert_eq!(r.image, *image, "{line}");
            assert_eq!(ports(&r), *want_ports, "{line}");
            assert_eq!(r.env.keys().collect::<Vec<_>>(), *env, "{line}");
            assert_eq!((r.volumes.len(), r.questions.len()), (*volumes, *questions), "{line}");
            assert_eq!(flags(&r.refused), *refused, "{line}");
            assert_eq!(r.args.map_or(0, |a| a.len()), *args, "{line}");
        }
    }

    #[test]
    fn privileged_is_named_not_dropped() {
        let r = read("docker run --privileged --cap-add NET_ADMIN --frobnicate=2 -Z nginx");
        assert_eq!(flags(&r.refused), ["--privileged", "--cap-add", "--frobnicate", "-Z"]);
        assert!(r.refused[0].why.contains("never allowed in Ducky"));
        assert_eq!(r.image, "nginx", "the rest of the line is still read");
        assert!(read("docker run --privileged=false nginx").refused.is_empty());
    }

    /// `docker run --help`, as the verdict per flag in the plan lists it.
    #[test]
    fn every_flag_of_docker_run_has_an_answer() {
        for name in SWITCHES {
            let r = read(&format!("docker run --{name} nginx"));
            let flag = format!("--{name}");
            assert!(r.taken.contains(&flag) || flags(&r.refused).contains(&flag.as_str()) || flags(&r.left_out).contains(&flag.as_str()), "{name}");
            assert!(!r.refused.iter().any(|s| s.why.contains("doesn't know")), "{name}: {:?}", r.refused);
        }
        for name in VALUES {
            let value = match *name {
                "add-host" => "db:10.0.0.5",
                "cpus" | "health-retries" | "stop-timeout" => "2",
                "dns" => "1.1.1.1",
                "env" | "label" => "A=b",
                "expose" | "publish" => "8080",
                "health-cmd" => "true",
                "health-interval" | "health-start-interval" | "health-start-period" | "health-timeout" => "5s",
                "memory" | "memory-reservation" | "shm-size" => "128m",
                "mount" => "type=volume,source=data,target=/data",
                "platform" => "linux/riscv64",
                "restart" => "always",
                "stop-signal" => "SIGINT",
                "sysctl" => "net.core.somaxconn=1024",
                "tmpfs" | "workdir" => "/run",
                "ulimit" => "nofile=1024",
                "volume" => "data:/data",
                _ => "x",
            };
            let r = read(&format!("docker run --{name} {value} nginx"));
            let flag = format!("--{name}");
            let said = r.taken.contains(&flag) || flags(&r.refused).contains(&flag.as_str()) || flags(&r.left_out).contains(&flag.as_str()) || r.questions.iter().any(|q| q.flag == flag);
            assert!(said, "{name} has no answer");
            assert!(!r.refused.iter().any(|s| s.why.contains("doesn't know")), "{name}: {:?}", r.refused);
            assert_eq!(r.image, "nginx", "{name} takes a value");
        }
    }

    #[test]
    fn an_open_port_becomes_local() {
        let r = read("docker run -p 8080:80 -p 0.0.0.0:8443:443 -p 127.0.0.1:9000:9000 -p 80:80 -p 7000-7002:7000-7002 -p 53:53/udp nginx");
        assert_eq!(ports(&r), ["8080:80", "8443:443", "9000:9000", "0:80", "7000:7000", "7001:7001", "7002:7002"]);
        assert!(r.ports.iter().all(|p| p.host_ip == "127.0.0.1"));
        assert_eq!(r.notes.iter().filter(|n| n.contains("127.0.0.1")).count(), 4, "{:?}", r.notes);
        assert!(!r.notes.iter().any(|n| n.starts_with("Port 9000 ")), "that one was local already");
        assert!(r.left_out[0].why.contains("only tcp"));
    }

    #[test]
    fn short_and_joined_forms_are_read() {
        let r = read("docker container run -dit -p8080:80 -eA=1 --name=x -u 1000:1000 -w/app -m 512m --cpus=1.5 alpine sh -c 'echo $HOME; ls'");
        assert_eq!((r.name.as_str(), r.workdir.as_str(), r.memory_mb, r.cpus), ("x", "/app", Some(512), Some(1.5)));
        assert_eq!((r.options.tty, r.options.stdin_open, r.options.user.as_str()), (true, true, "1000:1000"));
        assert_eq!(r.env["A"], "1");
        assert_eq!(r.args.unwrap(), ["sh", "-c", "echo $HOME; ls"], "single quotes keep everything as it is");
        assert!(r.open.is_empty());
    }

    #[test]
    fn line_breaks_of_every_shell_are_read() {
        for line in [
            "docker run \\\n  -p 8080:80 \\\n  nginx",
            "docker run \\ \r\n  -p 8080:80 \\\r\n  nginx",
            "docker run `\n  -p 8080:80 `\n  nginx",
            "docker run ^\r\n  -p 8080:80 ^\r\n  nginx",
            "docker run\n  -p 8080:80\n  nginx",
            "docker pull nginx && docker run -p 8080:80 nginx",
            "# start it\ndocker run -p 8080:80 nginx # the web server\ncurl localhost:8080",
        ] {
            let r = read(line);
            assert_eq!((r.image.as_str(), ports(&r)), ("nginx", vec!["8080:80".to_string()]), "{line}");
            assert_eq!(r.args, None, "{line}");
        }
    }

    #[test]
    fn what_a_shell_would_fill_in_is_an_open_value() {
        let r = read("docker run -e KEY=$OPENAI_KEY -e TOKEN -e URL=<your-url> -v $(pwd)/src:/src --user `id -u` --hostname \"${HOST}\" app:latest");
        let open: Vec<(&str, &str)> = r.open.iter().map(|o| (o.name.as_str(), o.text.as_str())).collect();
        assert_eq!(open, [("KEY", "$OPENAI_KEY"), ("TOKEN", "$TOKEN"), ("URL", "<your-url>"), ("", "`id -u`"), ("", "${HOST}")]);
        assert_eq!(r.env["KEY"], "", "never the text itself");
        assert_eq!((r.options.user.as_str(), r.options.hostname.as_str()), ("", ""));
        assert_eq!((r.questions[0].source.as_str(), r.questions[0].guest.as_str()), ("$(pwd)/src", "/src"));
        let r = read("docker run nginx:$TAG");
        assert_eq!((r.image.as_str(), r.open[0].flag.as_str()), ("", "image"));
    }

    #[test]
    fn a_folder_of_the_pc_is_a_question() {
        for (line, source, guest) in [
            (r"docker run -v C:\data:/data app", r"C:\data", "/data"),
            (r#"docker run -v "C:\My Files:/data:ro" app"#, r"C:\My Files", "/data"),
            ("docker run -v ./src:/src app", "./src", "/src"),
            ("docker run --mount type=bind,source=/srv/x,target=/x,readonly app", "/srv/x", "/x"),
            ("docker run -v %cd%:/w app", "%cd%", "/w"),
        ] {
            let r = read(line);
            assert_eq!(r.questions.len(), 1, "{line}");
            assert_eq!((r.questions[0].kind, r.questions[0].source.as_str(), r.questions[0].guest.as_str()), ("folder", source, guest), "{line}");
            assert!(r.volumes.is_empty(), "{line}");
        }
        let r = read("docker run --env-file .env --label-file l.txt app");
        assert_eq!(r.questions.iter().map(|q| q.kind).collect::<Vec<_>>(), ["env_file", "label_file"]);
    }

    #[test]
    fn limits_go_up_to_duckys_caps_and_say_so() {
        let r = read("docker run -m 32g --cpus 64 --shm-size 2g --pids-limit -1 --memory-swap 64g app");
        assert_eq!((r.memory_mb, r.cpus, r.options.shm_size), (Some(4096), Some(4.0), 1024));
        assert_eq!(r.notes.iter().filter(|n| n.contains("asked")).count(), 3, "{:?}", r.notes);
        assert_eq!(flags(&r.left_out), ["--pids-limit", "--memory-swap"]);
        assert!(r.left_out[0].why.starts_with("lowered"));
    }

    #[test]
    fn restart_becomes_start_with_ducky_and_not_beside_rm() {
        let r = read("docker run --restart unless-stopped app");
        assert!(r.start_with_ducky && r.restart == "unless-stopped");
        let r = read("docker run --rm --restart=always app");
        assert!(!r.start_with_ducky && r.options.remove_after);
        assert_eq!(flags(&r.refused), ["--restart"]);
    }

    #[test]
    fn a_health_check_comes_together_in_any_order() {
        let r = read("docker run --health-interval=1m30s --health-cmd 'curl -f localhost || exit 1' --health-timeout 500ms --health-retries 3 app");
        let health = r.options.health.unwrap();
        assert_eq!((health.command.as_str(), health.interval, health.timeout, health.retries), ("curl -f localhost || exit 1", 90, 1, 3));
        let r = read("docker run --health-interval=5s app");
        assert!(r.options.health.is_none());
        assert_eq!(flags(&r.left_out), ["--health-interval"]);
    }

    #[test]
    fn a_value_is_in_no_reason() {
        let r = read("docker run --privileged -e DB_PASSWORD=hunter2 -e a.b=hunter2 -e X=1 app");
        assert_eq!(r.secret_names, ["DB_PASSWORD"]);
        let said = serde_json::to_string(&(&r.refused, &r.left_out, &r.notes, &r.taken)).unwrap();
        assert!(!said.contains("hunter2") && said.contains("a.b"), "{said}");
    }

    #[test]
    fn other_text_is_refused() {
        for (line, says) in [
            ("docker compose up", "isn't a docker run"),
            ("npm start", "isn't a docker run"),
            ("", "isn't a docker run"),
            ("docker run -d", "No image"),
            ("docker run -e \"A=1 nginx", "never closed"),
        ] {
            let why = read_line(line, ROOM).unwrap_err();
            assert!(why.contains(says), "{line}: {why}");
        }
    }

    #[test]
    fn quotes_and_comments_are_read() {
        let file = "\u{feff}# settings\r\nA=1\r\nexport B = two words # note\nC=\"x # y\\n\\\"z\\\"\"\nD='$RAW \\n'\nE=\nF=a#b\nPEM=\"-----BEGIN\nline\n-----END\"\n1X=bad\nALONE\n\nG=\"open";
        let (found, problems) = read_env(file);
        let want = [("A", "1"), ("B", "two words"), ("C", "x # y\n\"z\""), ("D", "$RAW \\n"), ("E", ""), ("F", "a#b"), ("PEM", "-----BEGIN\nline\n-----END")];
        assert_eq!(found, want.map(|(k, v)| (k.to_string(), v.to_string())));
        assert_eq!(problems, ["Line 11: a variable's name has letters, digits and '_' only.", "Line 12: not NAME=value.", "Line 14: the quote of G is never closed."]);
    }

    #[test]
    fn a_later_file_wins() {
        let (all, problems) = merge_env(&["A=1\nB=1\nB=2".into(), "A=3\nC=4".into()]);
        assert_eq!(all.into_iter().collect::<Vec<_>>(), [("A", "3"), ("B", "2"), ("C", "4")].map(|(k, v)| (k.to_string(), v.to_string())));
        assert!(problems.is_empty());
    }

    #[test]
    fn an_env_file_answers_its_variables_and_hides_its_path() {
        let dir = std::env::temp_dir().join(format!("ducky-env-{}-{}", std::process::id(), crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (one, two) = (dir.join("one.env"), dir.join("two.env"));
        std::fs::write(&one, "PORT=1\nAPI_KEY=abc").unwrap();
        std::fs::write(&two, "PORT=2").unwrap();
        let out = env_answer(&format!("{}\n{}", one.display(), two.display()));
        assert_eq!(out["variables"], json!([{"name": "API_KEY", "value": "abc", "secret": true}, {"name": "PORT", "value": "2", "secret": false}]));
        let gone = env_answer(&dir.join("secret-name.env").to_string_lossy());
        assert_eq!(gone["ok"], false);
        assert!(!gone.to_string().contains("secret-name"));
        assert_eq!(env_answer(&dir.to_string_lossy())["ok"], false);
        let dropped = env_answer(&format!("{}\ndata:,PORT%3D%223%22%0AN%3D%C3%BC", one.display()));
        assert_eq!((&dropped["variables"][1]["value"], &dropped["variables"][2]["value"]), (&json!("ü"), &json!("3")));
        assert_eq!(env_answer("data:,A%3")["ok"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
