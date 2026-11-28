//! The If / Expression / Compare nodes' small JS-like language (`automations/expr.py`):
//! a Pratt parser builds a tree, a step-limited walker evaluates it against the node's
//! inputs and the run's fields. Unknown names are `null`. No `eval` anywhere.
//!
//! ponytail: numbers are JSON numbers, so NaN and ±Infinity (`1/0`, `number("x")`) are
//! `null` here where Python keeps a float; nothing a run stores can hold them either.
//! A wrong argument count says so plainly instead of Python's TypeError text.

use serde_json::{Map, Value};

use crate::store::pyjson::{dumps, float_repr, py_eq, repr};

const MAX_SOURCE: usize = 2000;
const MAX_STEPS: usize = 10_000;
const MAX_TEXT: usize = 100_000;

pub type Scope = Map<String, Value>;

#[derive(Clone, Debug)]
enum Tok {
    Num(Value),
    Str(String),
    Name(String),
    Op(&'static str),
    End,
}

#[derive(Clone, Debug)]
enum E {
    Lit(Value),
    Name(String),
    List(Vec<E>),
    If(Box<E>, Box<E>, Box<E>),
    Un(&'static str, Box<E>),
    Bin(&'static str, Box<E>, Box<E>),
    Get(Box<E>, Box<E>),
    Call(Box<E>, Vec<E>),
}

/// Longest first, as the Python token pattern tries them.
const OPS: [&str; 24] = ["===", "!==", "==", "!=", "<=", ">=", "&&", "||", "-", "+", "*", "/", "%", "<", ">", "!", "?", ":", ".", ",", "(", ")", "[", "]"];

fn unquote(body: &[char]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < body.len() {
        let c = body[i];
        if c == '\\' && i + 1 < body.len() {
            let next = body[i + 1];
            let hex: String = body.get(i + 2..i + 6).map(|h| h.iter().collect()).unwrap_or_default();
            if next == 'u' && hex.len() == 4 && hex.chars().all(|h| h.is_ascii_hexdigit()) {
                if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    out.push(ch);
                }
                i += 6;
                continue;
            }
            out.push(match next {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                '0' => '\0',
                other => other,
            });
            i += 2;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

fn digits(s: &[char], mut at: usize) -> usize {
    while at < s.len() && s[at].is_ascii_digit() {
        at += 1;
    }
    at
}

/// `\d+(?:\.\d+)?(?:[eE][+-]?\d+)?|\.\d+`: where the number ends, if one starts here.
fn number_end(s: &[char], at: usize) -> Option<usize> {
    let whole = digits(s, at);
    if whole == at {
        let frac = if s.get(at) == Some(&'.') { digits(s, at + 1) } else { at };
        return (frac > at + 1).then_some(frac);
    }
    let mut end = whole;
    if s.get(end) == Some(&'.') && digits(s, end + 1) > end + 1 {
        end = digits(s, end + 1);
    }
    if matches!(s.get(end), Some('e' | 'E')) {
        let sign = if matches!(s.get(end + 1), Some('+' | '-')) { end + 2 } else { end + 1 };
        if digits(s, sign) > sign {
            end = digits(s, sign);
        }
    }
    Some(end)
}

/// A quoted string's end (after its closing quote): `"(?:[^"\\]|\\.)*"`.
fn string_end(s: &[char], at: usize) -> Option<usize> {
    let quote = s[at];
    let mut i = at + 1;
    while i < s.len() {
        match s[i] {
            '\\' => {
                if i + 1 >= s.len() || s[i + 1] == '\n' {
                    return None;
                }
                i += 2;
            }
            c if c == quote => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

fn tokens(s: &[char]) -> Result<Vec<(Tok, usize)>, String> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < s.len() {
        let start = (at..s.len()).find(|&i| !s[i].is_whitespace());
        let Some(start) = start else { break };
        let c = s[start];
        if let Some(end) = number_end(s, start) {
            let raw: String = s[start..end].iter().collect();
            let value = if raw.contains(['.', 'e', 'E']) {
                raw.parse::<f64>().ok().and_then(|f| serde_json::Number::from_f64(f)).map_or(Value::Null, Value::Number)
            } else {
                raw.parse::<i64>().map(Value::from).unwrap_or_else(|_| raw.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map_or(Value::Null, Value::Number))
            };
            out.push((Tok::Num(value), start));
            at = end;
        } else if c == '"' || c == '\'' {
            let Some(end) = string_end(s, start) else { return Err(format!("Unexpected {} at {}", repr(&Value::String(c.into())), start + 1)) };
            out.push((Tok::Str(unquote(&s[start + 1..end - 1])), start));
            at = end;
        } else if c.is_ascii_alphabetic() || c == '_' || c == '$' {
            let end = (start + 1..s.len()).find(|&i| !(s[i].is_alphanumeric() || s[i] == '_' || s[i] == '$')).unwrap_or(s.len());
            out.push((Tok::Name(s[start..end].iter().collect()), start));
            at = end;
        } else {
            let rest: String = s[start..(start + 3).min(s.len())].iter().collect();
            let Some(op) = OPS.iter().find(|op| rest.starts_with(**op)) else { return Err(format!("Unexpected {} at {}", repr(&Value::String(c.into())), start + 1)) };
            out.push((Tok::Op(op), start));
            at = start + op.chars().count();
        }
    }
    out.push((Tok::End, s.len()));
    Ok(out)
}

fn tok_repr(tok: &Tok) -> String {
    match tok {
        Tok::Num(v) => repr(v),
        Tok::Str(s) | Tok::Name(s) => repr(&Value::String(s.clone())),
        Tok::Op(op) => repr(&Value::String((*op).into())),
        Tok::End => "None".into(),
    }
}

fn binding(op: &str) -> u8 {
    match op {
        "||" => 1,
        "&&" => 2,
        "==" | "!=" | "===" | "!==" => 3,
        "<" | "<=" | ">" | ">=" => 4,
        "+" | "-" => 5,
        "*" | "/" | "%" => 6,
        _ => 0,
    }
}

struct Parser {
    toks: Vec<(Tok, usize)>,
    i: usize,
}

impl Parser {
    fn peek(&self) -> &(Tok, usize) {
        &self.toks[self.i]
    }

    fn is_op(&self, op: &str) -> bool {
        matches!(self.peek().0, Tok::Op(o) if o == op)
    }

    fn take(&mut self) -> (Tok, usize) {
        let tok = self.toks[self.i].clone();
        self.i += 1;
        tok
    }

    fn expect(&mut self, op: &str) -> Result<(), String> {
        if !self.is_op(op) {
            let (tok, at) = self.peek();
            let got = if matches!(tok, Tok::End) { "the end".into() } else { tok_repr(tok) };
            return Err(format!("Expected {} at {}, got {got}", repr(&Value::String(op.into())), at + 1));
        }
        self.i += 1;
        Ok(())
    }

    fn parse(&mut self) -> Result<E, String> {
        let node = self.ternary()?;
        if !matches!(self.peek().0, Tok::End) {
            let (tok, at) = self.peek();
            return Err(format!("Unexpected {} at {}", tok_repr(tok), at + 1));
        }
        Ok(node)
    }

    fn ternary(&mut self) -> Result<E, String> {
        let cond = self.binary(1)?;
        if self.is_op("?") {
            self.i += 1;
            let yes = self.ternary()?;
            self.expect(":")?;
            let no = self.ternary()?;
            return Ok(E::If(Box::new(cond), Box::new(yes), Box::new(no)));
        }
        Ok(cond)
    }

    fn binary(&mut self, level: u8) -> Result<E, String> {
        let mut left = self.unary()?;
        loop {
            let Tok::Op(op) = self.peek().0 else { return Ok(left) };
            if binding(op) == 0 || binding(op) < level {
                return Ok(left);
            }
            self.i += 1;
            let right = self.binary(binding(op) + 1)?;
            left = E::Bin(op, Box::new(left), Box::new(right));
        }
    }

    fn unary(&mut self) -> Result<E, String> {
        if let Tok::Op(op @ ("!" | "-" | "+")) = self.peek().0 {
            self.i += 1;
            return Ok(E::Un(op, Box::new(self.unary()?)));
        }
        self.postfix()
    }

    fn args(&mut self, close: &str) -> Result<Vec<E>, String> {
        let mut items = Vec::new();
        if !self.is_op(close) {
            items.push(self.ternary()?);
            while self.is_op(",") {
                self.i += 1;
                items.push(self.ternary()?);
            }
        }
        self.expect(close)?;
        Ok(items)
    }

    fn postfix(&mut self) -> Result<E, String> {
        let mut node = self.primary()?;
        loop {
            if self.is_op(".") {
                self.i += 1;
                let (tok, at) = self.take();
                let Tok::Name(name) = tok else { return Err(format!("Expected a name after '.' at {}", at + 1)) };
                node = E::Get(Box::new(node), Box::new(E::Lit(Value::String(name))));
            } else if self.is_op("[") {
                self.i += 1;
                let key = self.ternary()?;
                self.expect("]")?;
                node = E::Get(Box::new(node), Box::new(key));
            } else if self.is_op("(") {
                self.i += 1;
                node = E::Call(Box::new(node), self.args(")")?);
            } else {
                return Ok(node);
            }
        }
    }

    fn primary(&mut self) -> Result<E, String> {
        let (tok, at) = self.take();
        Ok(match tok {
            Tok::Num(v) => E::Lit(v),
            Tok::Str(s) => E::Lit(Value::String(s)),
            Tok::Name(name) => match name.as_str() {
                "true" => E::Lit(Value::Bool(true)),
                "false" => E::Lit(Value::Bool(false)),
                "null" | "undefined" => E::Lit(Value::Null),
                _ => E::Name(name),
            },
            Tok::Op("(") => {
                let node = self.ternary()?;
                self.expect(")")?;
                node
            }
            Tok::Op("[") => E::List(self.args("]")?),
            Tok::End => return Err("The expression ends too early".into()),
            other => return Err(format!("Unexpected {} at {}", tok_repr(&other), at + 1)),
        })
    }
}

fn compile(src: &str) -> Result<E, String> {
    let text = src.trim();
    if text.is_empty() {
        return Err("Write an expression, e.g. score > 10".into());
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() > MAX_SOURCE {
        return Err(format!("Keep expressions under {MAX_SOURCE} characters"));
    }
    Parser { toks: tokens(&chars)?, i: 0 }.parse()
}

/// `check`: '' when the expression parses, else what is wrong.
pub fn check(src: &str) -> String {
    compile(src).err().unwrap_or_default()
}

// --------------------------------------------------------------------------- values

/// A number as Python holds it: an int, or a float.
#[derive(Clone, Copy, Debug)]
pub enum Num {
    I(i64),
    F(f64),
}

impl Num {
    pub fn f(self) -> f64 {
        match self {
            Num::I(i) => i as f64,
            Num::F(f) => f,
        }
    }

    pub fn value(self) -> Value {
        match self {
            Num::I(i) => Value::from(i),
            Num::F(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        }
    }

    fn is_nan(self) -> bool {
        matches!(self, Num::F(f) if f.is_nan())
    }
}

/// `expr.truthy`: JS-ish (an empty list is true, NaN is false).
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// `expr.as_text`.
pub fn as_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => i.to_string(),
            (_, Some(u), _) => u.to_string(),
            (_, _, Some(f)) if f.fract() == 0.0 && f.abs() < 1e16 => format!("{}", f as i64),
            (_, _, Some(f)) => float_repr(f),
            _ => n.to_string(),
        },
        other => dumps(other),
    }
}

/// `expr.as_number`: an int stays an int, text that reads as a whole number too.
pub fn as_number(value: &Value) -> Num {
    match value {
        Value::Bool(b) => Num::I(*b as i64),
        Value::Null => Num::I(0),
        Value::Number(n) => n.as_i64().map_or_else(|| Num::F(n.as_f64().unwrap_or(f64::NAN)), Num::I),
        Value::String(s) => {
            let text = s.trim();
            let lower = text.to_ascii_lowercase();
            match text.replace('_', "").parse::<f64>() {
                Ok(f) if f.fract() == 0.0 && f.is_finite() && !text.contains('.') && !lower.contains('e') && f.abs() < 9.2e18 => Num::I(f as i64),
                Ok(f) => Num::F(f),
                Err(_) => Num::F(f64::NAN),
            }
        }
        _ => Num::F(f64::NAN),
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "true/false",
        Value::Number(_) => "a number",
        Value::String(_) => "text",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}

fn loose_eq(a: &Value, b: &Value) -> bool {
    if a.is_null() || b.is_null() {
        return a.is_null() && b.is_null();
    }
    if (a.is_number() && b.is_string()) || (b.is_number() && a.is_string()) {
        return as_number(a).f() == as_number(b).f();
    }
    py_eq(a, b)
}

fn strict_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Bool(_), _) | (_, Value::Bool(_)) => false,
        (Value::Number(_), Value::Number(_)) => as_number(a).f() == as_number(b).f(),
        (Value::Null, Value::Null) => true,
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(_), Value::Array(_)) | (Value::Object(_), Value::Object(_)) => py_eq(a, b),
        _ => false,
    }
}

fn length(value: &Value) -> Option<i64> {
    match value {
        Value::String(s) => Some(s.chars().count() as i64),
        Value::Array(a) => Some(a.len() as i64),
        Value::Object(o) => Some(o.len() as i64),
        _ => None,
    }
}

fn to_int(n: Num) -> Result<i64, String> {
    match n {
        Num::I(i) => Ok(i),
        Num::F(f) if f.is_nan() => Err("cannot convert float NaN to integer".into()),
        Num::F(f) if f.is_infinite() => Err("cannot convert float infinity to integer".into()),
        Num::F(f) => Ok(f.trunc() as i64),
    }
}

/// Python's `seq[start:end]` bounds for a length.
fn bounds(args: &[Value], size: usize) -> Result<(usize, usize), String> {
    let clamp = |i: i64| -> usize {
        let size = size as i64;
        (if i < 0 { (i + size).max(0) } else { i.min(size) }) as usize
    };
    let start = clamp(args.first().map(|a| to_int(as_number(a))).transpose()?.unwrap_or(0));
    let end = match args.get(1) {
        Some(Value::Null) | None => size,
        Some(a) => clamp(to_int(as_number(a))?),
    };
    Ok((start, end.max(start)))
}

fn arg(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or(Value::Null)
}

fn method(target: &Value, name: &str, args: &[Value]) -> Result<Value, String> {
    if let Value::String(text) = target {
        let a0 = as_text(&arg(args, 0));
        let found = match name {
            "includes" => Some(Value::Bool(text.contains(&a0))),
            "startsWith" => Some(Value::Bool(text.starts_with(&a0))),
            "endsWith" => Some(Value::Bool(text.ends_with(&a0))),
            "toLowerCase" => Some(Value::String(text.to_lowercase())),
            "toUpperCase" => Some(Value::String(text.to_uppercase())),
            "trim" => Some(Value::String(text.trim().into())),
            "split" => Some(Value::Array(if !args.is_empty() && !a0.is_empty() {
                text.split(a0.as_str()).map(|p| Value::String(p.into())).collect()
            } else {
                text.chars().map(|c| Value::String(c.into())).collect()
            })),
            "slice" => {
                let chars: Vec<char> = text.chars().collect();
                let (a, b) = bounds(args, chars.len())?;
                Some(Value::String(chars[a..b].iter().collect()))
            }
            "replace" => Some(Value::String(text.replacen(&a0, &as_text(&arg(args, 1)), 1))),
            "indexOf" => Some(Value::from(text.find(&a0).map_or(-1, |at| text[..at].chars().count() as i64))),
            _ => None,
        };
        if let Some(value) = found {
            return Ok(value);
        }
    }
    if let Value::Array(items) = target {
        let a0 = arg(args, 0);
        let found = match name {
            "includes" => Some(Value::Bool(items.iter().any(|i| strict_eq(i, &a0)))),
            "join" => {
                let sep = if args.is_empty() { ",".into() } else { as_text(&a0) };
                Some(Value::String(items.iter().map(as_text).collect::<Vec<_>>().join(&sep)))
            }
            "slice" => {
                let (a, b) = bounds(args, items.len())?;
                Some(Value::Array(items[a..b].to_vec()))
            }
            "indexOf" => Some(Value::from(items.iter().position(|i| strict_eq(i, &a0)).map_or(-1, |p| p as i64))),
            _ => None,
        };
        if let Some(value) = found {
            return Ok(value);
        }
    }
    if let (Value::Object(fields), "keys") = (target, name) {
        return Ok(Value::Array(fields.keys().map(|k| Value::String(k.clone())).collect()));
    }
    Err(format!("{name}() doesn't work on {}", kind(target)))
}

/// Python's `round(x, n)` for a float: the nearest n-digit decimal, ties to even.
fn round_to(x: f64, digits: i64) -> f64 {
    if digits >= 0 {
        format!("{:.*}", digits.min(300) as usize, x).parse().unwrap_or(x)
    } else {
        let scale = 10f64.powi((-digits).min(300) as i32);
        (x / scale).round_ties_even() * scale
    }
}

fn least(args: &[Value], most: bool) -> Result<Value, String> {
    let items: Vec<Value> = match args {
        [Value::Array(list)] => list.clone(),
        _ => args.to_vec(),
    };
    let name = if most { "max" } else { "min" };
    let mut best: Option<Num> = None;
    for item in &items {
        let n = as_number(item);
        let better = match best {
            None => true,
            Some(b) => if most { n.f() > b.f() } else { n.f() < b.f() },
        };
        if better {
            best = Some(n);
        }
    }
    best.map(Num::value).ok_or_else(|| format!("{name}() iterable argument is empty"))
}

fn arity(name: &str, args: &[Value], min: usize, max: usize) -> Result<(), String> {
    if args.len() < min || args.len() > max {
        return Err(format!("{name}(): wrong number of arguments"));
    }
    Ok(())
}

fn function(name: &str, args: &[Value]) -> Option<Result<Value, String>> {
    let call = |min, max, f: &dyn Fn() -> Result<Value, String>| -> Result<Value, String> {
        arity(name, args, min, max)?;
        f().map_err(|why| format!("{name}(): {why}"))
    };
    let a0 = arg(args, 0);
    Some(match name {
        "fail" => {
            if args.len() > 1 {
                return Some(Err("fail(): wrong number of arguments".into()));
            }
            Err(if args.is_empty() { "Workflow validation failed".into() } else { as_text(&a0) })
        }
        "len" => call(1, 1, &|| Ok(Value::from(length(&a0).unwrap_or(0)))),
        "number" => call(1, 1, &|| Ok(as_number(&a0).value())),
        "text" => call(1, 1, &|| Ok(Value::String(as_text(&a0)))),
        "bool" => call(1, 1, &|| Ok(Value::Bool(truthy(&a0)))),
        "round" => {
            if let Err(why) = arity(name, args, 1, 2) {
                return Some(Err(why));
            }
            let n = as_number(&a0);
            let digits = arg(args, 1);
            if args.len() > 1 && truthy(&digits) && digits != Value::from(0) {
                match (to_int(as_number(&digits)), n) {
                    (Err(why), _) => Err(format!("round(): {why}")),
                    (Ok(_), Num::I(i)) => Ok(Value::from(i)),
                    (Ok(d), Num::F(f)) => Ok(Num::F(round_to(f, d)).value()),
                }
            } else {
                match n {
                    Num::I(i) => Ok(Value::from(i)),
                    Num::F(f) if f.is_nan() => Err("round(): cannot convert float NaN to integer".into()),
                    Num::F(f) if f.is_infinite() => Err("cannot convert float infinity to integer".into()),
                    Num::F(f) => Ok(Value::from(f.round_ties_even() as i64)),
                }
            }
        }
        "floor" | "ceil" => {
            if let Err(why) = arity(name, args, 1, 1) {
                return Some(Err(why));
            }
            match as_number(&a0) {
                Num::I(i) => Ok(Value::from(i)),
                Num::F(f) if f.is_nan() => Err(format!("{name}(): cannot convert float NaN to integer")),
                Num::F(f) if f.is_infinite() => Err("cannot convert float infinity to integer".into()),
                Num::F(f) => Ok(Value::from(if name == "floor" { f.floor() } else { f.ceil() } as i64)),
            }
        }
        "abs" => call(1, 1, &|| {
            Ok(match as_number(&a0) {
                Num::I(i) => i.checked_abs().map_or(Num::F((i as f64).abs()), Num::I),
                Num::F(f) => Num::F(f.abs()),
            }
            .value())
        }),
        "min" | "max" => least(args, name == "max").map_err(|why| format!("{name}(): {why}")),
        "contains" => call(2, 2, &|| {
            let needle = arg(args, 1);
            Ok(Value::Bool(match &a0 {
                Value::String(s) => s.contains(&as_text(&needle)),
                Value::Array(items) => items.iter().any(|i| strict_eq(i, &needle)),
                Value::Object(fields) => fields.contains_key(&as_text(&needle)),
                _ => false,
            }))
        }),
        "matches" => {
            if let Err(why) = arity(name, args, 2, 2) {
                return Some(Err(why));
            }
            regex::Regex::new(&as_text(&arg(args, 1))).map(|re| Value::Bool(re.is_match(&as_text(&a0)))).map_err(|why| format!("matches(): {why}"))
        }
        "json" => call(1, 1, &|| match &a0 {
            Value::String(s) => serde_json::from_str(s).map_err(|why| why.to_string()),
            other => Ok(other.clone()),
        }),
        "lower" => call(1, 1, &|| Ok(Value::String(as_text(&a0).to_lowercase()))),
        "upper" => call(1, 1, &|| Ok(Value::String(as_text(&a0).to_uppercase()))),
        _ => return None,
    })
}

fn get(target: &Value, key: &Value) -> Value {
    if key.as_str() == Some("length") {
        if let Some(size) = length(target) {
            return Value::from(size);
        }
    }
    match target {
        Value::Object(fields) => fields.get(&as_text(key)).cloned().unwrap_or(Value::Null),
        Value::Array(_) | Value::String(_) => {
            let n = as_number(key);
            if n.is_nan() || n.f().fract() != 0.0 || !n.f().is_finite() {
                return Value::Null;
            }
            let index = n.f() as i64;
            let items: Vec<Value> = match target {
                Value::Array(a) => a.clone(),
                Value::String(s) => s.chars().map(|c| Value::String(c.into())).collect(),
                _ => Vec::new(),
            };
            let size = items.len() as i64;
            if -size <= index && index < size {
                items[(if index < 0 { index + size } else { index }) as usize].clone()
            } else {
                Value::Null
            }
        }
        _ => Value::Null,
    }
}

fn arith(op: &str, a: Num, b: Num) -> Num {
    match (op, a, b) {
        ("+", Num::I(x), Num::I(y)) => x.checked_add(y).map_or(Num::F(x as f64 + y as f64), Num::I),
        ("-", Num::I(x), Num::I(y)) => x.checked_sub(y).map_or(Num::F(x as f64 - y as f64), Num::I),
        ("*", Num::I(x), Num::I(y)) => x.checked_mul(y).map_or(Num::F(x as f64 * y as f64), Num::I),
        ("+", _, _) => Num::F(a.f() + b.f()),
        ("-", _, _) => Num::F(a.f() - b.f()),
        ("*", _, _) => Num::F(a.f() * b.f()),
        _ if b.f() == 0.0 => Num::F(if a.f() == 0.0 { f64::NAN } else { f64::INFINITY.copysign(a.f()) }),
        ("/", _, _) => Num::F(a.f() / b.f()),
        _ => Num::F(a.f() % b.f()),
    }
}

struct Walker<'a> {
    scope: &'a Scope,
    steps: usize,
}

impl Walker<'_> {
    fn run(&mut self, node: &E) -> Result<Value, String> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return Err("The expression took too many steps".into());
        }
        Ok(match node {
            E::Lit(v) => v.clone(),
            E::Name(name) => self.scope.get(name).cloned().unwrap_or(Value::Null),
            E::List(items) => Value::Array(items.iter().map(|i| self.run(i)).collect::<Result<_, _>>()?),
            E::If(cond, yes, no) => {
                let pick = if truthy(&self.run(cond)?) { yes } else { no };
                self.run(pick)?
            }
            E::Un(op, inner) => {
                let value = self.run(inner)?;
                match *op {
                    "!" => Value::Bool(!truthy(&value)),
                    "-" => match as_number(&value) {
                        Num::I(i) => i.checked_neg().map_or(Num::F(-(i as f64)), Num::I),
                        Num::F(f) => Num::F(-f),
                    }
                    .value(),
                    _ => as_number(&value).value(),
                }
            }
            E::Bin(op, left, right) => self.binary(op, left, right)?,
            E::Get(target, key) => {
                let (target, key) = (self.run(target)?, self.run(key)?);
                get(&target, &key)
            }
            E::Call(callee, arg_nodes) => {
                let args: Vec<Value> = arg_nodes.iter().map(|a| self.run(a)).collect::<Result<_, _>>()?;
                if let E::Get(target, key) = callee.as_ref() {
                    if let E::Lit(Value::String(name)) = key.as_ref() {
                        return method(&self.run(target)?, name, &args);
                    }
                }
                if let E::Name(name) = callee.as_ref() {
                    if let Some(out) = function(name, &args) {
                        return out;
                    }
                    return Err(format!("{name} isn't a function you can call here"));
                }
                return Err("that isn't a function you can call here".into());
            }
        })
    }

    fn binary(&mut self, op: &str, left: &E, right: &E) -> Result<Value, String> {
        let a = self.run(left)?;
        if op == "&&" {
            return if truthy(&a) { self.run(right) } else { Ok(a) };
        }
        if op == "||" {
            return if truthy(&a) { Ok(a) } else { self.run(right) };
        }
        let b = self.run(right)?;
        Ok(match op {
            "+" => match (&a, &b) {
                (Value::Array(x), Value::Array(y)) => Value::Array(x.iter().chain(y).cloned().collect()),
                _ if a.is_string() || b.is_string() || a.is_object() || a.is_array() || b.is_object() || b.is_array() => {
                    let out = as_text(&a) + &as_text(&b);
                    if out.chars().count() > MAX_TEXT {
                        return Err("That text got too long".into());
                    }
                    Value::String(out)
                }
                _ => arith("+", as_number(&a), as_number(&b)).value(),
            },
            "-" | "*" | "/" | "%" => arith(op, as_number(&a), as_number(&b)).value(),
            "==" => Value::Bool(loose_eq(&a, &b)),
            "!=" => Value::Bool(!loose_eq(&a, &b)),
            "===" => Value::Bool(strict_eq(&a, &b)),
            "!==" => Value::Bool(!strict_eq(&a, &b)),
            _ => Value::Bool(match (&a, &b) {
                (Value::String(x), Value::String(y)) => match op {
                    "<" => x < y,
                    "<=" => x <= y,
                    ">" => x > y,
                    _ => x >= y,
                },
                _ => {
                    let (x, y) = (as_number(&a).f(), as_number(&b).f());
                    match op {
                        "<" => x < y,
                        "<=" => x <= y,
                        ">" => x > y,
                        _ => x >= y,
                    }
                }
            }),
        })
    }
}

/// `expr.evaluate`: `src` against `scope` (node inputs first, then run fields).
pub fn evaluate(src: &str, scope: &Scope) -> Result<Value, String> {
    let tree = compile(src)?;
    Walker { scope, steps: 0 }.run(&tree)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(src: &str, scope: Value) -> Result<Value, String> {
        evaluate(src, scope.as_object().unwrap())
    }

    #[test]
    fn reads_like_python() {
        assert_eq!(ev("score > 10 && name.includes(\"duck\")", json!({"score": 11, "name": "a duck"})), Ok(json!(true)));
        assert_eq!(ev("items.length ? items[0] : \"none\"", json!({"items": []})), Ok(json!("none")));
        assert_eq!(ev("round(price * 1.2)", json!({"price": 10})), Ok(json!(12)));
        assert_eq!(ev("7 / 2", json!({})), Ok(json!(3.5)));
        assert_eq!(ev("'3' == 3", json!({})), Ok(json!(true)));
        assert_eq!(ev("'3' === 3", json!({})), Ok(json!(false)));
        assert_eq!(ev("1 + 'a'", json!({})), Ok(json!("1a")));
        assert_eq!(ev("[1,2].concat", json!({})), Ok(Value::Null));
        assert_eq!(ev("round(2.5)", json!({})), Ok(json!(2)));
        assert_eq!(ev("'abc'.slice(-2)", json!({})), Ok(json!("bc")));
    }

    #[test]
    fn says_what_is_wrong() {
        assert_eq!(check(""), "Write an expression, e.g. score > 10");
        assert_eq!(check("a +"), "The expression ends too early");
        assert_eq!(check("(a"), "Expected ')' at 3, got the end");
        assert_eq!(check("a = 1"), "Unexpected '=' at 3");
        assert_eq!(ev("fail('no')", json!({})), Err("no".into()));
        assert_eq!(ev("nope(1)", json!({})), Err("nope isn't a function you can call here".into()));
        assert_eq!(ev("(1).x()", json!({})), Err("x() doesn't work on a number".into()));
    }
}
