//! Checks a Dockerfile before it is built. Everything here is a note, never a refusal.
//!
//! A rule carries Docker's own name where Docker has the same one (`SecretsUsedInArgOrEnv`,
//! `JSONArgsRecommended`, `StageNameCasing`), so it can be looked up; the others are Ducky's.
//! `# check=skip=A,B;error=true` at the top of the file is obeyed: a skipped rule says
//! nothing (`skip=all`: none does). `error=true` makes Docker stop at a note; Ducky says so
//! and builds on.
//!
//! [`check`] reads the text alone; [`check_in`] also looks at the build folder and at the
//! files beside the Dockerfile.

#![allow(clippy::disallowed_methods)] // files are read in sync code only: the async callers wrap it in spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde_json::{json, Map, Value};

use super::panel::refusal;
use super::tools::agent_reads;
use super::{builds, paths, platform_notice};
use crate::api::Api;

type Fields = Map<String, Value>;

/// A build folder without an ignore file is worth a note from here on.
const BIG_FOLDER: u64 = 100 << 20;
/// Files counted in each part of the build folder.
const COUNTED_FILES: usize = 20_000;

/// `# name=value` at the very top of a Dockerfile.
static DIRECTIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#\s*([A-Za-z][A-Za-z0-9]*)\s*=\s*(.+?)\s*$").expect("directive"));
/// Docker's own word list for `SecretsUsedInArgOrEnv`.
static SECRET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:_|^)(?:apikey|auth|credential|credentials|key|password|pword|passwd|secret|token)(?:_|$)").expect("secret"));
static PUBLIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:_|^)public(?:_|$)").expect("public"));
/// `<<EOF`, `<<-"EOF"`; never the shell's `<<<`.
static HEREDOC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:^|[^<])<<(-?)["']?([A-Za-z_][A-Za-z0-9_]*)["']?"#).expect("heredoc"));

/// A variable of this name holds a key, by Docker's list.
pub fn secret_name(name: &str) -> bool {
    SECRET.is_match(name) && !PUBLIC.is_match(name)
}

/// One thing to look at.
#[derive(Clone, Debug, PartialEq)]
pub struct Note {
    pub rule: &'static str,
    /// 0: about the build folder, not about a line.
    pub line: usize,
    pub why: String,
    pub fix: String,
}

impl Note {
    pub fn text(&self) -> String {
        let at = if self.line == 0 { String::new() } else { format!("line {}: ", self.line) };
        format!("{at}{} {}", self.why, self.fix)
    }

    pub fn json(&self) -> Value {
        json!({"rule": self.rule, "line": self.line, "why": self.why, "fix": self.fix, "text": self.text()})
    }
}

/// What the check may look at beside the text.
#[derive(Clone, Copy, Default)]
pub struct Place<'a> {
    pub context: Option<&'a Path>,
    pub dockerfile: Option<&'a Path>,
    /// The stages asked for; empty: the last one.
    pub targets: &'a [String],
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Checked {
    pub notes: Vec<Note>,
    /// The file says `error=true` and there are notes: Docker would stop here.
    pub stops_in_docker: bool,
}

// ---------------------------------------------------------------- reading the file

/// One instruction, its continued lines joined.
struct Step {
    word: String,
    rest: String,
    line: usize,
}

#[derive(Default)]
struct Read {
    steps: Vec<Step>,
    /// Lowercase rule names.
    skip: Vec<String>,
    error: bool,
}

fn read(text: &str) -> Read {
    let lines: Vec<&str> = text.trim_start_matches('\u{feff}').lines().collect();
    let (mut out, mut escape, mut at) = (Read::default(), '\\', 0);
    // Directives stand before anything else, comments included.
    while let Some(found) = lines.get(at).and_then(|line| DIRECTIVE.captures(line.trim())) {
        match found[1].to_ascii_lowercase().as_str() {
            "escape" if &found[2] == "`" => escape = '`',
            "check" => {
                for (key, value) in found[2].split(';').filter_map(|part| part.split_once('=')) {
                    match key.trim().to_ascii_lowercase().as_str() {
                        "skip" => out.skip.extend(value.split(',').map(|rule| rule.trim().to_ascii_lowercase())),
                        "error" => out.error = value.trim().eq_ignore_ascii_case("true"),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        at += 1;
    }
    while at < lines.len() {
        let first = at;
        let mut whole = String::new();
        while let Some(line) = lines.get(at) {
            at += 1;
            let bare = line.trim();
            if bare.is_empty() || bare.starts_with('#') {
                // Between continued lines both are skipped, as Docker does.
                if whole.is_empty() {
                    break;
                }
                continue;
            }
            match line.trim_end().strip_suffix(escape) {
                Some(head) => whole.push_str(head),
                None => {
                    whole.push_str(line);
                    break;
                }
            }
        }
        let whole = whole.trim();
        if whole.is_empty() {
            continue;
        }
        let (word, rest) = whole.split_once(char::is_whitespace).unwrap_or((whole, ""));
        let word = word.to_ascii_uppercase();
        if matches!(word.as_str(), "RUN" | "COPY" | "ADD") {
            for found in HEREDOC.captures_iter(rest) {
                let ends = |line: &str| if found[1].is_empty() { line == &found[2] } else { line.trim_start_matches('\t') == &found[2] };
                // No end: not a heredoc after all, so nothing is swallowed.
                if let Some(body) = lines[at.min(lines.len())..].iter().position(|line| ends(line)) {
                    at += body + 1;
                }
            }
        }
        out.steps.push(Step { word, rest: rest.trim().to_string(), line: first + 1 });
    }
    out
}

/// The leading `--flags` of an instruction, and what follows them.
fn flags(rest: &str) -> (Vec<&str>, &str) {
    let (mut out, mut rest) = (Vec::new(), rest.trim_start());
    while rest.starts_with("--") {
        let (flag, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        out.push(flag);
        rest = after.trim_start();
    }
    (out, rest)
}

/// Words with quotes honoured and taken off.
fn words(text: &str) -> Vec<String> {
    let (mut out, mut word, mut open, mut quote) = (Vec::new(), String::new(), false, None::<char>);
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                open = true;
            }
            (None | Some('"'), '\\') => {
                word.extend(chars.next());
                open = true;
            }
            (None, c) if c.is_whitespace() => {
                if open {
                    out.push(std::mem::take(&mut word));
                    open = false;
                }
            }
            (_, c) => {
                word.push(c);
                open = true;
            }
        }
    }
    if open {
        out.push(word);
    }
    out
}

/// The `["a", "b"]` form, when it is one.
fn json_form(text: &str) -> Option<Vec<String>> {
    text.starts_with('[').then(|| serde_json::from_str(text).ok()).flatten()
}

// ---------------------------------------------------------------- the rules

struct Stage {
    name: String,
    line: usize,
    /// Indexes of the stages it takes something from.
    uses: Vec<usize>,
    shell: bool,
}

/// The stage `name` means: a stage's name, or its number where numbers count.
fn stage_of(stages: &[Stage], name: &str, numbers: bool) -> Option<usize> {
    stages
        .iter()
        .rposition(|stage| !stage.name.is_empty() && stage.name.eq_ignore_ascii_case(name))
        .or_else(|| name.parse().ok().filter(|index: &usize| numbers && *index < stages.len()))
}

fn latest(image: &str) -> bool {
    let last = image.rsplit('/').next().unwrap_or(image);
    !image.contains('$') && !image.contains('@') && last.split_once(':').is_none_or(|(_, tag)| tag == "latest")
}

/// Is a COPY source in the build folder? None: can't be told from here.
fn there(context: &Path, source: &str) -> Option<bool> {
    if source.contains('$') || source.contains("://") || source.starts_with("git@") || source.starts_with("<<") {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in source.split('/') {
        match part {
            "" | "." => {}
            // Docker never leaves the build folder: `..` at its top stays there.
            ".." => drop(parts.pop()),
            other => parts.push(other),
        }
    }
    let Some(last) = parts.pop() else { return Some(true) };
    let wild = |part: &str| part.contains(['*', '?', '[']);
    if parts.iter().any(|part| wild(part)) || last.contains('[') {
        return None;
    }
    let folder = parts.iter().fold(context.to_path_buf(), |path, part| path.join(part));
    if !paths::is_inside(&folder.join(if wild(last) { "" } else { last }), context) {
        return None;
    }
    if !wild(last) {
        return Some(std::fs::symlink_metadata(folder.join(last)).is_ok());
    }
    let pattern = regex::escape(last).replace(r"\*", ".*").replace(r"\?", ".");
    let pattern = Regex::new(&format!("^{pattern}$")).ok()?;
    let entries = std::fs::read_dir(&folder).into_iter().flatten().flatten();
    Some(entries.into_iter().any(|entry| pattern.is_match(&entry.file_name().to_string_lossy())))
}

/// The build folder itself: its ignore files, or none and a lot to send.
fn folder_notes(context: &Path, big: u64) -> Vec<Note> {
    let has = |name: &str| context.join(name).is_file();
    match (has(".containerignore"), has(".dockerignore")) {
        (true, true) => vec![Note {
            rule: "BothIgnoreFiles",
            line: 0,
            why: "The build folder has a .containerignore and a .dockerignore; only .containerignore is read.".into(),
            fix: "Keep one of the two.".into(),
        }],
        (false, false) => {
            let (mut total, mut largest) = (0u64, (0u64, String::new()));
            for entry in std::fs::read_dir(context).into_iter().flatten().flatten() {
                let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
                let size = if meta.is_dir() { paths::dir_size(&entry.path(), COUNTED_FILES) } else { meta.len() };
                total += size;
                if size > largest.0 {
                    largest = (size, entry.file_name().to_string_lossy().into_owned());
                }
            }
            if total < big {
                return Vec::new();
            }
            vec![Note {
                rule: "NoIgnoreFile",
                line: 0,
                why: format!("The build folder holds {} MB and has no ignore file, so all of it is sent to the builder; {} is the largest part.", total >> 20, largest.1),
                fix: "Add a .dockerignore that names what the build doesn't need.".into(),
            }]
        }
        _ => Vec::new(),
    }
}

/// Every rule over `text` and, as far as `place` says, over the folder around it.
pub fn check_in(text: &str, place: &Place) -> Checked {
    let file = read(text);
    let mut notes = place.context.map(|context| folder_notes(context, BIG_FOLDER)).unwrap_or_default();
    if let Some(dockerfile) = place.dockerfile {
        let policy = format!("{}.rego", dockerfile.file_name().unwrap_or_default().to_string_lossy());
        if dockerfile.with_file_name(&policy).is_file() {
            notes.push(Note {
                rule: "BuildPolicy",
                line: 0,
                why: format!("{policy} is a build policy, and Ducky's builder doesn't read it: its rules don't hold for this build."),
                fix: "Check by hand what it asks for.".into(),
            });
        }
    }
    let mut stages: Vec<Stage> = Vec::new();
    // A stage named through an argument may be any of them: then none is called unused.
    let mut unsure = false;
    for step in &file.steps {
        let mut note = |rule: &'static str, why: String, fix: &str| notes.push(Note { rule, line: step.line, why, fix: fix.into() });
        match step.word.as_str() {
            "FROM" => {
                let (_, rest) = flags(&step.rest);
                let words = words(rest);
                let Some(image) = words.first() else { continue };
                let name = match words.as_slice() {
                    [_, word, name, ..] if word.eq_ignore_ascii_case("AS") => name.clone(),
                    _ => String::new(),
                };
                let base = stage_of(&stages, image, false);
                unsure |= image.contains('$') && !image.contains([':', '/', '@']);
                if base.is_none() && !image.eq_ignore_ascii_case("scratch") && latest(image) {
                    note("LatestBase", format!("{image} means its newest version, so the same file can build something else tomorrow."), "Name a version, like alpine:3.20.");
                }
                if name.chars().any(char::is_uppercase) {
                    note("StageNameCasing", format!("The stage name '{name}' has capital letters."), &format!("Write it as '{}'.", name.to_lowercase()));
                }
                stages.push(Stage { name, line: step.line, uses: base.into_iter().collect(), shell: false });
            }
            word @ ("ENV" | "ARG") => {
                let words = words(&step.rest);
                // `ENV NAME value` is the old form: one name, the rest is its value.
                let old = word == "ENV" && words.first().is_some_and(|first| !first.contains('='));
                for name in words.iter().take(if old { 1 } else { usize::MAX }).map(|word| word.split('=').next().unwrap_or_default()) {
                    if secret_name(name) {
                        let ends = if word == "ENV" { "ends up in the image" } else { "can be read in the image's history" };
                        note("SecretsUsedInArgOrEnv", format!("{word} {name} {ends}."), "Use a build secret.");
                    }
                }
            }
            "SHELL" => {
                if let Some(stage) = stages.last_mut() {
                    stage.shell = true;
                }
            }
            word @ ("CMD" | "ENTRYPOINT") => {
                if !step.rest.is_empty() && json_form(&step.rest).is_none() && !stages.last().is_some_and(|stage| stage.shell) {
                    note("JSONArgsRecommended", format!("{word} runs through a shell, which keeps the stop signal from the program."), &format!("Write it as a list: {word} [\"program\", \"argument\"]."));
                }
            }
            "RUN" => {
                for flag in flags(&step.rest).0 {
                    if flag.starts_with("--security") {
                        note("RunSecurity", "RUN --security stops the build here: Ducky's builder doesn't know it.".into(), "Remove the flag.");
                    } else if flag.starts_with("--device") {
                        note("RunDevice", "RUN --device stops the build here: a container can have the GPU, a build can't.".into(), "Do this step when the container runs.");
                    } else if let Some(mount) = flag.strip_prefix("--mount=") {
                        for from in mount.split(',').filter_map(|part| part.strip_prefix("from=")) {
                            take(&mut stages, from, &mut unsure);
                        }
                    }
                }
            }
            word @ ("COPY" | "ADD") => {
                let (flags, rest) = flags(&step.rest);
                if let Some(from) = flags.iter().find_map(|flag| flag.strip_prefix("--from=")) {
                    take(&mut stages, from, &mut unsure);
                    continue;
                }
                let Some(context) = place.context else { continue };
                let words = json_form(rest).unwrap_or_else(|| words(rest));
                for source in words.iter().take(words.len().saturating_sub(1)) {
                    if there(context, source) == Some(false) {
                        note("MissingCopySource", format!("{word} takes '{source}', and it isn't in the build folder."), "Correct the path; it counts from the build folder.");
                    }
                }
            }
            _ => {}
        }
    }
    if !unsure {
        for (index, stage) in unused(&stages, place.targets) {
            let name = if stage.name.is_empty() { format!("number {index}") } else { format!("'{}'", stage.name) };
            notes.push(Note { rule: "UnusedStage", line: stage.line, why: format!("The stage {name} is in no way part of the finished image."), fix: "Remove it, or build it by its name.".into() });
        }
    }
    notes.retain(|note| !file.skip.iter().any(|skip| skip == "all" || skip.eq_ignore_ascii_case(note.rule)));
    notes.sort_by_key(|note| note.line);
    let stops_in_docker = file.error && !notes.is_empty();
    Checked { notes, stops_in_docker }
}

/// The stage being read takes something from `from`; an image of that name is no stage.
fn take(stages: &mut [Stage], from: &str, unsure: &mut bool) {
    *unsure |= from.contains('$');
    let found = stage_of(stages, from.trim_matches(['"', '\'']), true);
    if let (Some(index), Some(stage)) = (found, stages.last_mut()) {
        stage.uses.push(index);
    }
}

fn unused<'a>(stages: &'a [Stage], targets: &[String]) -> Vec<(usize, &'a Stage)> {
    let Some(last) = stages.len().checked_sub(1) else { return Vec::new() };
    let mut next: Vec<usize> = targets.iter().map(|name| if name.is_empty() { last } else { stage_of(stages, name, true).unwrap_or(last) }).collect();
    if next.is_empty() {
        next.push(last);
    }
    let mut used = vec![false; stages.len()];
    while let Some(index) = next.pop() {
        if !std::mem::replace(&mut used[index], true) {
            next.extend(&stages[index].uses);
        }
    }
    stages.iter().enumerate().filter(|(index, _)| !used[*index]).collect()
}

/// What to look at in `dockerfile`, one sentence each with its line; empty = nothing.
#[cfg(test)]
pub fn check(dockerfile: &str) -> Vec<String> {
    let checked = check_in(dockerfile, &Place::default());
    let mut out: Vec<String> = checked.notes.iter().map(Note::text).collect();
    if checked.stops_in_docker {
        out.push(STOPS_IN_DOCKER.into());
    }
    out
}

pub const STOPS_IN_DOCKER: &str = "This file says error=true: Docker would stop here. Ducky only notes it and builds.";

// ---------------------------------------------------------------- the calls

/// The Dockerfile a build of `context` reads when none is named.
pub fn default_dockerfile(context: &Path) -> PathBuf {
    let first = context.join("Containerfile");
    if first.is_file() { first } else { context.join("Dockerfile") }
}

/// `{context, dockerfile?, target?}` of `chat`, checked. Reads files: call it off the async threads.
fn answer(chat: &str, request: &Value) -> Value {
    let invalid = |why: String| refusal("invalid", why, None);
    let sandbox = match paths::sandbox_dir(chat, false) {
        Ok(sandbox) => sandbox,
        Err(why) => return invalid(why),
    };
    // Only what the check needs; the tag is the build's own business.
    let asked = json!({"context": request["context"], "dockerfile": request["dockerfile"], "tag": "check"});
    let req = match builds::parse(&asked, &sandbox, chat) {
        Ok(req) => req,
        Err(why) => return invalid(why),
    };
    let dockerfile = req.dockerfile.clone().unwrap_or_else(|| default_dockerfile(&req.context));
    if !paths::is_sandbox_path(&dockerfile, chat) {
        return invalid(format!("'{}' leads out of this chat's sandbox.", dockerfile.display()));
    }
    let text = match std::fs::read_to_string(&dockerfile) {
        Ok(text) => text,
        Err(why) => return refusal("not_found", format!("Can't read '{}': {why}", dockerfile.display()), Some("Name the Dockerfile, or pick the folder that holds it.")),
    };
    let targets: Vec<String> = request["target"].as_str().filter(|target| !target.is_empty()).map(String::from).into_iter().collect();
    let checked = check_in(&text, &Place { context: Some(&req.context), dockerfile: Some(&dockerfile), targets: &targets });
    json!({
        "ok": true,
        "dockerfile": dockerfile.strip_prefix(&sandbox).unwrap_or(&dockerfile).to_string_lossy().replace('\\', "/"),
        "notes": checked.notes.iter().map(Note::json).collect::<Vec<_>>(),
        "stops_in_docker": checked.stops_in_docker,
        "stops_note": checked.stops_in_docker.then_some(STOPS_IN_DOCKER),
    })
}

async fn answered(chat: String, request: Value) -> Value {
    if let Some(later) = platform_notice::later_here("build_checks") {
        return later;
    }
    tokio::task::spawn_blocking(move || answer(&chat, &request)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// The call's `request` and the chat it is for (`chat_id`, else `conv_id`, in either place).
pub(super) fn request_of(args: &Fields) -> (String, Value) {
    let request = args.get("request").cloned().unwrap_or_default();
    let chat = ["chat_id", "conv_id"].iter().flat_map(|key| [request.get(*key), args.get(*key)]).flatten().filter_map(Value::as_str).map(str::trim).find(|chat| !chat.is_empty());
    (chat.unwrap_or_default().to_string(), request)
}

/// `sandbox_build_check(request)`; `request`: `{context, dockerfile?, target?, chat_id}`.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    let (chat, request) = request_of(&args);
    answered(chat, request).await
}

/// An agent's call; `who` says which chat asks. A read of its own sandbox: no card.
pub async fn agent(args: Value, who: Value) -> Value {
    match agent_reads::caller(&who) {
        Some(me) => answered(me.chat, args).await,
        None => agent_reads::failed(agent_reads::NO_CHAT, "no_chat"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ducky-build-checks-{}", crate::api::uuid4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn put(&self, name: &str, text: &str) -> PathBuf {
            let file = self.0.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, text).unwrap();
            file
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// (rule, line) of every note on the text alone.
    fn rules(text: &str) -> Vec<(&'static str, usize)> {
        check_in(text, &Place::default()).notes.iter().map(|note| (note.rule, note.line)).collect()
    }

    fn in_folder(text: &str, dir: &Dir) -> Vec<(&'static str, usize)> {
        check_in(text, &Place { context: Some(&dir.0), ..Place::default() }).notes.iter().map(|note| (note.rule, note.line)).collect()
    }

    #[test]
    fn a_key_in_env_or_arg_is_named_without_its_value() {
        let bad = "FROM alpine:3.20\nARG NPM_TOKEN\nRUN true\n\nENV API_KEY=hunter2 MODE=x\nENV DB_PASSWORD hunter2\n";
        assert_eq!(rules(bad), [("SecretsUsedInArgOrEnv", 2), ("SecretsUsedInArgOrEnv", 5), ("SecretsUsedInArgOrEnv", 6)]);
        let said = check(bad);
        assert_eq!(said[1], "line 5: ENV API_KEY ends up in the image. Use a build secret.");
        assert!(!said.join(" ").contains("hunter2"));
        assert_eq!(rules("FROM alpine:3.20\nARG VERSION=1\nENV PUBLIC_KEY=x NOTE=\"a TOKEN=b\"\nENV MODE API_KEY=x\n"), []);
    }

    #[test]
    fn a_base_without_a_version_is_named() {
        assert_eq!(rules("FROM alpine\n"), [("LatestBase", 1)]);
        assert_eq!(rules("FROM localhost:5000/app:latest\n"), [("LatestBase", 1)]);
        for good in ["FROM alpine:3.20\n", "FROM alpine@sha256:0011\n", "FROM scratch\n", "ARG V=1\nFROM node:${V}\n", "FROM --platform=linux/amd64 alpine:3.20 AS a\nFROM a\n"] {
            assert_eq!(rules(good), [], "{good}");
        }
    }

    #[test]
    fn an_unused_stage_is_named() {
        let bad = "FROM node:22 AS web\nFROM golang:1.23 AS old\nCOPY --from=web /a /a\nFROM alpine:3.20\nRUN true\n";
        // `web` is used by `old` only, which nothing uses.
        assert_eq!(rules(bad), [("UnusedStage", 1), ("UnusedStage", 2)]);
        let target = ["old".to_string()];
        let asked = check_in(bad, &Place { targets: &target, ..Place::default() });
        assert_eq!(asked.notes.iter().map(|note| note.line).collect::<Vec<_>>(), [4]);
        for good in [
            "FROM node:22 AS web\nFROM alpine:3.20\nCOPY --from=web /a /a\n",
            "FROM node:22\nFROM alpine:3.20\nCOPY --from=0 /a /a\n",
            "FROM node:22 AS web\nFROM alpine:3.20\nRUN --mount=type=bind,from=web,target=/w true\n",
            "ARG KIND=web\nFROM node:22 AS web\nFROM ${KIND}\n",
        ] {
            assert_eq!(rules(good), [], "{good}");
        }
    }

    #[test]
    fn a_stage_name_with_capitals_is_named() {
        assert_eq!(rules("FROM alpine:3.20 AS Web\n"), [("StageNameCasing", 1)]);
        assert_eq!(rules("FROM alpine:3.20 AS web\n"), []);
    }

    #[test]
    fn a_command_in_shell_form_is_named() {
        assert_eq!(rules("FROM alpine:3.20\nENTRYPOINT run me\nCMD node server.js\n"), [("JSONArgsRecommended", 2), ("JSONArgsRecommended", 3)]);
        assert_eq!(rules("FROM alpine:3.20\nHEALTHCHECK CMD true\nCMD [\"node\", \\\n  \"server.js\"]\n"), []);
        assert_eq!(rules("FROM alpine:3.20\nSHELL [\"/bin/bash\", \"-c\"]\nCMD node server.js\n"), [], "a shell chosen on purpose");
    }

    #[test]
    fn a_missing_copy_source_is_named() {
        let dir = Dir::new();
        dir.put("package.json", "{}");
        dir.put("src/main.js", "");
        let bad = "FROM alpine:3.20\nCOPY package.json lock.json /app/\nADD [\"nothing here\", \"/x\"]\nCOPY src/*.ts /app/\n";
        assert_eq!(in_folder(bad, &dir), [("MissingCopySource", 2), ("MissingCopySource", 3), ("MissingCopySource", 4)]);
        let good = "FROM alpine:3.20 AS a\nFROM alpine:3.20\nCOPY --chown=1:1 ./package.json /src ../src/*.js /app/\nCOPY --from=a /gone /x\nADD https://example.com/x.tgz /x\nCOPY $WHAT /y\nCOPY . .\n";
        assert_eq!(in_folder(good, &dir), []);
        assert_eq!(rules(bad), [], "without a folder nothing is guessed");
    }

    #[test]
    fn a_big_folder_without_an_ignore_file_is_named() {
        let dir = Dir::new();
        dir.put("node_modules/big.js", &"x".repeat(3 << 20));
        let notes = folder_notes(&dir.0, 2 << 20);
        assert_eq!((notes.len(), notes[0].rule), (1, "NoIgnoreFile"));
        assert!(notes[0].text().starts_with("The build folder holds 3 MB") && notes[0].why.contains("node_modules"), "{}", notes[0].text());
        assert_eq!(folder_notes(&dir.0, BIG_FOLDER), [], "a small folder needs none");
        dir.put(".containerignore", "node_modules\n");
        assert_eq!(folder_notes(&dir.0, 2 << 20), [], ".containerignore counts too");
    }

    #[test]
    fn both_ignore_files_are_named() {
        let dir = Dir::new();
        dir.put(".dockerignore", "a\n");
        assert_eq!(in_folder("FROM alpine:3.20\n", &dir), []);
        dir.put(".containerignore", "b\n");
        assert_eq!(in_folder("FROM alpine:3.20\n", &dir), [("BothIgnoreFiles", 0)]);
        assert!(folder_notes(&dir.0, BIG_FOLDER)[0].why.contains("only .containerignore is read"));
    }

    #[test]
    fn a_policy_file_is_named() {
        let dir = Dir::new();
        let file = dir.put("Dockerfile", "FROM alpine:3.20\n");
        let place = Place { dockerfile: Some(&file), ..Place::default() };
        assert_eq!(check_in("FROM alpine:3.20\n", &place).notes, []);
        dir.put("Dockerfile.rego", "package docker\n");
        let notes = check_in("FROM alpine:3.20\n", &place).notes;
        assert_eq!(notes[0].rule, "BuildPolicy");
        assert!(notes[0].why.contains("Dockerfile.rego"));
    }

    #[test]
    fn run_flags_that_stop_the_build_are_named() {
        let bad = "FROM alpine:3.20\nRUN --security=insecure true\nRUN --network=none --device=nvidia.com/gpu=all true\n";
        assert_eq!(rules(bad), [("RunSecurity", 2), ("RunDevice", 3)]);
        assert_eq!(rules("FROM alpine:3.20\nRUN --mount=type=cache,target=/c tool --device=x --security\n"), []);
    }

    #[test]
    fn a_skipped_rule_is_quiet() {
        let body = "FROM alpine\nCMD run me\n";
        assert_eq!(rules(body).len(), 2);
        assert_eq!(rules(&format!("# syntax=docker/dockerfile:1\n# check=skip=JSONArgsRecommended,Other\n{body}")), [("LatestBase", 3)]);
        assert_eq!(rules(&format!("# check=skip=all\n{body}")), []);
        assert_eq!(rules(&format!("# a comment first\n# check=skip=all\n{body}")).len(), 2, "a directive after a comment is a comment");
        let strict = format!("# check=skip=LatestBase;error=true\n{body}");
        assert!(check_in(&strict, &Place::default()).stops_in_docker);
        assert_eq!(check(&strict).last().map(String::as_str), Some(STOPS_IN_DOCKER));
        assert!(!check_in("# check=error=true\nFROM alpine:3.20\n", &Place::default()).stops_in_docker);
    }

    #[test]
    fn lines_count_over_continued_lines_and_heredocs() {
        let text = "FROM alpine:3.20\nRUN a \\\n  # why\n\n  && b\nRUN <<EOF\nCMD not one\nENV API_KEY=x\nEOF\nRUN cat <<< word\nCMD run me\n";
        assert_eq!(rules(text), [("JSONArgsRecommended", 11)]);
        assert_eq!(rules("# escape=`\nFROM alpine:3.20\nRUN a `\n  b\nCMD run me\n"), [("JSONArgsRecommended", 5)]);
        assert_eq!(rules(""), []);
    }

    #[tokio::test]
    async fn a_folder_outside_the_sandbox_is_refused() {
        let chat = format!("b2e65e88-check-{}", crate::api::uuid4());
        let out = agent(json!({"context": std::env::temp_dir().to_string_lossy()}), json!({"conv_id": chat})).await;
        if platform_notice::on_this_pc::refused("build_checks", &out) {
            return;
        }
        assert_eq!((out["ok"].clone(), out["code"].clone()), (json!(false), json!("invalid")));
        assert_eq!(agent(json!({"context": "work"}), json!({})).await["code"], "no_chat");
    }
}
