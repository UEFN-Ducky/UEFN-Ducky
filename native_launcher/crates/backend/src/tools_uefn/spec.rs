//! One listener tool as data: its arguments (pydantic's coercion of the Python annotation),
//! the params it sends, and the command. [`call`] runs a row the way its Python body does:
//! `tool_json(send_command(command, params), pretty=pretty)`.

use serde_json::{Map, Value};

use crate::bridge::listener::{listener, REQUEST_TIMEOUT_S};
use crate::store::pyjson::truthy;
use crate::tools::core::{answer, arg_bool, arg_int, tool_json};

/// An argument's Python annotation, as pydantic coerces it.
#[derive(Clone, Copy, Debug)]
pub enum Ty {
    Str,
    Int,
    Float,
    Bool,
    ListFloat,
    ListInt,
    ListStr,
    /// `dict`, `list`, `Any` and other shapes: passed as given.
    Any,
}

/// When a param row is sent.
#[derive(Clone, Copy, Debug)]
pub enum R {
    Always,
    /// `if x is not None: params[k] = x`
    IfNotNone,
    /// `if x: params[k] = x`
    IfTruthy,
}

/// A param's value: an argument, or a literal as JSON text.
#[derive(Clone, Copy, Debug)]
pub enum V {
    Arg(&'static str),
    Lit(&'static str),
}

#[derive(Debug)]
pub struct Arg {
    pub name: &'static str,
    pub ty: Ty,
    /// `Optional[...]` or a `None` default: null is a value.
    pub nullable: bool,
    /// The Python default as JSON text; `None` = required.
    pub default: Option<&'static str>,
}

#[derive(Debug)]
pub struct Simple {
    pub name: &'static str,
    pub command: &'static str,
    /// `send_command(..., timeout=)`; `None` = the bridge default.
    pub timeout: Option<f64>,
    pub args: &'static [Arg],
    pub params: &'static [(&'static str, V, R)],
}

fn float(name: &str, value: &Value) -> Result<Value, String> {
    let f = match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(*b as i64 as f64),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    };
    f.map(Value::from).ok_or_else(|| format!("{name}: not a number"))
}

fn list(name: &str, value: &Value, each: impl Fn(&Value) -> Result<Value, String>) -> Result<Value, String> {
    value.as_array().ok_or_else(|| format!("{name}: not a list"))?.iter().map(each).collect::<Result<Vec<_>, _>>().map(Value::Array)
}

fn string(name: &str, value: &Value) -> Result<Value, String> {
    value.as_str().map(Value::from).ok_or_else(|| format!("{name}: not a string"))
}

fn int(name: &str, value: &Value) -> Result<Value, String> {
    arg_int(&Value::Object(Map::from_iter([(name.to_string(), value.clone())])), name).map(Value::from)
}

/// One argument's value after pydantic: the given value coerced, or its default.
pub fn coerce(arg: &Arg, given: Option<&Value>) -> Result<Value, String> {
    let name = arg.name;
    let value = match given {
        Some(value) => value.clone(),
        None => match arg.default {
            Some(text) => return Ok(serde_json::from_str(text).expect("a generated default is JSON")),
            None => return Err(format!("{name}: Field required")),
        },
    };
    if value.is_null() {
        return if arg.nullable { Ok(Value::Null) } else { Err(format!("{name}: Input should not be None")) };
    }
    match arg.ty {
        Ty::Str => string(name, &value),
        Ty::Int => int(name, &value),
        Ty::Float => float(name, &value),
        Ty::Bool => Ok(Value::Bool(arg_bool(&Value::Object(Map::from_iter([(name.to_string(), value)])), name))),
        Ty::ListFloat => list(name, &value, |v| float(name, v)),
        Ty::ListInt => list(name, &value, |v| int(name, v)),
        Ty::ListStr => list(name, &value, |v| string(name, v)),
        Ty::Any => Ok(value),
    }
}

/// The params a row sends for these arguments.
pub fn params(row: &Simple, args: &Value) -> Result<Value, String> {
    let mut values = Map::new();
    for arg in row.args {
        values.insert(arg.name.to_string(), coerce(arg, args.get(arg.name))?);
    }
    let mut out = Map::new();
    for (key, value, rule) in row.params {
        let value = match value {
            V::Arg(name) => values[*name].clone(),
            V::Lit(text) => serde_json::from_str(text).expect("a generated literal is JSON"),
        };
        let send = match rule {
            R::Always => true,
            R::IfNotNone => !value.is_null(),
            R::IfTruthy => truthy(&value),
        };
        if send {
            out.insert(key.to_string(), value);
        }
    }
    Ok(Value::Object(out))
}

/// `send_command(command, params, timeout)` for this caller; the error is the bridge's text.
pub async fn send(identity: &Value, command: &str, params: &Value, timeout: Option<f64>) -> Result<Value, String> {
    listener().send_as(identity, command, params, timeout.unwrap_or(REQUEST_TIMEOUT_S)).await.map_err(|err| err.message().to_string())
}

/// A row's run: `tool_json(send_command(...), pretty=pretty)`.
pub async fn call(row: &'static Simple, args: Value, identity: Value) -> Value {
    let out = async {
        let sent = params(row, &args)?;
        let result = send(&identity, row.command, &sent, row.timeout).await?;
        Ok(tool_json(&result, arg_bool(&args, "pretty")))
    };
    answer(row.name, out.await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    static ROW: Simple = Simple {
        name: "t",
        command: "t",
        timeout: None,
        args: &[
            Arg { name: "path", ty: Ty::Str, nullable: false, default: None },
            Arg { name: "limit", ty: Ty::Int, nullable: true, default: Some("200") },
            Arg { name: "size", ty: Ty::Float, nullable: true, default: Some("null") },
            Arg { name: "tags", ty: Ty::ListStr, nullable: true, default: Some("null") },
            Arg { name: "pretty", ty: Ty::Bool, nullable: false, default: Some("false") },
        ],
        params: &[
            ("path", V::Arg("path"), R::Always),
            ("limit", V::Arg("limit"), R::IfNotNone),
            ("size", V::Arg("size"), R::Always),
            ("tags", V::Arg("tags"), R::IfTruthy),
            ("mode", V::Lit("\"x\""), R::Always),
        ],
    };

    #[test]
    fn defaults_rules_and_coercion_match_the_python_body() {
        let sent = params(&ROW, &json!({"path": "/Game/A", "size": 2})).unwrap();
        assert_eq!(sent, json!({"path": "/Game/A", "limit": 200, "size": 2.0, "mode": "x"}));
        let sent = params(&ROW, &json!({"path": "p", "limit": null, "tags": ["a"], "size": "1.5"})).unwrap();
        assert_eq!(sent, json!({"path": "p", "size": 1.5, "tags": ["a"], "mode": "x"}));
        assert_eq!(params(&ROW, &json!({"path": "p", "tags": []})).unwrap().get("tags"), None);
    }

    #[test]
    fn a_missing_or_wrong_argument_is_the_tools_error() {
        assert!(params(&ROW, &json!({})).unwrap_err().contains("path"));
        assert!(params(&ROW, &json!({"path": 3})).is_err());
        assert!(params(&ROW, &json!({"path": "p", "limit": "x"})).is_err());
    }

    #[test]
    fn every_generated_row_is_well_formed() {
        for row in super::super::simple::SIMPLE {
            for arg in row.args {
                if let Some(text) = arg.default {
                    serde_json::from_str::<Value>(text).unwrap_or_else(|_| panic!("{}.{}", row.name, arg.name));
                }
            }
            for (key, value, _) in row.params {
                match value {
                    V::Arg(name) => assert!(row.args.iter().any(|a| a.name == *name), "{}.{key}", row.name),
                    V::Lit(text) => assert!(serde_json::from_str::<Value>(text).is_ok(), "{}.{key}", row.name),
                }
            }
        }
        assert_eq!(super::super::simple::SIMPLE.len(), super::super::simple::RUNS.len());
    }
}
