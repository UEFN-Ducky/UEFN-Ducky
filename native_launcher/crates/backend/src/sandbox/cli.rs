//! The command line for sandboxes: `ducky sandbox list | run | logs | stop | open | prune |
//! vm | diagnose`.
//!
//! [`main`] is the program a terminal starts. It reads the words, asks the running Ducky over
//! its local address (`engine_door::local`: this user only, never a program inside a sandbox)
//! and prints the answer: results on standard output, everything else on the error output.
//! Ducky's side ([`answer`]) uses the tab's own calls, so the same checks hold.
//!
//! Exit codes: the program's own for `run`, [`NOT_STARTED`] when it could not be started, 127
//! when it isn't there (the shell's own answer); else 0, 1 for a failure and
//! `cli::EXIT_USAGE` for words that make no sense. A question needs a real terminal: `y` from
//! a pipe is no yes, `--force` is.

use std::future::Future;
use std::io::{IsTerminal, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::engine_door::local;
use super::panel;
use crate::api::Api;

const NAME: &str = "ducky-cli";
/// Docker's code for "the program was not started".
pub const NOT_STARTED: i32 = 125;
const FAILED: i32 = 1;
const USAGE: i32 = crate::cli::EXIT_USAGE as i32;
const MAX_LINE: u64 = 32 * 1024 * 1024;

const HELP: &str = "usage: ducky sandbox <command> [--json] [--quiet]

  list                                 every sandbox, app and container
  run <sandbox> [--image <image>] [--timeout <seconds>] -- <program> [args…]
  logs <sandbox>/<name> [--lines <n>]
  stop <sandbox>/<name>
  open <sandbox>                       show its folder
  prune [--dry-run] [--force]          remove unused images and caches
  vm status | start | stop [--force]
  diagnose <file> [--force]            write the diagnostics file; it is never sent

--quiet prints names only. A question needs a terminal; --force answers it.";

// ---------------------------------------------------------------- the words

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Form {
    #[default]
    Text,
    Json,
    Quiet,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Command {
    List,
    Run { sandbox: String, image: String, timeout_s: u64, program: Vec<String> },
    Logs { name: String, lines: u64 },
    Stop { name: String },
    Open { sandbox: String },
    Prune { dry_run: bool },
    Vm { action: String },
    Diagnose { file: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Call {
    command: Command,
    form: Form,
    force: bool,
}

/// The words after `sandbox`. Err: what is wrong with them.
fn parse(args: &[String]) -> Result<Call, String> {
    let split = args.iter().position(|a| a == "--");
    let (ours, program) = split.map_or((args, &[][..]), |at| (&args[..at], &args[at + 1..]));
    let (mut names, mut form, mut force, mut dry_run) = (Vec::new(), Form::Text, false, false);
    let (mut image, mut timeout_s, mut lines) = (None, None, None);
    let mut words = ours.iter();
    while let Some(word) = words.next() {
        let mut value = || words.next().filter(|v| !v.starts_with("--")).cloned().ok_or(format!("{word} needs a value"));
        let number = |text: String| text.parse::<u64>().ok().filter(|n| *n > 0).ok_or(format!("not a number: {text}"));
        match word.as_str() {
            "--json" => form = Form::Json,
            "--quiet" | "-q" => form = Form::Quiet,
            "--force" | "-f" => force = true,
            "--dry-run" => dry_run = true,
            "--image" => image = Some(value()?),
            "--timeout" => timeout_s = Some(number(value()?)?),
            "--lines" => lines = Some(number(value()?)?),
            flag if flag.starts_with('-') => return Err(format!("unknown option {flag}")),
            name => names.push(name.to_string()),
        }
    }
    let words: Vec<&str> = names.iter().map(String::as_str).collect();
    let command = match words.as_slice() {
        ["list" | "ls"] => Command::List,
        ["run", sandbox] if !program.is_empty() => Command::Run { sandbox: sandbox.to_string(), image: image.take().unwrap_or_default(), timeout_s: timeout_s.take().unwrap_or(3600), program: program.to_vec() },
        ["run", ..] => return Err("run needs a sandbox and, after --, a program".into()),
        ["logs", name] => Command::Logs { name: name.to_string(), lines: lines.take().unwrap_or(500) },
        ["stop", name] => Command::Stop { name: name.to_string() },
        ["open", sandbox] => Command::Open { sandbox: sandbox.to_string() },
        ["prune"] => Command::Prune { dry_run },
        ["vm", action @ ("status" | "start" | "stop")] => Command::Vm { action: action.to_string() },
        ["diagnose", file] => Command::Diagnose { file: file.to_string() },
        [] => return Err("no command given".into()),
        other => return Err(format!("not a command: {}", other.join(" "))),
    };
    let is_run = matches!(command, Command::Run { .. });
    // An option of another command is a mistake to hear about, not one to drop.
    if (!is_run && (split.is_some() || image.is_some() || timeout_s.is_some())) || lines.is_some() || (dry_run && command != (Command::Prune { dry_run: true })) {
        return Err("an option that this command doesn't take".into());
    }
    Ok(Call { command, form, force })
}

// ---------------------------------------------------------------- Ducky's side

/// What the command prints and ends with. `ask`: a question first; the same words come again
/// with `yes` holding `token`, which names what was asked about.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Reply {
    exit: i32,
    out: String,
    err: String,
    ask: Option<(String, String)>,
}

impl Reply {
    fn done(out: String) -> Self {
        Reply { out, ..Reply::default() }
    }
    fn failed(exit: i32, err: impl Into<String>) -> Self {
        Reply { exit, err: err.into(), ..Reply::default() }
    }
}

type Answer<'a> = Pin<Box<dyn Future<Output = Value> + Send + 'a>>;

/// The calls behind a command: the tab's methods, and the sandbox's own (`run`, `stop`).
trait Ducky: Send + Sync {
    fn panel(&self, name: &'static str, args: Value) -> Answer<'_>;
    fn sandbox(&self, name: &'static str, args: Value) -> Answer<'_>;
    /// Every part of the diagnostics written to `file` (`events::save_to`): no window opens.
    fn diagnostics<'a>(&'a self, file: &'a str, replace: bool) -> Answer<'a>;
}

struct Live(Arc<Api>);

impl Ducky for Live {
    fn panel(&self, name: &'static str, args: Value) -> Answer<'_> {
        let args = args.as_object().cloned().unwrap_or_default();
        Box::pin(async move {
            // The person at this PC asks: the listener let nobody else in.
            if name == "sandbox_open_folder" {
                return super::sandbox_open_folder(self.0.clone(), args).await.unwrap_or_else(|e| json!({"ok": false, "error": e}));
            }
            panel::call(self.0.clone(), name, args, panel::Caller::Local).await
        })
    }
    fn sandbox(&self, name: &'static str, args: Value) -> Answer<'_> {
        let args = args.as_object().cloned().unwrap_or_default();
        Box::pin(async move { super::call(&self.0, name, &args).await })
    }
    fn diagnostics<'a>(&'a self, file: &'a str, replace: bool) -> Answer<'a> {
        Box::pin(super::events::save_to(&self.0, file, &[], replace))
    }
}

/// One row as the command line shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Row {
    id: String,
    chat: String,
    title: String,
    name: String,
    service: String,
    kind: String,
    state: String,
    /// An app's process; 0 for everything else.
    pid: u64,
}

impl Row {
    /// `shop` for a sandbox, `shop/api` for what runs in it.
    fn shown(&self) -> String {
        let sandbox = if self.title.is_empty() { &self.chat } else { &self.title };
        let name = if self.service.is_empty() { &self.name } else { &self.service };
        if self.kind == "sandbox" { sandbox.clone() } else { format!("{sandbox}/{name}") }
    }
    fn json(&self) -> Value {
        json!({"id": self.id, "sandbox": self.chat, "title": self.title, "name": self.name, "service": self.service, "kind": self.kind, "state": self.state})
    }
    fn is_chat(&self, text: &str) -> bool {
        self.chat == text || (!self.title.is_empty() && (self.title.eq_ignore_ascii_case(text) || slug(&self.title) == slug(text)))
    }
    fn is_name(&self, text: &str) -> bool {
        self.name == text || (!self.service.is_empty() && self.service == text)
    }
}

fn slug(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-").to_lowercase()
}

fn why(answer: &Value) -> String {
    let error = answer["error"].as_str().unwrap_or("Ducky gave no reason.");
    answer["fix"].as_str().map_or_else(|| error.to_string(), |fix| format!("{error} {fix}"))
}

/// Every row, page after page, with the engine's word and the list's generation.
async fn rows(ducky: &dyn Ducky) -> Result<(Vec<Row>, String, u64), String> {
    let (mut out, mut cursor) = (Vec::new(), String::new());
    loop {
        let page = ducky.panel("sandbox_rows", json!({"cursor": cursor, "limit": 100, "kind": ""})).await;
        if page["ok"] != true {
            return Err(why(&page));
        }
        for item in page["items"].as_array().into_iter().flatten() {
            let text = |key: &str| item[key].as_str().unwrap_or_default().to_string();
            let detail: Value = serde_json::from_str(&text("detail")).unwrap_or_default();
            let service = ["service", "given"].iter().find_map(|k| detail[*k].as_str().filter(|s| !s.is_empty())).unwrap_or_default().to_string();
            out.push(Row { id: text("id"), chat: text("conv_id"), title: text("chat_title"), name: text("name"), service, kind: text("kind"), state: text("state"), pid: detail["pid"].as_u64().unwrap_or(0) });
        }
        match page["next_cursor"].as_str().filter(|next| !next.is_empty() && *next != cursor) {
            Some(next) => cursor = next.to_string(),
            None => return Ok((out, page["engine"].as_str().unwrap_or_default().to_string(), page["generation"].as_u64().unwrap_or(0))),
        }
    }
}

/// The one row that is meant; two that fit are named, never guessed between.
fn one<'a>(fits: Vec<&'a Row>, asked: &str) -> Result<&'a Row, String> {
    match fits.as_slice() {
        [row] => Ok(row),
        [] => Err(format!("Nothing is named '{asked}'. 'ducky sandbox list' shows what there is.")),
        many => Err(format!("'{asked}' fits several: {}. Use its id.", many.iter().map(|r| format!("{} ({})", r.shown(), r.id)).collect::<Vec<_>>().join(", "))),
    }
}

/// `<sandbox>/<name>`, a name that is there once, or a row's id.
fn find<'a>(rows: &'a [Row], asked: &str) -> Result<&'a Row, String> {
    if let Some(row) = rows.iter().find(|r| r.id == asked) {
        return Ok(row);
    }
    let inside = rows.iter().filter(|r| r.kind != "sandbox");
    let fits = match asked.rsplit_once('/') {
        Some((chat, name)) => inside.filter(|r| r.is_chat(chat) && r.is_name(name)).collect(),
        None => inside.filter(|r| r.is_name(asked)).collect(),
    };
    one(fits, asked)
}

fn find_sandbox<'a>(rows: &'a [Row], asked: &str) -> Result<&'a Row, String> {
    one(rows.iter().filter(|r| r.kind == "sandbox" && (r.id == asked || r.is_chat(asked))).collect(), asked)
}

fn lines(list: impl IntoIterator<Item = String>) -> String {
    list.into_iter().map(|line| line + "\n").collect()
}

/// Columns as wide as their longest cell.
fn table(rows: &[[String; 4]]) -> String {
    let wide: Vec<usize> = (0..4).map(|c| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0)).collect();
    lines(rows.iter().map(|r| r.iter().zip(&wide).map(|(cell, w)| format!("{cell:<w$}", w = *w)).collect::<Vec<_>>().join("  ").trim_end().to_string()))
}

fn quoted(word: &str) -> String {
    let plain = !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "_-./:=@%+,".contains(c));
    if plain { word.into() } else { format!("'{}'", word.replace('\'', r"'\''")) }
}

/// A `run`'s answer: the program's output and its own code, or why it never ran.
fn ran(answer: &Value, form: Form) -> Reply {
    let text = ["output", "output_tail"].iter().find_map(|k| answer[*k].as_str()).unwrap_or_default();
    let error = answer["error"].as_str().unwrap_or_default();
    // No code: it was never started, or Ducky ended it.
    let exit = answer["exit_code"].as_i64().and_then(|code| i32::try_from(code).ok()).unwrap_or(if answer["ok"] == true { 0 } else { NOT_STARTED });
    let out = match form {
        Form::Json => json!({"exit_code": exit, "output": text, "error": error}).to_string() + "\n",
        _ if text.is_empty() || text.ends_with('\n') => text.to_string(),
        _ => format!("{text}\n"),
    };
    Reply { exit, out, err: error.to_string(), ask: None }
}

/// Follow a started job to its end.
async fn finish(ducky: &dyn Ducky, started: Value, wait: Duration) -> Result<(), String> {
    if started["ok"] != true {
        return Err(why(&started));
    }
    let Some(id) = started["job"]["id"].as_str().map(String::from) else { return Ok(()) };
    let until = tokio::time::Instant::now() + Duration::from_secs(180);
    let mut job = started["job"].clone();
    loop {
        match job["state"].as_str().unwrap_or_default() {
            "queued" | "running" if tokio::time::Instant::now() < until => tokio::time::sleep(wait).await,
            "queued" | "running" => return Err("It is still being stopped; the Sandbox tab shows when it is done.".into()),
            "failed" | "cancelled" => return Err(job["error"].as_str().unwrap_or("It did not stop.").into()),
            _ => return Ok(()),
        }
        let now = ducky.panel("sandbox_job", json!({"job_id": id})).await;
        if now["ok"] != true {
            return Err(why(&now));
        }
        job = now["job"].clone();
    }
}

/// One command against the running Ducky. `yes`: the token of the question that was answered yes.
async fn answer(ducky: &dyn Ducky, call: &Call, yes: Option<&str>) -> Reply {
    act(ducky, call, yes).await.unwrap_or_else(|error| Reply::failed(if matches!(call.command, Command::Run { .. }) { NOT_STARTED } else { FAILED }, error))
}

/// Was exactly this answered with yes? Else the question.
fn agreed(call: &Call, yes: Option<&str>, question: String, token: String) -> Option<Reply> {
    (!call.force && yes != Some(token.as_str())).then(|| Reply { ask: Some((question, token)), ..Reply::default() })
}

async fn act(ducky: &dyn Ducky, call: &Call, yes: Option<&str>) -> Result<Reply, String> {
    let form = call.form;
    let said = |text: String, value: Value| match form {
        Form::Json => format!("{value}\n"),
        Form::Quiet => String::new(),
        Form::Text => format!("{text}\n"),
    };
    Ok(match &call.command {
        Command::List => {
            let (rows, ..) = rows(ducky).await?;
            Reply::done(match form {
                Form::Json => format!("{}\n", Value::Array(rows.iter().map(Row::json).collect())),
                Form::Quiet => lines(rows.iter().map(Row::shown)),
                Form::Text => {
                    let head = ["NAME", "KIND", "STATE", "ID"].map(String::from);
                    table(&std::iter::once(head).chain(rows.iter().map(|r| [r.shown(), r.kind.clone(), r.state.clone(), r.id.clone()])).collect::<Vec<_>>())
                }
            })
        }
        Command::Run { sandbox, image, timeout_s, program } => {
            let (rows, ..) = rows(ducky).await?;
            let chat = find_sandbox(&rows, sandbox)?.chat.clone();
            let command = program.iter().map(|w| quoted(w)).collect::<Vec<_>>().join(" ");
            ran(&ducky.sandbox("run", json!({"conv_id": chat, "command": command, "shell": "bash", "image": image, "timeout_s": timeout_s})).await, form)
        }
        Command::Logs { name, lines: most } => {
            let (rows, ..) = rows(ducky).await?;
            let row = find(&rows, name)?;
            let got = ducky.panel("sandbox_logs", json!({"row_id": row.id, "cursor": "", "limit": most})).await;
            if got["ok"] != true {
                return Err(why(&got));
            }
            let items = got["items"].as_array().cloned().unwrap_or_default();
            Reply::done(match form {
                Form::Json => format!("{}\n", Value::Array(items.iter().map(|l| json!({"at": l["at"], "stream": l["stream"], "text": l["text"]})).collect())),
                _ => lines(items.iter().map(|l| l["text"].as_str().unwrap_or_default().to_string())),
            })
        }
        Command::Stop { name } => {
            let (rows, _, generation) = rows(ducky).await?;
            let row = find(&rows, name)?;
            if row.kind == "app" {
                // A stop without a process ends every program of the sandbox.
                if row.pid == 0 {
                    return Err(format!("{} names no process; stop it in the Sandbox tab.", row.shown()));
                }
                let done = ducky.sandbox("stop", json!({"conv_id": row.chat, "pid": row.pid})).await;
                if done["ok"] != true {
                    return Err(why(&done));
                }
            } else {
                let started = ducky.panel("sandbox_action", json!({"row_id": row.id, "action": "stop", "generation": generation})).await;
                finish(ducky, started, Duration::from_millis(500)).await?;
            }
            Reply::done(said(format!("Stopped {}", row.shown()), json!({"stopped": row.id})))
        }
        Command::Open { sandbox } => {
            let (rows, ..) = rows(ducky).await?;
            let chat = find_sandbox(&rows, sandbox)?.chat.clone();
            let opened = ducky.panel("sandbox_open_folder", json!({"conv_id": chat})).await;
            if opened["ok"] != true {
                return Err(why(&opened));
            }
            let path = opened["path"].as_str().unwrap_or_default().to_string();
            Reply::done(if form == Form::Json { format!("{}\n", json!({"path": path})) } else { format!("{path}\n") })
        }
        Command::Prune { dry_run } => {
            let found = ducky.panel("sandbox_storage_preview", json!({})).await;
            if found["ok"] != true {
                return Err(why(&found));
            }
            let preview = &found["preview"];
            let items: Vec<&Value> = preview["items"].as_array().into_iter().flatten().filter(|i| i["protected"].is_null()).collect();
            let label = |i: &Value| i["label"].as_str().unwrap_or_default().to_string();
            if *dry_run || items.is_empty() {
                return Ok(Reply::done(match form {
                    Form::Json => format!("{}\n", Value::Array(items.iter().map(|i| json!({"id": i["id"], "kind": i["kind"], "name": i["label"], "size_mb": i["size_mb"]})).collect())),
                    Form::Quiet => lines(items.iter().map(|i| label(i))),
                    Form::Text if items.is_empty() => "Nothing to remove.\n".into(),
                    Form::Text => lines(items.iter().map(|i| format!("{} ({}, {} MB)", label(i), i["kind"].as_str().unwrap_or_default(), i["size_mb"].as_u64().unwrap_or(0)))),
                }));
            }
            let ids: Vec<&str> = items.iter().filter_map(|i| i["id"].as_str()).collect();
            let question = format!("{}Remove these {}?", lines(items.iter().map(|i| format!("  {}", label(i)))), items.len());
            if let Some(ask) = agreed(call, yes, question, ids.join("\n")) {
                return Ok(ask);
            }
            let done = ducky.panel("sandbox_storage_apply", json!({"preview_id": preview["preview_id"], "ids": ids})).await;
            if done["ok"] != true {
                return Err(why(&done));
            }
            let outcomes = done["result"]["outcomes"].as_array().cloned().unwrap_or_default();
            let removed = outcomes.iter().filter(|o| o["state"] == "removed").count();
            let left: Vec<String> = outcomes.iter().filter(|o| o["state"] != "removed").map(|o| format!("Not removed: {} ({})", o["id"].as_str().unwrap_or_default(), o["error"].as_str().unwrap_or("changed since"))).collect();
            Reply { exit: if left.is_empty() { 0 } else { FAILED }, out: said(format!("Removed {removed}"), json!({"removed": removed, "left": left.len()})), err: left.join("\n"), ask: None }
        }
        Command::Vm { action } if action == "status" => {
            let (rows, engine, _) = rows(ducky).await?;
            let running = running(&rows).len();
            Reply::done(if form == Form::Quiet { format!("{engine}\n") } else { said(format!("{engine}, {running} running"), json!({"state": engine, "running": running})) })
        }
        Command::Vm { action } => {
            let stops = action == "stop";
            if stops {
                let (rows, ..) = rows(ducky).await?;
                let busy = running(&rows);
                let question = format!("Still running:\n{}Stop the sandbox VM and all of these?", lines(busy.iter().map(|r| format!("  {}", r.shown()))));
                let token = busy.iter().map(|r| r.id.as_str()).collect::<Vec<_>>().join("\n");
                if !busy.is_empty() {
                    if let Some(ask) = agreed(call, yes, question, token) {
                        return Ok(ask);
                    }
                }
            }
            let done = ducky.panel(if stops { "sandbox_vm_stop" } else { "sandbox_vm_start" }, json!({})).await;
            if done["ok"] != true {
                return Err(why(&done));
            }
            Reply::done(said(if stops { "The sandbox VM is stopped." } else { "The sandbox VM is started." }.into(), json!({"ok": true})))
        }
        Command::Diagnose { file } => {
            let there = tokio::fs::metadata(file).await.is_ok_and(|m| m.is_file());
            if there {
                if let Some(ask) = agreed(call, yes, format!("{file} is already there. Write over it?"), file.clone()) {
                    return Ok(ask);
                }
            }
            // `there` only after a yes: a file made since the look is refused, not replaced.
            let saved = ducky.diagnostics(file, there).await;
            if saved["ok"] != true {
                return Err(why(&saved));
            }
            let path = saved["path"].as_str().unwrap_or(file).to_string();
            Reply::done(if form == Form::Json { format!("{}\n", json!({"path": path})) } else { format!("{path}\n") })
        }
    })
}

/// What stops with the VM: its containers and clusters. Apps on the PC's own walls go on.
fn running(rows: &[Row]) -> Vec<&Row> {
    rows.iter().filter(|r| r.state == "running" && !matches!(r.kind.as_str(), "sandbox" | "app" | "image" | "volume")).collect()
}

// ---------------------------------------------------------------- the connection

static OPEN: Mutex<Option<local::Serving>> = Mutex::new(None);

/// At Ducky's start: answer this user's terminals.
pub fn listen(api: &Arc<Api>) {
    let api = api.clone();
    let mut open = OPEN.lock().unwrap_or_else(|p| p.into_inner());
    if !open.as_ref().is_some_and(local::Serving::alive) {
        // Taken by another Ducky: that one answers.
        *open = local::serve(NAME, move |stream| serve_one(Live(api.clone()), stream)).ok();
    }
}

/// One command: a line `{args, yes}` in, a line with the [`Reply`] out.
async fn serve_one(ducky: Live, stream: local::Stream) {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(10), (&mut stream).take(1024 * 1024).read_line(&mut line)).await;
    if !matches!(read, Ok(Ok(n)) if n > 0) {
        return;
    }
    let reply = reply_to(&ducky, &line).await;
    let ask = reply.ask.as_ref().map(|(question, token)| json!({"question": question, "token": token}));
    let line = json!({"exit": reply.exit, "out": reply.out, "err": reply.err, "ask": ask}).to_string() + "\n";
    let _ = stream.write_all(line.as_bytes()).await;
    let _ = stream.flush().await;
}

async fn reply_to(ducky: &dyn Ducky, line: &str) -> Reply {
    let asked: Value = serde_json::from_str(line).unwrap_or_default();
    let args: Vec<String> = asked["args"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
    match parse(&args) {
        Ok(call) => answer(ducky, &call, asked["yes"].as_str()).await,
        Err(error) => Reply::failed(USAGE, error),
    }
}

async fn send(args: &[String], yes: Option<&str>) -> Result<Reply, String> {
    let stream = local::connect(NAME).await.map_err(|e| format!("Ducky isn't running, or this terminal may not reach it ({e})."))?;
    let lost = |e: std::io::Error| format!("Ducky closed the connection ({e}).");
    let mut stream = BufReader::new(stream);
    stream.write_all((json!({"args": args, "yes": yes}).to_string() + "\n").as_bytes()).await.map_err(lost)?;
    stream.flush().await.map_err(lost)?;
    let mut line = String::new();
    stream.take(MAX_LINE).read_line(&mut line).await.map_err(lost)?;
    let got: Value = serde_json::from_str(&line).map_err(|_| "Ducky closed the connection without an answer.".to_string())?;
    let text = |key: &str| got[key].as_str().unwrap_or_default().to_string();
    let ask = got["ask"].as_object().map(|a| (a["question"].as_str().unwrap_or_default().to_string(), a["token"].as_str().unwrap_or_default().to_string()));
    Ok(Reply { exit: got["exit"].as_i64().and_then(|e| i32::try_from(e).ok()).unwrap_or(FAILED), out: text("out"), err: text("err"), ask })
}

/// The person's yes: only typed into a real terminal.
fn confirmed(terminal: bool, question: &str, read: impl FnOnce() -> String) -> Result<(), String> {
    if !terminal {
        return Err(format!("{question}\nA question needs a terminal; --force answers it. Nothing was done."));
    }
    eprint!("{question} [y/N] ");
    let _ = std::io::stderr().flush();
    if matches!(read().trim().to_ascii_lowercase().as_str(), "y" | "yes") { Ok(()) } else { Err("Nothing was done.".into()) }
}

fn typed() -> String {
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    line
}

/// A file named from the terminal's folder, as Ducky (which has another) must read it.
fn own_file(args: &mut [String], call: &Call) -> Result<(), String> {
    let Command::Diagnose { file } = &call.command else { return Ok(()) };
    let full = std::path::absolute(file).map_err(|e| format!("{file}: {e}"))?;
    // From the end: the command word itself may read the same.
    if let Some(word) = args.iter_mut().rev().find(|a| a.as_str() == file.as_str()) {
        *word = full.to_string_lossy().into_owned();
    }
    Ok(())
}

/// `ducky sandbox <args>`: the whole program; its return is the exit code.
#[allow(clippy::disallowed_methods)] // a program of its own: it waits for the terminal and for Ducky
pub fn main(args: &[String]) -> i32 {
    if args.is_empty() || args.iter().take_while(|a| *a != "--").any(|a| matches!(a.as_str(), "--help" | "-h" | "help")) {
        println!("{HELP}");
        return if args.is_empty() { USAGE } else { 0 };
    }
    let mut args = args.to_vec();
    let call = match parse(&args) {
        Ok(call) => call,
        Err(error) => {
            eprintln!("ducky: {error}\n\n{HELP}");
            return USAGE;
        }
    };
    let not_reached = if matches!(call.command, Command::Run { .. }) { NOT_STARTED } else { FAILED };
    let fail = |error: String, code: i32| {
        eprintln!("ducky: {error}");
        code
    };
    if let Err(error) = own_file(&mut args, &call) {
        return fail(error, FAILED);
    }
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => return fail(error.to_string(), not_reached),
    };
    let mut yes: Option<String> = None;
    loop {
        let reply = match runtime.block_on(send(&args, yes.as_deref())) {
            Ok(reply) => reply,
            Err(error) => return fail(error, not_reached),
        };
        if let Some((question, token)) = reply.ask {
            // Both ends: a question nobody sees is not answered either.
            let terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
            if let Err(error) = confirmed(terminal, &question, typed) {
                return fail(error, FAILED);
            }
            yes = Some(token);
            continue;
        }
        let mut out = std::io::stdout().lock();
        let written = out.write_all(reply.out.as_bytes()).and_then(|()| out.flush());
        if !reply.err.is_empty() {
            eprintln!("ducky: {}", reply.err);
        }
        // `| head` closing its end is no failure of the command.
        return if written.is_err_and(|e| e.kind() != std::io::ErrorKind::BrokenPipe) { FAILED } else { reply.exit };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split(' ').filter(|w| !w.is_empty()).map(String::from).collect()
    }

    /// A Ducky with one sandbox `Shop`, its app and two containers; keeps what it was asked.
    #[derive(Default)]
    struct Fake {
        got: Mutex<Vec<(String, Value)>>,
        run: Value,
    }

    impl Fake {
        fn calls(&self, name: &str) -> Vec<Value> {
            self.got.lock().unwrap().iter().filter(|(n, _)| n == name).map(|(_, a)| a.clone()).collect()
        }
        async fn say(&self, line: &str, yes: Option<&str>) -> Reply {
            answer(self, &parse(&words(line)).unwrap(), yes).await
        }
    }

    fn row(id: &str, kind: &str, name: &str, state: &str, service: &str) -> Value {
        let pid = if name == "dev" { 42 } else { 0 };
        json!({"id": id, "conv_id": "c1", "chat_title": "Shop", "kind": kind, "name": name, "state": state, "detail": json!({"service": service, "pid": pid}).to_string()})
    }

    impl Ducky for Fake {
        fn panel(&self, name: &'static str, args: Value) -> Answer<'_> {
            self.got.lock().unwrap().push((name.into(), args.clone()));
            let out = match name {
                // Two pages: the second only by the first one's cursor.
                "sandbox_rows" if args["cursor"] == "" => json!({"ok": true, "generation": 7, "engine": "running", "next_cursor": "p2", "items": [row("sandbox:c1", "sandbox", "Shop", "running", ""), row("app:c1/dev", "app", "dev", "running", ""), row("app:c1/odd", "app", "odd", "running", "")]}),
                "sandbox_rows" => json!({"ok": true, "generation": 7, "engine": "running", "next_cursor": null, "items": [row("aa1", "service", "ducky-x-shop-api-1", "running", "api"), row("aa2", "service", "ducky-x-shop-db-1", "exited", "db")]}),
                "sandbox_logs" => json!({"ok": true, "items": [{"at": 1.5, "stream": "stdout", "text": "ready", "more": 1}]}),
                "sandbox_action" => json!({"ok": true, "job": {"id": "j1", "state": "running"}}),
                "sandbox_job" => json!({"ok": true, "job": {"id": "j1", "state": "done"}}),
                "sandbox_storage_preview" => json!({"ok": true, "preview": {"preview_id": "p", "items": [{"id": "i1", "kind": "image", "label": "old:1", "size_mb": 12}, {"id": "kept:x", "label": "x", "protected": "in use"}]}}),
                "sandbox_storage_apply" => json!({"ok": true, "result": {"outcomes": [{"id": "old:1", "state": "removed"}]}}),
                _ => json!({"ok": true}),
            };
            Box::pin(async move { out })
        }
        fn sandbox(&self, name: &'static str, args: Value) -> Answer<'_> {
            self.got.lock().unwrap().push((name.into(), args));
            let out = if name == "run" { self.run.clone() } else { json!({"ok": true}) };
            Box::pin(async move { out })
        }
        fn diagnostics<'a>(&'a self, file: &'a str, replace: bool) -> Answer<'a> {
            self.got.lock().unwrap().push(("diagnostics".into(), json!({"file": file, "replace": replace})));
            Box::pin(async move { json!({"ok": true, "saved": true, "path": file, "bytes": 1}) })
        }
    }

    #[tokio::test]
    async fn json_is_stable() {
        let ducky = Fake::default();
        let list = ducky.say("list --json", None).await;
        let rows: Value = serde_json::from_str(&list.out).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 5, "every page");
        assert_eq!(rows[3], json!({"id": "aa1", "sandbox": "c1", "title": "Shop", "name": "ducky-x-shop-api-1", "service": "api", "kind": "service", "state": "running"}));
        assert_eq!(ducky.say("logs shop/api --json", None).await.out, "[{\"at\":1.5,\"stream\":\"stdout\",\"text\":\"ready\"}]\n");
        assert_eq!(ducky.say("vm status --json", None).await.out, "{\"state\":\"running\",\"running\":1}\n");
        assert_eq!(ducky.say("list --quiet", None).await.out, "Shop\nShop/dev\nShop/odd\nShop/api\nShop/db\n");
        assert!(ducky.say("list", None).await.out.starts_with("NAME "));
    }

    #[tokio::test]
    async fn the_exit_code_is_the_programs() {
        for (answer, exit) in [
            (json!({"ok": true, "exit_code": 0, "output": "hi"}), 0),
            (json!({"ok": false, "exit_code": 3, "output": "no"}), 3),
            (json!({"ok": false, "error": "The sandbox is busy."}), NOT_STARTED),
        ] {
            let ducky = Fake { run: answer, ..Fake::default() };
            let reply = ducky.say("run Shop -- npm test --quiet", None).await;
            assert_eq!(reply.exit, exit);
            assert_eq!(reply.err.is_empty(), exit != NOT_STARTED);
            // The program's own options stay the program's.
            assert_eq!(ducky.calls("run")[0]["command"], "npm test --quiet");
        }
        assert_eq!(Fake::default().say("run nobody -- ls", None).await.exit, NOT_STARTED);
        assert_eq!(quoted("a b'c"), r"'a b'\''c'");
        assert_eq!(quoted("$(x)"), "'$(x)'");
    }

    #[tokio::test]
    async fn a_missing_program_gives_127() {
        let ducky = Fake { run: json!({"ok": false, "exit_code": 127, "output": "bash: nope: command not found"}), ..Fake::default() };
        let reply = ducky.say("run shop -- nope", None).await;
        assert_eq!((reply.exit, reply.out.as_str()), (127, "bash: nope: command not found\n"));
    }

    #[test]
    fn a_piped_yes_is_refused() {
        let error = confirmed(false, "Remove?", || panic!("the pipe is not read")).unwrap_err();
        assert!(error.contains("--force"));
        assert!(confirmed(true, "Remove?", || "y\n".into()).is_ok());
        assert!(confirmed(true, "Remove?", || "\n".into()).is_err());
    }

    #[test]
    fn from_inside_a_sandbox_it_is_refused() {
        use super::local::{allowed, Peer};
        assert!(allowed(Peer { same_user: Some(true), walled: Some(true) }).is_err());
        assert!(allowed(Peer { same_user: Some(true), walled: Some(false) }).is_ok());
    }

    #[tokio::test]
    async fn vm_stop_names_what_runs() {
        let ducky = Fake::default();
        let (question, token) = ducky.say("vm stop", None).await.ask.unwrap();
        assert!(question.contains("Shop/api") && !question.contains("Shop/db") && !question.contains("Shop/dev"), "{question}");
        assert!(ducky.calls("sandbox_vm_stop").is_empty());
        // A yes to another list is no yes to this one.
        assert!(ducky.say("vm stop", Some("other")).await.ask.is_some());
        assert_eq!(ducky.say("vm stop", Some(&token)).await.exit, 0);
        assert_eq!(ducky.say("vm stop --force", None).await.exit, 0);
        assert_eq!(ducky.calls("sandbox_vm_stop").len(), 2);
    }

    #[tokio::test]
    async fn prune_shows_first_and_removes_only_what_was_shown() {
        let ducky = Fake::default();
        assert_eq!(ducky.say("prune --dry-run --quiet", None).await.out, "old:1\n");
        assert!(ducky.say("prune", None).await.ask.unwrap().0.contains("old:1"));
        assert!(ducky.calls("sandbox_storage_apply").is_empty());
        assert_eq!(ducky.say("prune --force", None).await.out, "Removed 1\n");
        assert_eq!(ducky.calls("sandbox_storage_apply")[0]["ids"], json!(["i1"]));
    }

    #[tokio::test]
    async fn stop_waits_for_the_end() {
        let ducky = Fake::default();
        assert_eq!(ducky.say("stop shop/api", None).await.out, "Stopped Shop/api\n");
        assert_eq!(ducky.calls("sandbox_action")[0], json!({"row_id": "aa1", "action": "stop", "generation": 7}));
        assert_eq!(ducky.calls("sandbox_job").len(), 1);
        ducky.say("stop dev", None).await;
        assert_eq!(ducky.calls("stop")[0], json!({"conv_id": "c1", "pid": 42}));
        // No process named: a stop would end the whole sandbox, so none is sent.
        assert_eq!(ducky.say("stop odd", None).await.exit, FAILED);
        assert_eq!(ducky.calls("stop").len(), 1);
        assert!(ducky.say("stop shop/none", None).await.err.contains("Nothing is named"));
    }

    async fn diagnose(ducky: &Fake, file: &str, force: bool, yes: Option<&str>) -> Reply {
        answer(ducky, &Call { command: Command::Diagnose { file: file.into() }, form: Form::Text, force }, yes).await
    }

    #[tokio::test]
    async fn diagnose_writes_the_file_it_was_given() {
        let ducky = Fake::default();
        let file = std::env::temp_dir().join(format!("ducky-diagnose-new-{}.zip", std::process::id())).to_string_lossy().into_owned();
        assert_eq!(diagnose(&ducky, &file, false, None).await, Reply::done(format!("{file}\n")));
        assert_eq!(ducky.calls("diagnostics"), [json!({"file": file, "replace": false})]);
        assert!(ducky.calls("sandbox_diagnostics_save").is_empty(), "the panel method opens a window");

        // Named from the terminal's folder; a file named like the command changes only the file's word.
        let mut args = words("diagnose diagnose");
        let call = parse(&args).unwrap();
        own_file(&mut args, &call).unwrap();
        assert_eq!(args[0], "diagnose");
        assert!(std::path::Path::new(&args[1]).is_absolute(), "{args:?}");
    }

    #[tokio::test]
    async fn diagnose_keeps_an_existing_file_without_force() {
        let ducky = Fake::default();
        let path = std::env::temp_dir().join(format!("ducky-diagnose-old-{}.zip", std::process::id()));
        tokio::fs::write(&path, "mine").await.unwrap();
        let file = path.to_string_lossy().into_owned();
        let (question, token) = diagnose(&ducky, &file, false, None).await.ask.unwrap();
        assert!(question.contains(&file));
        assert!(confirmed(false, &question, || "y".into()).is_err(), "a piped yes is none");
        assert!(diagnose(&ducky, &file, false, Some("other")).await.ask.is_some());
        assert!(ducky.calls("diagnostics").is_empty(), "nothing was written");
        assert_eq!(diagnose(&ducky, &file, false, Some(&token)).await.exit, 0);
        assert_eq!(diagnose(&ducky, &file, true, None).await.exit, 0);
        assert_eq!(ducky.calls("diagnostics"), vec![json!({"file": file, "replace": true}); 2]);
        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[test]
    fn two_that_fit_are_named() {
        let row = |id: &str, chat: &str| Row { id: id.into(), chat: chat.into(), title: "Shop".into(), name: "api".into(), service: String::new(), kind: "service".into(), state: "running".into(), pid: 0 };
        let rows = [row("a", "c1"), row("b", "c2")];
        let error = find(&rows, "shop/api").unwrap_err();
        assert!(error.contains("(a)") && error.contains("(b)"), "{error}");
        assert_eq!(find(&rows, "c2/api").unwrap().id, "b");
        assert_eq!(find(&rows, "a").unwrap().id, "a");
    }

    #[test]
    fn wrong_words_are_refused() {
        for line in ["", "fly", "run shop", "run shop ls", "logs", "vm restart", "list --lines 5", "stop x --dry-run", "list -- x", "logs x --lines", "logs x --lines 0", "list --nope"] {
            assert!(parse(&words(line)).is_err(), "{line}");
        }
        assert_eq!(parse(&words("logs a/b --lines 5 --json")).unwrap(), Call { command: Command::Logs { name: "a/b".into(), lines: 5 }, form: Form::Json, force: false });
    }
}
