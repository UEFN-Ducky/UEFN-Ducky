//! The sandbox Custom code nodes run in (`automations/jsrt.py`, on QuickJS through
//! `rquickjs` instead of mini-racer).
//!
//! One runtime per run, on a thread of its own, always dropped. The code is the node's
//! module, loaded as an ES module named [`FILE_NAME`] with its two `export` keywords
//! blanked in place, so line and column numbers in errors are the ones in the editor.
//! No eval / new Function (the harness replaces every way to reach them before the code
//! loads, and checks they are gone), no WebAssembly, timers, fetch, files or modules to
//! import: the runtime has no module loader and no host function but the one the harness
//! keeps inside the frozen `ducky` object.
//!
//! Stop and the memory cap end a run from inside the engine: an interrupt handler that
//! reads the Stop flag (it also breaks a `while (true)`), and the runtime's memory limit.
//! ponytail: every `ducky` call is a synchronous host call that answers at once (the host
//! side needs no thread of its own here); `ducky.sleep` blocks the runtime, waking every
//! 50 ms for Stop.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, LazyLock};
use std::time::{Duration, Instant};

use regex::Regex;
use rquickjs::allocator::{Allocator, RustAllocator};
use rquickjs::{Context, Ctx, Function, Module, Runtime};
use serde_json::{json, Value};

pub const FILE_NAME: &str = "ducky-node.js";
pub const MAX_RESULT_BYTES: usize = 1024 * 1024;
pub const MAX_LOG_CHARS: usize = 16 * 1024;
pub const MAX_SLEEP_S: f64 = 3600.0;
pub const MEMORY_MB: usize = 256;
const STOP_GRACE: Duration = Duration::from_millis(1500);
/// The longest a run may compute without a `ducky` call (a sleep or a tool resets it), so a
/// runaway loop ends by itself; a node's `timeout_sec` sets its own.
pub const TIME_LIMIT_S: u64 = 60;
/// QuickJS's own stack limit, well inside the worker thread's [`WORKER_STACK`]: deep
/// recursion throws a RangeError instead of overflowing the native stack (the backend).
const JS_STACK: usize = 512 * 1024;
const WORKER_STACK: usize = 8 * 1024 * 1024;

static FRAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"ducky-node\.js:(\d+)(?::(\d+))?").expect("frame pattern"));
static NODE_EXPORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(export)\s+const\s+node\b").expect("export pattern"));
static RUN_EXPORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b(export\s+default)\s+(?:async\s+)?function\s*run\b").expect("export pattern"));
static PATHS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:[A-Za-z]:[\\/]|\\\\|/(?:Users|home|tmp|var|opt|private)/)[^\s'"<>|:*?]*"#).expect("path pattern"));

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

/// Line and column of the first frame in the user's code, as the editor counts them.
fn place(text: &str) -> (Value, Value) {
    match FRAME.captures(text) {
        Some(c) => {
            let line: i64 = c[1].parse().unwrap_or(1);
            let col: i64 = c.get(2).and_then(|m| m.as_str().parse().ok()).unwrap_or(1);
            (json!(line), json!(col.max(1)))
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
  const op = globalThis.__ducky_op;
  delete globalThis.__ducky_op;
  // No code from strings: eval, Function and every function kind's constructor refuse.
  const refuse = function () { throw new EvalError("Code generation from strings is not allowed"); };
  const locked = { configurable: false, enumerable: false, writable: false, value: refuse };
  for (const kind of [function () {}, async function () {}, function* () {}, async function* () {}]) {
    Object.defineProperty(Object.getPrototypeOf(kind), "constructor", locked);
  }
  Object.defineProperty(globalThis, "eval", locked);
  Object.defineProperty(globalThis, "Function", locked);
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
      const run = globalThis.__ducky_run;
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
  for (const name of ["WebAssembly", "Atomics", "SharedArrayBuffer", "FinalizationRegistry", "WeakRef",
                      "setTimeout", "clearTimeout", "setInterval", "clearInterval", "queueMicrotask", "setImmediate"]) {
    try { delete globalThis[name]; } catch (e) { globalThis[name] = undefined; }
  }
  const works = (make) => { try { return make() === 1; } catch (e) { return false; } };
  send("eval_check", works(() => (0, eval)("1")) || works(() => Function("return 1")())
    || works(() => (function () {}).constructor("return 1")()) || works(() => Object.getPrototypeOf(function* () {}).constructor("yield 1")().next().value));
})
"#;

/// The run's memory: at most `cap` bytes, and `refused` says that it once asked for more. The
/// engine alone doesn't tell: with nothing left it throws null, or a promise just never settles.
struct Capped {
    held: usize,
    cap: usize,
    refused: Arc<AtomicBool>,
}

impl Capped {
    /// Whether `size` more bytes fit beside what stays held when `freed` go.
    fn fits(&self, freed: usize, size: usize) -> bool {
        let fits = (self.held - freed).checked_add(size).is_some_and(|all| all <= self.cap);
        if !fits {
            self.refused.store(true, Ordering::SeqCst);
        }
        fits
    }

    fn took(&mut self, ptr: *mut u8) -> *mut u8 {
        if !ptr.is_null() {
            // SAFETY: `ptr` was just given by `RustAllocator`.
            self.held += unsafe { RustAllocator::usable_size(ptr) };
        }
        ptr
    }
}

// SAFETY: every pointer is `RustAllocator`'s own; this only counts, and answers null at the cap.
unsafe impl Allocator for Capped {
    fn alloc(&mut self, size: usize) -> *mut u8 {
        if !self.fits(0, size) {
            return std::ptr::null_mut();
        }
        let ptr = RustAllocator.alloc(size);
        self.took(ptr)
    }

    fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
        if !self.fits(0, count.saturating_mul(size)) {
            return std::ptr::null_mut();
        }
        let ptr = RustAllocator.calloc(count, size);
        self.took(ptr)
    }

    unsafe fn dealloc(&mut self, ptr: *mut u8) {
        self.held -= RustAllocator::usable_size(ptr);
        RustAllocator.dealloc(ptr);
    }

    unsafe fn realloc(&mut self, ptr: *mut u8, new_size: usize) -> *mut u8 {
        if ptr.is_null() {
            return self.alloc(new_size);
        }
        let old = RustAllocator::usable_size(ptr);
        if !self.fits(old, new_size) {
            return std::ptr::null_mut();
        }
        let moved = RustAllocator.realloc(ptr, new_size);
        if !moved.is_null() {
            self.held -= old;
        }
        self.took(moved)
    }

    unsafe fn usable_size(ptr: *mut u8) -> usize {
        RustAllocator::usable_size(ptr)
    }
}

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

    #[allow(clippy::disallowed_methods)] // the script runs on a blocking thread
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

/// A run's outcome: `{"ok", "value", "log", "error": {"message","line","col"} | None,
/// "stopped", "ms"}`, `value` being what `run` returned (an object).
pub struct Settings {
    pub input: Value,
    pub settings: Value,
    pub nodes: Value,
    pub run_info: Value,
    pub memory_mb: usize,
    /// Seconds of computing without a `ducky` call; 0 is [`TIME_LIMIT_S`].
    pub timeout_s: u64,
}

fn js_string(value: &Value) -> String {
    serde_json::to_string(&value.to_string()).unwrap_or_else(|_| "\"null\"".into())
}

/// What a failed engine call threw.
fn caught(ctx: &Ctx<'_>, error: rquickjs::Error) -> String {
    if !matches!(error, rquickjs::Error::Exception) {
        return error.to_string();
    }
    thrown_text(&ctx.catch())
}

/// A thrown value as `Name: message` then its stack (or the thrown text).
fn thrown_text(thrown: &rquickjs::Value<'_>) -> String {
    if let Some(exception) = thrown.as_exception() {
        let name: String = exception.get("name").unwrap_or_else(|_| "Error".into());
        format!("{name}: {}\n{}", exception.message().unwrap_or_default(), exception.stack().unwrap_or_default())
    } else if let Some(text) = thrown.as_string() {
        text.to_string().unwrap_or_default()
    } else {
        "failed".into()
    }
}

/// The promise jobs `run` queued (its awaits), until none is left, Stop or the time limit. A
/// drain ends at the first job that throws, also when the interrupt handler ends one: the rest
/// of the queue goes on unless the run is over. What the last such job threw: `run` may never
/// settle after it (no memory left for its next step), and then that is why.
fn drain(ctx: &Ctx<'_>, cancel: &AtomicBool, timed_out: &AtomicBool) -> Option<String> {
    let mut why = None;
    while !cancel.load(Ordering::SeqCst) && !timed_out.load(Ordering::SeqCst) {
        match ctx.drain_jobs() {
            Ok(()) => break,
            // QuickJS throws null when there is no memory left to make the error itself.
            Err(job) => why = job.into_value(ctx).ok().map(|thrown| if thrown.is_null() { "out of memory".into() } else { thrown_text(&thrown) }),
        }
    }
    why
}

/// The runtime's thread: set it up, run the code, report the outcome (once).
fn work(code: String, setup: Settings, host: Box<dyn Host>, cancel: Arc<AtomicBool>) -> (Value, String) {
    let memory = setup.memory_mb.max(16) * 1024 * 1024;
    let job = Rc::new(RefCell::new(Job { host, cancel: cancel.clone(), log: Vec::new(), log_size: 0, log_sent: None, done: None, eval_on: true }));
    let quit = |why: String| (failure(&sanitize(&why, 300), Value::Null, Value::Null), String::new());
    let refused = Arc::new(AtomicBool::new(false));
    let runtime = match Runtime::new_with_alloc(Capped { held: 0, cap: memory, refused: refused.clone() }) {
        Ok(runtime) => runtime,
        Err(why) => return quit(why.to_string()),
    };
    runtime.set_max_stack_size(JS_STACK);
    let limit_ms = (if setup.timeout_s == 0 { TIME_LIMIT_S } else { setup.timeout_s }) * 1000;
    let (base, last_call, timed_out) = (Instant::now(), Arc::new(AtomicU64::new(0)), Arc::new(AtomicBool::new(false)));
    let (stop, since, over) = (cancel.clone(), last_call.clone(), timed_out.clone());
    runtime.set_interrupt_handler(Some(Box::new(move || {
        let busy = (base.elapsed().as_millis() as u64).saturating_sub(since.load(Ordering::SeqCst));
        if busy > limit_ms {
            over.store(true, Ordering::SeqCst);
        }
        stop.load(Ordering::SeqCst) || over.load(Ordering::SeqCst)
    })));
    let context = match Context::full(&runtime) {
        Ok(context) => context,
        Err(why) => return quit(why.to_string()),
    };
    let harness = format!(
        "{HARNESS}({}, {}, {}, {})",
        js_string(&setup.input),
        js_string(&setup.settings),
        js_string(&setup.nodes),
        js_string(&setup.run_info)
    );
    // The module's own lines first, so every line number is the editor's.
    let script = format!("{}\n;globalThis.__ducky_run = typeof run === \"function\" ? run : undefined;", strip_exports(&code));
    let outcome = context.with(|ctx| {
        let (host_job, mark) = (job.clone(), last_call.clone());
        let op = Function::new(ctx.clone(), move |name: String, args: String| {
            let reply = host_job.borrow_mut().answer(&name, &args);
            mark.store(base.elapsed().as_millis() as u64, Ordering::SeqCst); // a call ends a busy stretch
            reply
        })
        .map_err(|e| caught(&ctx, e))?;
        ctx.globals().set("__ducky_op", op).map_err(|e| caught(&ctx, e))?;
        // The harness says whether code from strings still works: it must not, or nothing runs.
        ctx.eval::<(), _>(harness).map_err(|e| caught(&ctx, e))?;
        if job.borrow().eval_on {
            return Ok(failure("Custom code can't run safely here: restart Ducky and try again.", Value::Null, Value::Null));
        }
        let (_, loaded) = Module::declare(ctx.clone(), FILE_NAME, script).and_then(|module| module.eval()).map_err(|e| caught(&ctx, e))?;
        drain(&ctx, &cancel, &timed_out);
        if let Some(Err(e)) = loaded.result::<rquickjs::Value>() {
            return Err(caught(&ctx, e));
        }
        ctx.eval::<(), _>("__ducky_go(); void 0").map_err(|e| caught(&ctx, e))?;
        match drain(&ctx, &cancel, &timed_out) {
            Some(why) if job.borrow().done.is_none() => Err(why),
            _ => Ok::<Value, String>(Value::Null),
        }
    });
    let job = job.borrow();
    let log = job.log_text();
    let result = match outcome {
        _ if job.cancel.load(Ordering::SeqCst) => json!({"ok": false, "stopped": true, "error": {"message": "Stopped", "line": null, "col": null}}),
        _ if timed_out.load(Ordering::SeqCst) => failure(&format!("Timed out: custom code may compute at most {} s without a ducky call.", limit_ms / 1000), Value::Null, Value::Null),
        Ok(Value::Object(refused)) => Value::Object(refused),
        Err(why) => {
            let (line, col) = place(&why);
            let message = why.lines().next().unwrap_or("failed").trim_start_matches("Error: ").to_string();
            failure(&sanitize(&message, 300), line, col)
        }
        Ok(_) => result_of(job.done.as_ref()),
    };
    // At the cap QuickJS throws a plain "out of memory", in the code or the harness, or null
    // when there is no room for that error; a promise whose next step found none never settles.
    let out_of_memory = result["error"]["message"].as_str().is_some_and(|m| m.to_lowercase().contains("out of memory") || (refused.load(Ordering::SeqCst) && ["null", NO_RESULT].contains(&m)));
    if out_of_memory {
        return (failure(&format!("Out of memory: custom code may use at most {} MB.", memory / (1024 * 1024)), Value::Null, Value::Null), log);
    }
    (result, log)
}

const NO_RESULT: &str = "The code ended without a result.";

/// `_Run._result`: what `run` handed back, or why it failed.
fn result_of(done: Option<&Value>) -> Value {
    let Some(done) = done.filter(|d| d.is_object()) else { return failure(NO_RESULT, Value::Null, Value::Null) };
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

/// `jsrt.check_syntax`: syntax errors in a Custom code module, without running any of it
/// (it is compiled as the module it runs as, never evaluated).
pub fn check_syntax(code: &str) -> Vec<Value> {
    let script = strip_exports(code);
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("custom-code-check".into()).spawn(move || {
        let compiled = || -> Result<Option<String>, rquickjs::Error> {
            let runtime = Runtime::new()?;
            runtime.set_memory_limit(64 * 1024 * 1024);
            let context = Context::full(&runtime)?;
            Ok(context.with(|ctx| Module::declare(ctx.clone(), FILE_NAME, script).err().map(|e| caught(&ctx, e))))
        };
        let _ = tx.send(compiled().unwrap_or_else(|e| Some(e.to_string())));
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
    let (line, col) = place(&why);
    let message = why.lines().next().unwrap_or("failed").to_string();
    vec![json!({"line": line.as_i64().unwrap_or(1).max(1), "col": col.as_i64().unwrap_or(1).max(1), "message": sanitize(&message, 300), "severity": "error"})]
}

/// `jsrt.run`: run a Custom code module's `run(input, ducky)` in a fresh runtime. Blocks
/// the caller (a runner thread) until it ends; `cancel` set ends it within ~50 ms.
pub fn run(code: &str, setup: Settings, host: Box<dyn Host>, cancel: Arc<AtomicBool>) -> Value {
    let started = Instant::now();
    let (done_tx, done_rx) = mpsc::channel();
    let code = code.to_string();
    let worker_cancel = cancel.clone();
    let spawned = std::thread::Builder::new().name("custom-code".into()).stack_size(WORKER_STACK).spawn(move || {
        let _ = done_tx.send(work(code, setup, host, worker_cancel));
    });
    if let Err(why) = spawned {
        return json!({"ok": false, "value": null, "log": "", "error": {"message": sanitize(&why.to_string(), 300), "line": null, "col": null}, "stopped": false, "ms": 0});
    }
    let mut stopped = false;
    let (outcome, log) = loop {
        match done_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(out) => break out,
            Err(mpsc::RecvTimeoutError::Disconnected) => break (failure(NO_RESULT, Value::Null, Value::Null), String::new()),
            // The interrupt handler sees the flag; a host call in progress ends on its own.
            Err(mpsc::RecvTimeoutError::Timeout) if cancel.load(Ordering::SeqCst) && !stopped => {
                stopped = true;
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

    /// `tool` answers its name and arguments; anything else fails.
    struct Echo;

    impl Host for Echo {
        fn call(&mut self, name: &str, args: Vec<Value>) -> Result<Value, String> {
            match name {
                "tool" => Ok(json!({"tool": args[0], "args": args[1]})),
                _ => Err(format!("no {name} here")),
            }
        }
    }

    fn go(code: &str) -> Value {
        let setup = Settings { input: json!({"n": 2}), settings: json!({"k": "v"}), nodes: json!({}), run_info: json!({}), memory_mb: 32, timeout_s: 0 };
        run(code, setup, Box::new(Echo), Arc::new(AtomicBool::new(false)))
    }

    #[test]
    fn a_script_returns_its_object_and_its_log() {
        let out = go("export const node = {};\nexport default async function run(input, ducky) {\n  ducky.log('hi', {a: 1});\n  return { doubled: input.n * 2, k: ducky.settings.k };\n}");
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["value"], json!({"doubled": 4, "k": "v"}));
        assert_eq!(out["log"], json!("hi {\"a\":1}"));
    }

    #[test]
    fn a_tool_call_goes_through_the_host() {
        let out = go("export default async function run(input, ducky) {\n  const got = await ducky.tool('ping', {x: 1});\n  let refused = '';\n  try { await ducky.builtin('nope'); } catch (e) { refused = e.message; }\n  return { got, refused };\n}");
        assert_eq!(out["value"], json!({"got": {"tool": "ping", "args": {"x": 1}}, "refused": "no builtin here"}), "{out}");
    }

    #[test]
    fn a_thrown_error_names_its_line() {
        let out = go("export default async function run() {\n  const a = 1;\n  throw new Error('broke here');\n}");
        assert_eq!(out["ok"], json!(false));
        assert_eq!(out["error"]["message"], json!("broke here"), "{out}");
        assert_eq!(out["error"]["line"], json!(3), "{out}");
    }

    #[test]
    fn code_from_strings_is_refused() {
        let out = go("export default async function run() {\n  for (const make of [() => eval('1'), () => Function('return 1')(), () => (async function () {}).constructor('')]) {\n    try { make(); return { ran: true }; } catch (e) {}\n  }\n  return { ran: false };\n}");
        assert_eq!(out["value"], json!({"ran": false}), "{out}");
    }

    #[test]
    fn stop_ends_an_endless_loop() {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            flag.store(true, Ordering::SeqCst);
        });
        let setup = Settings { input: json!({}), settings: json!({}), nodes: json!({}), run_info: json!({}), memory_mb: 32, timeout_s: 0 };
        let out = run("export default async function run() { while (true) {} }", setup, Box::new(Echo), cancel);
        assert_eq!((out["ok"].clone(), out["stopped"].clone()), (json!(false), json!(true)), "{out}");
    }

    #[test]
    fn a_runaway_loop_times_out_and_deep_recursion_fails_cleanly() {
        let setup = |timeout_s| Settings { input: json!({}), settings: json!({}), nodes: json!({}), run_info: json!({}), memory_mb: 32, timeout_s };
        let started = Instant::now();
        let out = run("export default async function run() { while (true) {} }", setup(1), Box::new(Echo), Arc::new(AtomicBool::new(false)));
        assert!(started.elapsed() < Duration::from_secs(10), "the loop ended by itself");
        assert_eq!((out["ok"].clone(), out["stopped"].clone()), (json!(false), json!(false)), "{out}");
        assert!(out["error"]["message"].as_str().unwrap_or_default().starts_with("Timed out"), "{out}");
        let out = run("export default async function run() { function f() { return f() + 1; } return { n: f() }; }", setup(0), Box::new(Echo), Arc::new(AtomicBool::new(false)));
        assert_eq!(out["ok"], json!(false), "{out}");
        assert!(!out["error"]["message"].as_str().unwrap_or_default().is_empty(), "{out}");
        // The backend is still up: another run works.
        assert_eq!(go("export default async function run(input) { return { n: input.n }; }")["ok"], json!(true));
    }

    /// A loop that awaits queues one short job after another: Stop and the time limit end it
    /// too, though the engine drains its queue in one call.
    #[test]
    fn an_endless_chain_of_awaits_ends_on_stop_and_at_the_limit() {
        let setup = |timeout_s, memory_mb| Settings { input: json!({}), settings: json!({}), nodes: json!({}), run_info: json!({}), memory_mb, timeout_s };
        for code in [
            "export default async function run() { while (true) await null; }",
            "export default async function run() { const step = () => Promise.resolve().then(step); await step(); }",
        ] {
            let cancel = Arc::new(AtomicBool::new(false));
            let flag = cancel.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                flag.store(true, Ordering::SeqCst);
            });
            let started = Instant::now();
            // The second one keeps every step's promise: with 32 MB it could end before the Stop.
            let out = run(code, setup(0, MEMORY_MB), Box::new(Echo), cancel);
            assert_eq!((out["ok"].clone(), out["stopped"].clone()), (json!(false), json!(true)), "{code}: {out}");
            assert!(started.elapsed() < Duration::from_secs(10), "{code}: Stop took {:?}", started.elapsed());
            let started = Instant::now();
            let out = run(code, setup(1, 32), Box::new(Echo), Arc::new(AtomicBool::new(false)));
            assert!(started.elapsed() < Duration::from_secs(20), "{code}: the limit took {:?}", started.elapsed());
            let said = out["error"]["message"].as_str().unwrap_or_default();
            // Here it may reach the memory cap first.
            assert!(said.starts_with("Timed out") || said.starts_with("Out of memory"), "{code}: {out}");
        }
        // A step that throws doesn't end the others.
        let out = go("export default async function run() { let n = 0; Promise.reject(new Error('lost')); for (let i = 0; i < 3; i++) { await null; n++; } return { n }; }");
        assert_eq!(out["value"], json!({"n": 3}), "{out}");
    }

    #[test]
    fn the_memory_cap_ends_a_run() {
        let out = go("export default async function run() { const all = []; while (true) all.push('x'.repeat(1 << 16) + all.length); }");
        assert_eq!(out["error"]["message"], json!("Out of memory: custom code may use at most 32 MB."), "{out}");
    }

    /// Where the last byte goes decides how the engine fails: an error, null, or a promise that
    /// never settles. Every one of them has to read as the memory cap.
    #[test]
    fn a_chain_of_promises_at_the_memory_cap_says_so() {
        for pad in 0..12 {
            let code = format!("const pad = new ArrayBuffer({}); export default async function run() {{ const step = () => Promise.resolve().then(step); await step(); return {{ n: pad.byteLength }}; }}", pad * 40_009);
            let setup = Settings { input: json!({}), settings: json!({}), nodes: json!({}), run_info: json!({}), memory_mb: 16, timeout_s: 3 };
            let out = run(&code, setup, Box::new(Echo), Arc::new(AtomicBool::new(false)));
            let said = out["error"]["message"].as_str().unwrap_or_default();
            assert!(said.starts_with("Out of memory") || said.starts_with("Timed out"), "pad {pad}: {out}");
        }
        // The code's own null, and a promise nobody settles, are not the memory's fault.
        assert_eq!(go("export default async function run() { throw null; }")["error"]["message"], json!("null"));
        assert_eq!(go("export default async function run() { await new Promise(() => {}); }")["error"]["message"], json!(NO_RESULT));
    }

    #[test]
    fn syntax_errors_name_their_place_and_nothing_runs() {
        assert!(check_syntax("export default async function run() { return {}; }").is_empty());
        let problems = check_syntax("export default async function run() {\n  return {;\n}");
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0]["line"], json!(2), "{problems:?}");
        assert_eq!(problems[0]["severity"], json!("error"));
    }
}
