//! Where a build's time went, and a note of how an image was built.
//!
//! The builder prints no times, so the build hands its lines over as they arrive: [`begin`]
//! right before the build's client starts, [`line`] for each line, [`finish`] once
//! `builds::finish` has recorded the end. A build whose lines never came through [`line`]
//! still gets its steps and cache use, without times.
//!
//! Every line is cleaned (`vm::build::clean`) before it is kept. Saved per build under
//! `sandbox-builds/insight/<chat>/<build>.json`; the image's note under `sandbox-builds/notes`,
//! beside it the same facts as an in-toto statement with SLSA provenance. A note never holds
//! an argument's value, a path of this PC or a login.

#![allow(clippy::disallowed_methods)] // sync code; the async calls wrap it in spawn_blocking

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::builds::{self, History, Record};
use super::panel::refusal;
use super::storage::TOKEN_LABEL;
use super::vm::build::{self as vm_build, Options, Run};
use super::vm::{Engine, JobSpec, OperationKey, OwnerKey};
use super::{paths, platform_notice};
use crate::api::Api;

type Fields = Map<String, Value>;

/// Log lines a build keeps for the tab.
const LOG_LINES: usize = 1000;
/// Lines of one step looked at for the reason it failed.
const TAIL_LINES: usize = 12;
/// A Dockerfile longer than this isn't kept with a failed build.
const DOCKERFILE_LINES: usize = 2000;
const RECENT_BUILDS: usize = 20;
const KEEP_NOTES: usize = 500;

fn fixed(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a fixed pattern")
}

static STEP: LazyLock<Regex> = LazyLock::new(|| fixed(r"^(?:\[(\d+)/\d+\]\s+)?STEP\s+(\d+)/\d+:\s*(.*)$"));
static COMMIT: LazyLock<Regex> = LazyLock::new(|| fixed(r"^(?:\[\d+/\d+\]\s+)?COMMIT\b"));
static CACHED: LazyLock<Regex> = LazyLock::new(|| fixed(r"^(?:\[\d+/\d+\]\s+)?-->\s+(?:Using cache|Cache pulled)\b"));
static LAYER: LazyLock<Regex> = LazyLock::new(|| fixed(r"^(?:\[\d+/\d+\]\s+)?-->\s+[0-9a-f]{6,}\s*$"));
static PULLED: LazyLock<Regex> = LazyLock::new(|| fixed(r"^Trying to pull (\S+?)\.{3}"));
static FAILED_AT: LazyLock<Regex> = LazyLock::new(|| fixed(r#"^Error: building at STEP "(.*?)": (.*)$"#));
static ERROR: LazyLock<Regex> = LazyLock::new(|| fixed(r"^(?i:error): (.*)$"));
static AT_LINE: LazyLock<Regex> = LazyLock::new(|| fixed(r"(?i)\bline (\d+)\b"));
static TELLING: LazyLock<Regex> = LazyLock::new(|| fixed(r"(?i)error|err!|fail|not found|no such|cannot|can't|denied|out of date|invalid|missing|unable"));
static HEREDOC: LazyLock<Regex> = LazyLock::new(|| fixed(r#"<<-?\s*["']?([A-Za-z_][A-Za-z0-9_]*)["']?"#));
static SCP_ADDRESS: LazyLock<Regex> = LazyLock::new(|| fixed(r"^(?:[^/\\@:]+@)?([A-Za-z0-9.-]{2,}):([^\\]+)$"));

// ---------------------------------------------------------------- what is kept

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Step {
    pub stage: String,
    /// Its number in the stage, as the builder counts; 0 = saving the image.
    pub number: usize,
    /// The Dockerfile line it starts at.
    pub line: Option<usize>,
    pub text: String,
    /// `pull`, `copy`, `run`, `export` or `other`.
    pub kind: String,
    /// None: the build's lines carried no times.
    pub seconds: Option<f64>,
    pub cached: Option<bool>,
    pub error: Option<String>,
}

/// The first step that was built instead of taken from the cache.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Miss {
    /// Its place in `steps`.
    pub step: usize,
    /// Changed files the step copies; empty when it copies none of them.
    pub files: Vec<String>,
    /// Steps built from there on, and their time.
    pub again: usize,
    pub seconds: Option<f64>,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Slower {
    pub text: String,
    pub before: f64,
    pub after: f64,
}

/// Against the last good build of the same tag.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Compare {
    pub build: u64,
    pub seconds: f64,
    /// Above 0: this build took longer.
    pub difference: f64,
    pub slower: Vec<Slower>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Base {
    pub name: String,
    pub digest: Option<String>,
}

/// The Dockerfile of a failed build, as it was then.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Source {
    pub path: String,
    pub lines: Vec<String>,
    pub failed_line: Option<usize>,
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogLine {
    /// Seconds after the build's start.
    pub at: f64,
    /// The step's place in `steps`.
    pub step: Option<usize>,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Insight {
    pub build: u64,
    pub tag: String,
    /// As the build's record: `running`, `succeeded`, `failed`, `cancelled`, `interrupted`.
    pub result: String,
    pub seconds: f64,
    pub timed: bool,
    /// Stages ran side by side: the steps' times add up to more than the build.
    pub parallel: bool,
    pub steps: Vec<Step>,
    pub all_cached: bool,
    pub miss: Option<Miss>,
    pub compare: Option<Compare>,
    pub bases: Vec<Base>,
    pub downloads: Vec<String>,
    pub dockerfile: Option<Source>,
    pub log: Vec<LogLine>,
    pub log_truncated: bool,
    pub note: Option<Note>,
}

/// How an image was built. Names and digests only.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Note {
    pub name: String,
    pub image: String,
    /// Inside the sandbox.
    pub folder: String,
    pub dockerfile: String,
    pub dockerfile_sha256: String,
    pub repository: Option<String>,
    pub commit: Option<String>,
    pub target: Option<String>,
    pub platforms: Vec<String>,
    pub builder: String,
    /// Unix seconds.
    pub started: f64,
    pub seconds: f64,
    pub steps: usize,
    pub cached: usize,
    pub bases: Vec<Base>,
    /// Names of the build's arguments.
    pub arguments: Vec<String>,
}

// ---------------------------------------------------------------- the builder's lines

#[derive(Clone, Debug, Default)]
struct Open {
    /// The builder's stage number, from 1.
    stage: usize,
    number: usize,
    text: String,
    from: f64,
    /// When its layer was written.
    layer: Option<f64>,
    cached: Option<bool>,
    tail: VecDeque<String>,
}

/// Follows a build line by line.
#[derive(Clone, Debug, Default)]
struct Reader {
    open: Vec<Open>,
    current: Option<usize>,
    parallel: bool,
    /// When the last stage began to be saved.
    export: Option<f64>,
    log: VecDeque<LogLine>,
    cut: bool,
    pulled: Vec<String>,
    failed: Option<usize>,
    error: Option<String>,
}

impl Reader {
    fn line(&mut self, at: f64, raw: &str) {
        let raw = raw.trim_end();
        // A progress bar redraws its line: only what it ended on.
        let text = vm_build::clean(raw.rsplit('\r').next().unwrap_or(raw));
        if let Some(found) = STEP.captures(&text) {
            self.step(at, &found[3], found.get(1).and_then(|m| m.as_str().parse().ok()).unwrap_or(1), found[2].parse().unwrap_or(0));
        } else if COMMIT.is_match(&text) {
            self.export.get_or_insert(at);
        } else if let Some(found) = FAILED_AT.captures(&text) {
            let step = found[1].to_string();
            self.failed = self.open.iter().rposition(|open| open.text == step).or(self.current).or_else(|| self.open.len().checked_sub(1));
            self.error = Some(found[2].to_string());
        } else {
            if let Some(found) = PULLED.captures(&text) {
                let name = found[1].to_string();
                if !self.pulled.contains(&name) {
                    self.pulled.push(name);
                }
            } else if let Some(found) = ERROR.captures(&text).filter(|_| self.error.is_none()) {
                self.error = Some(found[1].to_string());
            }
            if let Some(open) = self.current.and_then(|i| self.open.get_mut(i)) {
                if CACHED.is_match(&text) {
                    open.cached = Some(true);
                } else if LAYER.is_match(&text) {
                    open.layer = Some(at);
                    open.cached.get_or_insert(false);
                } else if !text.trim().is_empty() {
                    open.tail.push_back(text.clone());
                    if open.tail.len() > TAIL_LINES {
                        open.tail.pop_front();
                    }
                }
            }
        }
        self.log.push_back(LogLine { at: round(at), step: self.current, text });
        if self.log.len() > LOG_LINES {
            self.log.pop_front();
            self.cut = true;
        }
    }

    fn step(&mut self, at: f64, text: &str, stage: usize, number: usize) {
        // The label Ducky adds to every image is no step of the Dockerfile: it belongs to saving.
        if text.starts_with("LABEL") && text.contains(TOKEN_LABEL) {
            self.current = None;
            self.export.get_or_insert(at);
            return;
        }
        self.export = None;
        let came_back = self.current.and_then(|i| self.open.get(i)).is_some_and(|open| open.stage != stage) && self.open.iter().any(|open| open.stage == stage);
        self.parallel |= came_back;
        self.current = Some(self.open.len());
        self.open.push(Open { stage, number, text: text.to_string(), from: at, ..Default::default() });
    }

    /// From a finished build whose lines were not handed over: steps and cache, no times.
    fn from_run(run: &Run) -> Self {
        let mut reader = Self::default();
        for (stage, found) in run.stages.iter().enumerate() {
            for (number, step) in found.steps.iter().enumerate() {
                reader.open.push(Open { stage: stage + 1, number: number + 1, text: step.text.clone(), cached: step.cached, ..Default::default() });
            }
        }
        reader.current = reader.open.len().checked_sub(1);
        if let (Some(open), Some(stage)) = (reader.open.last_mut(), run.stages.last()) {
            let lines: Vec<&str> = stage.log.lines().filter(|l| !l.trim().is_empty() && !l.contains("-->") && !FAILED_AT.is_match(l)).collect();
            open.tail = lines[lines.len().saturating_sub(TAIL_LINES)..].iter().map(|l| l.to_string()).collect();
        }
        for text in run.output.lines() {
            if let Some(found) = FAILED_AT.captures(text) {
                let step = found[1].to_string();
                reader.failed = reader.open.iter().rposition(|open| open.text == step).or(reader.current);
                reader.error = Some(found[2].to_string());
            } else if let Some(found) = ERROR.captures(text).filter(|_| reader.error.is_none()) {
                reader.error = Some(found[1].to_string());
            }
            reader.log.push_back(LogLine { at: 0.0, step: None, text: text.to_string() });
        }
        reader
    }

    /// The steps as they stand `total` seconds into the build. Without stages side by side
    /// their times add up to `total`: the first starts with the build, the last ends with it.
    fn steps(&self, total: f64, timed: bool, file: &[Vec<Instruction>]) -> Vec<Step> {
        let mut steps = Vec::with_capacity(self.open.len() + 1);
        for (i, open) in self.open.iter().enumerate() {
            let from = if i == 0 { 0.0 } else { open.from };
            let next = self.open[i + 1..].iter().find(|later| later.stage == open.stage);
            let end = match next {
                Some(next) => next.from,
                None if self.parallel => open.layer.unwrap_or(total),
                None => self.open.get(i + 1).map(|next| next.from).or(self.export).unwrap_or(total),
            };
            let stage = file_stage(file, &self.open, open.stage);
            let alias = self.open.iter().find(|first| first.stage == open.stage).map(|first| stage_name(&first.text)).unwrap_or_default();
            steps.push(Step {
                stage: alias,
                number: open.number,
                line: stage.and_then(|stage| instruction_line(stage, open)),
                text: open.text.clone(),
                kind: kind(&open.text).into(),
                seconds: timed.then(|| round((end - from).max(0.0))),
                cached: open.cached,
                error: None,
            });
        }
        if let (Some(from), true) = (self.export, timed) {
            steps.push(Step { text: "Save the image".into(), kind: "export".into(), seconds: Some(round((total - from).max(0.0))), ..Default::default() });
        }
        steps
    }

    /// Why step `at` failed: what it printed last, else the builder's own words.
    fn reason(&self, at: Option<usize>) -> String {
        let tail: Vec<&String> = at.and_then(|i| self.open.get(i)).map(|open| open.tail.iter().collect()).unwrap_or_default();
        let telling: Vec<&String> = tail.iter().copied().filter(|line| TELLING.is_match(line)).collect();
        let (lines, most) = if telling.is_empty() { (tail, 3) } else { (telling, 4) };
        let mut out: Vec<String> = lines[lines.len().saturating_sub(most)..].iter().map(|line| line.to_string()).collect();
        out.extend(self.error.clone().filter(|error| !out.contains(error)));
        out.join("\n")
    }
}

/// Milliseconds are enough, and keep the saved file short.
fn round(seconds: f64) -> f64 {
    (seconds * 1000.0).round() / 1000.0
}

fn word(text: &str) -> String {
    text.split_whitespace().next().unwrap_or_default().to_uppercase()
}

fn kind(text: &str) -> &'static str {
    match word(text).as_str() {
        "FROM" => "pull",
        "COPY" | "ADD" => "copy",
        "RUN" => "run",
        _ => "other",
    }
}

fn stage_name(from: &str) -> String {
    let words: Vec<&str> = from.split_whitespace().filter(|w| !w.starts_with("--")).collect();
    match words.as_slice() {
        [_, _, as_word, alias, ..] if as_word.eq_ignore_ascii_case("AS") => alias.to_string(),
        [_, image, ..] => image.to_string(),
        _ => "stage".into(),
    }
}

// ---------------------------------------------------------------- the Dockerfile

#[derive(Clone, Debug, PartialEq)]
struct Instruction {
    /// From 1.
    line: usize,
    /// One line, continuations joined.
    text: String,
}

/// The Dockerfile's instructions with their lines, one list per stage; what stands before
/// the first `FROM` is no stage's.
fn instructions(text: &str) -> Vec<Vec<Instruction>> {
    let lines: Vec<&str> = text.lines().collect();
    let escape = lines
        .iter()
        .take_while(|line| line.trim_start().starts_with('#'))
        .find_map(|line| line.trim_start_matches(['#', ' ']).replace(' ', "").to_lowercase().strip_prefix("escape=").and_then(|c| c.chars().next()))
        .unwrap_or('\\');
    let (mut stages, mut i) = (Vec::<Vec<Instruction>>::new(), 0);
    while i < lines.len() {
        let first = i;
        let mut joined = String::new();
        if lines[i].trim().is_empty() || lines[i].trim_start().starts_with('#') {
            i += 1;
            continue;
        }
        while i < lines.len() {
            let line = lines[i].trim();
            i += 1;
            // Comments and empty lines inside a continued instruction are skipped.
            if i - 1 > first && (line.is_empty() || line.starts_with('#')) {
                continue;
            }
            let more = line.ends_with(escape);
            joined.push_str(line.trim_end_matches(escape).trim_end());
            if !more {
                break;
            }
            joined.push(' ');
        }
        if matches!(word(&joined).as_str(), "RUN" | "COPY" | "ADD") {
            for end in HEREDOC.captures_iter(&joined).map(|found| found[1].to_string()) {
                while i < lines.len() && lines[i].trim() != end {
                    i += 1;
                }
                i = (i + 1).min(lines.len());
            }
        }
        let instruction = Instruction { line: first + 1, text: joined.trim().to_string() };
        if word(&instruction.text) == "FROM" {
            stages.push(vec![instruction]);
        } else if let Some(stage) = stages.last_mut() {
            stage.push(instruction);
        }
    }
    stages
}

fn same_words(a: &str, b: &str) -> bool {
    a.split_whitespace().eq(b.split_whitespace())
}

/// The Dockerfile's stage behind the builder's stage number. Its `FROM` decides: the
/// builder leaves out stages nothing uses, so the numbers alone can be off.
fn file_stage<'a>(file: &'a [Vec<Instruction>], open: &[Open], stage: usize) -> Option<&'a Vec<Instruction>> {
    let from = open.iter().find(|step| step.stage == stage)?;
    let by_number = file.get(stage.checked_sub(1)?);
    let same = |found: &&Vec<Instruction>| found.first().is_some_and(|first| same_words(&first.text, &from.text));
    by_number.filter(same).or_else(|| file.iter().find(same)).or(by_number)
}

fn instruction_line(stage: &[Instruction], step: &Open) -> Option<usize> {
    let by_number = stage.get(step.number.checked_sub(1)?).filter(|found| word(&found.text) == word(&step.text));
    by_number.or_else(|| stage.iter().find(|found| same_words(&found.text, &step.text))).map(|found| found.line)
}

/// Names of the Dockerfile's arguments, never their values.
fn argument_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in text.lines().filter(|line| word(line) == "ARG") {
        for name in line.split_whitespace().skip(1).map(|w| w.split('=').next().unwrap_or_default().to_string()) {
            let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if valid && !names.contains(&name) {
                names.push(name);
            }
            // `ARG NAME="two words"`: what follows a value may be the rest of it.
            if line.contains(['"', '\'']) {
                break;
            }
        }
    }
    names
}

/// What a COPY or ADD takes from the build folder; None when it takes nothing from there.
fn copied(text: &str) -> Option<Vec<String>> {
    let rest = text.trim().split_once(char::is_whitespace)?.1.trim();
    if kind(text) != "copy" || rest.contains("<<") {
        return None;
    }
    let mut body = rest;
    while body.starts_with("--") {
        if body.starts_with("--from=") {
            return None;
        }
        body = body.split_once(char::is_whitespace)?.1.trim_start();
    }
    let mut words: Vec<String> = if body.starts_with('[') { serde_json::from_str(body).ok()? } else { body.split_whitespace().map(String::from).collect() };
    words.pop()?; // where it goes
    Some(words)
}

fn takes(source: &str, file: &str) -> bool {
    let source = source.trim_start_matches("./").trim_matches('/');
    if source.is_empty() || source == "." {
        return true;
    }
    let pattern: String = source
        .chars()
        .map(|c| match c {
            '*' => "[^/]*".to_string(),
            '?' => "[^/]".to_string(),
            other => regex::escape(&other.to_string()),
        })
        .collect();
    Regex::new(&format!("^{pattern}(/.*)?$")).is_ok_and(|re| re.is_match(file))
}

// ---------------------------------------------------------------- the explanation

/// `41 s`, `0.4 s`, `2 min 05 s`.
pub fn seconds_text(seconds: f64) -> String {
    if seconds < 9.95 {
        return format!("{} s", (seconds * 10.0).round() / 10.0);
    }
    let whole = seconds.round() as u64;
    if whole < 120 {
        format!("{whole} s")
    } else {
        format!("{} min {:02} s", whole / 60, whole % 60)
    }
}

fn first_miss(steps: &[Step], record: &Record, before: Option<&Insight>) -> Option<Miss> {
    let at = steps.iter().position(|step| step.cached == Some(false))?;
    let built = || steps[at..].iter().filter(|step| step.cached == Some(false));
    let again = built().count();
    let seconds = built().map(|step| step.seconds).sum::<Option<f64>>().map(round);
    let step = &steps[at];
    let files: Vec<String> = copied(&step.text).map_or_else(Vec::new, |sources| {
        let changed = record.changes.iter().filter_map(|change| change.split_once(' ')).filter(|(verb, _)| matches!(*verb, "added" | "changed" | "removed"));
        changed.filter(|(_, file)| sources.iter().any(|source| takes(source, file))).map(|(verb, file)| format!("{file} {}", if verb == "changed" { "changed" } else { verb })).collect()
    });
    let why = match files.as_slice() {
        _ if record.no_cache => "the cache was turned off for this build".to_string(),
        [one] => one.clone(),
        [one, rest @ ..] => format!("{one} and {} more files too", rest.len()),
        [] => match before {
            None => "no earlier build of this tag to compare with".into(),
            Some(before) if !before.steps.iter().any(|old| old.text == step.text) => "this line is new or was changed".into(),
            Some(_) => "something it builds on changed (a base, an argument or a secret)".into(),
        },
    };
    let time = seconds.map(|s| format!(", {}", seconds_text(s))).unwrap_or_default();
    let ran = if record.no_cache || before.is_none() { "ran" } else { "ran again" };
    let text = format!("{} missed the cache: {why}; {again} step{} {ran}{time}", step.text, if again == 1 { "" } else { "s" });
    let files = files.iter().filter_map(|file| file.rsplit_once(' ')).map(|(file, _)| file.to_string()).collect();
    Some(Miss { step: at, files, again, seconds, text })
}

fn compare(steps: &[Step], seconds: f64, before: &Insight) -> Compare {
    let mut slower: Vec<Slower> = steps
        .iter()
        .filter_map(|step| {
            let old = before.steps.iter().find(|old| old.text == step.text && old.stage == step.stage)?;
            Some(Slower { text: step.text.clone(), before: old.seconds?, after: step.seconds? })
        })
        .filter(|both| both.after - both.before > 1.0)
        .collect();
    slower.sort_by(|a, b| (b.after - b.before).total_cmp(&(a.after - a.before)));
    slower.truncate(3);
    Compare { build: before.build, seconds: before.seconds, difference: round(seconds - before.seconds), slower }
}

/// What was known before the build started.
#[derive(Clone, Debug, Default)]
struct Draft {
    folder: String,
    dockerfile: String,
    text: String,
    repository: Option<String>,
    target: Option<String>,
    platforms: Vec<String>,
    arguments: Vec<String>,
    bases: Vec<Base>,
}

fn explain(record: &Record, reader: &Reader, draft: &Draft, before: Option<&Insight>, total: f64, timed: bool) -> Insight {
    let file = instructions(&draft.text);
    let mut steps = reader.steps(total, timed, &file);
    let mut dockerfile = None;
    if record.result == "failed" {
        let at = reader.failed.or_else(|| reader.current.filter(|_| reader.export.is_none()));
        // Without a word from the builder (a time limit), the record says why.
        let own = record.error.clone().filter(|_| reader.error.is_none());
        let error = [Some(reader.reason(at)), own].into_iter().flatten().filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n");
        if let Some(step) = at.and_then(|i| steps.get_mut(i)) {
            step.error = Some(error.clone());
        }
        // A file the builder couldn't read has no steps; its message names the line.
        let named = || AT_LINE.captures(&error).filter(|_| steps.is_empty()).and_then(|found| found[1].parse().ok());
        let failed_line = at.and_then(|i| steps.get(i)).and_then(|step| step.line).or_else(named);
        if !draft.text.is_empty() {
            let lines = draft.text.lines().take(DOCKERFILE_LINES).map(vm_build::clean).collect();
            dockerfile = Some(Source { path: draft.dockerfile.clone(), lines, failed_line, error });
        }
    }
    let mut downloads = reader.pulled.clone();
    for address in file.iter().flatten().filter(|i| word(&i.text) == "ADD").flat_map(|i| i.text.split_whitespace().filter(|w| w.contains("://"))) {
        downloads.extend(without_login(address).filter(|address| !downloads.contains(address)));
    }
    let note = (record.result == "succeeded").then(|| note(record, draft, &steps));
    Insight {
        build: record.id,
        tag: record.target.clone(),
        result: record.result.clone(),
        seconds: round(total),
        timed,
        parallel: reader.parallel,
        all_cached: steps.iter().any(|step| step.cached == Some(true)) && !steps.iter().any(|step| step.cached == Some(false)),
        miss: first_miss(&steps, record, before),
        compare: before.map(|before| compare(&steps, total, before)),
        bases: draft.bases.clone(),
        downloads,
        dockerfile,
        log: reader.log.iter().cloned().collect(),
        log_truncated: reader.cut,
        note,
        steps,
    }
}

// ---------------------------------------------------------------- the note

/// A repository's address without the login in it. None for a folder of this PC.
fn without_login(address: &str) -> Option<String> {
    let address = address.trim().split(['?', '#']).next().unwrap_or_default();
    if let Some((scheme, rest)) = address.split_once("://") {
        if scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = host.rsplit('@').next().unwrap_or(host);
        return (!host.is_empty()).then(|| if path.is_empty() { format!("{scheme}://{host}") } else { format!("{scheme}://{host}/{path}") });
    }
    SCP_ADDRESS.captures(address).map(|found| format!("{}:{}", &found[1], &found[2]))
}

/// The `origin` address of the checkout the build folder sits in, inside the sandbox.
fn repository(context: &Path, sandbox: &Path) -> Option<String> {
    let dot_git = context.ancestors().take_while(|folder| folder.starts_with(sandbox)).map(|folder| folder.join(".git")).find(|git| git.exists())?;
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        dot_git.parent()?.join(text.trim().strip_prefix("gitdir:")?.trim())
    };
    let common = std::fs::read_to_string(git_dir.join("commondir")).ok().map_or(git_dir.clone(), |dir| git_dir.join(dir.trim()));
    let config = std::fs::read_to_string(common.join("config")).ok()?;
    let mut origin = false;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            origin = line == "[remote \"origin\"]";
        } else if let Some((_, address)) = line.split_once('=').filter(|(key, _)| origin && key.trim() == "url") {
            return without_login(address);
        }
    }
    None
}

fn note(record: &Record, draft: &Draft, steps: &[Step]) -> Note {
    let own: Vec<&Step> = steps.iter().filter(|step| step.kind != "export").collect();
    Note {
        name: record.target.clone(),
        image: record.image_id.clone().unwrap_or_default(),
        folder: draft.folder.clone(),
        dockerfile: draft.dockerfile.clone(),
        dockerfile_sha256: if draft.text.is_empty() { String::new() } else { hex(&Sha256::digest(&draft.text)) },
        repository: draft.repository.clone(),
        commit: record.revision.clone(),
        target: draft.target.clone(),
        platforms: if draft.platforms.is_empty() { Some(record.platform.clone()).filter(|p| !p.is_empty()).into_iter().collect() } else { draft.platforms.clone() },
        builder: record.builder.clone(),
        started: record.started,
        seconds: record.seconds,
        steps: own.len(),
        cached: own.iter().filter(|step| step.cached == Some(true)).count(),
        bases: draft.bases.clone(),
        arguments: draft.arguments.clone(),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Note {
    /// `built from commit 3f2a1c0 on node:24-alpine@sha256:1a2b…, 9 of 12 steps from the cache, 41 s`
    pub fn text(&self) -> String {
        let from = match &self.commit {
            Some(commit) => format!("commit {}", commit.chars().take(7).collect::<String>()),
            None => self.folder.clone(),
        };
        let bases: Vec<String> = self
            .bases
            .iter()
            .map(|base| match &base.digest {
                Some(digest) => format!("{}@{}…", base.name, digest.chars().take(19).collect::<String>()),
                None => base.name.clone(),
            })
            .collect();
        let on = if bases.is_empty() { String::new() } else { format!(" on {}", bases.join(" and ")) };
        format!("built from {from}{on}, {} of {} steps from the cache, {}", self.cached, self.steps, seconds_text(self.seconds))
    }

    /// The note as an in-toto statement with SLSA v1 provenance.
    pub fn provenance(&self) -> Value {
        let digest = self.image.trim_start_matches("sha256:");
        let sha256 = |text: &str| if text.len() == 64 { json!({"sha256": text}) } else { json!({}) };
        let mut used: Vec<Value> = self
            .bases
            .iter()
            .map(|base| json!({"uri": format!("docker-image://{}", base.name), "digest": sha256(base.digest.as_deref().unwrap_or_default().trim_start_matches("sha256:"))}))
            .collect();
        if let Some(commit) = &self.commit {
            let address = self.repository.as_deref().map(|r| if r.contains("://") { format!("git+{r}") } else { format!("git+ssh://{}", r.replacen(':', "/", 1)) });
            used.push(json!({"uri": address.unwrap_or_else(|| "git+local".into()), "digest": {"gitCommit": commit}}));
        }
        json!({
            "_type": "https://in-toto.io/Statement/v1",
            "subject": [{"name": self.name, "digest": sha256(digest)}],
            "predicateType": "https://slsa.dev/provenance/v1",
            "predicate": {
                "buildDefinition": {
                    "buildType": "https://uefnducky.org/sandbox/build/v1",
                    "externalParameters": {
                        "folder": self.folder,
                        "dockerfile": {"path": self.dockerfile, "digest": sha256(&self.dockerfile_sha256)},
                        "target": self.target,
                        "platforms": self.platforms,
                        "arguments": self.arguments,
                    },
                    "internalParameters": {"steps": self.steps, "cached": self.cached},
                    "resolvedDependencies": used,
                },
                "runDetails": {
                    "builder": {"id": "https://uefnducky.org/sandbox", "version": {"podman": self.builder}},
                    "metadata": {"startedOn": utc(self.started), "finishedOn": utc(self.started + self.seconds)},
                },
            },
        })
    }
}

/// Unix seconds as `2026-12-24T09:30:00Z`.
fn utc(at: f64) -> String {
    let at = at.max(0.0) as i64;
    let (days, rest) = (at / 86_400 + 719_468, at % 86_400);
    // Days to a date (Howard Hinnant's civil_from_days), for days after 1970.
    let era = days / 146_097;
    let day_of_era = days % 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 { shifted + 3 } else { shifted - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest / 60 % 60, rest % 60)
}

/// An image's file name in the notes folder; None for what is no image id.
fn note_key(image: &str) -> Option<String> {
    let id = image.trim_start_matches("sha256:");
    (!id.is_empty() && id.len() <= 80 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).then(|| id.to_string())
}

fn notes_dir() -> PathBuf {
    crate::app_data_dir().join("sandbox-builds").join("notes")
}

/// The note of the image with this id (`sha256:…` or bare), for the image page.
pub fn note_of(image: &str) -> Option<Note> {
    let bytes = std::fs::read(notes_dir().join(format!("{}.json", note_key(image)?))).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// After an image was saved to `file`: its provenance beside it, `<file>.provenance.json`.
/// None when Ducky has no note of that image.
pub fn export_note(image: &str, file: &Path) -> Result<Option<PathBuf>, String> {
    let Some(note) = note_of(image) else { return Ok(None) };
    let mut name = file.as_os_str().to_os_string();
    name.push(".provenance.json");
    let beside = PathBuf::from(name);
    write(&beside, &serde_json::to_vec_pretty(&note.provenance()).map_err(|error| error.to_string())?)?;
    Ok(Some(beside))
}

fn save_note(note: &Note) -> Result<(), String> {
    let Some(key) = note_key(&note.image) else { return Ok(()) };
    let dir = notes_dir();
    write(&dir.join(format!("{key}.json")), &serde_json::to_vec(note).map_err(|error| error.to_string())?)?;
    write(&dir.join(format!("{key}.provenance.json")), &serde_json::to_vec_pretty(&note.provenance()).map_err(|error| error.to_string())?)?;
    // Two files per image; the oldest go first.
    let mut files: Vec<(std::time::SystemTime, PathBuf)> =
        std::fs::read_dir(&dir).into_iter().flatten().flatten().filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path()))).collect();
    files.sort();
    for (_, old) in files.iter().take(files.len().saturating_sub(KEEP_NOTES * 2)) {
        let _ = std::fs::remove_file(old);
    }
    Ok(())
}

// ---------------------------------------------------------------- the build's hooks

struct Live {
    started: Instant,
    reader: Reader,
    draft: Draft,
}

static LIVE: LazyLock<Mutex<HashMap<String, Live>>> = LazyLock::new(Default::default);

fn live() -> MutexGuard<'static, HashMap<String, Live>> {
    LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A build about to start; paths on this PC.
pub struct Start<'a> {
    /// The build's job id (`Record::job`).
    pub job: &'a str,
    pub sandbox: &'a Path,
    pub context: &'a Path,
    pub dockerfile: Option<&'a Path>,
    /// The Dockerfile stage asked for.
    pub target: Option<&'a str>,
    pub options: &'a Options,
}

/// A path as it stands inside the sandbox; nothing for one that is not in it.
fn in_sandbox(path: &Path, sandbox: &Path) -> String {
    path.strip_prefix(sandbox).map(|rel| rel.to_string_lossy().replace('\\', "/")).unwrap_or_default()
}

fn draft(start: &Start) -> Draft {
    let candidates = match start.dockerfile {
        Some(file) => vec![file.to_path_buf()],
        None => vec![start.context.join("Containerfile"), start.context.join("Dockerfile")],
    };
    let (dockerfile, text) = candidates.iter().find_map(|file| Some((in_sandbox(file, start.sandbox), std::fs::read_to_string(file).ok()?))).unwrap_or_default();
    let mut arguments = argument_names(&text);
    if start.options.source_date_epoch.is_some() && !arguments.iter().any(|name| name == "SOURCE_DATE_EPOCH") {
        arguments.push("SOURCE_DATE_EPOCH".into());
    }
    Draft {
        folder: in_sandbox(start.context, start.sandbox),
        bases: vm_build::base_images(&text).into_iter().map(|name| Base { name, digest: None }).collect(),
        dockerfile,
        text,
        repository: repository(start.context, start.sandbox),
        target: start.target.filter(|t| !t.is_empty()).map(String::from),
        platforms: start.options.platforms.clone(),
        arguments,
    }
}

/// The digest of each base as the engine has it now; one it can't name stays without.
fn find_digests(engine: &dyn Engine, owner: &OwnerKey, hist: &History, bases: &mut [Base]) {
    for base in bases.iter_mut().filter(|base| !base.name.contains('$')) {
        let name = super::containers::run_name(owner, &base.name, hist).unwrap_or_else(|_| base.name.clone());
        let args = ["image", "inspect", "--format", "{{.Digest}}", name.as_str()].map(String::from).to_vec();
        let job = JobSpec { program: "podman".into(), args, cwd: None, env: Vec::new(), timeout: Duration::from_secs(30) };
        let answer = engine.run(&OperationKey(format!("base-digest-{}", crate::api::uuid4())), owner, &job);
        base.digest = answer.ok().filter(|out| out.exit_code == 0).map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|digest| digest.starts_with("sha256:"));
    }
}

/// Right before the build's client starts, once its bases are there.
pub fn begin(engine: &dyn Engine, owner: &OwnerKey, hist: &History, start: &Start) {
    let mut draft = draft(start);
    find_digests(engine, owner, hist, &mut draft.bases);
    live().insert(start.job.to_string(), Live { started: Instant::now(), reader: Reader::default(), draft });
}

/// One line of a running build, as it arrives. A job [`begin`] doesn't know is left alone.
pub fn line(job: &str, text: &str) {
    if let Some(live) = live().get_mut(job) {
        let at = live.started.elapsed().as_secs_f64();
        live.reader.line(at, text);
    }
}

/// After `builds::finish`: the build's insight is saved, and the note of its image.
pub fn finish(conv_id: &str, id: u64, run: &Run) -> Result<(), String> {
    let hist = builds::history(conv_id);
    let record = hist.records.iter().find(|r| r.id == id).ok_or_else(|| format!("No build {id} in this chat."))?;
    let (mut reader, draft) = live().remove(&record.job).map(|live| (live.reader, live.draft)).unwrap_or_default();
    let timed = !reader.log.is_empty();
    if !timed {
        reader = Reader::from_run(run);
    }
    let last = reader.log.back().map_or(0.0, |line| line.at);
    let insight = explain(record, &reader, &draft, before(conv_id, &hist, record).as_ref(), run.seconds.max(last), timed);
    let dir = insight_dir(conv_id)?;
    write(&dir.join(format!("{id}.json")), &serde_json::to_vec(&insight).map_err(|error| error.to_string())?)?;
    // As long as the history keeps the build.
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let number = entry.path().file_stem().and_then(|stem| stem.to_str()?.parse::<u64>().ok());
        if number.is_some_and(|number| !hist.records.iter().any(|r| r.id == number)) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    insight.note.as_ref().map_or(Ok(()), save_note)
}

fn insight_dir(conv_id: &str) -> Result<PathBuf, String> {
    Ok(crate::app_data_dir().join("sandbox-builds").join("insight").join(paths::valid_conv(conv_id)?))
}

fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    std::fs::write(&tmp, bytes).map_err(|error| error.to_string())?;
    std::fs::rename(&tmp, path).map_err(|error| error.to_string())
}

fn load(conv_id: &str, id: u64) -> Option<Insight> {
    serde_json::from_slice(&std::fs::read(insight_dir(conv_id).ok()?.join(format!("{id}.json"))).ok()?).ok()
}

/// The last good build of the same tag before `record`.
fn before(conv_id: &str, hist: &History, record: &Record) -> Option<Insight> {
    let earlier = hist.records.iter().rev().filter(|r| r.id < record.id && r.target == record.target && r.result == "succeeded");
    earlier.into_iter().find_map(|r| load(conv_id, r.id))
}

// ---------------------------------------------------------------- the answers

/// `image-build-<chat>-<number>`: the chat.
fn chat_of(job: &str) -> Option<&str> {
    job.strip_prefix("image-build-")?.rsplit_once('-').map(|(chat, _)| chat)
}

/// `{ok, insight, note_text, recent}`; `chat` limits the answer to one chat's builds.
fn answer(job: &str, chat: Option<&str>) -> Value {
    let missing = || refusal("not_found", format!("No build '{job}' in the Sandbox tab."), Some("Look at the build list again."));
    let Some(conv_id) = chat_of(job).filter(|conv| chat.is_none_or(|chat| chat == *conv)) else { return missing() };
    let hist = builds::history(conv_id);
    let Some(record) = hist.records.iter().find(|r| r.job == job) else { return missing() };
    let running = live().get(job).map(|live| (live.reader.clone(), live.draft.clone(), live.started.elapsed().as_secs_f64()));
    let insight = match running {
        Some((reader, draft, so_far)) if record.result == "running" => explain(record, &reader, &draft, before(conv_id, &hist, record).as_ref(), so_far, true),
        // A build from before this Ducky, or one whose end was never noted: its log is what there is.
        _ => load(conv_id, record.id).unwrap_or_else(|| Insight {
            build: record.id,
            tag: record.target.clone(),
            result: record.result.clone(),
            seconds: record.seconds,
            log: record.stages.iter().flat_map(|stage| stage.log.lines()).map(|text| LogLine { text: text.to_string(), ..Default::default() }).collect(),
            ..Default::default()
        }),
    };
    let same: Vec<&Record> = hist.records.iter().filter(|r| r.target == record.target && r.result != "running").collect();
    let recent: Vec<Value> = same[same.len().saturating_sub(RECENT_BUILDS)..].iter().map(|r| json!({"build": r.id, "seconds": r.seconds, "result": r.result, "started": r.started})).collect();
    json!({"ok": true, "note_text": insight.note.as_ref().map(Note::text), "recent": recent, "insight": insight})
}

async fn answer_off_thread(job: String, chat: Option<String>) -> Value {
    if let Some(later) = platform_notice::later_here("build_insight") {
        return later;
    }
    tokio::task::spawn_blocking(move || answer(&job, chat.as_deref())).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    answer_off_thread(args.get("job_id").and_then(Value::as_str).unwrap_or_default().trim().to_string(), None).await
}

/// An agent's call; `who` says which chat asks. `build` is the number `sandbox_image_build` answers.
pub async fn agent(args: Value, who: Value) -> Value {
    let Some(chat) = super::tools::agent_reads::caller(&who).map(|caller| caller.chat) else {
        return refusal("forbidden", "Only a chat can ask about its builds.".into(), None);
    };
    let job = match args["build"].as_u64() {
        Some(build) => format!("image-build-{chat}-{build}"),
        None => args["job_id"].as_str().unwrap_or_default().to_string(),
    };
    answer_off_thread(job, Some(chat)).await
}

#[cfg(test)]
mod tests {
    use super::super::vm::build::fake::Podman;
    use super::*;

    const FILE: &str = "ARG VERSION=1\n# the app\nFROM node:24-alpine\nWORKDIR /app\nCOPY package.json \\\n  # the lock file too\n  package-lock.json ./\nRUN npm ci\nCOPY . .\nRUN npm run build\n";

    fn read(lines: &[(f64, &str)]) -> Reader {
        let mut reader = Reader::default();
        lines.iter().for_each(|(at, text)| reader.line(*at, text));
        reader
    }

    fn record(result: &str, changes: &[&str]) -> Record {
        Record { id: 2, target: "ducky-b2e65e88/app:dev".into(), result: result.into(), changes: changes.iter().map(|c| c.to_string()).collect(), ..Default::default() }
    }

    fn draft_of(text: &str) -> Draft {
        Draft { text: text.into(), dockerfile: "work/app/Dockerfile".into(), folder: "work/app".into(), ..Default::default() }
    }

    fn rebuilt() -> Reader {
        read(&[
            (0.4, "STEP 1/6: FROM node:24-alpine"),
            (0.5, "STEP 2/6: WORKDIR /app"),
            (0.6, "--> Using cache 1a2b3c4d"),
            (0.7, "STEP 3/6: COPY package.json package-lock.json ./"),
            (0.8, "--> Using cache 2b3c4d5e"),
            (0.9, "STEP 4/6: RUN npm ci"),
            (0.9, "--> Using cache 3c4d5e6f"),
            (1.0, "STEP 5/6: COPY . ."),
            (3.0, "--> 4d5e6f70"),
            (3.0, "STEP 6/6: RUN npm run build"),
            (60.0, "done in 90s"),
            (97.0, "--> 5e6f7081"),
            (97.0, "STEP 7/7: LABEL \"ducky.token\"=\"x\""),
            (97.5, "COMMIT ducky-b2e65e88/staging-2"),
            (99.0, "--> 6f708192"),
        ])
    }

    #[test]
    fn the_first_miss_is_named() {
        let before = Insight { build: 1, seconds: 50.0, steps: vec![Step { text: "COPY . .".into(), stage: "node:24-alpine".into(), seconds: Some(0.5), ..Default::default() }], ..Default::default() };
        let got = explain(&record("succeeded", &["changed README.md"]), &rebuilt(), &draft_of(FILE), Some(&before), 100.0, true);
        let miss = got.miss.unwrap();
        assert_eq!(miss.text, "COPY . . missed the cache: README.md changed; 2 steps ran again, 96 s");
        assert_eq!((miss.step, miss.files, miss.again), (4, vec!["README.md".to_string()], 2));
        assert_eq!(got.steps.iter().map(|s| s.line).collect::<Vec<_>>(), [Some(3), Some(4), Some(5), Some(8), Some(9), Some(10), None]);
        let compare = got.compare.unwrap();
        assert_eq!((compare.build, compare.difference, compare.slower.len()), (1, 50.0, 1));

        // Only files the step copies are named.
        let steps = [Step { text: "COPY --chown=1:1 src/*.rs lib /app/".into(), cached: Some(false), ..Default::default() }];
        let miss = first_miss(&steps, &record("succeeded", &["changed README.md", "added src/a.rs", "removed lib/x/y.rs"]), Some(&before)).unwrap();
        assert_eq!(miss.files, ["src/a.rs", "lib/x/y.rs"]);
        assert_eq!(copied("COPY --from=build /app /app"), None);
        assert_eq!(copied(r#"COPY ["a b", "c", "/x/"]"#).unwrap(), ["a b", "c"]);
        let without = first_miss(&steps, &Record { no_cache: true, ..record("succeeded", &[]) }, None).unwrap();
        assert!(without.text.contains("the cache was turned off") && without.text.ends_with("1 step ran"), "{}", without.text);
    }

    #[test]
    fn times_add_up_to_the_build() {
        let steps = rebuilt().steps(100.0, true, &instructions(FILE));
        assert_eq!(steps.len(), 7, "Ducky's own label is no step");
        assert_eq!(steps.iter().map(|s| s.kind.as_str()).collect::<Vec<_>>(), ["pull", "other", "copy", "run", "copy", "run", "export"]);
        assert!((steps.iter().filter_map(|s| s.seconds).sum::<f64>() - 100.0).abs() < 0.01, "{steps:?}");
        assert_eq!(steps[5].seconds, Some(94.0));

        // Stages side by side: each step ends where its own stage goes on.
        let mixed = read(&[
            (0.0, "[1/2] STEP 1/2: FROM rust AS build"),
            (0.0, "[2/2] STEP 1/2: FROM alpine"),
            (1.0, "[1/2] STEP 2/2: RUN cargo build"),
            (2.0, "[2/2] STEP 2/2: RUN apk add git"),
            (9.0, "--> 4d5e6f70"),
        ]);
        assert!(mixed.parallel);
        let steps = mixed.steps(30.0, true, &[]);
        assert_eq!(steps.iter().map(|s| s.seconds.unwrap()).collect::<Vec<_>>(), [1.0, 2.0, 29.0, 7.0]);
        assert_eq!(steps[2].stage, "build");
    }

    #[test]
    fn a_cached_build_says_so() {
        let reader = read(&[(0.1, "STEP 1/2: FROM alpine"), (0.2, "STEP 2/2: COPY . /app"), (0.3, "--> Using cache 1a2b3c4d"), (0.3, "--> 1a2b3c4d"), (0.4, "COMMIT x")]);
        let got = explain(&record("succeeded", &[]), &reader, &draft_of("FROM alpine\nCOPY . /app\n"), None, 0.5, true);
        assert!(got.all_cached && got.miss.is_none());
        assert_eq!((got.steps[1].cached, got.steps[1].kind.as_str()), (Some(true), "copy"));
    }

    #[test]
    fn a_failed_step_is_found_in_the_dockerfile() {
        let lines = [
            (0.1, "STEP 1/4: FROM node:24-alpine"),
            (0.2, "STEP 2/4: WORKDIR /app"),
            (0.3, "--> 1a2b3c4d"),
            (0.4, "STEP 3/4: COPY package.json package-lock.json ./"),
            (0.5, "--> 2b3c4d5e"),
            (0.6, "STEP 4/4: RUN npm ci"),
            (2.0, "npm warn old lockfile"),
            (3.0, "npm error the lock file is out of date"),
            (3.1, "Error: building at STEP \"RUN npm ci\": while running runtime: exit status 1"),
        ];
        let got = explain(&record("failed", &[]), &read(&lines), &draft_of(FILE), None, 3.2, true);
        let file = got.dockerfile.unwrap();
        assert_eq!((file.failed_line, file.lines[7].as_str()), (Some(8), "RUN npm ci"));
        assert!(file.error.starts_with("npm error the lock file is out of date"), "{}", file.error);
        assert_eq!(got.steps[3].error.as_deref(), Some(file.error.as_str()));
        assert!(got.note.is_none(), "no image, no note");

        // A file the builder can't read has no steps, but a line.
        let unread = explain(&record("failed", &[]), &read(&[(0.1, "Error: parsing Dockerfile: line 7: unknown instruction: COPPY")]), &draft_of(FILE), None, 0.2, true);
        assert_eq!(unread.dockerfile.unwrap().failed_line, Some(7));
    }

    #[test]
    fn heredocs_and_unused_stages_keep_the_lines_right() {
        let file = instructions("FROM a AS unused\nRUN x\nFROM b\nRUN <<EOF\nFROM nowhere\nEOF\nRUN y\n");
        assert_eq!(file.len(), 2);
        assert_eq!(file[1].iter().map(|i| i.line).collect::<Vec<_>>(), [3, 4, 7]);
        let reader = read(&[(0.0, "STEP 1/3: FROM b"), (0.0, "STEP 2/3: RUN <<EOF"), (0.0, "STEP 3/3: RUN y")]);
        assert_eq!(reader.steps(1.0, true, &file).iter().map(|s| s.line).collect::<Vec<_>>(), [Some(3), Some(4), Some(7)]);
    }

    #[test]
    fn a_build_without_lines_has_steps_but_no_times() {
        let output = "STEP 1/2: FROM alpine\nSTEP 2/2: RUN false\nsh: false: not found\nError: building at STEP \"RUN false\": exit status 1\n";
        let run = Run { output: output.into(), stages: vm_build::parse_stages(output), error: Some("x".into()), ..Default::default() };
        let got = explain(&record("failed", &[]), &Reader::from_run(&run), &draft_of("FROM alpine\nRUN false\n"), None, 4.0, false);
        assert_eq!(got.steps.iter().map(|s| s.seconds).collect::<Vec<_>>(), [None, None]);
        assert_eq!(got.dockerfile.unwrap().failed_line, Some(2));
        assert!(got.steps[1].error.as_deref().unwrap().starts_with("sh: false: not found"));
    }

    /// A chat's sandbox under the real root and its saved builds; all removed on drop.
    struct Sbx(String);

    impl Sbx {
        fn new() -> Self {
            let sbx = Self(format!("b2e65e88-insight-{}", crate::api::uuid4()));
            std::fs::create_dir_all(sbx.app()).unwrap();
            std::fs::write(sbx.app().join("Dockerfile"), "FROM node:24-alpine\nARG NPM_TOKEN=s3cr3tvalue\nCOPY . .\n").unwrap();
            sbx
        }
        fn root(&self) -> PathBuf {
            paths::root().join(&self.0)
        }
        fn app(&self) -> PathBuf {
            self.root().join("work").join("app")
        }
        fn owner(&self) -> OwnerKey {
            OwnerKey::new(self.0.clone(), self.0.clone())
        }
    }

    impl Drop for Sbx {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.root());
            let _ = std::fs::remove_dir_all(insight_dir(&self.0).unwrap());
            let _ = std::fs::remove_file(builds::history_path(&self.0).unwrap());
        }
    }

    #[test]
    fn the_bases_have_digests() {
        let sbx = Sbx::new();
        let podman = Podman::default();
        let digest = format!("sha256:{}", "ab".repeat(32));
        podman.0.lock().unwrap().tags.insert("docker.io/library/node:24-alpine".into(), digest.clone());
        let job = format!("image-build-{}-1", sbx.0);
        let options = Options::default();
        let app = sbx.app();
        begin(&podman, &sbx.owner(), &History::default(), &Start { job: &job, sandbox: &sbx.root(), context: &app, dockerfile: None, target: None, options: &options });
        line(&job, "STEP 1/3: FROM node:24-alpine");
        line(&job, "STEP 3/3: COPY . .");
        line(&job, "--> Using cache 1a2b3c4d");
        builds::update(&sbx.0, |hist| {
            let id = builds::begin(hist, Record { target: "ducky-b2e65e88/app".into(), revision: Some("3f2a1c0d".repeat(5)), started: 1_798_104_600.0, ..Default::default() });
            let record = hist.records.last_mut().unwrap();
            (record.job, record.result, record.seconds) = (job.clone(), "succeeded".into(), 41.0);
            record.image_id = Some(format!("{}-{id}", crate::api::uuid4()));
        })
        .unwrap();
        finish(&sbx.0, 1, &Run { seconds: 41.0, ..Default::default() }).unwrap();

        let got = answer(&job, None);
        assert_eq!(got["insight"]["bases"][0]["digest"], json!(digest));
        assert_eq!(got["note_text"], json!("built from commit 3f2a1c0 on node:24-alpine@sha256:abababababab…, 1 of 2 steps from the cache, 41 s"));
        assert_eq!(got["recent"][0]["seconds"], json!(41.0));
        assert_eq!(answer(&job, Some("another-chat"))["code"], "not_found");

        let image = got["insight"]["note"]["image"].as_str().unwrap().to_string();
        let note = note_of(&image).unwrap();
        let used = &note.provenance()["predicate"]["buildDefinition"]["resolvedDependencies"];
        assert_eq!(used[0]["digest"]["sha256"], json!("ab".repeat(32)));
        let beside = export_note(&image, &app.join("app.tar")).unwrap().unwrap();
        assert!(beside.ends_with("app.tar.provenance.json") && beside.is_file());
        for name in [format!("{image}.json"), format!("{image}.provenance.json")] {
            std::fs::remove_file(notes_dir().join(name)).unwrap();
        }
    }

    #[test]
    fn no_path_of_the_pc_is_written() {
        let sbx = Sbx::new();
        let git = sbx.app().join(".git");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("config"), format!("[remote \"origin\"]\n\turl = {}\n", sbx.root().display())).unwrap();
        let (root, app, options) = (sbx.root(), sbx.app(), Options::default());
        let draft = draft(&Start { job: "j", sandbox: &root, context: &app, dockerfile: None, target: Some("app"), options: &options });
        let note = note(&record("succeeded", &[]), &draft, &[]);
        let written = format!("{}{}", serde_json::to_string(&note).unwrap(), note.provenance());
        assert_eq!((note.folder.as_str(), note.dockerfile.as_str(), note.repository.as_deref()), ("work/app", "work/app/Dockerfile", None));
        assert_eq!(note.arguments, ["NPM_TOKEN"]);
        assert!(!written.contains(&sbx.0) && !written.contains("s3cr3tvalue"), "{written}");
        assert_eq!(in_sandbox(Path::new("/elsewhere/x"), &root), "");
    }

    #[test]
    fn a_login_in_the_repository_address_is_dropped() {
        for (given, kept) in [
            ("https://bob:ghp_secret@github.com/me/app.git", Some("https://github.com/me/app.git")),
            ("https://token@github.com/me/app?key=1", Some("https://github.com/me/app")),
            ("ssh://git@host:22/me/app", Some("ssh://host:22/me/app")),
            ("git@github.com:me/app.git", Some("github.com:me/app.git")),
            ("C:\\Users\\bob\\app", None),
            ("C:/Users/bob/app", None),
            ("/home/bob/app", None),
            ("file:///home/bob/app", None),
        ] {
            assert_eq!(without_login(given).as_deref(), kept, "{given}");
        }
    }

    #[test]
    fn dates_and_times_read_well() {
        assert_eq!(utc(0.0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(951_827_696.0), "2000-02-29T12:34:56Z");
        assert_eq!([seconds_text(0.44), seconds_text(41.2), seconds_text(125.0)], ["0.4 s", "41 s", "2 min 05 s"]);
    }
}
