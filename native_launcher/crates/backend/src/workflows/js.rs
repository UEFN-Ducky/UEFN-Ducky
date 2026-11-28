//! The V8 sandbox Custom code nodes run in (`automations/jsrt.py`, on `deno_core` instead
//! of mini-racer).
//!
//! One isolate per run, on a thread of its own, always dropped. The code is the node's
//! module with its two `export` keywords blanked in place, so line and column numbers in
//! errors are the ones in the editor. No eval / new Function (a V8 flag set once per
//! process, checked again in every isolate), no WebAssembly, timers, fetch, files or
//! `Deno`: deno_core gives a script no file or network op, and the harness keeps the one
//! op there is (`op_ducky`) inside the frozen `ducky` object, then deletes `Deno`.
//!
//! Stop and the memory cap end a run from outside: `terminate_execution` on the
//! isolate's thread-safe handle, which also breaks a `while (true)`.
//! ponytail: every `ducky` call is a synchronous op that answers at once (the host side
//! needs no thread of its own here); `ducky.sleep` blocks the isolate, waking every 50 ms
//! for Stop.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, LazyLock, Once};
use std::time::{Duration, Instant};

use deno_core::{op2, v8, JsRuntime, OpState, RuntimeOptions};
use regex::Regex;
use serde_json::{json, Value};

pub const FILE_NAME: &str = "ducky-node.js";
pub const MAX_RESULT_BYTES: usize = 1024 * 1024;
pub const MAX_LOG_CHARS: usize = 16 * 1024;
pub const MAX_SLEEP_S: f64 = 3600.0;
pub const MEMORY_MB: usize = 256;
const PREFIX: &str = "\"use strict\";";
const STOP_GRACE: Duration = Duration::from_millis(1500);

static FRAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"ducky-node\.js:(\d+):(\d+)").expect("frame pattern"));
static NODE_EXPORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(export)\s+const\s+node\b").expect("export pattern"));
static RUN_EXPORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(export\s+default)\s+(?:async\s+)?function\s*run\b").expect("export pattern"));
static PATHS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:[A-Za-z]:[\\/]|\\\\|/(?:Users|home|tmp|var|opt|private)/)[^\s'"<>|:*?]*"#).expect("path pattern"));
static FLAGS: Once = Once::new();

/// What one `ducky` call does on the host side: `(name, args)` → the value, or an error
/// the JavaScript gets as an Error. `log` gets the whole log text after each line.
pub trait Host: Send {
    fn call(&mut self, name: &str, args: Vec<Value>) -> Result<Value, String>;
    fn log(&mut self, _text: &str) {}
}

/// `code_check.mask`: strings, template text and comments blanked (newlines kept), so a
/// pattern looks only at the code itself.
/// ponytail: `${…}` inside a template and regex literals are blanked with it.
pub fn mask(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    let mut out = String::with_capacity(code.len());
    let blank = |c: char| if c == '\n' || c == '\r' { c } else { ' ' };
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                out.push(' ');
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            let start = i;
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            out.extend(chars[start..i].iter().map(|&c| blank(c)));
        } else if c == '"' || c == '\'' || c == '`' {
            out.push(c);
            i += 1;
            while i < chars.len() && chars[i] != c && (c == '`' || chars[i] != '\n') {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    out.push(' ');
                    i += 1;
                }
                out.push(blank(chars[i]));
                i += 1;
            }
            if i < chars.len() && chars[i] == c {
                out.push(c);
                i += 1;
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// `strip_exports`: blank the two `export` keywords in place, never inside strings or comments.
pub fn strip_exports(code: &str) -> String {
    let masked = mask(code);
    let mut out: Vec<char> = code.chars().collect();
    // Char offsets: the mask keeps one char for each char of the code.
    let index: Vec<usize> = masked.char_indices().map(|(b, _)| b).collect();
    for pattern in [&*NODE_EXPORT, &*RUN_EXPORT] {
        if let Some(found) = pattern.captures(&masked).and_then(|c| c.get(1)) {
            for (k, byte) in index.iter().enumerate() {
                if (found.start()..found.end()).contains(byte) && out[k] != '\r' && out[k] != '\n' {
                    out[k] = ' ';
                }
            }
        }
    }
    out.into_iter().collect()
}

/// `sanitize`: a short message, no traceback, no paths on this PC.
pub fn sanitize(message: &str, limit: usize) -> String {
    let mut text = message.trim().to_string();
    if text.contains("Traceback (most recent call last)") {
        text = text.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("failed").to_string();
    }
    let text = PATHS.replace_all(&text, |c: &regex::Captures| format!("…/{}", c[0].trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or_default())).into_owned();
    if text.chars().count() <= limit {
        text
    } else {
        text.chars().take(limit - 1).collect::<String>() + "…"
    }
}

fn column(line: i64, col: i64) -> i64 {
    if line == 1 {
        (col - PREFIX.len() as i64).max(1)
    } else {
        col.max(1)
    }
}

/// Line and column of the first frame in the user's code, as the editor counts them.
fn place(text: &str) -> (Value, Value) {
    match FRAME.captures(text) {
        Some(c) => {
            let line: i64 = c[1].parse().unwrap_or(1);
            (json!(line), json!(column(line, c[2].parse().unwrap_or(1))))
        }
        None => (Value::Null, Value::Null),
    }
}

fn failure(message: &str, line: Value, col: Value) -> Value {
    json!({"ok": false, "error": {"message": message, "line": line, "col": col}})
}

const HARNESS: &str = r#"
((inputJson, settingsJson, nodesJson, runJson) => {
  "use strict";
  const op = Deno.core.ops.op_ducky;
  const send = (name, value) => JSON.parse(op(name, JSON.stringify(value === undefined ? null : value)));
  const state = { cancelled: false };
  const call = async (name, args) => {
    const reply = send(name, args);
    state.cancelled = !!reply.cancelled;
    if (!reply.ok) throw new Error(reply.error);
    return reply.value;
  };
  const text = (value) => {
    if (typeof value === "string") return value;
    try { const json = JSON.stringify(value); return json === undefined ? String(value) : json; }
    catch (e) { return String(value); }
  };
  const freeze = (value) => {
    if (value && typeof value === "object" && !Object.isFrozen(value)) {
      Object.freeze(value);
      for (const key of Object.keys(value)) freeze(value[key]);
    }
    return value;
  };
  const log = (...values) => { send("log", values.map(text).join(" ")); };
  const ducky = freeze({
    tool: (name, args) => call("tool", [String(name), args === undefined ? {} : args]),
    builtin: (type, input, config) => call("builtin", [String(type), input === undefined ? {} : input, config === undefined ? {} : config]),
    expr: (source, scope) => call("expr", [String(source), scope === undefined ? null : scope]),
    template: (value, scope) => call("template", [value, scope === undefined ? null : scope]),
    log,
    sleep: (seconds) => call("sleep", [Number(seconds)]),
    cancelled: () => state.cancelled,
    settings: JSON.parse(settingsJson),
    nodes: JSON.parse(nodesJson),
    run: JSON.parse(runJson),
  });
  const fixed = { configurable: false, enumerable: false, writable: false };
  Object.defineProperty(globalThis, "__ducky_go", { ...fixed, value: async () => {
    let done;
    try {
      if (typeof run !== "function") throw new Error("The code needs: export default async function run(input, ducky)");
      const out = await run(JSON.parse(inputJson), ducky);
      if (out !== undefined && out !== null && (typeof out !== "object" || Array.isArray(out))) {
        throw new Error("run must return an object, like { text: \"…\" }");
      }
      done = { ok: true, json: JSON.stringify(out === undefined ? null : out) };
    } catch (e) {
      const error = e instanceof Error;
      done = { ok: false, name: error ? String(e.name || "Error") : "", message: error ? String(e.message) : text(e), stack: error ? String(e.stack || "") : "" };
    }
    send("done", done);
  } });
  globalThis.console = freeze({ log, info: log, warn: log, error: log, debug: log });
  for (const name of ["Deno", "WebAssembly", "Atomics", "SharedArrayBuffer", "FinalizationRegistry", "WeakRef",
                      "setTimeout", "clearTimeout", "setInterval", "clearInterval", "queueMicrotask", "setImmediate"]) {
    try { delete globalThis[name]; } catch (e) { globalThis[name] = undefined; }
  }
  send("eval_check", (function () { try { return (0, eval)("1") === 1; } catch (e) { return false; } })());
})
"#;

/// What the isolate's thread keeps between `ducky` calls.
struct Job {
    host: Box<dyn Host>,
    cancel: Arc<AtomicBool>,
    log: Vec<String>,
    log_size: usize,
    log_sent: Option<Instant>,
    done: Option<Value>,
    eval_on: bool,
}

impl Job {
    fn log_text(&self) -> String {
        let text = self.log.join("\n");
        let size = text.chars().count();
        if size <= MAX_LOG_CHARS {
            text
        } else {
            "…".to_string() + &text.chars().skip(size - (MAX_LOG_CHARS - 1)).collect::<String>()
        }
    }

    fn line(&mut self, line: String) {
        self.log_size += line.chars().count() + 1;
        self.log.push(line);
        while self.log_size > MAX_LOG_CHARS * 2 && self.log.len() > 1 {
            self.log_size -= self.log.remove(0).chars().count() + 1;
        }
        // Live view: at most ~10 updates a second; the last one is sent when the run ends.
        if self.log_sent.is_none_or(|at| at.elapsed() >= Duration::from_millis(100)) {
            self.log_sent = Some(Instant::now());
            let text = self.log_text();
            self.host.log(&text);
        }
    }

    fn sleep(&self, seconds: f64) -> Result<Value, String> {
        let wait = if seconds.is_finite() { seconds.clamp(0.0, MAX_SLEEP_S) } else { 0.0 };
        let until = Instant::now() + Duration::from_secs_f64(wait);
        while Instant::now() < until {
            if self.cancel.load(Ordering::SeqCst) {
                return Err("Stopped".into());
            }
            std::thread::sleep(Duration::from_millis(50).min(until.saturating_duration_since(Instant::now())));
        }
        if self.cancel.load(Ordering::SeqCst) {
            return Err("Stopped".into());
        }
        Ok(Value::Null)
    }

    fn answer(&mut self, name: &str, raw: &str) -> String {
        let args: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
        let reply = match name {
            "eval_check" => {
                self.eval_on = args == json!(true);
                return "{}".into();
            }
            "log" => {
                self.line(args.as_str().map(str::to_string).unwrap_or_default());
                return "{\"ok\":true}".into();
            }
            "done" => {
                self.done = Some(args);
                return "{\"ok\":true}".into();
            }
            "sleep" => self.sleep(args.get(0).and_then(Value::as_f64).unwrap_or(f64::NAN)).map_err(|e| e.to_string()),
            _ => self.host.call(name, args.as_array().cloned().unwrap_or_default()),
        };
        let cancelled = self.cancel.load(Ordering::SeqCst);
        let out = match reply {
            Ok(value) => json!({"ok": true, "value": value, "cancelled": cancelled}),
            Err(why) => json!({"ok": false, "error": Some(sanitize(&why, 500)).filter(|w| !w.is_empty()).unwrap_or_else(|| format!("{name} failed")), "cancelled": cancelled}),
        };
        // JSON the JavaScript side can parse: serde_json never writes NaN or Infinity.
        out.to_string()
    }
}

#[op2]
#[string]
fn op_ducky(state: &mut OpState, #[string] name: String, #[string] args: String) -> String {
    let job = state.borrow::<Rc<RefCell<Job>>>().clone();
    let reply = job.borrow_mut().answer(&name, &args);
    reply
}

deno_core::extension!(ducky_host, ops = [op_ducky]);

/// A run's outcome: `{"ok", "value", "log", "error": {"message","line","col"} | None,
/// "stopped", "ms"}`, `value` being what `run` returned (an object).
pub struct Settings {
    pub input: Value,
    pub settings: Value,
    pub nodes: Value,
    pub run_info: Value,
    pub memory_mb: usize,
}

fn js_string(value: &Value) -> String {
    serde_json::to_string(&value.to_string()).unwrap_or_else(|_| "\"null\"".into())
}

/// The isolate's thread: set it up, run the code, report the outcome (once).
fn work(code: String, setup: Settings, host: Box<dyn Host>, cancel: Arc<AtomicBool>, handle_tx: mpsc::Sender<v8::IsolateHandle>) -> (Value, String) {
    FLAGS.call_once(|| {
        let _ = deno_core::v8_set_flags(vec!["ducky".into(), "--disallow-code-generation-from-strings".into()]);
    });
    let memory = setup.memory_mb.max(16) * 1024 * 1024;
    let job = Rc::new(RefCell::new(Job { host, cancel, log: Vec::new(), log_size: 0, log_sent: None, done: None, eval_on: true }));
    let oom = Arc::new(AtomicBool::new(false));
    let mut runtime = JsRuntime::new(RuntimeOptions {
        extensions: vec![ducky_host::init()],
        create_params: Some(v8::CreateParams::default().heap_limits(0, memory)),
        ..Default::default()
    });
    runtime.op_state().borrow_mut().put(job.clone());
    let handle = runtime.v8_isolate().thread_safe_handle();
    let _ = handle_tx.send(handle.clone());
    {
        let (handle, oom) = (handle.clone(), oom.clone());
        runtime.add_near_heap_limit_callback(move |current, _initial| {
            oom.store(true, Ordering::SeqCst);
            handle.terminate_execution();
            current * 2 // room to unwind; the run is over
        });
    }
    let out_of_memory = || failure(&format!("Out of memory: custom code may use at most {} MB.", memory / (1024 * 1024)), Value::Null, Value::Null);
    let harness = format!(
        "{HARNESS}({}, {}, {}, {})",
        js_string(&setup.input),
        js_string(&setup.settings),
        js_string(&setup.nodes),
        js_string(&setup.run_info)
    );
    let script = format!("{PREFIX}{}\nvoid 0;\n//# sourceURL={FILE_NAME}", strip_exports(&code));
    let tokio = match tokio::runtime::Builder::new_current_thread().enable_time().build() {
        Ok(rt) => rt,
        Err(why) => return (failure(&sanitize(&why.to_string(), 300), Value::Null, Value::Null), String::new()),
    };
    let outcome = (|| {
        // The harness says whether eval still works: it must not, or nothing runs.
        runtime.execute_script("ducky-harness.js", harness).map_err(|e| e.to_string())?;
        if job.borrow().eval_on {
            return Ok(failure("Custom code can't run safely here: restart Ducky and try again.", Value::Null, Value::Null));
        }
        runtime.execute_script(FILE_NAME, script).map_err(|e| e.to_string())?;
        runtime.execute_script("ducky-go.js", "__ducky_go(); void 0".to_string()).map_err(|e| e.to_string())?;
        tokio.block_on(runtime.run_event_loop(Default::default())).map_err(|e| e.to_string())?;
        Ok::<Value, String>(Value::Null)
    })();
    let job = job.borrow();
    let log = job.log_text();
    let result = match outcome {
        _ if oom.load(Ordering::SeqCst) => out_of_memory(),
        _ if job.cancel.load(Ordering::SeqCst) => json!({"ok": false, "stopped": true, "error": {"message": "Stopped", "line": null, "col": null}}),
        Ok(Value::Object(refused)) => Value::Object(refused),
        Err(why) => {
            let (line, col) = place(&why);
            let message = why.lines().next().unwrap_or("failed").trim_start_matches("Uncaught ").to_string();
            failure(&sanitize(&message, 300), line, col)
        }
        Ok(_) => result_of(job.done.as_ref()),
    };
    (result, log)
}

/// `_Run._result`: what `run` handed back, or why it failed.
fn result_of(done: Option<&Value>) -> Value {
    let Some(done) = done.filter(|d| d.is_object()) else { return failure("The code ended without a result.", Value::Null, Value::Null) };
    if done.get("ok") != Some(&Value::Bool(true)) {
        let (line, col) = place(done.get("stack").and_then(Value::as_str).unwrap_or_default());
        let name = done.get("name").and_then(Value::as_str).unwrap_or_default();
        let message = done.get("message").and_then(Value::as_str).unwrap_or_default();
        let text = if name.is_empty() || name == "Error" { message.to_string() } else { format!("{name}: {message}") };
        return failure(&sanitize(if text.is_empty() { "failed" } else { &text }, 300), line, col);
    }
    let raw = done.get("json").and_then(Value::as_str).unwrap_or("null");
    if raw.len() > MAX_RESULT_BYTES {
        return failure(&format!("run returned more than {} MB.", MAX_RESULT_BYTES / (1024 * 1024)), Value::Null, Value::Null);
    }
    let value: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    json!({"ok": true, "value": if value.is_object() { value } else { json!({}) }})
}

const PARSED: &str = "__ducky_parsed__";

/// `jsrt.check_syntax`: syntax errors in a Custom code module, without running any of it.
/// It is compiled as the script it runs as (a top-level `return` is an error here too),
/// and a guard in front of it throws before any of it runs.
pub fn check_syntax(code: &str) -> Vec<Value> {
    let guard = format!("throw \"{PARSED}\";");
    let script = format!("{PREFIX}{guard}{}\nvoid 0;\n//# sourceURL={FILE_NAME}", strip_exports(code));
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("custom-code-check".into()).spawn(move || {
        FLAGS.call_once(|| {
            let _ = deno_core::v8_set_flags(vec!["ducky".into(), "--disallow-code-generation-from-strings".into()]);
        });
        let mut runtime = JsRuntime::new(RuntimeOptions::default());
        let _ = tx.send(runtime.execute_script(FILE_NAME, script).err().map(|e| e.to_string()));
    });
    let slow = || vec![json!({"line": 1, "col": 1, "message": "Checking the code took too long.", "severity": "warning"})];
    if spawned.is_err() {
        return slow();
    }
    let why = match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(None) => return Vec::new(),
        Ok(Some(why)) => why,
        Err(_) => return slow(),
    };
    if why.contains(PARSED) && !why.contains("SyntaxError") {
        return Vec::new(); // it compiled, and the guard stopped it
    }
    let (line, col) = place(&why);
    let line = line.as_i64().unwrap_or(1).max(1);
    let col = col.as_i64().unwrap_or(1);
    let col = if line == 1 { (col - guard.len() as i64).max(1) } else { col.max(1) };
    let message = why.lines().next().unwrap_or("failed").trim_start_matches("Uncaught ").to_string();
    vec![json!({"line": line, "col": col, "message": sanitize(&message, 300), "severity": "error"})]
}

/// `jsrt.run`: run a Custom code module's `run(input, ducky)` in a fresh isolate. Blocks
/// the caller (a runner thread) until it ends; `cancel` set ends it within ~50 ms.
pub fn run(code: &str, setup: Settings, host: Box<dyn Host>, cancel: Arc<AtomicBool>) -> Value {
    let started = Instant::now();
    let (handle_tx, handle_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let code = code.to_string();
    let worker_cancel = cancel.clone();
    let spawned = std::thread::Builder::new().name("custom-code".into()).spawn(move || {
        let _ = done_tx.send(work(code, setup, host, worker_cancel, handle_tx));
    });
    if let Err(why) = spawned {
        return json!({"ok": false, "value": null, "log": "", "error": {"message": sanitize(&why.to_string(), 300), "line": null, "col": null}, "stopped": false, "ms": 0});
    }
    let handle = handle_rx.recv().ok();
    let mut stopped = false;
    let (outcome, log) = loop {
        match done_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(out) => break out,
            Err(mpsc::RecvTimeoutError::Disconnected) => break (failure("The code ended without a result.", Value::Null, Value::Null), String::new()),
            Err(mpsc::RecvTimeoutError::Timeout) if cancel.load(Ordering::SeqCst) && !stopped => {
                stopped = true;
                if let Some(handle) = &handle {
                    handle.terminate_execution();
                }
                match done_rx.recv_timeout(STOP_GRACE) {
                    Ok(out) => break out,
                    Err(_) => break (Value::Null, String::new()),
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    };
    let ok = outcome.get("ok") == Some(&Value::Bool(true));
    let stopped = stopped || outcome.get("stopped") == Some(&Value::Bool(true)) || (!ok && cancel.load(Ordering::SeqCst));
    let outcome = if stopped { json!({"ok": false, "stopped": true, "error": {"message": "Stopped", "line": null, "col": null}}) } else { outcome };
    let ok = !stopped && ok;
    json!({
        "ok": ok,
        "value": if ok { outcome["value"].clone() } else { Value::Null },
        "log": log,
        "error": if ok { Value::Null } else { outcome.get("error").cloned().unwrap_or_else(|| json!({"message": "Stopped", "line": null, "col": null})) },
        "stopped": stopped,
        "ms": started.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_are_blanked_in_place() {
        let code = "export const node = {};\n// export default function run\nexport default async function run(input) {}";
        let out = strip_exports(code);
        assert_eq!(out.len(), code.len());
        assert!(out.starts_with("       const node"));
        assert!(out.contains("// export default function run"));
        assert!(out.contains("               async function run(input)"));
    }

    #[test]
    fn messages_lose_paths() {
        assert_eq!(sanitize("can't open C:\\Users\\me\\x.txt", 500), "can't open …/x.txt");
    }
}
