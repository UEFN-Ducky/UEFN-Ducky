//! Check a Custom code node's JavaScript without running it (`automations/code_check.py`).
//!
//! The `node` declaration (its pins, settings and the tools it may call) is read here as a
//! plain literal, so a save never runs anyone's code. `check` also refuses what the sandbox
//! doesn't have (modules, network, eval) and asks V8 for syntax errors. Problems carry
//! 1-based line and column numbers so the editor can underline them.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::graph::{clean_pins, PIN_TYPES};
use super::js;
use crate::store::pyjson::repr;

pub const MAX_NODE_BYTES: usize = 64 * 1024;
pub const MAX_WORKFLOW_BYTES: usize = 256 * 1024;
const KINDS: [&str; 2] = ["step", "value"];
pub const FIELD_TYPES: [&str; 10] = ["text", "textarea", "number", "boolean", "select", "model", "file", "folder", "project", "ducky"];
const TOP_KEYS: [&str; 6] = ["kind", "inputs", "outputs", "settings", "tools", "builtins"];
const PIN_KEYS: [&str; 6] = ["id", "label", "type", "required", "description", "default"];
const FIELD_KEYS: [&str; 6] = ["id", "label", "type", "default", "options", "description"];
const REGEX_AFTER_WORDS: [&str; 14] = ["return", "typeof", "case", "do", "else", "in", "of", "new", "delete", "void", "throw", "yield", "await", "instanceof"];

/// Node types that steer the run (starts, loops, branches, ends) or show it: code can't run
/// them through `ducky.builtin`, and their Code tab is read-only.
pub const FLOW_TYPES: [&str; 17] = [
    "start.manual", "start.cron", "start.chat", "spotlight.step", "spotlight.closed", "flow.input", "flow.output", "flow.end", "flow.foreach", "flow.repeat", "flow.branch", "logic.if",
    "workflow.call", "fortnite.servers", "pipeline.finish", "util.preview", "code.js",
];
/// `NOT_BUILTINS`: built-ins code can't run through `ducky.builtin` either, and why.
pub const NOT_BUILTINS: [(&str, &str); 1] = [("tool.call", "tool.call can't run through ducky.builtin: call tools with ducky.tool and list each one in node.tools.")];

static WORDISH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][\w\-]*$").expect("wordish"));
static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[+-]?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?").expect("number"));
static NODE_DECL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bexport const node\s*=").expect("node decl"));
static RUN_DECL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bexport default (?:async )?function run\s*\(").expect("run decl"));
static EXPORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bexport\b").expect("export"));
static NEW_BEFORE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bnew\s+$").expect("new"));
static BANNED: LazyLock<Vec<(Regex, bool, &str)>> = LazyLock::new(|| {
    [
        (r"\bimport\b", "import isn't available: custom code can't load modules. Call tools with ducky.tool."),
        (r"\brequire\s*\(", "require() isn't available: custom code can't load modules. Call tools with ducky.tool."),
        (r"\bfetch\s*\(", "fetch() isn't available: custom code has no network. Call an MCP tool with ducky.tool."),
        (r"\bprocess\s*\.", "process isn't available in custom code."),
        (r"\beval\s*\(", "eval() is turned off in custom code."),
        (r"\bnew\s+Function\b", "new Function is turned off in custom code."),
        (r"\bFunction\s*\(", "Function() is turned off in custom code."),
        (r"\bWebAssembly\b", "WebAssembly isn't available in custom code."),
    ]
    .into_iter()
    .map(|(p, m)| (Regex::new(p).expect("banned"), p.starts_with(r"\bFunction"), m))
    .collect()
});

pub fn code_sha(code: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(code.as_bytes()))
}

pub fn code_bytes(code: &str) -> usize {
    code.len()
}

/// (line, column), 1-based, of the end of `before` (the text up to a place).
fn place(before: &str) -> (usize, usize) {
    let line = before.matches('\n').count() + 1;
    let col = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    (line, col)
}

fn problem_at(before: &str, message: &str, severity: &str) -> Value {
    let (line, col) = place(before);
    json!({"line": line, "col": col, "message": message, "severity": severity})
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || c == '$'
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The identifier starting at `i`, as its end.
fn ident_end(chars: &[char], i: usize) -> Option<usize> {
    if !chars.get(i).copied().is_some_and(is_ident_start) {
        return None;
    }
    let mut j = i + 1;
    while chars.get(j).copied().is_some_and(is_ident) {
        j += 1;
    }
    Some(j)
}

// --------------------------------------------------------------------------- masking

/// `mask`: comments, string and regex contents blanked (same length in chars, same
/// newlines), so a search for `fetch(` never trips on a log message. Code inside a template
/// literal's `${...}` stays.
pub fn mask(code: &str) -> String {
    let src: Vec<char> = code.chars().collect();
    let n = src.len();
    let mut out = src.clone();
    let blank = |out: &mut Vec<char>, a: usize, b: usize| {
        for c in out.iter_mut().take(b.min(n)).skip(a) {
            if *c != '\r' && *c != '\n' {
                *c = ' ';
            }
        }
    };
    let starts = |i: usize, s: &str| s.chars().enumerate().all(|(k, c)| src.get(i + k) == Some(&c));
    let mut modes = vec!["code"];
    let mut braces = vec![0i64];
    let mut prev = String::new();
    let mut i = 0;
    while i < n {
        let ch = src[i];
        if *modes.last().unwrap_or(&"code") == "tpl" {
            if ch == '\\' {
                blank(&mut out, i, i + 2);
                i += 2;
            } else if ch == '`' {
                modes.pop();
                prev = "`".into();
                i += 1;
            } else if starts(i, "${") {
                modes.push("code");
                braces.push(0);
                prev = "(".into();
                i += 2;
            } else {
                blank(&mut out, i, i + 1);
                i += 1;
            }
            continue;
        }
        if starts(i, "//") {
            let end = (i..n).find(|&k| src[k] == '\n').unwrap_or(n);
            blank(&mut out, i, end);
            i = end;
            continue;
        }
        if starts(i, "/*") {
            let end = (i + 2..n.saturating_sub(1)).find(|&k| src[k] == '*' && src[k + 1] == '/').map(|k| k + 2).unwrap_or(n);
            blank(&mut out, i, end);
            i = end;
            continue;
        }
        if ch == '\'' || ch == '"' {
            let mut j = i + 1;
            while j < n && src[j] != ch && src[j] != '\n' {
                j += if src[j] == '\\' { 2 } else { 1 };
            }
            blank(&mut out, i + 1, j);
            prev = ch.to_string();
            i = (j + 1).min(n);
            continue;
        }
        if ch == '`' {
            modes.push("tpl");
            i += 1;
            continue;
        }
        if ch == '/' && (prev.is_empty() || (prev.chars().count() == 1 && "(,=:[!&|?{};+-*%<>~^".contains(prev.as_str())) || REGEX_AFTER_WORDS.contains(&prev.as_str())) {
            let (mut j, mut in_class) = (i + 1, false);
            while j < n && src[j] != '\n' {
                match src[j] {
                    '\\' => {
                        j += 2;
                        continue;
                    }
                    '[' => in_class = true,
                    ']' => in_class = false,
                    '/' if !in_class => break,
                    _ => {}
                }
                j += 1;
            }
            blank(&mut out, i + 1, j);
            i = (j + 1).min(n);
            while i < n && (src[i].is_alphanumeric() || src[i] == '_') {
                i += 1;
            }
            prev = "/".into();
            continue;
        }
        if ch.is_alphabetic() || ch == '_' || ch == '$' {
            if let Some(end) = ident_end(&src, i) {
                prev = src[i..end].iter().collect();
                i = end;
                continue;
            }
        }
        if ch == '{' {
            if let Some(b) = braces.last_mut() {
                *b += 1;
            }
        } else if ch == '}' {
            if braces.last() == Some(&0) && modes.len() > 1 {
                modes.pop();
                braces.pop();
                prev = "x".into();
                i += 1;
                continue;
            }
            if let Some(b) = braces.last_mut() {
                *b -= 1;
            }
        }
        if !ch.is_whitespace() {
            prev = if ch.is_ascii_digit() || ch == ')' || ch == ']' { "x".into() } else { ch.to_string() };
        }
        i += 1;
    }
    out.into_iter().collect()
}

// --------------------------------------------------------------------------- the node literal

/// A parsed literal with where each part starts (char index in the code).
#[derive(Clone, Debug)]
enum Lit {
    Obj(usize, Vec<(String, usize, Lit)>),
    Arr(usize, Vec<(usize, Lit)>),
    Val(Value),
}

impl Lit {
    fn plain(&self) -> Value {
        match self {
            Lit::Obj(_, items) => Value::Object(items.iter().map(|(k, _, v)| (k.clone(), v.plain())).collect::<Map<_, _>>()),
            Lit::Arr(_, items) => Value::Array(items.iter().map(|(_, v)| v.plain()).collect()),
            Lit::Val(v) => v.clone(),
        }
    }

    fn pos(&self) -> usize {
        match self {
            Lit::Obj(p, _) | Lit::Arr(p, _) => *p,
            Lit::Val(_) => 0,
        }
    }

    fn get(&self, key: &str) -> Option<&Lit> {
        match self {
            Lit::Obj(_, items) => items.iter().find(|(k, ..)| k == key).map(|(_, _, v)| v),
            _ => None,
        }
    }

    fn key_at(&self, key: &str) -> usize {
        match self {
            Lit::Obj(p, items) => items.iter().find(|(k, ..)| k == key).map(|(_, at, _)| *at).unwrap_or(*p),
            other => other.pos(),
        }
    }

    fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
}

struct Reader<'a> {
    text: &'a [char],
    i: usize,
}

type Read<T> = Result<T, (String, usize)>;

impl Reader<'_> {
    fn fail<T>(&self, message: impl Into<String>) -> Read<T> {
        Err((message.into(), self.i))
    }

    fn peek(&self) -> Option<char> {
        self.text.get(self.i).copied()
    }

    fn starts(&self, s: &str) -> bool {
        s.chars().enumerate().all(|(k, c)| self.text.get(self.i + k) == Some(&c))
    }

    fn ws(&mut self) -> Read<()> {
        while let Some(c) = self.peek() {
            if c.is_whitespace() {
                self.i += 1;
            } else if self.starts("//") {
                self.i = (self.i..self.text.len()).find(|&k| self.text[k] == '\n').unwrap_or(self.text.len());
            } else if self.starts("/*") {
                match (self.i + 2..self.text.len().saturating_sub(1)).find(|&k| self.text[k] == '*' && self.text[k + 1] == '/') {
                    Some(end) => self.i = end + 2,
                    None => return self.fail("This comment is never closed with */."),
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    fn value(&mut self) -> Read<Lit> {
        self.ws()?;
        let Some(ch) = self.peek() else { return self.fail("node ends too early: close every { and [.") };
        match ch {
            '{' => return self.obj(),
            '[' => return self.arr(),
            '\'' | '"' => return Ok(Lit::Val(json!(self.string()?))),
            '`' => return self.fail("Use plain quotes in node, not a template literal (`...`): node is read without running it."),
            _ => {}
        }
        if self.starts("...") {
            return self.fail("node can't use ... (spread): write every value out.");
        }
        if ch.is_ascii_digit() || "+-.".contains(ch) {
            return self.number();
        }
        if let Some(end) = ident_end(self.text, self.i) {
            let name: String = self.text[self.i..end].iter().collect();
            let found = match name.as_str() {
                "true" => json!(true),
                "false" => json!(false),
                "null" => Value::Null,
                _ => return self.fail(format!("node can only hold plain values, and {name} is a name (node is read without running the code).")),
            };
            self.i = end;
            return Ok(Lit::Val(found));
        }
        self.fail(format!("Unexpected {} in node.", repr(&json!(ch.to_string()))))
    }

    fn number(&mut self) -> Read<Lit> {
        let rest: String = self.text[self.i..].iter().take(80).collect();
        let Some(found) = NUMBER.find(&rest) else { return self.fail("This isn't a number.") };
        let raw = found.as_str().to_string();
        self.i += raw.chars().count();
        if self.peek().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '$') {
            return self.fail("node holds plain decimal numbers only.");
        }
        let value = if raw.contains(['.', 'e', 'E']) {
            raw.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map(Value::Number).unwrap_or(Value::Null)
        } else {
            raw.trim_start_matches('+').parse::<i64>().map(Value::from).unwrap_or_else(|_| raw.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map(Value::Number).unwrap_or(Value::Null))
        };
        Ok(Lit::Val(value))
    }

    fn string(&mut self) -> Read<String> {
        let quote = self.text[self.i];
        let start = self.i;
        self.i += 1;
        let mut parts = String::new();
        loop {
            let Some(ch) = self.peek().filter(|c| *c != '\n') else { return Err(("This string isn't closed on its line.".into(), start)) };
            if ch == quote {
                self.i += 1;
                return Ok(parts);
            }
            if ch != '\\' {
                parts.push(ch);
                self.i += 1;
                continue;
            }
            let nxt = self.text.get(self.i + 1).copied();
            match nxt {
                Some('\n') => self.i += 2,
                Some('\r') if self.text.get(self.i + 2) == Some(&'\n') => self.i += 3,
                Some('u') => {
                    let digits: String = if self.text.get(self.i + 2) == Some(&'{') {
                        match (self.i + 3..self.text.len()).find(|&k| self.text[k] == '}') {
                            Some(end) => {
                                let d = self.text[self.i + 3..end].iter().collect();
                                self.i = end + 1;
                                d
                            }
                            None => String::new(),
                        }
                    } else {
                        let d = self.text.iter().skip(self.i + 2).take(4).collect();
                        self.i += 6;
                        d
                    };
                    match u32::from_str_radix(&digits, 16).ok().and_then(char::from_u32) {
                        Some(c) => parts.push(c),
                        None => return self.fail("Bad \\u escape in this string."),
                    }
                }
                Some('x') => {
                    let digits: String = self.text.iter().skip(self.i + 2).take(2).collect();
                    match u32::from_str_radix(&digits, 16).ok().and_then(char::from_u32) {
                        Some(c) if digits.len() == 2 => parts.push(c),
                        _ => return self.fail("Bad \\x escape in this string."),
                    }
                    self.i += 4;
                }
                other => {
                    let c = other.unwrap_or_default();
                    parts.push(match c {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        'b' => '\u{8}',
                        'f' => '\u{c}',
                        'v' => '\u{b}',
                        '0' => '\0',
                        other => other,
                    });
                    self.i += 2;
                }
            }
        }
    }

    fn key(&mut self) -> Read<(String, usize)> {
        self.ws()?;
        let at = self.i;
        match self.peek() {
            Some('\'' | '"') => return Ok((self.string()?, at)),
            Some('[') => return self.fail("node can't use computed keys ([...]): write the key out."),
            _ => {}
        }
        if self.starts("...") {
            return self.fail("node can't use ... (spread): write every value out.");
        }
        let Some(end) = ident_end(self.text, self.i) else { return self.fail("Expected a key here.") };
        let key = self.text[self.i..end].iter().collect();
        self.i = end;
        Ok((key, at))
    }

    fn obj(&mut self) -> Read<Lit> {
        let pos = self.i;
        let mut items: Vec<(String, usize, Lit)> = Vec::new();
        self.i += 1;
        loop {
            self.ws()?;
            if self.peek() == Some('}') {
                self.i += 1;
                return Ok(Lit::Obj(pos, items));
            }
            let (key, at) = self.key()?;
            self.ws()?;
            if self.peek() != Some(':') {
                return self.fail(format!("Expected : after {key}."));
            }
            self.i += 1;
            if items.iter().any(|(k, ..)| *k == key) {
                return Err((format!("{key} appears twice."), at));
            }
            let value = self.value()?;
            items.push((key, at, value));
            self.ws()?;
            match self.peek() {
                Some(',') => self.i += 1,
                Some('}') => {}
                _ => return self.fail("Expected , or } here."),
            }
        }
    }

    fn arr(&mut self) -> Read<Lit> {
        let pos = self.i;
        let mut items: Vec<(usize, Lit)> = Vec::new();
        self.i += 1;
        loop {
            self.ws()?;
            if self.peek() == Some(']') {
                self.i += 1;
                return Ok(Lit::Arr(pos, items));
            }
            let at = self.i;
            items.push((at, self.value()?));
            self.ws()?;
            match self.peek() {
                Some(',') => self.i += 1,
                Some(']') => {}
                _ => return self.fail("Expected , or ] here."),
            }
        }
    }
}

fn char_index(text: &str, byte: usize) -> usize {
    text[..byte].chars().count()
}

/// The text before char index `index` (for its line and column).
fn before(chars: &[char], index: usize) -> String {
    chars[..index.min(chars.len())].iter().collect()
}

/// `parse_declaration`: the `node` literal, or the problem with it.
fn parse_literal(code: &str, masked: &str) -> Result<Lit, Value> {
    let chars: Vec<char> = code.chars().collect();
    let Some(found) = NODE_DECL.find(masked) else {
        return Err(problem_at("", "Declare the node: export const node = { kind, inputs, outputs, settings, tools, builtins };", "error"));
    };
    let mut reader = Reader { text: &chars, i: char_index(masked, found.end()) };
    let read = (|| {
        reader.ws()?;
        if reader.peek() != Some('{') {
            return reader.fail("node must be a plain object: export const node = { ... };");
        }
        let raw = reader.value()?;
        reader.ws()?;
        if reader.peek().is_some_and(|c| ".+-*/%?[(`&|=<>,".contains(c)) {
            return reader.fail("node must be a plain { ... } literal, with nothing after it but ;");
        }
        Ok(raw)
    })();
    read.map_err(|(message, index)| problem_at(&before(&chars, index), &message, "error"))
}

/// `parse_declaration` as plain data.
pub fn parse_declaration(code: &str) -> (Option<Value>, Vec<Value>) {
    match parse_literal(code, &mask(code)) {
        Ok(raw) => (Some(raw.plain()), Vec::new()),
        Err(problem) => (None, vec![problem]),
    }
}

/// `_declaration`: validate the parsed literal.
fn declaration(raw: &Lit, chars: &[char]) -> (Value, Vec<Value>) {
    let mut problems: Vec<Value> = Vec::new();
    let mut err = |index: usize, message: String, severity: &str| problems.push(problem_at(&before(chars, index), &message, severity));
    let Lit::Obj(_, top) = raw else { return (Value::Null, problems) };
    for (key, at, _) in top {
        if !TOP_KEYS.contains(&key.as_str()) {
            err(*at, format!("node has no {}; it takes {}.", repr(&json!(key)), TOP_KEYS.join(", ")), "warning");
        }
    }
    let mut kind = raw.get("kind").map(Lit::plain).unwrap_or_else(|| json!("step"));
    if !kind.as_str().is_some_and(|k| KINDS.contains(&k)) {
        err(raw.key_at("kind"), "kind is \"step\" (white pins, runs in line) or \"value\" (runs when its value is needed).".into(), "error");
        kind = json!("step");
    }
    let mut rows = |key: &str, err: &mut dyn FnMut(usize, String, &str)| -> Vec<(usize, Lit)> {
        match raw.get(key) {
            None => Vec::new(),
            Some(Lit::Arr(_, items)) => items.clone(),
            Some(_) => {
                err(raw.key_at(key), format!("{key} must be a list [...]."), "error");
                Vec::new()
            }
        }
    };
    let mut pins = |key: &str, err: &mut dyn FnMut(usize, String, &str)| -> Vec<Value> {
        let mut out: Vec<Value> = Vec::new();
        for (index, row) in rows(key, err) {
            if !matches!(row, Lit::Obj(..)) {
                err(index, format!("Each of {key} is an object like {{ id: \"text\", type: \"text\", label: \"Text\" }}."), "error");
                continue;
            }
            let plain = row.plain();
            let pid = plain.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
            if pid.trim().is_empty() {
                err(if row.has("id") { row.key_at("id") } else { index }, format!("Each of {key} needs an id."), "error");
                continue;
            }
            if out.iter().any(|p| p["id"] == pid.as_str()) {
                err(row.key_at("id"), format!("{key} has {} twice.", repr(&json!(pid))), "error");
                continue;
            }
            if !WORDISH.is_match(&pid) {
                err(row.key_at("id"), format!("{} can't be used in {{{{nodes.<id>.<pin>}}}} placeholders; use letters, digits, _ and -.", repr(&json!(pid))), "warning");
            }
            if !plain.get("type").and_then(Value::as_str).is_some_and(|t| PIN_TYPES.contains(&t)) {
                err(if row.has("type") { row.key_at("type") } else { index }, format!("{pid}: type is one of {}.", PIN_TYPES.join(", ")), "error");
            }
            if plain.get("label").is_some_and(|l| !l.is_string()) {
                err(row.key_at("label"), format!("{pid}: label is text."), "error");
            }
            if plain.get("required").is_some_and(|r| !r.is_boolean()) {
                err(row.key_at("required"), format!("{pid}: required is true or false."), "error");
            }
            if let Lit::Obj(_, items) = &row {
                for (extra, at, _) in items {
                    if !PIN_KEYS.contains(&extra.as_str()) {
                        err(*at, format!("{pid}: pins take {}, not {}.", PIN_KEYS.join(", "), repr(&json!(extra))), "warning");
                    }
                }
            }
            out.push(plain);
        }
        out
    };
    let mut sink = |index: usize, message: String, severity: &str| err(index, message, severity);
    let inputs = pins("inputs", &mut sink);
    let outputs = pins("outputs", &mut sink);
    let mut settings: Vec<Value> = Vec::new();
    for (index, row) in rows("settings", &mut sink) {
        if !matches!(row, Lit::Obj(..)) {
            sink(index, "Each setting is an object like { id: \"timeout\", type: \"number\", label: \"Timeout (s)\" }.".into(), "error");
            continue;
        }
        let plain = row.plain();
        let fid = plain.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
        if fid.trim().is_empty() {
            sink(if row.has("id") { row.key_at("id") } else { index }, "Each setting needs an id.".into(), "error");
            continue;
        }
        if settings.iter().any(|f| f["id"] == fid.as_str()) {
            sink(row.key_at("id"), format!("settings has {} twice.", repr(&json!(fid))), "error");
            continue;
        }
        let mut ftype = plain.get("type").and_then(Value::as_str).unwrap_or_default().to_string();
        if !FIELD_TYPES.contains(&ftype.as_str()) {
            sink(if row.has("type") { row.key_at("type") } else { index }, format!("{fid}: type is one of {}.", FIELD_TYPES.join(", ")), "error");
            ftype = "text".into();
        }
        let label = match plain.get("label") {
            Some(l) if crate::store::pyjson::truthy(l) => crate::store::pyjson::pystr(l),
            _ => fid.clone(),
        };
        let mut field = json!({"id": fid, "label": label, "type": ftype});
        if let Some(default) = plain.get("default") {
            field["default"] = default.clone();
        }
        if plain.get("description").is_some_and(crate::store::pyjson::truthy) {
            field["description"] = json!(crate::store::pyjson::pystr(&plain["description"]));
        }
        if let Some(options) = plain.get("options").filter(|o| !o.is_null()) {
            let mut clean: Vec<Value> = Vec::new();
            for opt in options.as_array().into_iter().flatten() {
                match opt {
                    Value::String(s) if !s.trim().is_empty() => clean.push(json!({"id": s, "label": s})),
                    Value::Object(o) => {
                        let id = [o.get("id"), o.get("value")].into_iter().flatten().find(|v| crate::store::pyjson::truthy(v));
                        if let Some(id) = id {
                            let oid = crate::store::pyjson::pystr(id);
                            let label = o.get("label").filter(|l| crate::store::pyjson::truthy(l)).map(crate::store::pyjson::pystr).unwrap_or_else(|| oid.clone());
                            clean.push(json!({"id": oid, "label": label}));
                        }
                    }
                    _ => {}
                }
            }
            if options.as_array().is_none_or(|a| a.len() != clean.len()) {
                sink(row.key_at("options"), format!("{fid}: options are [\"a\", \"b\"] or [{{ id: \"a\", label: \"A\" }}]."), "error");
            }
            field["options"] = json!(clean);
        }
        if ftype == "select" && !field.get("options").is_some_and(crate::store::pyjson::truthy) {
            sink(row.key_at("type"), format!("{fid}: a select needs options."), "warning");
        }
        if let Lit::Obj(_, items) = &row {
            for (extra, at, _) in items {
                if !FIELD_KEYS.contains(&extra.as_str()) {
                    sink(*at, format!("{fid}: settings take {}, not {}.", FIELD_KEYS.join(", "), repr(&json!(extra))), "warning");
                }
            }
        }
        settings.push(field);
    }
    let mut names = |key: &str, sink: &mut dyn FnMut(usize, String, &str)| -> Vec<(usize, String)> {
        let mut out: Vec<(usize, String)> = Vec::new();
        for (index, item) in rows(key, sink) {
            match item.plain() {
                Value::String(s) if !s.trim().is_empty() => {
                    if !out.iter().any(|(_, n)| *n == s) {
                        out.push((index, s));
                    }
                }
                _ => sink(index, format!("Each of {key} is a name in quotes."), "error"),
            }
        }
        out
    };
    let tools = names("tools", &mut sink);
    let builtins = names("builtins", &mut sink);
    for (index, name) in &builtins {
        if FLOW_TYPES.contains(&name.as_str()) {
            sink(*index, format!("{name} chooses where a workflow goes (or starts or ends one), so code can't run it."), "error");
        } else if let Some((_, why)) = NOT_BUILTINS.iter().find(|(t, _)| t == name) {
            sink(*index, why.to_string(), "error");
        }
    }
    let decl = json!({
        "kind": kind, "inputs": inputs, "outputs": outputs, "settings": settings,
        "tools": tools.into_iter().map(|(_, n)| n).collect::<Vec<_>>(), "builtins": builtins.into_iter().map(|(_, n)| n).collect::<Vec<_>>(),
    });
    (decl, problems)
}

/// `_is_property`: a property named like a banned global (`x.fetch`, `{ import: 1 }`).
fn is_property(masked: &str, start: usize) -> bool {
    let before = masked[..start].trim_end();
    if before.ends_with('.') && !before.ends_with("...") {
        return true;
    }
    let chars: Vec<char> = masked[start..].chars().take(64).collect();
    match ident_end(&chars, 0) {
        Some(end) => {
            let rest: String = masked[start..].chars().skip(end).collect();
            rest.trim_start().starts_with(':') && !before.ends_with('?')
        }
        None => false,
    }
}

/// `check`: everything wrong with one node's code, plus what its declaration says.
pub fn check(code: &str) -> Value {
    let chars: Vec<char> = code.chars().collect();
    let mut problems: Vec<Value> = Vec::new();
    let size = code_bytes(code);
    if size > MAX_NODE_BYTES {
        problems.push(problem_at("", &format!("This code is {} KB; a node holds at most {} KB.", size / 1024, MAX_NODE_BYTES / 1024), "error"));
    }
    let masked = mask(code);
    for (pattern, is_function, message) in BANNED.iter() {
        for found in pattern.find_iter(&masked) {
            if *is_function && NEW_BEFORE.is_match(&masked[..found.start()]) {
                continue; // already reported as new Function
            }
            if is_property(&masked, found.start()) {
                continue;
            }
            problems.push(problem_at(&masked[..found.start()], message, "error"));
        }
    }
    let decls: Vec<_> = NODE_DECL.find_iter(&masked).collect();
    let runs: Vec<_> = RUN_DECL.find_iter(&masked).collect();
    for extra in decls.iter().skip(1) {
        problems.push(problem_at(&masked[..extra.start()], "node is declared twice; keep one export const node.", "error"));
    }
    if runs.is_empty() {
        problems.push(problem_at("", "Add the run function: export default async function run(input, ducky) { ... }", "error"));
    }
    for extra in runs.iter().skip(1) {
        problems.push(problem_at(&masked[..extra.start()], "run is declared twice; keep one export default function run.", "error"));
    }
    let declared: Vec<usize> = decls.iter().chain(runs.iter()).map(|m| m.start()).collect();
    for found in EXPORT.find_iter(&masked) {
        if !declared.contains(&found.start()) {
            problems.push(problem_at(&masked[..found.start()], "Only node and run are exported; remove this export.", "error"));
        }
    }
    let mut decl = Value::Null;
    match parse_literal(code, &masked) {
        Ok(raw) => {
            if matches!(raw, Lit::Obj(..)) {
                let (found, more) = declaration(&raw, &chars);
                decl = found;
                problems.extend(more);
            }
        }
        Err(problem) => problems.push(problem),
    }
    if size <= MAX_NODE_BYTES {
        problems.extend(js::check_syntax(code));
    }
    problems.sort_by_key(|p| (p["line"].as_u64().unwrap_or(1), p["col"].as_u64().unwrap_or(1)));
    let mut unique: Vec<Value> = Vec::new();
    for row in problems {
        if !unique.iter().any(|u| u["line"] == row["line"] && u["col"] == row["col"] && u["message"] == row["message"]) {
            unique.push(row);
        }
    }
    let ok = !unique.iter().any(|p| p["severity"] == "error");
    let pins = json!({"exec": decl.get("kind").and_then(Value::as_str).unwrap_or("step") == "step", "inputs": clean_pins(decl.get("inputs")), "outputs": clean_pins(decl.get("outputs"))});
    json!({
        "ok": ok,
        "problems": unique,
        "node": decl,
        "pins": pins,
        "settings_spec": decl.get("settings").cloned().unwrap_or_else(|| json!([])),
        "uses": {"tools": decl.get("tools").cloned().unwrap_or_else(|| json!([])), "builtins": decl.get("builtins").cloned().unwrap_or_else(|| json!([]))},
        "code_sha": code_sha(code),
    })
}

/// `code_node.declared`: what the save wrote into config when it is this code, else checked now.
pub fn declared(cfg: &Map<String, Value>, code: &str) -> Value {
    let sha = code_sha(code);
    let mut out = json!({
        "code_sha": sha,
        "pins": cfg.get("pins").filter(|p| p.is_object()).cloned().unwrap_or_else(|| json!({})),
        "settings_spec": cfg.get("settings_spec").filter(|p| p.is_array()).cloned().unwrap_or_else(|| json!([])),
        "uses": cfg.get("uses").filter(|p| p.is_object()).cloned().unwrap_or_else(|| json!({})),
    });
    if cfg.get("code_sha").and_then(Value::as_str) == Some(sha.as_str()) && cfg.get("pins").is_some_and(Value::is_object) {
        out["problems"] = cfg.get("problems").filter(|p| p.is_array()).cloned().unwrap_or_else(|| json!([]));
        return out;
    }
    let checked = check(code);
    out["problems"] = checked["problems"].clone();
    if checked["ok"] == true {
        for key in ["pins", "settings_spec", "uses"] {
            out[key] = checked[key].clone();
        }
    }
    out
}

/// `code_api.BLANK_CODE`: a new Custom code node's code.
pub const BLANK_CODE: &str = "// @ts-check
export const node = {
  kind: \"step\",
  inputs: [{ id: \"text\", type: \"text\", label: \"Text\" }],
  outputs: [{ id: \"text\", type: \"text\", label: \"Text\" }],
  settings: [],
  tools: [],
  builtins: [],
};

/** @param {Record<string, any>} input @param {import(\"ducky\").Ducky} ducky */
export default async function run(input, ducky) {
  ducky.log(\"Got\", input.text);
  return { text: input.text };
}
";

/// `store._with_code`: every Custom code node as saved: blank code filled in, its sha and
/// problems refreshed, its pins, settings and tools read from the code (kept from the last
/// good check while the code has errors). A node sent without its code but with the saved
/// code's sha keeps the saved code. Blocks (V8 checks the syntax): call it off the runtime.
pub fn with_code(mut graph: Value, before: &Value) -> Result<Value, String> {
    let old: Map<String, Value> = before["nodes"].as_array().into_iter().flatten().filter(|n| n["type"] == "code.js").map(|n| (crate::store::pyjson::pystr(&n["id"]), n["config"].clone())).collect();
    let mut total = 0;
    let mut values: Vec<String> = Vec::new();
    let Some(nodes) = graph.get_mut("nodes").and_then(Value::as_array_mut) else { return Ok(graph) };
    for node in nodes.iter_mut().filter(|n| n["type"] == "code.js") {
        let id = crate::store::pyjson::pystr(&node["id"]);
        let name = node.get("label").filter(|l| crate::store::pyjson::truthy(l)).map(crate::store::pyjson::pystr).unwrap_or_else(|| id.clone());
        let was = old.get(&id).cloned().unwrap_or_else(|| json!({}));
        if !node["config"].is_object() {
            node["config"] = json!({});
        }
        let cfg = node["config"].as_object_mut().ok_or("bad config")?;
        let mut code = match cfg.get("code") {
            Some(Value::String(code)) => code.clone(),
            _ => {
                let sha = cfg.get("code_sha").filter(|s| crate::store::pyjson::truthy(s)).map(crate::store::pyjson::pystr).unwrap_or_default();
                match was.get("code") {
                    Some(Value::String(saved)) if !sha.is_empty() && sha == crate::store::pyjson::pystr(&was["code_sha"]) => saved.clone(),
                    _ if !sha.is_empty() => return Err(format!("{name}: it came without its code and its code_sha isn't the saved one. Send the code, or read the workflow again for the current code_sha.")),
                    _ => String::new(),
                }
            }
        };
        if code.trim().is_empty() {
            code = BLANK_CODE.into();
        }
        let size = code_bytes(&code);
        if size > MAX_NODE_BYTES {
            return Err(format!("{name}: its code is {} KB; a node holds at most {} KB.", size / 1024, MAX_NODE_BYTES / 1024));
        }
        total += size;
        let checked = check(&code);
        cfg.insert("code".into(), json!(code));
        cfg.insert("code_sha".into(), checked["code_sha"].clone());
        cfg.insert("problems".into(), checked["problems"].clone());
        if checked["ok"] == true {
            for key in ["pins", "settings_spec", "uses"] {
                cfg.insert(key.into(), checked[key].clone());
            }
        } else {
            for (key, empty) in [("pins", json!({"exec": true, "inputs": [], "outputs": []})), ("settings_spec", json!([])), ("uses", json!({"tools": [], "builtins": []}))] {
                let kept = if was.get(key).is_some() { was[key].clone() } else { cfg.get(key).cloned().unwrap_or(Value::Null) };
                let same = (kept.is_object() && empty.is_object()) || (kept.is_array() && empty.is_array());
                cfg.insert(key.into(), if same { kept } else { empty });
            }
            let pins = cfg["pins"].clone();
            cfg.insert("pins".into(), json!({"exec": pins.get("exec") != Some(&Value::Bool(false)), "inputs": clean_pins(pins.get("inputs")), "outputs": clean_pins(pins.get("outputs"))}));
        }
        for key in ["settings", "inputs"] {
            if !cfg.get(key).is_some_and(Value::is_object) {
                cfg.insert(key.into(), json!({}));
            }
        }
        let spend = cfg.get("spend") == Some(&Value::Bool(true));
        cfg.insert("spend".into(), json!(spend));
        cfg.remove("code_lines");
        if cfg.contains_key("based_on") && !cfg["based_on"].get("type").is_some_and(crate::store::pyjson::truthy) {
            cfg.remove("based_on");
        }
        if cfg["pins"].get("exec") == Some(&Value::Bool(false)) {
            values.push(id);
        }
    }
    if total > MAX_WORKFLOW_BYTES {
        return Err(format!("This workflow holds {} KB of code; the most is {} KB.", total / 1024, MAX_WORKFLOW_BYTES / 1024));
    }
    // A value node has no white pins: a white wire on one would stop the run there.
    if !values.is_empty() {
        if let Some(edges) = graph.get_mut("edges").and_then(Value::as_array_mut) {
            edges.retain(|e| e["kind"] == "data" || !(values.contains(&crate::store::pyjson::pystr(&e["source"])) || values.contains(&crate::store::pyjson::pystr(&e["target"]))));
        }
    }
    Ok(graph)
}

/// `first_error`: "Line N: message" of the first error.
pub fn first_error(problems: &Value) -> String {
    problems.as_array().into_iter().flatten().find(|p| p["severity"] == "error").map(|p| format!("Line {}: {}", p["line"], crate::store::pyjson::pystr(&p["message"]))).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "export const node = {\n  kind: \"step\",\n  inputs: [{ id: \"text\", type: \"text\", label: \"Text\" }],\n  outputs: [{ id: \"text\", type: \"text\" }],\n  settings: [{ id: \"mode\", type: \"select\", options: [\"a\", { id: \"b\", label: \"B\" }] }],\n  tools: ['workspace_read_file'],\n  builtins: [], // trailing\n};\nexport default async function run(input, ducky) {\n  ducky.log(\"fetch(\" + `x ${input.text}`);\n  return { text: input.text };\n}\n";

    #[test]
    fn masks_strings_comments_and_regexes() {
        let masked = mask("a = 'fetch(' // eval(\nb = /x\\/y/g; `t ${c} u`");
        assert_eq!(masked.chars().count(), "a = 'fetch(' // eval(\nb = /x\\/y/g; `t ${c} u`".chars().count());
        assert!(!masked.contains("fetch") && !masked.contains("eval"));
        assert!(masked.contains("${c}"));
    }

    #[test]
    fn reads_the_node_literal() {
        let (decl, problems) = parse_declaration(GOOD);
        assert!(problems.is_empty(), "{problems:?}");
        let decl = decl.unwrap_or_default();
        assert_eq!(decl["tools"], json!(["workspace_read_file"]));
        let (_, problems) = parse_declaration("export const node = { kind: step };");
        assert_eq!(problems[0]["message"], "node can only hold plain values, and step is a name (node is read without running the code).");
        assert_eq!((problems[0]["line"].clone(), problems[0]["col"].clone()), (json!(1), json!(29)));
    }

    #[test]
    fn declaration_problems_like_python() {
        let code = "export const node = { kind: \"x\", inputs: [{ id: \"a\", type: \"nope\" }], builtins: [\"flow.end\", \"tool.call\"], extra: 1 };\nexport default function run() { return {}; }\nexport const x = 1;\nfetch(1); x.fetch(2); ({ import: 1 });";
        let masked = mask(code);
        let lit = parse_literal(code, &masked).unwrap_or(Lit::Val(Value::Null));
        let chars: Vec<char> = code.chars().collect();
        let (_, problems) = declaration(&lit, &chars);
        let messages: Vec<String> = problems.iter().map(|p| crate::store::pyjson::pystr(&p["message"])).collect();
        assert!(messages.iter().any(|m| m.starts_with("node has no 'extra'")));
        assert!(messages.iter().any(|m| m.starts_with("kind is \"step\"")));
        assert!(messages.iter().any(|m| m.starts_with("a: type is one of text, number")));
        assert!(messages.iter().any(|m| m.starts_with("flow.end chooses where")));
        assert!(messages.iter().any(|m| m.starts_with("tool.call can't run through")));
        let exports = EXPORT.find_iter(&masked).count();
        assert_eq!(exports, 3);
        let banned = BANNED.iter().map(|(p, _, _)| p.find_iter(&masked).filter(|m| !is_property(&masked, m.start())).count()).sum::<usize>();
        assert_eq!(banned, 1);
    }
}
