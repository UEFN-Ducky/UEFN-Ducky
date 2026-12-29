//! Several builds from one bake file.
//!
//! Reads `docker-bake.hcl`, `docker-bake.json` and the `build` parts of a Compose file (with
//! `x-bake`), merges them in Docker's order, shows the result, and builds each target through
//! `builds::image_build`, one after the other: a stage two targets share comes from the layer
//! cache the second time. A failed target stops only the ones that need it.
//!
//! **HCL.** Read on Dec 24 2026 in the bake files of docker/buildx, moby/buildkit, moby/moby
//! and jenkinsci/docker: variables (many with `null`), `${NAME}`, lists, maps, `a ? b : c`,
//! `==`, `&&`, `<`, a matrix, own `function` blocks in three of the four, and the functions
//! `equal`, `notequal`, `concat`, `flatten`, `contains`, `length`, `md5`, `parseint`,
//! `regexall`, `regex_replace`. All of these are read here, with a few plain ones beside them
//! ([`call`]). NOT read: `for` expressions, sums, `%{ }` directives, every other function
//! (`timestamp`, `formatdate`…). Each is named with its file and line, and stops only the
//! targets whose value needs it. A `validation` is named and not applied.
//!
//! **Values.** `var` beats the folder's `.env`, which beats a default. Ducky's own environment
//! is never read: a file an agent wrote could copy a key out of it into an image.
//!
//! **Paths** stay inside the chat's sandbox. Docker asks (`--allow fs.read=…`); here one that
//! leaves is refused.

#![allow(clippy::disallowed_methods)] // files are read in sync code only: the async callers wrap it in spawn_blocking

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::build_checks::{self, Place};
use super::panel::refusal;
use super::vm::build as vm_build;
use super::tools::{agent_actions, agent_reads};
use super::{builds, paths, platform_notice, project_services};
use crate::api::Api;

type Fields = Map<String, Value>;
type Said<T> = Result<T, String>;

/// Docker's order without a named file: all that exist are read, the last one wins.
pub const DEFAULT_FILES: [&str; 8] = [
    "compose.yaml",
    "compose.yml",
    "docker-compose.yml",
    "docker-compose.yaml",
    "docker-bake.json",
    "docker-bake.hcl",
    "docker-bake.override.json",
    "docker-bake.override.hcl",
];

const MAX_FILE: u64 = 1 << 20;
/// Brackets in brackets, and links of one `a.b[c]` or `a && b` chain.
const MAX_DEPTH: usize = 24;
const MAX_CHAIN: usize = 12;
/// Values in values while one is worked out (a variable that names itself ends here).
const MAX_EVAL: usize = 100;
const MAX_STEPS: usize = 200_000;
const MAX_TEXT: usize = 64 << 10;
const MAX_TARGETS: usize = 100;
/// The panel's calls end at 30 s; a longer run is followed with `status`.
const TAB_WAIT: Duration = Duration::from_secs(10);
const KEPT_RUNS: usize = 20;

// ---------------------------------------------------------------- the file's words

#[derive(Clone, Copy, Debug, Default)]
struct At {
    file: usize,
    /// 0: not known (JSON and YAML give none).
    line: usize,
}

#[derive(Clone, Debug)]
struct Expr {
    kind: Kind,
    at: At,
}

#[derive(Clone, Debug)]
enum Kind {
    Lit(Value),
    Text(Vec<Expr>),
    List(Vec<Expr>),
    Map(Vec<(Expr, Expr)>),
    Name(String),
    /// `target.<name>.<attribute>`
    OfTarget(String, String),
    Get(Box<Expr>, Box<Expr>),
    Call(String, Vec<Expr>),
    Not(Box<Expr>),
    Op(&'static str, Box<Expr>, Box<Expr>),
    If(Box<Expr>, Box<Expr>, Box<Expr>),
    /// Something this reader doesn't know; an error only where its value is needed.
    Unread(&'static str),
}

fn lit(value: impl Into<Value>, at: At) -> Expr {
    Expr { kind: Kind::Lit(value.into()), at }
}

struct Block {
    kind: String,
    labels: Vec<String>,
    attrs: Vec<(String, Expr)>,
    blocks: Vec<Block>,
    at: At,
}

const OPS: [&[&str]; 4] = [&["||"], &["&&"], &["==", "!="], &["<=", ">=", "<", ">"]];

struct Reader<'a> {
    chars: Vec<char>,
    pos: usize,
    breaks: Vec<usize>,
    name: &'a str,
    file: usize,
    /// Lines before this text in its file (a heredoc's body).
    before: usize,
    /// The one place everything here has (a JSON string).
    fixed: Option<At>,
    /// Line ends count as space (inside brackets).
    open: bool,
    depth: usize,
}

fn say(name: &str, at: At) -> String {
    if at.line == 0 { name.to_string() } else { format!("{name} line {}", at.line) }
}

impl<'a> Reader<'a> {
    fn new(text: &str, name: &'a str, file: usize) -> Self {
        let chars: Vec<char> = text.trim_start_matches('\u{feff}').chars().collect();
        let breaks = chars.iter().enumerate().filter(|(_, c)| **c == '\n').map(|(at, _)| at).collect();
        Self { chars, pos: 0, breaks, name, file, before: 0, fixed: None, open: false, depth: 0 }
    }

    fn at(&self) -> At {
        self.fixed.unwrap_or_else(|| At { file: self.file, line: self.before + self.breaks.partition_point(|at| *at < self.pos) + 1 })
    }

    fn fail<T>(&self, why: &str) -> Said<T> {
        Err(format!("{}: {why}", say(self.name, self.at())))
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn looking(&self, word: &str) -> bool {
        word.chars().enumerate().all(|(at, c)| self.chars.get(self.pos + at) == Some(&c))
    }

    fn eat(&mut self, word: &str) -> bool {
        let found = self.looking(word);
        if found {
            self.pos += word.chars().count();
        }
        found
    }

    fn line_end(&mut self) {
        while self.peek().is_some_and(|c| c != '\n') {
            self.pos += 1;
        }
    }

    fn space(&mut self) {
        loop {
            match self.peek() {
                Some('\n') if !self.open => return,
                Some(c) if c.is_whitespace() => self.pos += 1,
                Some('#') => self.line_end(),
                Some('/') if self.looking("//") => self.line_end(),
                Some('/') if self.looking("/*") => {
                    self.pos += 2;
                    while self.peek().is_some() && !self.looking("*/") {
                        self.pos += 1;
                    }
                    self.pos += 2;
                }
                _ => return,
            }
        }
    }

    fn deeper(&mut self) -> Said<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH { self.fail("this is nested too deep") } else { Ok(()) }
    }

    fn ident(&mut self) -> Said<String> {
        if !self.peek().is_some_and(|c| c.is_alphabetic() || c == '_') {
            return self.fail(&match self.peek() {
                Some(c) => format!("a name is missing before '{c}'"),
                None => "the file ends too early".into(),
            });
        }
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-') {
            self.pos += 1;
        }
        Ok(self.chars[start..self.pos].iter().collect())
    }

    /// Attributes and blocks, to the end of the file (`top`) or the closing `}`.
    fn body(&mut self, top: bool) -> Said<(Vec<(String, Expr)>, Vec<Block>)> {
        self.deeper()?;
        let (mut attrs, mut blocks) = (Vec::new(), Vec::new());
        loop {
            self.open = true;
            self.space();
            if self.peek().is_none() {
                if top {
                    break;
                }
                return self.fail("a '}' is missing");
            }
            if !top && self.eat("}") {
                break;
            }
            let at = self.at();
            let name = self.ident()?;
            self.open = false;
            self.space();
            if self.eat("=") {
                self.space();
                attrs.push((name, self.expr()?));
                self.space();
                if !matches!(self.peek(), None | Some('\n' | '}')) {
                    return self.fail("can't read the rest of this line");
                }
                continue;
            }
            let mut labels = Vec::new();
            loop {
                self.space();
                match self.peek() {
                    Some('{') => break,
                    Some('"') => {
                        self.pos += 1;
                        match self.template(true)? {
                            Kind::Lit(Value::String(label)) => labels.push(label),
                            _ => return self.fail("a name can't hold ${…}"),
                        }
                    }
                    Some(c) if c.is_alphabetic() || c == '_' => labels.push(self.ident()?),
                    _ => return self.fail(&format!("'{name}' needs a value ('=') or a '{{'")),
                }
            }
            self.pos += 1;
            let (inner, nested) = self.body(false)?;
            blocks.push(Block { kind: name, labels, attrs: inner, blocks: nested, at });
        }
        self.depth -= 1;
        Ok((attrs, blocks))
    }

    fn expr(&mut self) -> Said<Expr> {
        self.deeper()?;
        self.space();
        let at = self.at();
        let mut out = self.binary(0)?;
        self.space();
        while self.peek().is_some_and(|c| "+-*/%".contains(c)) {
            self.pos += 1;
            self.space();
            self.binary(0)?;
            self.space();
            out.kind = Kind::Unread("a sum");
        }
        if self.eat("?") {
            let yes = self.expr()?;
            self.space();
            if !self.eat(":") {
                return self.fail("a ':' is missing after '?'");
            }
            let no = self.expr()?;
            out = Expr { kind: Kind::If(Box::new(out), Box::new(yes), Box::new(no)), at };
        }
        self.depth -= 1;
        Ok(out)
    }

    fn binary(&mut self, level: usize) -> Said<Expr> {
        let Some(ops) = OPS.get(level) else { return self.single() };
        let at = self.at();
        let mut left = self.binary(level + 1)?;
        for _ in 0..MAX_CHAIN {
            self.space();
            let Some(op) = ops.iter().copied().find(|op| self.looking(op)) else { return Ok(left) };
            self.pos += op.len();
            self.space();
            let right = self.binary(level + 1)?;
            left = Expr { kind: Kind::Op(op, Box::new(left), Box::new(right)), at };
        }
        self.fail("this line is too long to read")
    }

    fn single(&mut self) -> Said<Expr> {
        let at = self.at();
        let kind = match self.peek() {
            Some('!') => {
                self.pos += 1;
                self.deeper()?;
                self.space();
                let inner = self.single()?;
                self.depth -= 1;
                Kind::Not(Box::new(inner))
            }
            Some('"') => {
                self.pos += 1;
                self.template(true)?
            }
            Some('<') if self.looking("<<") => self.heredoc()?,
            Some('[') => self.brackets(']')?,
            Some('{') => self.brackets('}')?,
            Some('(') => {
                self.pos += 1;
                let was = std::mem::replace(&mut self.open, true);
                let inner = self.expr()?;
                self.space();
                self.open = was;
                if !self.eat(")") {
                    return self.fail("a ')' is missing");
                }
                inner.kind
            }
            Some(c) if c == '-' || c.is_ascii_digit() => self.number()?,
            Some(c) if c.is_alphabetic() || c == '_' => self.word()?,
            _ => return self.fail("a value is missing"),
        };
        let mut out = Expr { kind, at };
        for _ in 0..MAX_CHAIN {
            let key = if self.eat(".") {
                if self.eat("*") {
                    out.kind = Kind::Unread("'.*'");
                    continue;
                }
                let at = self.at();
                if self.peek().is_some_and(|c| c.is_ascii_digit()) { Expr { kind: self.number()?, at } } else { lit(self.ident()?, at) }
            } else if self.eat("[") {
                if self.eat("*]") {
                    out.kind = Kind::Unread("'[*]'");
                    continue;
                }
                let was = std::mem::replace(&mut self.open, true);
                let key = self.expr()?;
                self.space();
                self.open = was;
                if !self.eat("]") {
                    return self.fail("a ']' is missing");
                }
                key
            } else {
                return Ok(out);
            };
            if !matches!(out.kind, Kind::Unread(_)) {
                out = Expr { kind: Kind::Get(Box::new(out), Box::new(key)), at };
            }
        }
        self.fail("this line is too long to read")
    }

    fn number(&mut self) -> Said<Kind> {
        let start = self.pos;
        self.eat("-");
        while self.peek().is_some_and(|c| c.is_ascii_digit()) || (self.peek() == Some('.') && self.chars.get(self.pos + 1).is_some_and(char::is_ascii_digit)) {
            self.pos += 1;
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        match serde_json::from_str(&text) {
            Ok(number) => Ok(Kind::Lit(number)),
            Err(_) => self.fail(&format!("'{text}' is not a number")),
        }
    }

    fn word(&mut self) -> Said<Kind> {
        let name = self.ident()?;
        if self.eat("(") {
            return Ok(Kind::Call(name, self.items(")")?));
        }
        if name == "target" && self.eat(".") {
            let target = self.ident()?;
            if !self.eat(".") {
                return self.fail("target.<name> needs an attribute, like target.app.tags");
            }
            return Ok(Kind::OfTarget(target, self.ident()?));
        }
        Ok(match name.as_str() {
            "true" => Kind::Lit(true.into()),
            "false" => Kind::Lit(false.into()),
            "null" => Kind::Lit(Value::Null),
            _ => Kind::Name(name),
        })
    }

    /// Comma-separated values up to `close`.
    fn items(&mut self, close: &str) -> Said<Vec<Expr>> {
        let was = std::mem::replace(&mut self.open, true);
        let mut out = Vec::new();
        loop {
            self.space();
            if self.eat(close) {
                break;
            }
            out.push(self.expr()?);
            self.space();
            if !self.eat(",") && !self.looking(close) {
                return self.fail(&format!("a ',' or '{close}' is missing"));
            }
        }
        self.open = was;
        Ok(out)
    }

    fn brackets(&mut self, close: char) -> Said<Kind> {
        self.pos += 1;
        let was = std::mem::replace(&mut self.open, true);
        self.space();
        let kind = if self.for_ahead() {
            self.skip_to(close)?;
            Kind::Unread("a 'for' expression")
        } else if close == ']' {
            Kind::List(self.items("]")?)
        } else {
            let mut pairs = Vec::new();
            loop {
                self.space();
                if self.eat("}") {
                    break;
                }
                let at = self.at();
                let key = match self.peek() {
                    Some('"' | '(') => self.single()?,
                    _ => lit(self.ident()?, at),
                };
                self.space();
                if !self.eat("=") && !self.eat(":") {
                    return self.fail("a '=' is missing");
                }
                pairs.push((key, self.expr()?));
                self.space();
                self.eat(",");
            }
            Kind::Map(pairs)
        };
        self.open = was;
        Ok(kind)
    }

    /// `for x in …`, not a key named `for`.
    fn for_ahead(&self) -> bool {
        let after = self.chars.get(self.pos + 3).is_some_and(|c| c.is_whitespace());
        self.looking("for") && after && self.chars[self.pos + 3..].iter().find(|c| !c.is_whitespace()).is_some_and(|c| c.is_alphabetic() || *c == '_')
    }

    /// Past the bracket that closes the one just opened; strings in between don't count.
    fn skip_to(&mut self, close: char) -> Said<()> {
        let mut waiting = vec![close];
        loop {
            self.space();
            let Some(c) = self.peek() else { return self.fail(&format!("a '{close}' is missing")) };
            self.pos += 1;
            match c {
                '"' => drop(self.template(true)?),
                '[' => waiting.push(']'),
                '{' => waiting.push('}'),
                '(' => waiting.push(')'),
                ']' | '}' | ')' => {
                    if waiting.pop() != Some(c) {
                        return self.fail(&format!("'{c}' closes nothing"));
                    }
                    if waiting.is_empty() {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
    }

    /// A string's inside with its `${…}`: after the opening quote (`quoted`), or the whole text.
    fn template(&mut self, quoted: bool) -> Said<Kind> {
        let at = self.at();
        let (mut parts, mut text) = (Vec::new(), String::new());
        loop {
            let Some(c) = self.peek() else {
                if quoted {
                    return self.fail("a '\"' is missing");
                }
                break;
            };
            if quoted && c == '"' {
                self.pos += 1;
                break;
            }
            if quoted && c == '\n' {
                return self.fail("a '\"' is missing");
            }
            // `$${` is the text `${`, for the Dockerfile or the shell to read.
            if self.eat("$${") {
                text.push_str("${");
                continue;
            }
            if self.eat("%%{") {
                text.push_str("%{");
                continue;
            }
            if self.looking("%{") {
                return self.fail("a '%{' directive is not read here");
            }
            if self.eat("${") {
                if self.peek() == Some('~') {
                    return self.fail("'${~' is not read here");
                }
                if !text.is_empty() {
                    parts.push(lit(std::mem::take(&mut text), at));
                }
                let was = std::mem::replace(&mut self.open, true);
                parts.push(self.expr()?);
                self.space();
                self.open = was;
                if !self.eat("}") {
                    return self.fail("a '}' is missing after '${'");
                }
                continue;
            }
            self.pos += 1;
            if quoted && c == '\\' {
                let escaped = self.peek();
                self.pos += 1;
                text.push(match escaped {
                    Some('n') => '\n',
                    Some('t') => '\t',
                    Some('r') => '\r',
                    Some(same @ ('"' | '\\')) => same,
                    Some('u') => {
                        let code: String = self.chars.iter().skip(self.pos).take(4).collect();
                        self.pos += 4;
                        match u32::from_str_radix(&code, 16).ok().and_then(char::from_u32) {
                            Some(found) => found,
                            None => return self.fail("'\\u' needs four hex digits"),
                        }
                    }
                    _ => return self.fail("this '\\' stands before nothing it can escape"),
                });
                continue;
            }
            text.push(c);
        }
        if parts.is_empty() {
            return Ok(Kind::Lit(text.into()));
        }
        if !text.is_empty() {
            parts.push(lit(text, at));
        }
        Ok(Kind::Text(parts))
    }

    fn heredoc(&mut self) -> Said<Kind> {
        self.pos += 2;
        let dedent = self.eat("-");
        let end = self.ident()?;
        self.line_end();
        self.pos += 1;
        let first = self.at();
        let mut lines: Vec<String> = Vec::new();
        loop {
            if self.peek().is_none() {
                return self.fail(&format!("the text's end '{end}' is missing"));
            }
            let start = self.pos;
            self.line_end();
            let line: String = self.chars[start..self.pos].iter().collect();
            if line.trim() == end {
                break;
            }
            lines.push(line);
            self.pos += 1;
        }
        if dedent {
            let indent = |line: &String| line.chars().take_while(|c| *c == ' ' || *c == '\t').count();
            let least = lines.iter().filter(|line| !line.trim().is_empty()).map(indent).min().unwrap_or(0);
            lines = lines.iter().map(|line| line.chars().skip(least).collect()).collect();
        }
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let mut inner = Reader::new(&text, self.name, self.file);
        inner.before = first.line.saturating_sub(1);
        inner.fixed = self.fixed;
        inner.depth = self.depth;
        inner.template(false)
    }
}

// ---------------------------------------------------------------- the files together

struct Def {
    name: String,
    attrs: Vec<(String, Expr)>,
}

#[derive(Default)]
struct Model {
    files: Vec<String>,
    vars: BTreeMap<String, Option<Expr>>,
    targets: Vec<Def>,
    groups: BTreeMap<String, Expr>,
    /// The file's own functions: the names of their values, and the result.
    functions: BTreeMap<String, (Vec<String>, Expr)>,
    /// The Compose services with a `build`: the default group when no file has one.
    services: Vec<String>,
    notes: Vec<String>,
}

/// One spelling per attribute: `set` and Compose write some of them differently.
fn canonical(key: &str) -> String {
    let key = key.replace('_', "-");
    match key.as_str() {
        "platform" => "platforms",
        "tag" => "tags",
        "arg" => "args",
        "label" => "labels",
        "annotation" => "annotations",
        "secrets" => "secret",
        "outputs" => "output",
        "ulimit" => "ulimits",
        "extra-host" => "extra-hosts",
        "additional-contexts" => "contexts",
        "resources" => "resource",
        same => same,
    }
    .to_string()
}

impl Model {
    fn say(&self, at: At) -> String {
        say(self.files.get(at.file).map_or("bake file", String::as_str), at)
    }

    fn hcl(&mut self, name: &str, text: &str) -> Said<()> {
        self.files.push(name.to_string());
        let (attrs, blocks) = Reader::new(text, name, self.files.len() - 1).body(true)?;
        self.parts(attrs, blocks)
    }

    /// The JSON form: the same parts as objects, and `${…}` in its strings.
    fn json(&mut self, name: &str, model: &Value) -> Said<()> {
        self.files.push(name.to_string());
        let at = At { file: self.files.len() - 1, line: 0 };
        let entries = |body: &Value| -> Said<Vec<(String, Expr)>> {
            let body = body.as_object().ok_or_else(|| format!("{name}: a part of it is not an object"))?;
            body.iter().filter(|(key, _)| !matches!(key.as_str(), "//" | "validation")).map(|(key, value)| Ok((key.clone(), from_json(value, name, at)?))).collect()
        };
        let (mut attrs, mut blocks) = (Vec::new(), Vec::new());
        for (kind, value) in model.as_object().ok_or_else(|| format!("{name} is not a bake file: it holds no object"))? {
            if !matches!(kind.as_str(), "variable" | "group" | "target" | "function") {
                attrs.push((kind.clone(), from_json(value, name, at)?));
                continue;
            }
            for (label, body) in value.as_object().ok_or_else(|| format!("{name}: '{kind}' is not an object"))? {
                let bodies = body.as_array().map_or_else(|| std::slice::from_ref(body), Vec::as_slice);
                for body in bodies {
                    let inner = entries(body)?;
                    let nested = if body.get("validation").is_some() { vec![Block { kind: "validation".into(), labels: Vec::new(), attrs: Vec::new(), blocks: Vec::new(), at }] } else { Vec::new() };
                    blocks.push(Block { kind: kind.clone(), labels: vec![label.clone()], attrs: inner, blocks: nested, at });
                }
            }
        }
        self.parts(attrs, blocks)
    }

    fn parts(&mut self, attrs: Vec<(String, Expr)>, blocks: Vec<Block>) -> Said<()> {
        for (name, value) in attrs {
            self.vars.insert(name, Some(value));
        }
        for block in blocks {
            let at = self.say(block.at);
            let [name] = block.labels.as_slice() else {
                return Err(format!("{at}: '{}' needs one name, like {} \"app\".", block.kind, block.kind));
            };
            let name = name.clone();
            match block.kind.as_str() {
                "variable" => {
                    if let Some(check) = block.blocks.iter().find(|inner| inner.kind == "validation") {
                        self.notes.push(format!("{}: the validation of '{name}' is not read; its value is used as it is.", self.say(check.at)));
                    }
                    let default = block.attrs.into_iter().find(|(key, _)| key == "default").map(|(_, value)| value);
                    if default.is_some() || !self.vars.contains_key(&name) {
                        self.vars.insert(name, default);
                    }
                }
                "group" => {
                    if let Some((_, targets)) = block.attrs.into_iter().find(|(key, _)| key == "targets") {
                        self.groups.insert(name, targets);
                    }
                }
                "target" => {
                    if let Some(inner) = block.blocks.first() {
                        return Err(format!("{}: '{}' is not a part of a target this reader knows.", self.say(inner.at), inner.kind));
                    }
                    self.targets.push(Def { name, attrs: block.attrs.into_iter().map(|(key, value)| (canonical(&key), value)).collect() });
                }
                "function" => {
                    let part = |wanted: &str| block.attrs.iter().find(|(key, _)| key == wanted).map(|(_, value)| value);
                    let params: Option<Vec<String>> = match part("params").map(|params| &params.kind) {
                        None => Some(Vec::new()),
                        Some(Kind::List(params)) => params
                            .iter()
                            .map(|param| match &param.kind {
                                Kind::Name(name) | Kind::Lit(Value::String(name)) => Some(name.clone()),
                                _ => None,
                            })
                            .collect(),
                        Some(_) => None,
                    };
                    match (params, part("result"), part("variadic_params")) {
                        (Some(params), Some(result), None) => drop(self.functions.insert(name, (params, result.clone()))),
                        _ => self.notes.push(format!("{at}: the function {name}() is not read; a target that calls it can't be built here.")),
                    }
                }
                other => return Err(format!("{at}: '{other}' is not a part of a bake file this reader knows.")),
            }
        }
        Ok(())
    }

    /// The `build` parts of a Compose file. `folder` is the file's own folder in the sandbox.
    fn compose(&mut self, name: &str, model: &Value, folder: &str) -> Said<()> {
        self.files.push(name.to_string());
        let at = At { file: self.files.len() - 1, line: 0 };
        for skipped in ["include", "extends"] {
            if model.get(skipped).is_some() {
                self.notes.push(format!("{name}: '{skipped}' is not followed; name the other file too."));
            }
        }
        // A Compose path counts from its file, a bake path from the bake folder.
        let own = |path: &str| {
            let elsewhere = remote(path) || path.contains("://") || path.starts_with("target:") || Path::new(path).has_root() || Path::new(path).is_absolute();
            if elsewhere { path.to_string() } else { format!("{IN_SANDBOX}{folder}/{path}") }
        };
        for (service, body) in model.get("services").and_then(Value::as_object).into_iter().flatten() {
            let target = service.replace('.', "_");
            if body.get("extends").is_some() {
                self.notes.push(format!("{name}: '{service}' extends another service, which is not followed."));
            }
            let build = match body.get("build") {
                None | Some(Value::Null) => continue,
                Some(Value::String(context)) => json!({"context": context}),
                Some(build @ Value::Object(_)) => build.clone(),
                Some(_) => return Err(format!("{name}: the build of '{service}' is not a folder or an object.")),
            };
            let mut attrs: Vec<(String, Expr)> = Vec::new();
            if let Some(image) = body.get("image").and_then(Value::as_str).filter(|_| build.get("tags").is_none()) {
                attrs.push(("tags".into(), lit(json!([image]), at)));
            }
            if build.get("context").is_none() {
                attrs.push(("context".into(), lit(own("."), at)));
            }
            let bake = build.get("x-bake").and_then(Value::as_object).cloned().unwrap_or_default();
            let plain = build.as_object().into_iter().flatten().filter(|(key, _)| !key.starts_with("x-"));
            for (key, value) in plain.chain(bake.iter()) {
                let key = canonical(key);
                let value = match key.as_str() {
                    "context" => json!(own(value.as_str().unwrap_or("."))),
                    "contexts" => {
                        let pairs = pairs(value).map_err(|why| format!("{name}: contexts of '{service}': {why}"))?;
                        pairs.into_iter().map(|(key, value)| {
                            let path = value.as_str().unwrap_or_default();
                            let path = path.strip_prefix("service:").map_or_else(|| own(path), |service| format!("target:{}", service.replace('.', "_")));
                            (key, Value::String(path))
                        }).collect::<Fields>().into()
                    }
                    // `- npm` or `- source: npm`, both the name of a secret.
                    "secret" => list(value).into_iter().map(|one| match one.get("source") {
                        Some(source) => json!({"id": source}),
                        None => one,
                    }).collect(),
                    _ => value.clone(),
                };
                attrs.push((key, lit(value, at)));
            }
            if !self.services.contains(&target) {
                self.services.push(target.clone());
            }
            self.targets.push(Def { name: target, attrs });
        }
        Ok(())
    }
}

fn from_json(value: &Value, name: &str, at: At) -> Said<Expr> {
    let kind = match value {
        Value::String(text) => {
            let mut reader = Reader::new(text, name, at.file);
            reader.fixed = Some(at);
            reader.template(false)?
        }
        Value::Array(items) => Kind::List(items.iter().map(|item| from_json(item, name, at)).collect::<Said<_>>()?),
        Value::Object(map) => Kind::Map(map.iter().map(|(key, value)| Ok((lit(key.clone(), at), from_json(value, name, at)?))).collect::<Said<_>>()?),
        other => Kind::Lit(other.clone()),
    };
    Ok(Expr { kind, at })
}

/// YAML's `<<: *other`, which the reader leaves as a key.
fn merge_keys(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.values_mut().for_each(merge_keys);
            let Some(under) = map.shift_remove("<<") else { return };
            for other in list(&under).iter().filter_map(Value::as_object) {
                for (key, value) in other {
                    map.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(merge_keys),
        _ => {}
    }
}

/// `$NAME`, `${NAME}` and `${NAME:-default}` in a Compose text; `$$` is a `$`.
fn interpolate(text: &str, get: &dyn Fn(&str) -> Option<String>, depth: usize) -> Said<String> {
    let name_end = |text: &str| text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(text.len());
    let (mut out, mut rest) = (String::new(), text);
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        if let Some(after) = rest.strip_prefix('$') {
            out.push('$');
            rest = after;
        } else if let Some(after) = rest.strip_prefix('{') {
            let mut open = 1;
            let end = after.char_indices().find(|(_, c)| {
                open += i32::from(*c == '{') - i32::from(*c == '}');
                open == 0
            });
            let Some((end, _)) = end else { return Err(format!("'{text}': a '}}' is missing")) };
            let (name, word) = after[..end].split_at(name_end(&after[..end]));
            let (some, word) = word.strip_prefix(':').map_or((false, word), |word| (true, word));
            // With the ':' an empty value counts as none.
            let value = get(name).filter(|value| !(some && value.is_empty()));
            let other = |word: &str| if depth > 8 { Err("too many ${ in one another".to_string()) } else { interpolate(word, get, depth + 1) };
            match (word.chars().next(), value) {
                (None, value) if !some => out.push_str(&value.unwrap_or_default()),
                (Some('-'), Some(value)) | (Some('?'), Some(value)) => out.push_str(&value),
                (Some('-'), None) => out.push_str(&other(&word[1..])?),
                (Some('?'), None) => return Err(format!("{name} has no value: {}", &word[1..])),
                (Some('+'), Some(_)) => out.push_str(&other(&word[1..])?),
                (Some('+'), None) => {}
                _ => return Err(format!("can't read '${{{}}}'", &after[..end])),
            }
            rest = &after[end + 1..];
        } else {
            let end = name_end(rest);
            if end == 0 || rest.starts_with(|c: char| c.is_ascii_digit()) {
                out.push('$');
            } else {
                out.push_str(&get(&rest[..end]).unwrap_or_default());
                rest = &rest[end..];
            }
        }
        if out.len() > MAX_TEXT {
            return Err("a value gets too long".into());
        }
    }
    out.push_str(rest);
    Ok(out)
}

fn interpolate_all(value: &mut Value, get: &dyn Fn(&str) -> Option<String>) -> Said<()> {
    match value {
        Value::String(text) if text.contains('$') => *text = interpolate(text, get, 0)?,
        Value::Array(items) => items.iter_mut().try_for_each(|item| interpolate_all(item, get))?,
        Value::Object(map) => map.values_mut().try_for_each(|item| interpolate_all(item, get))?,
        _ => {}
    }
    Ok(())
}

/// A `.env` file's names and values.
fn env_file(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.strip_prefix("export ").unwrap_or(line).split_once('='))
        .map(|(name, value)| {
            let value = value.trim();
            let quoted = ['"', '\''].iter().find_map(|q| value.strip_prefix(*q)?.split_once(*q).map(|(inside, _)| inside));
            (name.trim().to_string(), quoted.unwrap_or_else(|| value.split(" #").next().unwrap_or_default().trim_end()).to_string())
        })
        .collect()
}

// ---------------------------------------------------------------- values

fn list(value: &Value) -> Vec<Value> {
    match value {
        Value::Null => Vec::new(),
        Value::Array(items) => items.clone(),
        one => vec![one.clone()],
    }
}

fn text(value: &Value) -> Said<String> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => Ok(number.to_string()),
        Value::Bool(yes) => Ok(yes.to_string()),
        Value::Null => Err("a value is missing here (null)".into()),
        _ => Err("a list or map stands where a text belongs".into()),
    }
}

fn texts(value: &Value) -> Said<Vec<String>> {
    list(value).iter().filter(|one| !one.is_null()).map(text).filter(|one| one.as_ref() != Ok(&String::new())).collect()
}

fn truth(value: &Value) -> Said<bool> {
    match value {
        Value::Bool(yes) => Ok(*yes),
        Value::String(text) if matches!(text.as_str(), "true" | "1") => Ok(true),
        Value::String(text) if matches!(text.as_str(), "false" | "0") => Ok(false),
        _ => Err("needs true or false".into()),
    }
}

/// A map, also written as a list of `name=value`; a name without a value is null.
fn pairs(value: &Value) -> Said<Fields> {
    match value {
        Value::Null => Ok(Fields::new()),
        Value::Object(map) => Ok(map.clone()),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                let item = text(item)?;
                Ok(item.split_once('=').map_or((item.clone(), Value::Null), |(name, value)| (name.to_string(), json!(value))))
            })
            .collect(),
        _ => Err("needs a map".into()),
    }
}

/// `type=registry,ref=x`, the same as an object, or one bare word (under "").
fn spec(value: &Value) -> Said<BTreeMap<String, String>> {
    match value {
        Value::Object(map) => map.iter().filter(|(_, value)| !value.is_null()).map(|(key, value)| Ok((key.clone(), text(value)?))).collect(),
        other => Ok(text(other)?.split(',').map(|part| part.split_once('=').unwrap_or(("", part))).map(|(key, value)| (key.trim().to_string(), value.trim().to_string())).collect()),
    }
}

struct Eval<'a> {
    model: &'a Model,
    var: &'a BTreeMap<String, String>,
    env: &'a BTreeMap<String, String>,
    depth: Cell<usize>,
    steps: Cell<usize>,
}

impl Eval<'_> {
    fn value(&self, expr: &Expr, local: &Fields) -> Said<Value> {
        self.steps.set(self.steps.get() + 1);
        self.depth.set(self.depth.get() + 1);
        let out = if self.depth.get() > MAX_EVAL || self.steps.get() > MAX_STEPS {
            Err(format!("{}: this value leads back to itself, or is too big.", self.model.say(expr.at)))
        } else {
            self.worked_out(expr, local)
        };
        self.depth.set(self.depth.get() - 1);
        out
    }

    fn worked_out(&self, expr: &Expr, local: &Fields) -> Said<Value> {
        let here = |why: String| format!("{}: {why}", self.model.say(expr.at));
        let yes = |inner: &Expr| truth(&self.value(inner, local)?).map_err(here);
        Ok(match &expr.kind {
            Kind::Lit(value) => value.clone(),
            // `"${x}"` alone is x itself, a list too.
            Kind::Text(parts) if parts.len() == 1 => self.value(&parts[0], local)?,
            Kind::Text(parts) => {
                let mut out = String::new();
                for part in parts {
                    out.push_str(&text(&self.value(part, local)?).map_err(here)?);
                    if out.len() > MAX_TEXT {
                        return Err(here("this text gets too long.".into()));
                    }
                }
                out.into()
            }
            Kind::List(items) => items.iter().map(|item| self.value(item, local)).collect::<Said<Vec<_>>>()?.into(),
            Kind::Map(pairs) => {
                let mut out = Fields::new();
                for (key, value) in pairs {
                    out.insert(text(&self.value(key, local)?).map_err(here)?, self.value(value, local)?);
                }
                out.into()
            }
            Kind::Name(name) => match local.get(name) {
                Some(value) => value.clone(),
                None => self.variable(name)?.ok_or_else(|| here(format!("nothing is called '{name}'.")))?,
            },
            Kind::OfTarget(name, key) => {
                let key = canonical(key);
                let mut defs = self.model.targets.iter().filter(|def| def.name == *name).peekable();
                if defs.peek().is_none() {
                    return Err(here(format!("there is no target '{name}'.")));
                }
                match defs.flat_map(|def| &def.attrs).rfind(|(found, _)| *found == key) {
                    Some((_, value)) => self.value(value, &Fields::new())?,
                    None => Value::Null,
                }
            }
            Kind::Get(from, key) => {
                let (from, key) = (self.value(from, local)?, self.value(key, local)?);
                let found = match (&from, &key) {
                    (Value::Object(map), Value::String(key)) => map.get(key),
                    (Value::Array(items), key) => key.as_u64().and_then(|at| items.get(at as usize)),
                    _ => None,
                };
                found.cloned().ok_or_else(|| here(format!("there is no {key} in this value.")))?
            }
            Kind::Not(inner) => (!yes(inner)?).into(),
            Kind::Op("&&", left, right) => (yes(left)? && yes(right)?).into(),
            Kind::Op("||", left, right) => (yes(left)? || yes(right)?).into(),
            Kind::Op(op @ ("<" | "<=" | ">" | ">="), left, right) => {
                let (left, right) = (number(&self.value(left, local)?).map_err(here)?, number(&self.value(right, local)?).map_err(here)?);
                match *op {
                    "<" => left < right,
                    "<=" => left <= right,
                    ">" => left > right,
                    _ => left >= right,
                }
                .into()
            }
            Kind::Op(op, left, right) => ((self.value(left, local)? == self.value(right, local)?) == (*op == "==")).into(),
            Kind::If(test, then, other) => self.value(if yes(test)? { then } else { other }, local)?,
            Kind::Call(name, args) => {
                let args = args.iter().map(|arg| self.value(arg, local)).collect::<Said<Vec<_>>>()?;
                match self.model.functions.get(name) {
                    Some((params, _)) if params.len() != args.len() => return Err(here(format!("{name}() takes {} value(s), and got {}.", params.len(), args.len()))),
                    Some((params, result)) => self.value(result, &params.iter().cloned().zip(args).collect())?,
                    None => call(name, &args).map_err(here)?,
                }
            }
            Kind::Unread(what) => return Err(here(format!("{what} is not read here; write its result out."))),
        })
    }

    /// `var`, then `.env`, then the default; the default says which kind of value it is.
    fn variable(&self, name: &str) -> Said<Option<Value>> {
        let Some(default) = self.model.vars.get(name) else {
            return Ok(match name {
                "BAKE_LOCAL_PLATFORM" => Some(format!("linux/{}", if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" }).into()),
                "BAKE_CMD_CONTEXT" => Some("cwd://".into()),
                _ => None,
            });
        };
        let default = default.as_ref().map(|value| self.value(value, &Fields::new())).transpose();
        let Some(given) = self.var.get(name).or_else(|| self.env.get(name)) else { return Ok(Some(default?.unwrap_or_else(|| "".into()))) };
        // A default that can't be read doesn't matter once there is a value.
        let value = match default.ok().flatten() {
            Some(Value::Number(_)) => serde_json::from_str::<serde_json::Number>(given).map(Value::Number).map_err(|_| format!("'{name}' needs a number, and was given '{given}'."))?,
            Some(Value::Bool(_)) => truth(&json!(given)).map_err(|why| format!("'{name}' {why}."))?.into(),
            Some(Value::Array(_)) => given.split(',').map(str::trim).filter(|one| !one.is_empty()).collect::<Vec<_>>().into(),
            _ => given.clone().into(),
        };
        Ok(Some(value))
    }
}

fn number(value: &Value) -> Said<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
    .ok_or_else(|| "a number is needed to compare.".to_string())
}

fn flatten(items: &[Value], out: &mut Vec<Value>) {
    for item in items {
        match item {
            Value::Array(inner) => flatten(inner, out),
            one => out.push(one.clone()),
        }
    }
}

fn pattern(text: &str) -> Said<Regex> {
    regex::RegexBuilder::new(text).size_limit(1 << 20).build().map_err(|_| "this search pattern can't be read.".to_string())
}

fn call(name: &str, args: &[Value]) -> Said<Value> {
    let texts = || args.iter().map(text).collect::<Said<Vec<_>>>();
    let truths = || args.iter().map(truth).collect::<Said<Vec<_>>>();
    let short = |text: String| if text.len() > MAX_TEXT { Err("this text gets too long.".to_string()) } else { Ok(Value::String(text)) };
    match (name, args) {
        ("equal", [a, b]) => Ok((a == b).into()),
        ("notequal", [a, b]) => Ok((a != b).into()),
        ("and", [_, ..]) => Ok(truths()?.iter().all(|yes| *yes).into()),
        ("or", [_, ..]) => Ok(truths()?.iter().any(|yes| *yes).into()),
        ("not", [_]) => Ok((!truths()?[0]).into()),
        ("concat", _) if args.iter().all(Value::is_array) => {
            let all: Vec<Value> = args.iter().flat_map(list).collect();
            if all.len() > 1000 { Err("this list gets too long.".into()) } else { Ok(all.into()) }
        }
        ("join", [between, Value::Array(items)]) => short(items.iter().map(text).collect::<Said<Vec<_>>>()?.join(&text(between)?)),
        ("split", [between, whole]) => Ok(text(whole)?.split(text(between)?.as_str()).collect::<Vec<_>>().into()),
        ("upper", [_]) => Ok(texts()?[0].to_uppercase().into()),
        ("lower", [_]) => Ok(texts()?[0].to_lowercase().into()),
        ("trimspace", [_]) => Ok(texts()?[0].trim().into()),
        ("length", [Value::Array(items)]) => Ok(items.len().into()),
        ("contains", [Value::Array(items), one]) => Ok(items.contains(one).into()),
        ("flatten", [Value::Array(items)]) => {
            let mut out = Vec::new();
            flatten(items, &mut out);
            Ok(out.into())
        }
        ("md5", [_]) => Ok(md5::Md5::digest(texts()?[0].as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>().into()),
        ("parseint", [given, base]) => {
            let base = base.as_u64().filter(|base| (2..=36).contains(base)).ok_or("parseint() needs a base from 2 to 36.")?;
            i64::from_str_radix(&text(given)?, base as u32).map(Value::from).map_err(|_| "parseint() got no whole number.".into())
        }
        ("regexall", [_, _]) => {
            let texts = texts()?;
            let pattern = pattern(&texts[0])?;
            if pattern.captures_len() > 1 {
                return Err("regexall() with ( ) in its pattern is not read here.".into());
            }
            Ok(pattern.find_iter(&texts[1]).map(|found| found.as_str()).collect::<Vec<_>>().into())
        }
        ("regex_replace", [_, _, _]) => {
            let texts = texts()?;
            let pattern = pattern(&texts[1])?;
            // A replacement can hold each match several times: bound it before it is made.
            if pattern.find_iter(&texts[0]).count().saturating_mul(texts[2].len().saturating_mul(texts[0].len().max(1))) > MAX_TEXT << 6 {
                return Err("this text gets too long.".into());
            }
            short(pattern.replace_all(&texts[0], texts[2].as_str()).into_owned())
        }
        ("replace", [_, _, _]) => {
            let texts = texts()?;
            if texts[1].is_empty() {
                return Err("replace() needs a text to look for.".into());
            }
            if texts[0].matches(texts[1].as_str()).count().saturating_mul(texts[2].len()) > MAX_TEXT {
                return Err("this text gets too long.".into());
            }
            short(texts[0].replace(&texts[1], &texts[2]))
        }
        _ => Err(format!("{name}() with {} value(s) is not read here; give the result as a variable.", args.len())),
    }
}

// ---------------------------------------------------------------- targets

const MAPS: [&str; 4] = ["args", "labels", "contexts", "annotations"];
const LISTS: [&str; 9] = ["tags", "platforms", "secret", "ssh", "cache-from", "cache-to", "output", "ulimits", "entitlements"];

/// A target with its values worked out, by attribute.
#[derive(Clone, Debug, Default)]
struct Target {
    attrs: Fields,
    /// Where each stands, for the errors.
    at: BTreeMap<String, String>,
    /// Attributes whose value can't be read, with why.
    bad: BTreeMap<String, String>,
}

impl Target {
    /// `other` on top: maps join name by name, everything else is replaced.
    fn put(&mut self, other: &Target) {
        for (key, value) in &other.attrs {
            self.bad.remove(key);
            self.at.insert(key.clone(), other.at.get(key).cloned().unwrap_or_default());
            let mut whole = value.clone();
            if let (true, Some(Value::Object(mine)), Value::Object(theirs)) = (MAPS.contains(&key.as_str()), self.attrs.get(key), value) {
                let mut joined = mine.clone();
                joined.extend(theirs.clone());
                whole = joined.into();
            }
            self.attrs.insert(key.clone(), whole);
        }
        for (key, why) in &other.bad {
            self.attrs.shift_remove(key);
            self.bad.insert(key.clone(), why.clone());
        }
    }

    fn names(&self, key: &str) -> Said<Vec<String>> {
        self.attrs.get(key).map_or(Ok(Vec::new()), texts)
    }
}

/// Every target and group by its final name: files merged, each matrix taken apart.
struct Known {
    targets: Vec<(String, Target)>,
    groups: BTreeMap<String, Vec<String>>,
}

fn known(eval: &Eval) -> Said<Known> {
    let model = eval.model;
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if !model.services.is_empty() {
        groups.insert("default".into(), model.services.clone());
    }
    for (name, targets) in &model.groups {
        let names = texts(&eval.value(targets, &Fields::new())?).map_err(|why| format!("{}: group '{name}': {why}", model.say(targets.at)))?;
        groups.insert(name.clone(), names);
    }
    let mut names: Vec<&str> = Vec::new();
    for def in &model.targets {
        if !names.contains(&def.name.as_str()) {
            names.push(&def.name);
        }
    }
    let mut targets: Vec<(String, Target)> = Vec::new();
    for name in names {
        let attrs = move || model.targets.iter().filter(move |def| def.name == name).flat_map(|def| &def.attrs);
        let last = |key: &str| attrs().rfind(|(found, _)| found == key).map(|(_, value)| value);
        let combinations = || -> Said<Vec<(String, Fields)>> {
            let rows = match last("matrix") {
                Some(matrix) => combine(&eval.value(matrix, &Fields::new())?).map_err(|why| format!("{}: matrix of '{name}': {why}", model.say(matrix.at)))?,
                None => vec![Fields::new()],
            };
            let named = |local: Fields| {
                let own = match (last("matrix"), last("name")) {
                    (None, None) => name.to_string(),
                    (Some(_), Some(own)) => text(&eval.value(own, &local)?).map_err(|why| format!("{}: {why}", model.say(own.at)))?,
                    (Some(matrix), None) => return Err(format!("{}: '{name}' has a matrix, so it needs a name, like name = \"{name}-${{…}}\".", model.say(matrix.at))),
                    (None, Some(own)) => return Err(format!("{}: '{name}' has a name of its own and no matrix.", model.say(own.at))),
                };
                if own.is_empty() || !own.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
                    return Err(format!("'{own}' can't be a target's name: letters, digits, '_' and '-'."));
                }
                Ok((own, local))
            };
            rows.into_iter().map(named).collect()
        };
        let combinations = match combinations() {
            Ok(all) => all,
            // Its names can't be told: the target stands under its plain name and says why.
            Err(why) => {
                targets.push((name.to_string(), Target { bad: BTreeMap::from([("name".to_string(), why)]), ..Target::default() }));
                continue;
            }
        };
        let mut made = Vec::new();
        for (own, local) in combinations {
            if targets.iter().any(|(taken, _)| *taken == own) {
                return Err(format!("Two targets are called '{own}'; the name must hold every part of the matrix."));
            }
            let mut target = Target::default();
            for (key, value) in attrs().filter(|(key, _)| key != "matrix" && key != "name") {
                let mut one = Target::default();
                let at = model.say(value.at);
                let worked = eval.value(value, &local).and_then(|value| if MAPS.contains(&key.as_str()) { pairs(&value).map(Value::Object).map_err(|why| format!("{at}: {key} {why}.")) } else { Ok(value) });
                match worked {
                    // An attribute set to null is not set.
                    Ok(Value::Null) => continue,
                    Ok(value) => {
                        one.at.insert(key.clone(), at);
                        one.attrs.insert(key.clone(), value);
                    }
                    Err(why) => drop(one.bad.insert(key.clone(), why)),
                }
                target.put(&one);
            }
            made.push(own.clone());
            targets.push((own, target));
            if targets.len() > MAX_TARGETS {
                return Err(format!("These files make more than {MAX_TARGETS} targets."));
            }
        }
        if made != [name] {
            groups.insert(name.to_string(), made);
        }
    }
    Ok(Known { targets, groups })
}

/// Every combination of a matrix's lists, the last one changing fastest.
fn combine(matrix: &Value) -> Said<Vec<Fields>> {
    let mut out = vec![Fields::new()];
    for (name, values) in matrix.as_object().ok_or("needs a map of lists")? {
        let values = values.as_array().ok_or_else(|| format!("'{name}' needs a list"))?;
        if out.len().saturating_mul(values.len()) > MAX_TARGETS {
            return Err(format!("makes more than {MAX_TARGETS} targets"));
        }
        out = out.iter().flat_map(|row| values.iter().map(move |value| { let mut row = row.clone(); row.insert(name.clone(), value.clone()); row })).collect();
    }
    Ok(out)
}

fn like(pattern: &str, name: &str) -> bool {
    let pattern = regex::escape(pattern).replace(r"\*", ".*").replace(r"\?", ".");
    Regex::new(&format!("^{pattern}$")).is_ok_and(|pattern| pattern.is_match(name))
}

impl Known {
    fn target(&self, name: &str) -> Option<&Target> {
        self.targets.iter().find(|(found, _)| found == name).map(|(_, target)| target)
    }

    /// The targets `asked` means: names, groups (of groups) and patterns like `web-*`.
    fn pick(&self, asked: &[String], groups: &mut Vec<String>, out: &mut Vec<String>) -> Said<()> {
        for name in asked {
            if name.contains(['*', '?']) {
                let found: Vec<String> = self.targets.iter().map(|(name, _)| name).filter(|found| like(name, found)).cloned().collect();
                if found.is_empty() {
                    return Err(format!("No target is called like '{name}'. {}", self.offer()));
                }
                self.pick(&found, groups, out)?;
            } else if let Some(members) = self.groups.get(name).filter(|_| !groups.contains(name)) {
                groups.push(name.clone());
                self.pick(members, groups, out)?;
            } else if self.target(name).is_some() {
                if !out.contains(name) {
                    out.push(name.clone());
                }
            } else if !self.groups.contains_key(name) {
                return Err(format!("There is no target or group '{name}'. {}", self.offer()));
            }
        }
        Ok(())
    }

    fn offer(&self) -> String {
        let names: Vec<&str> = self.groups.keys().map(String::as_str).chain(self.targets.iter().map(|(name, _)| name.as_str())).collect();
        if names.is_empty() { "These files name nothing to build.".into() } else { format!("There are: {}.", names.join(", ")) }
    }

    /// `name` on top of all it inherits; the last parent wins over the ones before.
    fn whole(&self, name: &str, under: &mut Vec<String>) -> Said<Target> {
        let own = self.target(name).ok_or_else(|| format!("There is no target '{name}' to inherit from. {}", self.offer()))?;
        if under.iter().any(|seen| seen == name) {
            return Err(format!("Target '{name}' inherits from itself ({}).", under.join(", ")));
        }
        if let Some(why) = own.bad.get("inherits") {
            return Err(why.clone());
        }
        under.push(name.to_string());
        let mut out = Target::default();
        for parent in own.names("inherits")? {
            out.put(&self.whole(&parent, under)?);
        }
        under.pop();
        out.put(own);
        out.attrs.shift_remove("inherits");
        Ok(out)
    }
}

/// One `set`: `app.platform=linux/arm64`, `*.args.V+=1`.
struct Set {
    pattern: String,
    key: String,
    /// The name inside `args`, `labels` or `contexts`.
    part: String,
    value: String,
    add: bool,
}

fn sets(given: &[String]) -> Said<Vec<Set>> {
    given
        .iter()
        .map(|line| {
            let bad = || format!("'{line}' is not a setting: write target.key=value, like app.platform=linux/arm64.");
            let (left, value) = line.split_once('=').ok_or_else(bad)?;
            let (left, add) = left.strip_suffix('+').map_or((left, false), |left| (left, true));
            let mut words = left.splitn(3, '.');
            let (pattern, key, part) = (words.next().unwrap_or_default(), words.next().ok_or_else(bad)?, words.next().unwrap_or_default());
            let key = canonical(key);
            if pattern.is_empty() || key.is_empty() || MAPS.contains(&key.as_str()) == part.is_empty() {
                return Err(bad());
            }
            Ok(Set { pattern: pattern.into(), key, part: part.into(), value: value.into(), add })
        })
        .collect()
}

/// `=` replaces, `+=` adds, an empty value clears. A list set twice in one run gets both.
fn apply(target: &mut Target, name: &str, sets: &[Set]) -> Said<()> {
    let mut fresh: BTreeSet<&str> = BTreeSet::new();
    for set in sets.iter().filter(|set| like(&set.pattern, name)) {
        let key = set.key.as_str();
        target.at.insert(key.into(), format!("set {name}.{key}"));
        if !set.part.is_empty() {
            let map = target.attrs.entry(key).or_insert_with(|| json!({}));
            let map = map.as_object_mut().ok_or_else(|| format!("{key} of '{name}' is not a map."))?;
            if set.value.is_empty() {
                map.shift_remove(&set.part);
            } else {
                map.insert(set.part.clone(), json!(set.value));
            }
            continue;
        }
        let first = fresh.insert(key);
        if !set.add {
            target.bad.remove(key);
        }
        if set.value.is_empty() {
            target.attrs.shift_remove(key);
        } else if LISTS.contains(&key) {
            let mut all = if set.add || !first { target.attrs.get(key).map(list).unwrap_or_default() } else { Vec::new() };
            if key == "platforms" {
                all.extend(set.value.split(',').map(|one| json!(one.trim())));
            } else {
                all.push(json!(set.value));
            }
            target.attrs.insert(key.into(), all.into());
        } else if set.add {
            return Err(format!("{key} holds one value: use '=' and not '+='."));
        } else {
            target.attrs.insert(key.into(), json!(set.value));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- the plan

/// A path that already counts from the sandbox's own folder.
const IN_SANDBOX: &str = "sandbox://";

fn remote(given: &str) -> bool {
    let bare = given.split('#').next().unwrap_or_default();
    ["http://", "https://", "git://", "ssh://", "git@", "github.com/"].iter().any(|start| given.starts_with(start)) || bare.ends_with(".git") && bare.contains(['/', ':'])
}

/// Where the paths of one run may lie.
struct Root<'a> {
    sandbox: &'a Path,
    chat: &'a str,
}

impl Root<'_> {
    /// `given`, counted from `base` (a folder in the sandbox), as a path in the sandbox.
    fn place(&self, base: &str, given: &str, what: &str) -> Said<String> {
        if remote(given) {
            return Err(format!("The {what} '{given}' is an address: clone it first, then name its folder."));
        }
        let outside = || format!("The {what} '{given}' is outside this chat's sandbox.");
        let path = given.strip_prefix("cwd://").unwrap_or(given);
        let (base, path) = path.strip_prefix(IN_SANDBOX).map_or((base, path), |path| ("", path));
        let whole = if Path::new(path).has_root() || Path::new(path).is_absolute() {
            let real = paths::resolved(&self.sandbox.join(path));
            real.strip_prefix(paths::resolved(self.sandbox)).map_err(|_| outside())?.to_string_lossy().into_owned()
        } else {
            format!("{base}/{path}")
        };
        let whole = if cfg!(windows) { whole.replace('\\', "/") } else { whole };
        let mut parts: Vec<&str> = Vec::new();
        for part in whole.split('/') {
            match part {
                "" | "." => {}
                ".." => drop(parts.pop().ok_or_else(outside)?),
                other => parts.push(other),
            }
        }
        let out = if parts.is_empty() { ".".to_string() } else { parts.join("/") };
        // The same again on the real path: a link may lead out.
        if paths::is_sandbox_path(&self.sandbox.join(&out), self.chat) { Ok(out) } else { Err(outside()) }
    }

    fn read(&self, file: &str) -> Said<String> {
        let path = self.sandbox.join(file);
        if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_FILE) {
            return Err(format!("'{file}' is too big to be a build file."));
        }
        std::fs::read_to_string(&path).map_err(|why| format!("Can't read '{file}': {why}"))
    }
}

/// One build, ready for `builds::image_build`.
#[derive(Clone, Debug)]
struct Item {
    target: String,
    image: String,
    args: Value,
    /// Targets that must be built first.
    needs: Vec<String>,
    notes: Vec<String>,
    /// `build_checks` over its Dockerfile.
    checks: Vec<Value>,
    /// Arguments the build core of this Ducky doesn't take yet.
    missing: Vec<String>,
}

impl Item {
    /// As the person sees it: a value under a key's name is hidden.
    fn shown(&self) -> Value {
        let mut args = self.args.clone();
        for (name, value) in args.get_mut("build_args").and_then(Value::as_object_mut).into_iter().flatten() {
            if build_checks::secret_name(name) {
                *value = json!("•••");
            }
        }
        json!({"target": self.target, "image": self.image, "build": args, "needs": self.needs, "notes": self.notes, "checks": self.checks})
    }
}

/// What the caller asks for.
#[derive(Clone, Debug, Default)]
struct Ask {
    folder: String,
    files: Vec<String>,
    targets: Vec<String>,
    var: BTreeMap<String, String>,
    set: Vec<String>,
    timeout_s: Option<f64>,
    /// The person's word that the cache may be written (never an agent's).
    cache_write: bool,
}

impl Ask {
    fn read(request: &Value) -> Said<Self> {
        let names = |key: &str| texts(&request[key]).map_err(|why| format!("{key}: {why}"));
        let var = pairs(&request["var"]).map_err(|why| format!("var {why}"))?;
        let var = var.iter().map(|(name, value)| Ok((name.clone(), text(value).map_err(|why| format!("var {name}: {why}"))?))).collect::<Said<_>>()?;
        let folder = request["folder"].as_str().unwrap_or_default().trim().to_string();
        Ok(Self { folder, files: names("files")?, targets: names("targets")?, var, set: names("set")?, timeout_s: request["timeout_s"].as_f64(), cache_write: request["cache_write"] == true })
    }
}

#[derive(Clone, Debug)]
struct Plan {
    files: Vec<String>,
    /// In the order they are built.
    items: Vec<Item>,
    groups: Vec<String>,
    targets: Vec<String>,
    notes: Vec<String>,
}

impl Plan {
    /// Changes with anything that would be built differently; a build names the one it saw.
    fn token(&self) -> String {
        let mut digest = Sha256::new();
        for item in &self.items {
            digest.update(format!("{}\0{}\n", item.target, item.args));
        }
        digest.finalize().iter().take(12).map(|b| format!("{b:02x}")).collect()
    }

    fn shown(&self) -> Value {
        json!({
            "ok": true, "files": self.files, "groups": self.groups, "targets": self.targets, "notes": self.notes,
            "builds": self.items.iter().map(Item::shown).collect::<Vec<_>>(), "token": self.token(),
        })
    }
}

/// Reads and merges the files and works out every build. Nothing runs.
fn plan(sandbox: &Path, chat: &str, ask: &Ask) -> Said<Plan> {
    let root = Root { sandbox, chat };
    // Named files count from the folder, or from the sandbox when none is given: then the
    // first one's folder is the folder.
    let base = if ask.folder.is_empty() { ".".to_string() } else { root.place("", &ask.folder, "folder")? };
    let mut files = ask.files.iter().map(|file| root.place(&base, file, "bake file")).collect::<Said<Vec<_>>>()?;
    let folder = match files.first() {
        _ if !ask.folder.is_empty() => base,
        Some(first) => first.rsplit_once('/').map_or(".", |(folder, _)| folder).to_string(),
        None => "work".to_string(),
    };
    if files.is_empty() {
        files = DEFAULT_FILES.iter().map(|name| root.place(&folder, name, "bake file")).collect::<Said<Vec<_>>>()?;
        files.retain(|file| sandbox.join(file).is_file());
        if files.is_empty() {
            return Err(format!("'{folder}' has no bake file and no Compose file ({}).", DEFAULT_FILES.join(", ")));
        }
    }
    let env = root.place(&folder, ".env", "file").ok().filter(|file| sandbox.join(file).is_file()).map(|file| root.read(&file)).transpose()?.map(|text| env_file(&text)).unwrap_or_default();

    let mut model = Model::default();
    let mut stack = false;
    for file in &files {
        let text = root.read(file)?;
        let name = file.rsplit('/').next().unwrap_or(file);
        let own = file.rsplit_once('/').map_or(".", |(folder, _)| folder);
        let yaml = name.ends_with(".yaml") || name.ends_with(".yml");
        let mut read = if yaml {
            serde_norway::from_str::<Value>(&text).map_err(|why| format!("{name}: {why}"))?
        } else if name.ends_with(".json") {
            serde_json::from_str::<Value>(&text).map_err(|why| format!("{name}: {why}"))?
        } else {
            model.hcl(name, &text)?;
            continue;
        };
        if yaml || read.get("services").is_some() {
            stack = true;
            merge_keys(&mut read);
            // Only the builds count: a missing value elsewhere in the file is not our business.
            for service in read.get_mut("services").and_then(Value::as_object_mut).into_iter().flat_map(|all| all.values_mut()) {
                for key in ["build", "image"] {
                    if let Some(part) = service.get_mut(key) {
                        interpolate_all(part, &|name| ask.var.get(name).or_else(|| env.get(name)).cloned()).map_err(|why| format!("{name}: {why}"))?;
                    }
                }
            }
            model.compose(name, &read, own)?;
        } else {
            model.json(name, &read)?;
        }
    }
    let mut notes = model.notes.clone();
    notes.extend(ask.var.keys().filter(|name| !stack && !model.vars.contains_key(*name)).map(|name| format!("No file has a variable '{name}'; its value is not used.")));

    let eval = Eval { model: &model, var: &ask.var, env: &env, depth: Cell::new(0), steps: Cell::new(0) };
    let known = known(&eval)?;
    let asked = if ask.targets.is_empty() { vec!["default".to_string()] } else { ask.targets.clone() };
    if ask.targets.is_empty() && !known.groups.contains_key("default") && known.target("default").is_none() {
        return Err(format!("There is no 'default' to build: name the targets. {}", known.offer()));
    }
    let mut picked = Vec::new();
    known.pick(&asked, &mut Vec::new(), &mut picked)?;
    if picked.is_empty() {
        return Err(format!("Nothing to build in {}. {}", asked.join(", "), known.offer()));
    }
    let sets = sets(&ask.set)?;
    if let Some(set) = sets.iter().find(|set| !known.targets.iter().any(|(name, _)| like(&set.pattern, name))) {
        return Err(format!("set: no target is called like '{}'. {}", set.pattern, known.offer()));
    }
    let mut ordered: Vec<(String, Target)> = Vec::new();
    for name in &picked {
        order(&known, &sets, name, &mut Vec::new(), &mut ordered)?;
    }
    let mut items = Vec::new();
    for (name, target) in &ordered {
        items.push(item(&root, &folder, ask, name, target, &ordered)?);
    }
    let mut owners: BTreeMap<String, &str> = BTreeMap::new();
    for item in &items {
        let others = item.args["tags"].as_array().into_iter().flatten();
        for tag in std::iter::once(&item.args["tag"]).chain(others).filter_map(Value::as_str) {
            // `app` and `app:latest` are one name.
            let full = if tag.contains(':') { tag.to_string() } else { format!("{tag}:latest") };
            if let Some(other) = owners.insert(full, &item.target).filter(|other| *other != item.target) {
                return Err(format!("'{other}' and '{}' both build the image '{tag}'; give one of them another tag.", item.target));
            }
        }
    }
    // One file, several stages asked for: none of them is unused.
    checks(&root, &mut items);
    Ok(Plan { files, items, groups: known.groups.into_keys().collect(), targets: known.targets.into_iter().map(|(name, _)| name).collect(), notes })
}

/// `target:` contexts first, then the target itself.
fn order(known: &Known, sets: &[Set], name: &str, under: &mut Vec<String>, out: &mut Vec<(String, Target)>) -> Said<()> {
    if out.iter().any(|(done, _)| done == name) {
        return Ok(());
    }
    if under.iter().any(|seen| seen == name) {
        return Err(format!("Target '{name}' needs itself ({}).", under.join(", ")));
    }
    let mut target = known.whole(name, &mut Vec::new())?;
    apply(&mut target, name, sets)?;
    if let Some(why) = target.bad.values().next() {
        return Err(format!("Target '{name}' can't be built: {why}"));
    }
    under.push(name.to_string());
    for need in needs(&target) {
        if known.target(&need).is_none() {
            return Err(format!("Target '{name}' needs '{need}'. There is no such target. {}", known.offer()));
        }
        order(known, sets, &need, under, out)?;
    }
    under.pop();
    out.push((name.to_string(), target));
    Ok(())
}

fn needs(target: &Target) -> Vec<String> {
    let contexts = target.attrs.get("contexts").and_then(Value::as_object).into_iter().flat_map(|map| map.values());
    let mut out: Vec<String> = contexts.filter_map(|value| value.as_str()?.strip_prefix("target:").map(String::from)).collect();
    out.sort();
    out.dedup();
    out
}

/// The chat's own tags for a target, and a note for each registry name that was cut off.
fn tags(name: &str, target: &Target, notes: &mut Vec<String>) -> Said<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for tag in target.names("tags").map_err(|why| format!("tags of '{name}': {why}"))? {
        let own = tag.rsplit('/').next().unwrap_or_default().to_string();
        if !vm_build::tag_ok(&own) {
            return Err(format!("'{tag}' of target '{name}' is not an image tag: lowercase letters, digits, '.', '_' and '-', then an optional ':version'."));
        }
        if own != tag {
            notes.push(format!("{tag} is built as {own}, this chat's own image; push it from the Images page."));
        }
        if !out.contains(&own) {
            out.push(own);
        }
    }
    if out.is_empty() {
        let own = name.to_lowercase();
        if !vm_build::tag_ok(&own) {
            return Err(format!("Target '{name}' has no tag, and its name can't be one: give it tags."));
        }
        out.push(own);
    }
    Ok(out)
}

/// `target`'s attributes as `image_build`'s arguments, each in the name `vm::build::Options` has.
fn item(root: &Root, folder: &str, ask: &Ask, name: &str, target: &Target, all: &[(String, Target)]) -> Said<Item> {
    let mut notes = Vec::new();
    let own = tags(name, target, &mut notes)?;
    let context = target.attrs.get("context").map_or(Ok(".".to_string()), text)?;
    let context = root.place(folder, if context.is_empty() { "." } else { &context }, &format!("context of '{name}',"))?;
    let mut args = Fields::new();
    args.insert("context".into(), json!(context));
    args.insert("tag".into(), json!(own[0]));
    if own.len() > 1 {
        args.insert("tags".into(), json!(own[1..]));
    }
    if let Some(seconds) = ask.timeout_s {
        args.insert("timeout_s".into(), json!(seconds));
    }
    for (key, value) in &target.attrs {
        let at = target.at.get(key).cloned().unwrap_or_default();
        let here = |why: String| format!("{at}: {key} of '{name}' {why}");
        let mut set = |name: &str, value: Value| drop(args.insert(name.into(), value));
        match key.as_str() {
            "context" | "tags" | "description" => {}
            "dockerfile" => set("dockerfile", root.place(&context, &text(value).map_err(here)?, &format!("dockerfile of '{name}',"))?.into()),
            "target" => {
                let stage = text(value).map_err(here)?;
                if !stage.is_empty() {
                    set("target", stage.into());
                }
            }
            "args" | "labels" | "annotations" => {
                let mut out = Fields::new();
                for (name, value) in pairs(value).map_err(here)?.iter().filter(|(_, value)| !value.is_null()) {
                    if key != "args" && name.starts_with("ducky.") {
                        return Err(here(format!("sets '{name}', which only Ducky sets.")));
                    }
                    out.insert(name.clone(), text(value).map_err(here)?.into());
                }
                if !out.is_empty() {
                    set(if key == "args" { "build_args" } else { key.as_str() }, out.into());
                }
            }
            "contexts" => {
                let mut out = Fields::new();
                for (part, value) in pairs(value).map_err(here)? {
                    let given = text(&value).map_err(here)?;
                    let found = if let Some(need) = given.strip_prefix("target:") {
                        let needed = all.iter().find(|(name, _)| name == need).map(|(_, target)| target).ok_or_else(|| here(format!("needs '{need}', which is not there.")))?;
                        if needed.attrs.get("output").map(output).transpose().map_err(here)?.flatten().is_some() {
                            return Err(here(format!("needs '{need}', which builds files and no image.")));
                        }
                        vm_build::image_name(&super::vm::OwnerKey::new(root.chat, root.chat), &tags(need, needed, &mut Vec::new())?[0])
                    } else if let Some(image) = given.strip_prefix("docker-image://") {
                        image.to_string()
                    } else if given.starts_with("oci-layout://") {
                        return Err(here("names an image folder (oci-layout), which is not read here.".into()));
                    } else {
                        root.place(folder, &given, &format!("context '{part}' of '{name}',"))?
                    };
                    out.insert(part, found.into());
                }
                if !out.is_empty() {
                    set("contexts", out.into());
                }
            }
            "platforms" | "ulimits" | "extra-hosts" => {
                let between = if key == "extra-hosts" { ":" } else { "=" };
                let mut all: Vec<String> = match value {
                    Value::Object(map) => map.iter().map(|(name, value)| Ok(format!("{name}{between}{}", limit(value)?))).collect::<Said<_>>().map_err(here)?,
                    _ => texts(value).map_err(here)?,
                };
                // `local` is the builder's own platform: what a build has when none is named.
                all.retain(|one| key != "platforms" || one != "local");
                if !all.is_empty() {
                    set(match key.as_str() { "extra-hosts" => "add_host", same => same }, all.into());
                }
            }
            "secret" => {
                let mut names = Vec::new();
                for one in list(value) {
                    let one = spec(&one).map_err(here)?;
                    let id = one.get("id").or_else(|| one.get("")).cloned().unwrap_or_default();
                    if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
                        return Err(here("needs a secret's name, like id=npm.".into()));
                    }
                    if one.contains_key("src") || one.contains_key("source") || one.contains_key("env") {
                        notes.push(format!("The secret '{id}' comes from the ones saved on the Builds page, not from the file or variable named here."));
                    }
                    names.push(id);
                }
                if !names.is_empty() {
                    set("secrets", names.into());
                }
            }
            "ssh" => {
                if !list(value).is_empty() {
                    notes.push("ssh uses the key saved on the Builds page.".into());
                    set("ssh", true.into());
                }
            }
            "cache-from" | "cache-to" => {
                for one in list(value) {
                    let one = spec(&one).map_err(here)?;
                    let repo = one.get("ref").or_else(|| one.get("")).filter(|_| one.get("type").is_none_or(|kind| kind == "registry"));
                    let Some(repo) = repo else {
                        notes.push(format!("{key} type={} is left out: Ducky's shared cache is a registry repository.", one.get("type").map_or("", String::as_str)));
                        continue;
                    };
                    // The cache is a bare repository: the tag after the last '/' goes.
                    let repo = repo.rfind(':').filter(|colon| repo.rfind('/').is_none_or(|slash| slash < *colon)).map_or(repo.as_str(), |colon| &repo[..colon]);
                    if key == "cache-to" && !ask.cache_write {
                        notes.push(format!("The cache {repo} is only read: writing to it needs your word."));
                        continue;
                    }
                    if args.get("cache_repo").is_some_and(|taken| taken != repo) {
                        notes.push(format!("{key} {repo} is left out: one build has one cache."));
                        continue;
                    }
                    args.insert("cache_repo".into(), json!(repo));
                    if key == "cache-to" {
                        args.insert("cache_write".into(), true.into());
                    }
                }
            }
            "no-cache" => {
                if truth(value).map_err(here)? {
                    set("no_cache", true.into());
                }
            }
            "pull" => {
                if truth(value).map_err(here)? {
                    set("pull", true.into());
                }
            }
            "output" => {
                let all = list(value);
                if all.len() > 1 {
                    return Err(here("names more than one; a build here has one.".into()));
                }
                if all.first().map(spec).transpose().map_err(here)?.is_some_and(|one| one.get("type").is_some_and(|kind| kind == "registry") || one.get("push").is_some_and(|push| push == "true")) {
                    notes.push("The image is not pushed: push it from the Images page.".into());
                }
                if let Some((kind, path)) = output(value).map_err(here)? {
                    let kept = if kind == "none" { kind.to_string() } else { format!("{kind}:{}", root.place(folder, &path, &format!("output of '{name}',"))?) };
                    set("output", kept.into());
                }
            }
            "network" => match text(value).map_err(here)?.as_str() {
                "none" => set("network", "none".into()),
                "" | "default" => {}
                other => return Err(here(format!("asks for '{other}': a build here has the normal network or none."))),
            },
            "shm-size" => set("shm_size", text(value).map_err(here)?.into()),
            "dockerfile-inline" => return Err(here("is not read here: write it to a file and name that.".into())),
            "resource" => notes.push(format!("{at}: resource limits are left out; Ducky's own caps hold the whole build.")),
            "attest" | "provenance" | "sbom" | "call" | "entitlements" | "no-cache-filter" | "policy" | "isolation" | "privileged" => notes.push(format!("{at}: {key} is left out; Ducky's builds don't have it.")),
            _ => return Err(format!("{at}: '{key}' in target '{name}' is not known here. Correct or remove it.")),
        }
    }
    let known = serde_json::to_value(vm_build::Options::default()).unwrap_or_default();
    let missing: Vec<String> = args.keys().filter(|key| !["context", "tag", "dockerfile", "target", "timeout_s", "no_cache"].contains(&key.as_str()) && known.get(key.as_str()).is_none()).cloned().collect();
    if !missing.is_empty() {
        notes.push(not_yet(&missing));
    }
    let image = vm_build::image_name(&super::vm::OwnerKey::new(root.chat, root.chat), &own[0]);
    Ok(Item { target: name.into(), image, args: args.into(), needs: needs(target), notes, checks: Vec::new(), missing })
}

fn not_yet(missing: &[String]) -> String {
    format!("This Ducky's builds can't take {} yet, so this target won't build.", missing.join(", "))
}

/// A ulimit's value: a number, `soft:hard`, or `{soft, hard}`.
fn limit(value: &Value) -> Said<String> {
    match (value.get("soft"), value.get("hard")) {
        (Some(soft), Some(hard)) => Ok(format!("{}:{}", text(soft)?, text(hard)?)),
        _ => text(value),
    }
}

/// Where the result goes when it is no image: (`folder`, `tar` or `none`, path).
fn output(value: &Value) -> Said<Option<(&'static str, String)>> {
    let Some(first) = list(value).first().map(spec).transpose()? else { return Ok(None) };
    let to = |kind| first.get("dest").filter(|path| !path.is_empty()).map(|path| Some((kind, path.clone()))).ok_or_else(|| "needs a dest.".to_string());
    match (first.get("type").map(String::as_str), first.get("")) {
        (Some("local"), _) => to("folder"),
        (Some("tar" | "oci"), _) => to("tar"),
        (Some("docker"), _) if first.contains_key("dest") => to("tar"),
        (Some("cacheonly"), _) => Ok(Some(("none", String::new()))),
        (Some("docker" | "image" | "registry"), _) => Ok(None),
        (None, Some(path)) if path.is_empty() => Ok(None),
        (None, Some(path)) => Ok(Some(("folder", path.clone()))),
        (kind, _) => Err(format!("of type '{}' is not known here.", kind.unwrap_or_default())),
    }
}

/// `build_checks` over each item's Dockerfile, with all stages asked of that file.
fn checks(root: &Root, items: &mut [Item]) {
    let file_of = |item: &Item| {
        let context = root.sandbox.join(item.args["context"].as_str().unwrap_or("."));
        let file = item.args["dockerfile"].as_str().map_or_else(|| build_checks::default_dockerfile(&context), |file| root.sandbox.join(file));
        (context, file)
    };
    let asked: Vec<_> = items.iter().map(|item| (file_of(item), item.args["target"].as_str().unwrap_or_default().to_string())).collect();
    for (item, ((context, file), _)) in items.iter_mut().zip(&asked) {
        if !paths::is_sandbox_path(file, root.chat) {
            continue; // refused by name when it is built
        }
        let Ok(text) = std::fs::read_to_string(file) else {
            item.notes.push(format!("'{}' is not there, so this target can't build.", file.strip_prefix(root.sandbox).unwrap_or(file).display()));
            continue;
        };
        let targets: Vec<String> = asked.iter().filter(|((_, other), _)| other == file).map(|(_, stage)| stage.clone()).collect();
        let checked = build_checks::check_in(&text, &Place { context: Some(context), dockerfile: Some(file), targets: &targets });
        item.checks = checked.notes.iter().map(build_checks::Note::json).collect();
    }
}

// ---------------------------------------------------------------- the run

/// One bake while it runs and after it.
struct Bake {
    id: String,
    chat: String,
    results: Mutex<Vec<Value>>,
    stop: AtomicBool,
    done: AtomicBool,
}

static BAKES: Mutex<Vec<Arc<Bake>>> = Mutex::new(Vec::new());

fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Bake {
    fn new(chat: &str, items: &[Item]) -> Self {
        let results = items.iter().map(|item| json!({"target": item.target, "image": item.image, "state": "waiting"})).collect();
        Self { id: crate::api::uuid4(), chat: chat.into(), results: Mutex::new(results), stop: AtomicBool::new(false), done: AtomicBool::new(false) }
    }

    /// One bake per chat at a time.
    fn begin(chat: &str, items: &[Item]) -> Result<Arc<Self>, Value> {
        let mut bakes = held(&BAKES);
        if let Some(running) = bakes.iter().find(|bake| bake.chat == chat && !bake.done.load(Ordering::SeqCst)) {
            let mut no = refusal("busy", "This chat is already building a bake file.".into(), Some("Wait for it, or stop it first."));
            no["run"] = json!(running.id);
            return Err(no);
        }
        let bake = Arc::new(Self::new(chat, items));
        bakes.push(bake.clone());
        // Only finished ones make room.
        while bakes.len() > KEPT_RUNS {
            let Some(old) = bakes.iter().position(|bake| bake.done.load(Ordering::SeqCst)) else { break };
            bakes.remove(old);
        }
        Ok(bake)
    }

    fn find(chat: &str, id: &str) -> Option<Arc<Self>> {
        held(&BAKES).iter().rev().find(|bake| bake.chat == chat && (id.is_empty() || bake.id == id)).cloned()
    }

    /// Which is which: `ok` only when every target is built.
    fn answer(&self) -> Value {
        let results = held(&self.results).clone();
        let done = self.done.load(Ordering::SeqCst);
        let named = |state: &str| results.iter().filter(|one| one["state"] == state).filter_map(|one| one["target"].as_str()).collect::<Vec<_>>().join(", ");
        let (built, failed, skipped) = (named("built"), named("failed"), named("skipped"));
        let mut out = json!({"ok": true, "run": self.id, "running": !done, "results": results});
        if done && !(failed.is_empty() && skipped.is_empty()) {
            let said: Vec<String> = [("Failed", failed), ("Not built", skipped), ("Built", built)].into_iter().filter(|(_, names)| !names.is_empty()).map(|(what, names)| format!("{what}: {names}.")).collect();
            out["ok"] = false.into();
            out["code"] = "build_failed".into();
            out["error"] = said.join(" ").into();
        }
        out
    }

    /// Every item in turn. One whose need wasn't built is skipped; the others go on.
    fn run(&self, items: &[Item], build: &dyn Fn(&Item) -> Said<Value>) -> Value {
        for (index, item) in items.iter().enumerate() {
            let put = |fields: Value| {
                let mut results = held(&self.results);
                for (key, value) in fields.as_object().into_iter().flatten() {
                    results[index][key] = value.clone();
                }
            };
            let unbuilt = held(&self.results).iter().filter(|one| one["state"] != "built").filter_map(|one| one["target"].as_str()).find(|name| item.needs.iter().any(|need| need == name)).map(String::from);
            if self.stop.load(Ordering::SeqCst) {
                put(json!({"state": "skipped", "error": "The run was stopped before it."}));
                continue;
            }
            if let Some(need) = unbuilt {
                put(json!({"state": "skipped", "error": format!("It needs '{need}', which wasn't built.")}));
                continue;
            }
            put(json!({"state": "running"}));
            match if item.missing.is_empty() { build(item) } else { Err(not_yet(&item.missing)) } {
                Ok(done) => put(json!({"state": "built", "image": done["image"].as_str().unwrap_or(&item.image), "build": done["build"], "seconds": done["seconds"], "cache": done["cache"], "warnings": done["warnings"]})),
                Err(why) => put(json!({"state": "failed", "error": why})),
            }
        }
        self.done.store(true, Ordering::SeqCst);
        self.answer()
    }
}

/// A run that panics must not leave its chat "already building".
struct Ends(Arc<Bake>);

impl Drop for Ends {
    fn drop(&mut self) {
        self.0.done.store(true, Ordering::SeqCst);
    }
}

/// One build through the normal path, as `sandbox_image_build` does it. Blocking.
fn build_now(me: &agent_reads::Caller, item: &Item) -> Said<Value> {
    let engine = super::vm::production_for(&me.chat);
    let to_box = |path: &Path| super::vm::paths::client_path(&path.to_string_lossy());
    let owner = agent_actions::owner(me);
    let named = item.args["contexts"].as_object();
    let bases = |bases: &[String]| {
        super::tools::bases_ok(bases)?;
        if let Some(engine) = engine.as_deref() {
            engine.wake().map_err(|error| error.to_string())?;
        }
        // A base the bake file names as a context isn't pulled: the build is handed it.
        let pulled: Vec<String> = bases.iter().filter(|base| !named.is_some_and(|named| named.contains_key(*base))).cloned().collect();
        builds::fetch_bases(super::registry::shared(), &owner, &pulled, &builds::history(&me.chat))
    };
    let built = builds::image_build(engine.as_deref(), &owner, &me.chat, &item.args, &to_box, &bases);
    if let Some(image) = built.as_ref().ok().and_then(|answer| answer["image"].as_str()) {
        super::inventory::image_ran_by(image, &me.chat);
    }
    built
}

fn planned(chat: &str, ask: &Ask) -> Result<Plan, Value> {
    let sandbox = paths::sandbox_dir(chat, false).map_err(|why| refusal("invalid", why, None))?;
    plan(&sandbox, chat, ask).map_err(|why| refusal("invalid", why, Some("Nothing was built. Correct the file, then show it again.")))
}

/// Runs the plan; after `wait` it answers with how far it is and goes on.
fn start(me: agent_reads::Caller, plan: Plan, wait: Option<Duration>) -> Value {
    if super::vm::production_for(&me.chat).is_none() {
        return refusal("disconnected", builds::NO_VM.into(), None);
    }
    let bake = match Bake::begin(&me.chat, &plan.items) {
        Ok(bake) => bake,
        Err(no) => return no,
    };
    let running = bake.clone();
    let work = move || {
        let _ends = Ends(running.clone());
        running.run(&plan.items, &|item| build_now(&me, item))
    };
    match wait {
        Some(wait) => project_services::within(wait, work, || bake.answer()),
        None => work(),
    }
}

// ---------------------------------------------------------------- the calls

/// `show`, `build`, `status` or `stop` for `chat`. Blocking.
fn answer(chat: &str, action: &str, request: &Value) -> Value {
    let run = request["run"].as_str().unwrap_or_default();
    match action {
        "show" | "build" => {
            let plan = match Ask::read(request).map_err(|why| refusal("invalid", why, None)).and_then(|ask| planned(chat, &ask)) {
                Ok(plan) => plan,
                Err(no) => return no,
            };
            if action == "show" {
                return plan.shown();
            }
            // What is built is what was seen.
            if request["token"].as_str() != Some(plan.token().as_str()) {
                let mut no = refusal("preview_stale", "The files changed since they were shown, or were never shown; nothing was built.".into(), Some("Look at the new list, then build it."));
                no["preview"] = plan.shown();
                return no;
            }
            start(agent_reads::Caller { chat: chat.into(), project: String::new() }, plan, Some(TAB_WAIT))
        }
        "status" | "stop" => {
            let Some(bake) = Bake::find(chat, run) else { return refusal("not_found", "This chat has no such bake run.".into(), None) };
            if action == "stop" {
                bake.stop.store(true, Ordering::SeqCst);
            }
            let mut out = bake.answer();
            if action == "stop" && out["running"] == true {
                out["note"] = json!("No further target starts. The one being built goes on: cancel it in the build list.");
            }
            out
        }
        other => refusal("invalid", format!("'{other}' is not a bake action: show, build, status or stop."), None),
    }
}

async fn blocking(work: impl FnOnce() -> Value + Send + 'static) -> Value {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// `sandbox_bake(action, request)`. `request`: `{chat_id, folder?, files?, targets?, var?,
/// set?, timeout_s?, cache_write?}`, for `build` with the `token` that `show` answered, for
/// `status` and `stop` the `run`.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(later) = platform_notice::later_here("bake") {
        return later;
    }
    let (chat, request) = build_checks::request_of(&args);
    let action = args.get("action").and_then(Value::as_str).unwrap_or_default().to_string();
    blocking(move || answer(&chat, &action, &request)).await
}

/// An agent's call (the same fields, `action` beside them); `who` says which chat asks. A build
/// shows the Allow card with everything it will build, and never writes a shared cache.
pub async fn agent(args: Value, who: Value) -> Value {
    if let Some(later) = platform_notice::later_here("bake") {
        return later;
    }
    let Some(me) = agent_reads::caller(&who) else { return agent_reads::failed(agent_reads::NO_CHAT, "no_chat") };
    let action = args["action"].as_str().unwrap_or("show").to_string();
    if action != "build" {
        return blocking(move || answer(&me.chat, &action, &args)).await;
    }
    let ask = match Ask::read(&args) {
        Ok(ask) => Ask { cache_write: false, ..ask },
        Err(why) => return refusal("invalid", why, None),
    };
    let chat = me.chat.clone();
    let plan = match tokio::task::spawn_blocking(move || planned(&chat, &ask)).await {
        Ok(Ok(plan)) => plan,
        Ok(Err(no)) => return no,
        Err(error) => return refusal("unknown", error.to_string(), None),
    };
    let Some(api) = crate::bridge::island_host::app() else { return refusal("forbidden", "Ducky's window didn't answer, so nobody could allow this build.".into(), None) };
    let word = super::tools::ask_to_run(api, &me.chat, &format!("Build {} images from {}", plan.items.len(), plan.files.join(", ")), &card(&plan)).await;
    if !matches!(word.as_str(), "once" | "sandbox") {
        return refusal("forbidden", word, None);
    }
    blocking(move || start(me, plan, None)).await
}

/// The Allow card's detail: each image, and the saved keys it may read.
fn card(plan: &Plan) -> String {
    let line = |item: &Item| {
        let mut line = format!("{} -> {}", item.target, item.image);
        let secrets = texts(&item.args["secrets"]).unwrap_or_default();
        if !secrets.is_empty() {
            line.push_str(&format!(", reads the saved secrets: {}", secrets.join(", ")));
        }
        if item.args["ssh"] == true {
            line.push_str(", uses the saved SSH key");
        }
        line
    };
    plan.items.iter().map(line).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;

    /// A sandbox under the real root whose id starts with `b2e65e88`; removed on drop.
    struct Sbx {
        id: String,
        dir: PathBuf,
    }

    impl Sbx {
        fn new() -> Self {
            let id = format!("b2e65e88-bake-{}", crate::api::uuid4());
            let sbx = Self { dir: paths::root().join(&id), id };
            sbx.put("work/Dockerfile", "FROM alpine:3.20\n");
            sbx
        }
        fn put(&self, name: &str, text: &str) {
            let file = self.dir.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        fn plan(&self, request: Value) -> Said<Plan> {
            plan(&self.dir, &self.id, &Ask::read(&request)?)
        }
        /// `docker-bake.hcl` of its own, shown with `request`.
        fn hcl(&self, text: &str, request: Value) -> Said<Plan> {
            self.put("work/docker-bake.hcl", text);
            self.plan(request)
        }
    }

    impl Drop for Sbx {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn names(plan: &Plan) -> Vec<&str> {
        plan.items.iter().map(|item| item.target.as_str()).collect()
    }

    fn args<'a>(plan: &'a Plan, target: &str) -> &'a Value {
        &plan.items.iter().find(|item| item.target == target).unwrap().args
    }

    #[test]
    fn a_group_builds_its_targets() {
        let sbx = Sbx::new();
        let file = r#"
            group "default" { targets = ["api", "more"] }
            group "more" { targets = ["web", "worker", "api"] }
            target "api" {
              context    = "."   # here
              dockerfile = "Dockerfile"
              tags       = ["ghcr.io/me/api:1", "api:dev"]
            }
            target "web" {}
            target "worker" { target = "run" }
            target "old" {}
        "#;
        let plan = sbx.hcl(file, json!({})).unwrap();
        assert_eq!(names(&plan), ["api", "web", "worker"]);
        assert_eq!(*args(&plan, "api"), json!({"context": "work", "tag": "api:1", "tags": ["api:dev"], "dockerfile": "work/Dockerfile"}));
        assert_eq!(*args(&plan, "worker"), json!({"context": "work", "tag": "worker", "target": "run"}));
        assert!(plan.items[0].notes[0].contains("ghcr.io/me/api:1 is built as api:1"));
        assert_eq!(names(&sbx.plan(json!({"targets": ["w*", "old"]})).unwrap()), ["web", "worker", "old"]);
        let none = sbx.plan(json!({"targets": ["wbe"]})).unwrap_err();
        assert!(none.contains("no target or group 'wbe'") && none.contains("worker"), "{none}");
        assert!(sbx.hcl("target \"a\" {}\n", json!({})).unwrap_err().contains("no 'default'"));
        assert_eq!(names(&sbx.hcl("target \"default\" {}\n", json!({})).unwrap()), ["default"]);
    }

    #[test]
    fn the_json_form_reads_the_same() {
        let sbx = Sbx::new();
        let file = json!({"variable": {"TAG": {"default": "dev"}}, "group": {"default": {"targets": ["app"]}}, "target": {"app": {"tags": ["app:${TAG}"], "args": {"A": "$${B}", "N": 1}, "no-cache": true}}});
        sbx.put("work/docker-bake.json", &file.to_string());
        let plan = sbx.plan(json!({"var": {"TAG": "2"}})).unwrap();
        assert_eq!(*args(&plan, "app"), json!({"context": "work", "tag": "app:2", "build_args": {"A": "${B}", "N": "1"}, "no_cache": true}));
    }

    #[test]
    fn inherits_is_applied() {
        let sbx = Sbx::new();
        let file = r#"
            target "one" { args = { A = "one", B = "one" }, target = "one" }
        "#;
        assert!(sbx.hcl(file, json!({"targets": ["one"]})).is_err(), "attributes stand on lines of their own");
        let file = r#"
            target "one" {
              args = { A = "one", B = "one", C = "one" }
              target = "one"
            }
            target "two" {
              args = { B = "two", C = "two" }
              target = "two"
            }
            target "app" {
              inherits = ["one", "two"]
              args = { C = "app" }
            }
            target "loop" { inherits = ["loop"] }
            target "lost" { inherits = ["gone"] }
        "#;
        let plan = sbx.hcl(file, json!({"targets": ["app"]})).unwrap();
        assert_eq!(args(&plan, "app")["build_args"], json!({"A": "one", "B": "two", "C": "app"}), "the last parent wins, then the target");
        assert_eq!(args(&plan, "app")["target"], "two");
        assert!(sbx.plan(json!({"targets": ["loop"]})).unwrap_err().contains("inherits from itself"));
        assert!(sbx.plan(json!({"targets": ["lost"]})).unwrap_err().contains("no target 'gone'"));
    }

    #[test]
    fn values_are_worked_out() {
        let sbx = Sbx::new();
        let file = r#"
            variable "TAG" { default = "dev" }
            variable "REPO" { default = "me/${TAG}" }
            variable "RELEASE" { default = false }
            variable "EMPTY" {}
            target "base" { tags = ["base:${TAG}"] }
            target "app" {
              tags = [
                "app:${TAG}",
                RELEASE ? "app:latest" : "",
                notequal("", EMPTY) ? "app:${EMPTY}" : "",
              ]
              labels = {
                "repo" = REPO
                from   = join(",", target.base.tags)
                shell  = "$${HOME}"
                kind   = TAG == "dev" && !RELEASE ? upper("test") : "real"
              }
            }
        "#;
        let plan = sbx.hcl(file, json!({"targets": ["app"]})).unwrap();
        assert_eq!(args(&plan, "app")["tag"], "app:dev");
        assert_eq!(args(&plan, "app")["labels"], json!({"repo": "me/dev", "from": "base:dev", "shell": "${HOME}", "kind": "TEST"}));
        sbx.put("work/.env", "TAG=env\nexport EMPTY=\"x\" # why\n");
        let plan = sbx.plan(json!({"targets": ["app"]})).unwrap();
        assert_eq!((&args(&plan, "app")["tag"], &args(&plan, "app")["tags"]), (&json!("app:env"), &json!(["app:x"])));
        let plan = sbx.plan(json!({"targets": ["app"], "var": ["TAG=var", "RELEASE=true", "NOBODY=1"]})).unwrap();
        assert_eq!((&args(&plan, "app")["tag"], &args(&plan, "app")["tags"]), (&json!("app:var"), &json!(["app:latest", "app:x"])), "var beats .env");
        assert!(plan.notes[0].contains("'NOBODY'"));
        assert!(sbx.plan(json!({"targets": ["app"], "var": {"RELEASE": "maybe"}})).is_err());
    }

    /// The shapes of the bake files of buildkit, moby and Jenkins.
    #[test]
    fn what_real_files_use_is_read() {
        let sbx = Sbx::new();
        let file = r#"
            variable "DESTDIR" { default = "" }
            variable "GO" { default = null }
            variable "RELEASES" { default = [21, 25] }
            variable "FULL" { default = "3.25.1" }
            variable "REV" { default = 0 }
            function "bindir" {
              params = [defaultdir]
              result = DESTDIR != "" ? DESTDIR : "./bin/${defaultdir}"
            }
            function "tags" {
              params = [name, jdk]
              result = flatten([
                ["${name}:${jdk}"],
                # newest only
                equal(jdk, 25) ? ["${name}:new"] : [],
                REV > 0 ? ["${name}:${jdk}-${REV}"] : [],
              ])
            }
            target "_common" {
              args = {
                GO = GO // from the caller
                FLAGS = GO == "1" ? "-cover" : null
                KEEP = 1
              }
            }
            target "default" {
              inherits  = ["_common"]
              output    = [bindir("build")]
              platforms = GO != null && GO != "" ? ["linux/arm64"] : ["local"]
              labels    = { short = regex_replace(FULL, "\\.\\d+$", ""), lts = length(regexall("[0-9]+[.]", FULL)) < 2 }
            }
            target "jdk" {
              matrix = { release = RELEASES }
              name   = "jdk${release}"
              tags   = tags("app", release)
            }
            target "files" {
              matrix     = { dockerfile = ["Dockerfile"] }
              name       = "files-${md5(dockerfile)}"
              dockerfile = dockerfile
            }
            target "odd" {
              matrix = { a = ["1"] }
              name   = "odd-${uuidv4()}"
            }
        "#;
        let plan = sbx.hcl(file, json!({})).unwrap();
        assert_eq!(*args(&plan, "default"), json!({"context": "work", "tag": "default", "build_args": {"KEEP": "1"}, "output": "folder:work/bin/build", "labels": {"short": "3.25", "lts": "false"}}));
        let plan = sbx.plan(json!({"var": {"GO": "1", "REV": "2"}, "targets": ["default", "jdk", "files"]})).unwrap();
        assert_eq!((&args(&plan, "default")["build_args"]["FLAGS"], &args(&plan, "default")["platforms"]), (&json!("-cover"), &json!(["linux/arm64"])));
        assert_eq!((&args(&plan, "jdk21")["tag"], &args(&plan, "jdk25")["tags"]), (&json!("app:21"), &json!(["app:new", "app:25-2"])));
        assert_eq!(names(&plan)[3], format!("files-{}", md5::Md5::digest(b"Dockerfile").iter().map(|b| format!("{b:02x}")).collect::<String>()));
        // A name that can't be told stops its own target and no other.
        assert!(sbx.plan(json!({"targets": ["odd"]})).unwrap_err().contains("uuidv4()"));
        let why = sbx.hcl("function \"f\" {\n  params = [a]\n  result = f(a)\n}\ntarget \"default\" { target = f(\"x\") }\n", json!({})).unwrap_err();
        assert!(why.contains("leads back to itself"), "{why}");
        assert!(sbx.hcl("function \"f\" {\n  params = [a]\n  result = a\n}\ntarget \"default\" { target = f() }\n", json!({})).unwrap_err().contains("takes 1 value(s), and got 0"));
    }

    #[test]
    fn duckys_own_environment_is_never_read() {
        let sbx = Sbx::new();
        let name = std::env::vars().map(|(name, _)| name).find(|name| name.eq_ignore_ascii_case("path")).unwrap();
        let plan = sbx.hcl(&format!("variable \"{name}\" {{ default = \"mine\" }}\ntarget \"default\" {{ args = {{ P = {name} }} }}\n"), json!({})).unwrap();
        assert_eq!(args(&plan, "default")["build_args"]["P"], "mine");
    }

    #[test]
    fn an_unknown_part_is_named() {
        let sbx = Sbx::new();
        let of = |text: &str| sbx.hcl(text, json!({}));
        assert_eq!(of("target \"default\" {\n  tag = [\"a\"]\n  contxt = \".\"\n}\n").unwrap_err(), "docker-bake.hcl line 3: 'contxt' in target 'default' is not known here. Correct or remove it.");
        let why = of("target \"default\" {\n\n  labels = { at = timestamp() }\n}\n").unwrap_err();
        assert!(why.contains("docker-bake.hcl line 3") && why.contains("timestamp()"), "{why}");
        let why = of("target \"default\" {\n  tags = [for t in [\"a\"] : \"x:${t}\"]\n}\n").unwrap_err();
        assert!(why.contains("line 2") && why.contains("'for'"), "{why}");
        assert!(of("widget \"a\" {}\n").unwrap_err().contains("line 1: 'widget'"));
        assert!(of("target \"default\" {\n  tags = [\"a\"\n").unwrap_err().contains("is missing"));
        assert!(of("target \"default\" {\n  tags = [NOPE]\n}\n").unwrap_err().contains("line 2: nothing is called 'NOPE'"));
        assert!(of("target \"default\" {\n  args = { N = 1 + 2 }\n}\n").unwrap_err().contains("line 2: a sum is not read here"));
        // Only the target that needs it stops; a check on a variable is a note.
        let plan = of("variable \"V\" {\n  default = \"1\"\n  validation {\n    condition = strlen(V) >= 1 && V != \"\"\n  }\n}\ntarget \"default\" {}\ntarget \"late\" { labels = { at = timestamp() } }\n").unwrap();
        assert!(plan.notes[0].contains("line 3") && plan.notes[0].contains("validation of 'V'"), "{:?}", plan.notes);
        // Known to Docker, left out here, and said so.
        let plan = of("target \"default\" {\n  attest = [\"type=sbom\"]\n  resource = { memory = \"1g\" }\n}\n").unwrap();
        assert!(plan.items[0].notes[0].contains("line 2: attest") && plan.items[0].notes[1].contains("line 3: resource limits"));
    }

    #[test]
    fn a_value_that_leads_back_to_itself_ends() {
        let sbx = Sbx::new();
        let of = |text: &str| sbx.hcl(text, json!({})).unwrap_err();
        assert!(of("variable \"A\" { default = B }\nvariable \"B\" { default = A }\ntarget \"default\" { args = { X = A } }\n").contains("leads back to itself"));
        let mut bomb = String::from("variable \"V0\" { default = \"xxxxxxxxxxxxxxxx\" }\n");
        for n in 1..30 {
            bomb.push_str(&format!("variable \"V{n}\" {{ default = \"${{V{0}}}${{V{0}}}\" }}\n", n - 1));
        }
        assert!(of(&format!("{bomb}target \"default\" {{ args = {{ X = V29 }} }}\n")).contains("too"));
        assert!(of(&format!("target \"default\" {{ args = {} }}\n", "[".repeat(5000))).contains("nested too deep"));
        assert!(of(&format!("target \"default\" {{ args = a{} }}\n", ".a".repeat(5000))).contains("too long"));
    }

    #[test]
    fn files_merge_in_dockers_order() {
        let sbx = Sbx::new();
        sbx.put("work/compose.yaml", "services:\n  app:\n    build:\n      context: .\n      args: {A: compose, B: compose, C: compose}\n  db:\n    image: postgres:16\n");
        sbx.put("work/docker-bake.json", r#"{"target": {"app": {"args": {"B": "json", "C": "json"}}}}"#);
        sbx.put("work/docker-bake.hcl", "target \"app\" {\n  args = { C = \"hcl\" }\n}\n");
        sbx.put("work/docker-bake.override.hcl", "target \"app\" {\n  tags = [\"last:1\"]\n}\n");
        let plan = sbx.plan(json!({})).unwrap();
        assert_eq!(plan.files, ["work/compose.yaml", "work/docker-bake.json", "work/docker-bake.hcl", "work/docker-bake.override.hcl"]);
        assert_eq!(names(&plan), ["app"], "the services with a build are the default group");
        assert_eq!(args(&plan, "app")["build_args"], json!({"A": "compose", "B": "json", "C": "hcl"}));
        assert_eq!(args(&plan, "app")["tag"], "last:1");
        let one = sbx.plan(json!({"files": ["work/compose.yaml"]})).unwrap();
        assert_eq!(args(&one, "app")["build_args"]["C"], "compose", "a named file is read alone");
        assert_eq!(DEFAULT_FILES[0], "compose.yaml");
        assert_eq!(DEFAULT_FILES[7], "docker-bake.override.hcl");
    }

    #[test]
    fn a_compose_files_builds_are_read() {
        let sbx = Sbx::new();
        sbx.put("work/.env", "V=2\n");
        sbx.put("work/api/Dockerfile", "FROM base\n");
        let file = r#"
x-common: &common
  args: {MODE: "${MODE:-prod}", V: $V, PRICE: "$$5"}
services:
  base.img:
    build: .
  api:
    image: me/api:${V}
    environment: {X: "${NOPE:?only for running}"}
    build:
      <<: *common
      context: ./api
      additional_contexts: ["base=service:base.img"]
      secrets: [npm, {source: pip}]
      x-bake:
        no-cache: true
        platforms: [linux/amd64, linux/arm64]
        cache-from: ["type=registry,ref=ghcr.io/me/cache:api"]
        cache-to: ["type=registry,ref=ghcr.io/me/cache:api"]
"#;
        sbx.put("work/compose.yaml", file);
        let plan = sbx.plan(json!({})).unwrap();
        assert_eq!(names(&plan), ["base_img", "api"]);
        let api = args(&plan, "api");
        assert_eq!((&api["context"], &api["tag"]), (&json!("work/api"), &json!("api:2")));
        assert_eq!(api["build_args"], json!({"MODE": "prod", "V": "2", "PRICE": "$5"}));
        assert_eq!(api["contexts"]["base"], "ducky-b2e65e88/base_img");
        assert_eq!((&api["secrets"], &api["platforms"]), (&json!(["npm", "pip"]), &json!(["linux/amd64", "linux/arm64"])));
        assert_eq!((&api["cache_repo"], api.get("cache_write"), &api["no_cache"]), (&json!("ghcr.io/me/cache"), None, &json!(true)));
        assert!(plan.items[1].notes.iter().any(|note| note.contains("needs your word")));
        let word = sbx.plan(json!({"cache_write": true})).unwrap();
        assert_eq!(args(&word, "api")["cache_write"], true);
    }

    #[test]
    fn a_matrix_makes_one_target_each() {
        let sbx = Sbx::new();
        let file = r#"
            group "default" { targets = ["app"] }
            target "app" {
              name = "app-${tgt}-${item.v}"
              matrix = {
                tgt  = ["web", "api"]
                item = [{ v = "1" }, { v = "2" }]
              }
              target = tgt
              args = { V = item.v }
            }
        "#;
        let plan = sbx.hcl(file, json!({})).unwrap();
        assert_eq!(names(&plan), ["app-web-1", "app-web-2", "app-api-1", "app-api-2"]);
        assert_eq!((&args(&plan, "app-api-2")["target"], &args(&plan, "app-api-2")["build_args"]["V"]), (&json!("api"), &json!("2")));
        assert!(sbx.hcl("target \"default\" {\n  matrix = { a = [\"1\"] }\n}\n", json!({})).unwrap_err().contains("needs a name"));
        assert!(sbx.hcl("target \"a\" {\n  name = \"b\"\n  matrix = { a = [\"1\", \"2\"] }\n}\n", json!({})).unwrap_err().contains("Two targets"));
    }

    #[test]
    fn a_setting_replaces_adds_or_clears() {
        let sbx = Sbx::new();
        let file = "group \"default\" { targets = [\"app\", \"web\"] }\ntarget \"app\" {\n  platforms = [\"linux/amd64\"]\n  args = { A = \"1\", B = \"1\" }\n  target = \"dev\"\n}\ntarget \"web\" {}\n";
        let plan = sbx.hcl(file, json!({"set": ["app.platform+=linux/arm64", "*.args.A=2", "app.args.B=", "app.target=", "web.tags=w:1", "web.tags=w:2"]})).unwrap();
        assert_eq!(*args(&plan, "app"), json!({"context": "work", "tag": "app", "platforms": ["linux/amd64", "linux/arm64"], "build_args": {"A": "2"}}));
        assert_eq!((&args(&plan, "web")["tag"], &args(&plan, "web")["tags"]), (&json!("w:1"), &json!(["w:2"])));
        let plan = sbx.plan(json!({"set": ["app.platform=linux/arm64"]})).unwrap();
        assert_eq!(args(&plan, "app")["platforms"], json!(["linux/arm64"]));
        assert!(sbx.plan(json!({"set": ["nope.target=x"]})).unwrap_err().contains("no target is called like 'nope'"));
        for bad in ["app", "app=1", "app.args=1", "app.target.x=1"] {
            assert!(sbx.plan(json!({"set": [bad]})).unwrap_err().contains("is not a setting"), "{bad}");
        }
    }

    #[test]
    fn a_target_used_as_a_context_is_built_first() {
        let sbx = Sbx::new();
        let file = "target \"default\" {\n  contexts = { base = \"target:base\", pic = \"docker-image://alpine:3.20\", src = \"./src\" }\n}\ntarget \"base\" { tags = [\"base:1\"] }\n";
        let plan = sbx.hcl(file, json!({})).unwrap();
        assert_eq!(names(&plan), ["base", "default"]);
        assert_eq!(plan.items[1].needs, ["base"]);
        assert_eq!(args(&plan, "default")["contexts"], json!({"base": "ducky-b2e65e88/base:1", "pic": "alpine:3.20", "src": "work/src"}));
        assert!(sbx.hcl("target \"default\" { contexts = { a = \"target:default\" } }\n", json!({})).unwrap_err().contains("needs itself"));
        let files = "target \"default\" { contexts = { a = \"target:out\" } }\ntarget \"out\" { output = [\"type=local,dest=out\"] }\n";
        assert!(sbx.hcl(files, json!({})).unwrap_err().contains("no image"));
    }

    #[test]
    fn a_path_outside_is_refused() {
        let sbx = Sbx::new();
        let away = if cfg!(windows) { "C:/Windows" } else { "/etc" };
        for line in [
            "context = \"../..\"".to_string(),
            format!("context = \"{away}\""),
            "dockerfile = \"../../Dockerfile\"".into(),
            "contexts = { x = \"../../x\" }".into(),
            "output = [\"type=local,dest=../../out\"]".into(),
        ] {
            let why = sbx.hcl(&format!("target \"default\" {{\n  {line}\n}}\n"), json!({})).unwrap_err();
            assert!(why.contains("outside this chat's sandbox"), "{line}: {why}");
        }
        assert!(sbx.plan(json!({"files": ["../x/docker-bake.hcl"]})).unwrap_err().contains("outside this chat's sandbox"));
        for address in ["https://github.com/me/app.git", "git@github.com:me/app.git"] {
            let why = sbx.hcl(&format!("target \"default\" {{\n  context = \"{address}\"\n}}\n"), json!({})).unwrap_err();
            assert!(why.contains("clone it first"), "{why}");
            assert!(sbx.plan(json!({"files": [address]})).unwrap_err().contains("clone it first"));
        }
        // A folder that is a link to one outside.
        let outside = std::env::temp_dir().join(format!("ducky-bake-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&outside).unwrap();
        let link = sbx.dir.join("work").join("link");
        paths::tests::link_folder(&outside, &link);
        assert!(sbx.hcl("target \"default\" {\n  context = \"link\"\n}\n", json!({})).unwrap_err().contains("outside this chat's sandbox"));
        let _ = std::fs::remove_dir(&link);
        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn two_targets_never_share_an_image_and_no_host_network() {
        let sbx = Sbx::new();
        let two = "group \"default\" { targets = [\"a\", \"b\"] }\ntarget \"a\" { tags = [\"x/app\"] }\ntarget \"b\" { tags = [\"y/app:latest\"] }\n";
        assert!(sbx.hcl(two, json!({})).unwrap_err().contains("both build the image"));
        assert!(sbx.hcl("target \"default\" { network = \"host\" }\n", json!({})).unwrap_err().contains("normal network or none"));
        assert!(sbx.hcl("target \"default\" { labels = { \"ducky.token\" = \"x\" } }\n", json!({})).unwrap_err().contains("only Ducky sets"));
    }

    #[test]
    fn the_preview_hides_keys_and_names_bad_lines() {
        let sbx = Sbx::new();
        sbx.put("work/Dockerfile", "FROM alpine:3.20 AS one\nENV API_KEY=x\nFROM alpine:3.20 AS two\n");
        let file = "group \"default\" { targets = [\"one\", \"two\"] }\ntarget \"one\" {\n  target = \"one\"\n  args = { NPM_TOKEN = \"hunter2\" }\n}\ntarget \"two\" { target = \"two\" }\n";
        let plan = sbx.hcl(file, json!({})).unwrap();
        let shown = plan.shown();
        assert!(!shown.to_string().contains("hunter2"));
        let rules: Vec<_> = shown["builds"][0]["checks"].as_array().unwrap().iter().map(|note| note["rule"].clone()).collect();
        assert_eq!(rules, ["SecretsUsedInArgOrEnv"], "both stages are asked for, so none is unused");
        // The token holds the hidden value too: a change of it is a new preview.
        let other = sbx.hcl(&file.replace("hunter2", "hunter3"), json!({})).unwrap();
        assert_ne!(plan.token(), other.token());
        let stale = answer(&sbx.id, "build", &json!({"token": plan.token()}));
        assert_eq!((stale["code"].clone(), stale["preview"]["token"].clone()), (json!("preview_stale"), json!(other.token())));
        assert_eq!(answer(&sbx.id, "fly", &json!({}))["code"], "invalid");
        assert_eq!(answer(&sbx.id, "status", &json!({}))["code"], "not_found");
    }

    fn some(target: &str, needs: &[&str]) -> Item {
        Item { target: target.into(), image: format!("ducky-x/{target}"), args: json!({}), needs: needs.iter().map(|need| need.to_string()).collect(), notes: Vec::new(), checks: Vec::new(), missing: Vec::new() }
    }

    #[test]
    fn one_failed_target_leaves_the_others() {
        let items = [some("base", &[]), some("api", &["base"]), some("web", &[]), some("site", &["api"])];
        let bake = Bake::new("c", &items);
        assert_eq!(bake.answer()["running"], true);
        let asked = RefCell::new(Vec::new());
        let out = bake.run(&items, &|item| {
            asked.borrow_mut().push(item.target.clone());
            if item.target == "base" { Err("Build 1 failed at the base stage".into()) } else { Ok(json!({"image": item.image, "build": 2})) }
        });
        assert_eq!(*asked.borrow(), ["base", "web"]);
        assert_eq!((&out["ok"], &out["running"]), (&json!(false), &json!(false)));
        assert_eq!(out["error"], "Failed: base. Not built: api, site. Built: web.");
        assert!(out["results"][1]["error"].as_str().unwrap().contains("needs 'base'"));
        assert_eq!(out["results"][2]["build"], 2);
        let fine = [some("a", &[]), some("b", &["a"])];
        assert_eq!(Bake::new("c", &fine).run(&fine, &|_| Ok(json!({})))["ok"], true);
    }

    #[test]
    fn a_stopped_run_starts_nothing_more_and_a_missing_option_is_no_silent_build() {
        let items = [some("a", &[]), some("b", &[])];
        let bake = Bake::new("c", &items);
        let out = bake.run(&items, &|_| {
            bake.stop.store(true, Ordering::SeqCst);
            Ok(json!({}))
        });
        assert_eq!((&out["results"][0]["state"], &out["results"][1]["state"]), (&json!("built"), &json!("skipped")));
        let late = [Item { missing: vec!["target".into()], ..some("a", &[]) }];
        let out = Bake::new("c", &late).run(&late, &|_| panic!("must not build"));
        assert!(out["results"][0]["error"].as_str().unwrap().contains("can't take target yet"));
    }

    #[test]
    fn one_bake_per_chat() {
        let chat = format!("b2e65e88-{}", crate::api::uuid4());
        let items = [some("a", &[])];
        let first = Bake::begin(&chat, &items).ok().unwrap();
        assert_eq!(Bake::begin(&chat, &items).err().unwrap()["code"], "busy");
        drop(Ends(first.clone()));
        assert!(Bake::begin(&chat, &items).is_ok());
        assert!(Bake::find("another", &first.id).is_none(), "a run is its own chat's");
    }

    #[test]
    fn compose_texts_fill_in_their_values() {
        let get = |name: &str| match name {
            "A" => Some("a".to_string()),
            "E" => Some(String::new()),
            _ => None,
        };
        for (given, want) in [("$A-${A}", "a-a"), ("${E:-x}${E-x}", "x"), ("${N:-${A}b}", "ab"), ("${A:+y}${N:+y}", "y"), ("$$A 5$ $1", "$A 5$ $1"), ("${N}", "")] {
            assert_eq!(interpolate(given, &get, 0).as_deref(), Ok(want), "{given}");
        }
        assert!(interpolate("${N:?say it}", &get, 0).unwrap_err().contains("say it"));
        assert!(interpolate("${A", &get, 0).is_err());
    }
}
