//! The JavaScript a node runs, for its Code tab (`automations/codegen.py`), and what Custom
//! code can use (`code_api.py`'s MANIFEST and `dts`, `workflow_code_api`).
//!
//! Built-ins keep running their own step; this is what the node would be as Custom code.
//! Real JS only where it does exactly what the built-in does (Call tool, the Input nodes,
//! Text template, Expression and the simple list nodes); every other node calls its own
//! built-in through `ducky.builtin` with its settings written in. Route nodes get a
//! read-only explanation instead.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::code_check::{BLANK_CODE, FLOW_TYPES, MAX_NODE_BYTES, MAX_WORKFLOW_BYTES};
use super::expr::truthy;
use super::graph::{text, PIN_TYPES};
use super::nodes::{input_value, node_pins};
use crate::store::pyjson::{dumps, pystr};

type Fields = Map<String, Value>;

static BARE_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_$][\w$]*$").expect("bare key"));
const RUN_DOC: &str = r#"/** @param {Record<string, any>} input @param {import("ducky").Ducky} ducky */"#;
const RESULT_NOTE: &str = "As code, this step's result no longer lands in the run's fields ({{field}}); later steps read its outputs as {{nodes.<id>.<pin>}}.";
const TOOL_NOTE: &str = "Result.output is the tool's parsed result here (the built-in kept its raw text).";

fn type_note(ntype: &str) -> Option<&'static str> {
    Some(match ntype {
        "notify.message" => "It no longer posts when the run fails before it (the built-in's \"Also if the run fails before here\").",
        "pipeline.agent" => "A run opens its ducky group only for built-in Agent nodes, so with none left this ducky works outside that group.",
        "ducky.spawn" => "Run from a chat, a workflow opens a ducky group only for built-in Agent or Spawn ducky nodes, so with none left the new ducky works outside that group.",
        "tool.call" => TOOL_NOTE,
        _ => return None,
    })
}

fn flow_doc(ntype: &str) -> Option<&'static str> {
    Some(match ntype {
        "start.manual" => "Starts the workflow when you press Test or run_workflow runs it.",
        "start.cron" => "Starts the workflow on its schedule while UEFN Ducky is open.",
        "start.chat" => "Starts the workflow from a chat and passes the chat's text and files on.",
        "spotlight.step" => "Starts the workflow when a desktop spotlight reaches a step.",
        "spotlight.closed" => "Starts the workflow when a desktop spotlight ends.",
        "flow.input" => "Starts a reusable workflow: the values a Run workflow node passes in arrive here.",
        "flow.output" => "Ends this path and hands its values back to the workflow that ran this one.",
        "flow.end" => "Ends this path without posting a reply.",
        "pipeline.finish" => "Ends this path and sends its result and files back to the user.",
        "flow.branch" => "Follows the True or the False wire, from a field of the run or a judge ducky's answer.",
        "logic.if" => "Checks its condition, then follows the True or the False wire.",
        "flow.foreach" => "Runs the Each wire once per item of a list, then follows Done.",
        "flow.repeat" => "Runs the Each try wire until Until says yes or the tries run out, then follows Done.",
        "workflow.call" => "Runs another workflow like a function; if it has Return nodes and none is reached, this path stops (or fails, when a Repeat until in it ran out of tries).",
        "fortnite.servers" => "Checks Epic's servers (waiting while they are down), then follows True (up) or False (still down).",
        "util.preview" => "Shows what is wired in on its card; Use this runs the steps that take it.",
        "code.js" => "This node is custom code already.",
        _ => return None,
    })
}

// Helpers the generated code carries along, only when it uses them.
fn helper(name: &str) -> &'static str {
    match name {
        "asList" => r#"/** A value as a list, like the built-in: a list, JSON text of a list, an object's values, else one item. */
function asList(value) {
  if (Array.isArray(value)) return value;
  if (value === null || value === undefined || value === "") return [];
  if (typeof value === "string" && value.trim().startsWith("[")) {
    try {
      const parsed = JSON.parse(value);
      if (Array.isArray(parsed)) return parsed;
    } catch (_) {
      // not a list after all: one item
    }
  }
  if (typeof value === "object" && !value.path) return Object.values(value);
  return [value];
}"#,
        "asNumber" => r#"/** A value as a number, like the built-in (yes/no count as 1/0, blank as 0). */
function asNumber(value) {
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "number") return value;
  if (value === null || value === undefined) return 0;
  const text = String(value).trim();
  return text === "" ? NaN : Number(text);
}"#,
        "asText" => r#"/** A value as text, like the built-in: blank for nothing, JSON for lists and objects. */
function asText(value) {
  if (value === null || value === undefined) return "";
  if (typeof value === "object") return pyJson(value);
  return String(value);
}"#,
        "pyText" => r#"/** A value as text, like the built-in template: True/False, JSON for lists and objects. */
function pyText(value) {
  if (value === null || value === undefined) return "";
  if (value === true) return "True";
  if (value === false) return "False";
  if (typeof value === "object") return pyJson(value);
  return String(value);
}"#,
        "pyJson" => r#"/** JSON spaced the way the built-in writes it ("a": 1, "b": 2). */
function pyJson(value) {
  if (Array.isArray(value)) return "[" + value.map(pyJson).join(", ") + "]";
  if (value && typeof value === "object") {
    return "{" + Object.entries(value).map(([key, item]) => JSON.stringify(key) + ": " + pyJson(item)).join(", ") + "}";
  }
  return JSON.stringify(value) ?? "null";
}"#,
        _ => r#"/** {{placeholders}} in every text of the arguments, like the Call tool node. */
async function fill(value, ducky) {
  if (typeof value === "string") return ducky.template(value);
  if (Array.isArray(value)) return Promise.all(value.map((item) => fill(item, ducky)));
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, item] of Object.entries(value)) out[key] = await fill(item, ducky);
    return out;
  }
  return value;
}"#,
    }
}

fn key(k: &str) -> String {
    if BARE_KEY.is_match(k) {
        k.to_string()
    } else {
        dumps(&json!(k))
    }
}

/// A JS literal for plain data: bare keys where they can be, JSON strings.
pub fn js(value: &Value, indent: usize) -> String {
    let (pad, inner) = ("  ".repeat(indent), "  ".repeat(indent + 1));
    match value {
        Value::Object(m) if m.is_empty() => "{}".into(),
        Value::Object(m) => {
            let rows: Vec<String> = m.iter().map(|(k, v)| format!("{inner}{}: {},", key(k), js(v, indent + 1))).collect();
            format!("{{\n{}\n{pad}}}", rows.join("\n"))
        }
        Value::Array(a) if a.is_empty() => "[]".into(),
        Value::Array(a) => format!("[\n{}\n{pad}]", a.iter().map(|v| format!("{inner}{},", js(v, indent + 1))).collect::<Vec<_>>().join("\n")),
        _ => scalar(value),
    }
}

fn scalar(value: &Value) -> String {
    dumps(value)
}

/// One pin on one line: `{ id: "text", type: "text", label: "Text" }`.
fn inline(value: &Value) -> String {
    match value {
        Value::Object(m) if m.is_empty() => "{}".into(),
        Value::Object(m) => format!("{{ {} }}", m.iter().map(|(k, v)| format!("{}: {}", key(k), inline(v))).collect::<Vec<_>>().join(", ")),
        Value::Array(a) => format!("[{}]", a.iter().map(inline).collect::<Vec<_>>().join(", ")),
        _ => scalar(value),
    }
}

fn declared_pin(pin: &Value) -> Value {
    let id = pin["id"].clone();
    let mut out = Fields::new();
    out.insert("id".into(), id.clone());
    out.insert("type".into(), if truthy(&pin["type"]) { pin["type"].clone() } else { json!("any") });
    out.insert("label".into(), if truthy(&pin["label"]) { pin["label"].clone() } else { id });
    for k in ["required", "description", "default"] {
        if let Some(v) = pin.get(k) {
            out.insert(k.into(), v.clone());
        }
    }
    Value::Object(out)
}

fn pin_list(pins: &Value) -> String {
    let pins = pins.as_array().map(Vec::as_slice).unwrap_or_default();
    if pins.is_empty() {
        return "[]".into();
    }
    format!("[\n{}\n  ]", pins.iter().map(|p| format!("    {},", inline(&declared_pin(p)))).collect::<Vec<_>>().join("\n"))
}

fn comment(lines: &[String]) -> String {
    let mut out = Vec::new();
    for line in lines {
        let parts: Vec<&str> = line.lines().collect();
        for part in if parts.is_empty() { vec![""] } else { parts } {
            out.push(format!("// {part}").trim_end().to_string());
        }
    }
    out.join("\n")
}

fn strings(items: &[&str]) -> Value {
    json!(items)
}

fn declaration(kind: &str, pins: &Value, tools: &[&str], builtins: &[&str]) -> String {
    format!(
        "export const node = {{\n  kind: {},\n  inputs: {},\n  outputs: {},\n  settings: [],\n  tools: {},\n  builtins: {},\n}};",
        scalar(&json!(kind)),
        pin_list(&pins["inputs"]),
        pin_list(&pins["outputs"]),
        inline(&strings(tools)),
        inline(&strings(builtins)),
    )
}

struct Module<'a> {
    consts: String,
    tools: &'a [&'a str],
    builtins: &'a [&'a str],
    helpers: &'a [&'a str],
}

const NO_MODULE: Module<'static> = Module { consts: String::new(), tools: &[], builtins: &[], helpers: &[] };

fn module(header: &[String], kind: &str, pins: &Value, body: &str, m: Module) -> String {
    let mut wanted: Vec<&str> = Vec::new();
    for name in m.helpers {
        let needs: &[&str] = if matches!(*name, "asText" | "pyText") { &["pyJson"] } else { &[] };
        for need in needs.iter().chain([name]) {
            if !wanted.contains(need) {
                wanted.push(*need);
            }
        }
    }
    let mut parts = vec!["// @ts-check".to_string(), comment(header), declaration(kind, pins, m.tools, m.builtins)];
    if !m.consts.is_empty() {
        parts.push(m.consts);
    }
    parts.push(format!("{RUN_DOC}\nexport default async function run(input, ducky) {{\n{body}\n}}"));
    parts.extend(wanted.iter().map(|n| helper(n).to_string()));
    parts.join("\n\n") + "\n"
}

fn constant(name: &str, value: &Value, doc: &str) -> String {
    format!("/** {doc} */\nconst {name} = {};", js(value, 0))
}

/// `x or default` of a config value, as Python's f-strings print it.
fn or(cfg: &Fields, k: &str, default: &str) -> String {
    match cfg.get(k) {
        Some(v) if truthy(v) => pystr(v),
        _ => default.to_string(),
    }
}

// --------------------------------------------------------------------------- real JS

fn tool_call(cfg: &Fields, pins: &Value, header: &[String]) -> Option<String> {
    let name = or(cfg, "name", "").trim().to_string();
    let mut raw = cfg.get("arguments").cloned().filter(|v| !v.is_null());
    if raw.is_none() && cfg.get("arguments_json").is_some_and(truthy) {
        raw = Some(serde_json::from_str(&or(cfg, "arguments_json", "{}")).ok()?);
    }
    let raw = raw.filter(Value::is_object)?;
    if name.is_empty() {
        return None; // the built-in reads the tool or its arguments from the run: keep it
    }
    let n = scalar(&json!(name));
    let body = format!(
        "  const args = await fill(ARGS, ducky);\n  const data = await ducky.tool({n}, args);\n  const result = {{ tool: {n}, output: data, data }};\n  return {{ result, text: pyJson(result) }};"
    );
    let consts = constant("ARGS", &raw, "The tool's arguments; {{placeholders}} are filled from the run.");
    Some(module(header, "step", pins, &body, Module { consts, tools: &[name.as_str()], builtins: &[], helpers: &["fill", "pyJson"] }))
}

fn real(ntype: &str, cfg: &Fields, pins: &Value, header: &[String]) -> Option<String> {
    let simple = |body: &str, helpers: &[&str]| module(header, "value", pins, body, Module { helpers, ..NO_MODULE });
    Some(match ntype {
        "text.template" => {
            let consts = constant("TEMPLATE", &json!(or(cfg, "template", "")), "The template; blank joins every input.");
            let body = "  const template = TEMPLATE.trim() ? TEMPLATE : Object.keys(input).map((name) => \"{{\" + name + \"}}\").join(\" \");\n  return { text: pyText(await ducky.template(template, input)) };";
            module(header, "value", pins, body, Module { consts, helpers: &["pyText"], ..NO_MODULE })
        }
        "logic.expression" => {
            let consts = constant("EXPRESSION", &json!(or(cfg, "expression", "")), "The expression (Workflow expression rules, not JavaScript).");
            module(header, "value", pins, "  return { result: await ducky.expr(EXPRESSION, input) };", Module { consts, ..NO_MODULE })
        }
        "list.make" => {
            let names: Vec<Value> = cfg.get("names").and_then(Value::as_array).into_iter().flatten().map(|n| json!(pystr(n))).collect();
            simple(
                &format!(
                    "  const names = {};\n  const order = names.length ? names : Object.keys(input);\n  return {{ list: order.filter((name) => input[name] !== null && input[name] !== undefined).map((name) => input[name]) }};",
                    inline(&Value::Array(names))
                ),
                &[],
            )
        }
        "list.get" => {
            let fallback = cfg.get("index").cloned().unwrap_or(json!(0));
            simple(
                &format!(
                    "  const items = asList(input.list);\n  const raw = \"index\" in input ? input.index : {};\n  const index = asNumber(raw !== null && raw !== undefined && raw !== \"\" ? raw : 0);\n  if (Number.isNaN(index) || !Number.isInteger(index)) throw new Error(`Index must be a whole number, not ${{asText(raw)}}.`);\n  if (!items.length) throw new Error(\"The list is empty.\");\n  if (index < -items.length || index >= items.length) {{\n    throw new Error(`There is no item ${{index}}: the list has ${{items.length}} (first is 0, last is -1).`);\n  }}\n  return {{ item: items[index < 0 ? items.length + index : index] }};",
                    scalar(&fallback)
                ),
                &["asList", "asNumber", "asText"],
            )
        }
        "list.count" => simple(
            "  const value = input.list;\n  if (typeof value === \"string\" && !value.trim().startsWith(\"[\")) return { count: [...value].length };\n  if (value && typeof value === \"object\" && !Array.isArray(value) && !value.path) return { count: Object.keys(value).length };\n  return { count: asList(value).length };",
            &["asList"],
        ),
        "list.join" => simple(
            &format!(
                "  const raw = \"separator\" in input ? input.separator : {};\n  const separator = raw === null || raw === undefined ? \", \" : String(raw).replaceAll(\"\\\\n\", \"\\n\");\n  return {{ text: asList(input.list).map(asText).join(separator) }};",
                scalar(cfg.get("separator").unwrap_or(&Value::Null))
            ),
            &["asList", "asText"],
        ),
        _ => return None,
    })
}

// --------------------------------------------------------------------------- generate

fn made(code: String, kind: &str, convertible: bool, reason: &str) -> Value {
    json!({"code": code, "kind": kind, "convertible": convertible, "reason": reason})
}

fn flow(ntype: &str, cfg: &Fields, spec: Option<&Value>, label: &str, reason: &str) -> Value {
    let doc = flow_doc(ntype).map(str::to_string).unwrap_or_else(|| {
        spec.and_then(|s| s.get("description")).filter(|d| truthy(d)).map(pystr).unwrap_or_else(|| "It starts the workflow.".into())
    });
    let mut lines = vec![format!("{label} ({ntype}) chooses where the workflow goes, so it stays a built-in node."), doc, String::new()];
    let push = |lines: &mut Vec<String>, rows: &[&str]| lines.extend(rows.iter().map(|r| r.to_string()));
    match ntype {
        "logic.if" => {
            lines.push(format!("result = ({})", or(cfg, "expression", "…")));
            push(&mut lines, &["if (result) follow the \"true\" wire", "else follow the \"false\" wire"]);
        }
        "flow.branch" => {
            let test = if cfg.get("mode") == Some(&json!("agent")) {
                format!("the judge ducky says yes to: {}", or(cfg, "prompt", "…"))
            } else {
                let value = if cfg.get("equals").is_some_and(truthy) { or(cfg, "equals", "") } else { or(cfg, "contains", "") };
                format!("run.{} {} {}", or(cfg, "field", "…"), or(cfg, "op", "equals"), value).trim_end().to_string()
            };
            lines.push(format!("if ({test})"));
            push(&mut lines, &["  follow the \"true\" wire", "else follow the \"false\" wire"]);
        }
        "flow.foreach" => {
            lines.push(format!("for (const item of run.{}) follow the \"each\" wire", or(cfg, "field", "cards")));
            if cfg.get("continue_on_error").is_some_and(truthy) {
                lines.push("  (an item that fails is added to failed and the next one runs)".into());
            }
            lines.push("then follow the \"done\" wire".into());
        }
        "flow.repeat" => {
            lines.push(format!("for (let attempt = 1; attempt <= {}; attempt++) {{", or(cfg, "max", "3")));
            lines.push("  follow the \"each\" wire".into());
            lines.push(format!("  if ({}) break", or(cfg, "expression", "until")));
            push(&mut lines, &["}", "then follow the \"done\" wire with passed and attempt"]);
        }
        "fortnite.servers" => push(
            &mut lines,
            &["up = Epic's status page says Login, Game Services and Matchmaking work", "if (up) follow the \"true\" wire", "else follow the \"false\" wire"],
        ),
        "workflow.call" => {
            lines.push(format!("outputs = run workflow {} with this node's inputs", or(cfg, "workflow_id", "…")));
            lines.push("if it has Return nodes and none is reached, stop this path".into());
        }
        _ => {}
    }
    made(comment(&lines) + "\n", "flow", false, reason)
}

fn description_lines(spec: &Value) -> Vec<String> {
    spec.get("description").filter(|d| truthy(d)).map(pystr).unwrap_or_default().lines().map(str::to_string).collect()
}

/// `generate`: `{"code", "kind": "real" | "host" | "flow", "convertible", "reason"}` for one node.
pub fn generate(node: &Value, specs: &Fields) -> Value {
    let ntype = text(node.get("type"));
    let cfg = node.get("config").and_then(Value::as_object).cloned().unwrap_or_default();
    let spec = specs.get(&ntype);
    let label = [node.get("label"), spec.and_then(|s| s.get("label"))].into_iter().flatten().find(|v| truthy(v)).map(pystr).unwrap_or_else(|| ntype.clone());
    if ntype == "code.js" {
        let code = cfg.get("code").and_then(Value::as_str).filter(|c| !c.trim().is_empty()).unwrap_or(BLANK_CODE);
        return made(code.into(), "real", false, "This node is custom code already.");
    }
    if FLOW_TYPES.contains(&ntype.as_str()) || spec.is_some_and(|s| s["role"] == "starter") {
        return flow(&ntype, &cfg, spec, &label, "It chooses where the workflow goes (or starts or ends it); custom code is one step and never picks a route.");
    }
    let Some(spec) = spec else {
        return made(
            comment(&[format!("{label} ({ntype}) comes from a plugin that is off or not installed.")]) + "\n",
            "flow",
            false,
            "The plugin that adds this node is off or not installed.",
        );
    };
    let pins = node_pins(node, Some(spec), &mut |_| None);
    let step = truthy(&pins["exec"]);
    let mut notes: Vec<String> = Vec::new();
    if step {
        notes.push(RESULT_NOTE.into());
    }
    notes.extend(type_note(&ntype).map(str::to_string));
    if spec.get("paid").is_some_and(truthy) {
        notes.push("It spends credits only when this node's Spend switch is on or a person presses play.".into());
    }
    let mut header = vec![format!("{label}: the built-in {ntype} node as code.")];
    header.extend(description_lines(spec));
    header.extend(notes.iter().cloned());
    let code = if ntype == "tool.call" {
        tool_call(&cfg, &pins, &header)
    } else if ntype.starts_with("input.") {
        input_value(&ntype, &cfg).ok().map(|outputs| {
            let consts = constant("VALUE", &outputs, "What this node passes on (its value, set in the details).");
            module(&header, "value", &pins, "  return { ...VALUE };", Module { consts, ..NO_MODULE })
        })
    } else {
        real(&ntype, &cfg, &pins, &header)
    };
    if let Some(code) = code {
        return made(code, "real", true, &notes.join(" "));
    }
    if ntype == "tool.call" {
        let reason = "Choose the tool and type its arguments first: custom code calls a tool it names (ducky.tool), never one the run picks.";
        return made(comment(&[format!("{label}: the built-in {ntype} node."), reason.into()]) + "\n", "host", false, reason);
    }
    notes.retain(|n| n != TOOL_NOTE);
    let mut header = vec![format!("{label}: runs the built-in {ntype} step (Python) with the settings below.")];
    header.extend(description_lines(spec));
    header.extend(notes.iter().cloned());
    let baked: Fields = cfg.iter().filter(|(k, _)| *k != "inputs" && *k != "spend").map(|(k, v)| (k.clone(), v.clone())).collect();
    let consts = constant("CONFIG", &Value::Object(baked), "The settings this node had when it was converted.");
    let body = format!("  return await ducky.builtin({}, input, CONFIG);", scalar(&json!(ntype)));
    let code = module(&header, if step { "step" } else { "value" }, &pins, &body, Module { consts, builtins: &[ntype.as_str()], ..NO_MODULE });
    made(code, "host", true, &notes.join(" "))
}

// --------------------------------------------------------------------------- the ducky API

const MANIFEST: [(&str, &str, &str, bool); 10] = [
    ("tool", "tool(name: string, args?: Record<string, any>): Promise<any>", "Calls an MCP tool listed in node.tools and returns its parsed JSON result; throws when the result has ok:false. Args are passed as they are ({{placeholders}} are not filled in); spend and confirm_spend are removed. A ducky_terminal_run command runs without the Allow/Deny pop-up only when this code is approved and the exact command is a plain string literal in it.", true),
    ("builtin", "builtin(type: string, input?: Record<string, any>, config?: Record<string, any>): Promise<Record<string, any>>", "Runs a built-in node type listed in node.builtins with these input values and settings and returns its outputs. Paid generators spend only when this node's Spend switch is on or a person pressed play; a spend value passed here is ignored. Start, loop, branch and end nodes can't be run this way, and neither can Call tool (use ducky.tool).", true),
    ("expr", "expr(source: string, scope?: Record<string, any>): Promise<any>", "Works out an expression exactly like the Expression node (its rules, not JavaScript's), over the run's fields plus scope.", true),
    ("template", "template(text: string, scope?: Record<string, any>): Promise<any>", "Fills {{a.b}} placeholders like other nodes do, from the run's fields and nodes plus scope. A text that is only one placeholder keeps the value's type.", true),
    ("log", "log(...values: any[]): void", "Adds a line to this step's log, shown live on the node while it runs and kept with the run (last 16 KB).", false),
    ("sleep", "sleep(seconds: number): Promise<void>", "Waits (at most 3600 seconds). Ends early with an error when the run is stopped.", true),
    ("cancelled", "cancelled(): boolean", "Whether the run was stopped (updated each time a ducky call returns).", false),
    ("settings", "readonly settings: Readonly<Record<string, any>>", "This node's settings values (declared defaults filled in).", false),
    ("nodes", "readonly nodes: Readonly<Record<string, Readonly<Record<string, any>>>>", "What each node that already ran in this run made: nodes[nodeId][pinId].", false),
    ("run", "readonly run: Readonly<{ workflow_id: string; workflow_name: string; run_id: string; caller_conv_id: string }>", "Which workflow and run this is, and the chat it reports to (blank when none).", false),
];

/// `dts`: TypeScript declarations for `import("ducky").Ducky`.
pub fn dts() -> String {
    let mut lines = vec!["declare module \"ducky\" {".to_string(), "  export interface ToolArgs {}".into(), "  export interface Ducky {".into()];
    for (name, ts, doc, _) in MANIFEST {
        lines.push(format!("    /** {doc} */"));
        if name == "tool" {
            lines.push("    tool<K extends keyof ToolArgs>(name: K, args?: ToolArgs[K]): Promise<any>;".into());
        }
        lines.push(format!("    {ts};"));
    }
    lines.extend(["  }".into(), "}".into(), String::new()]);
    lines.join("\n")
}

fn declaration_schema() -> Value {
    json!({
        "kind": {"type": "string", "enum": ["step", "value"], "default": "step",
                 "doc": "step: white pins, runs in line. value: no white pins, runs when a value it makes is needed."},
        "inputs": {"type": "array", "items": {"id": "string", "type": PIN_TYPES, "label": "string?", "required": "boolean?", "description": "string?"}},
        "outputs": {"type": "array", "items": {"id": "string", "type": PIN_TYPES, "label": "string?", "description": "string?"}},
        "settings": {"type": "array", "items": {"id": "string", "type": super::code_check::FIELD_TYPES, "label": "string?", "default": "any?",
                                                "options": "for select: [\"a\", \"b\"] or [{id, label}]"}},
        "tools": {"type": "array", "items": "MCP tool name ducky.tool may call"},
        "builtins": {"type": "array", "items": "built-in node type ducky.builtin may run (never a route node, nor tool.call: use tools)"},
        "rules": [
            "node is a plain literal: objects, arrays, quoted strings, numbers, true/false/null, comments, trailing commas.",
            "No expressions, template literals, spreads or names in node; it is read without running the code.",
            "Exactly one `export const node = {...}` and one `export default async function run(input, ducky) {...}`; nothing else is exported.",
            "No import, require, fetch, process, eval, Function or WebAssembly.",
            format!("At most {} KB of code per node and {} KB per workflow.", MAX_NODE_BYTES / 1024, MAX_WORKFLOW_BYTES / 1024),
        ],
    })
}

const EXAMPLES: [(&str, &str); 3] = [
    (
        "Run a terminal command (the command is written in the code, so once approved it runs without the pop-up)",
        r#"// @ts-check
export const node = {
  kind: "step",
  inputs: [{ id: "session", type: "text", label: "Terminal session" }],
  outputs: [{ id: "exit_code", type: "number", label: "Exit code" }, { id: "output", type: "text", label: "Output" }],
  settings: [],
  tools: ["ducky_terminal_run"],
  builtins: [],
};

/** @param {Record<string, any>} input @param {import("ducky").Ducky} ducky */
export default async function run(input, ducky) {
  const r = await ducky.tool("ducky_terminal_run", { session_id: input.session || "", command: "npm run build" });
  ducky.log("exit", r.exit_code);
  return { exit_code: r.exit_code, output: r.output_tail };
}
"#,
    ),
    (
        "A value node: no white pins, runs when its value is needed",
        r#"// @ts-check
export const node = {
  kind: "value",
  inputs: [{ id: "names", type: "json", label: "Names", required: true }],
  outputs: [{ id: "text", type: "text", label: "Greeting" }, { id: "count", type: "number", label: "Count" }],
  settings: [{ id: "greeting", type: "text", label: "Greeting", default: "Hello" }],
  tools: [],
  builtins: [],
};

/** @param {Record<string, any>} input @param {import("ducky").Ducky} ducky */
export default async function run(input, ducky) {
  const names = Array.isArray(input.names) ? input.names : [];
  return { text: names.map((name) => `${ducky.settings.greeting} ${name}`).join("\n"), count: names.length };
}
"#,
    ),
    (
        "Run a built-in node from code (paid ones spend only when this node's Spend switch is on)",
        r#"// @ts-check
export const node = {
  kind: "step",
  inputs: [{ id: "image", type: "image", label: "Image", required: true }],
  outputs: [{ id: "image", type: "image", label: "Image" }],
  settings: [{ id: "width", type: "number", label: "Width", default: 512 }],
  tools: [],
  builtins: ["image.resize"],
};

/** @param {Record<string, any>} input @param {import("ducky").Ducky} ducky */
export default async function run(input, ducky) {
  const out = await ducky.builtin("image.resize", { image: input.image, width: ducky.settings.width }, { mode: "fit" });
  return { image: out.image };
}
"#,
    ),
];

// --------------------------------------------------------------------------- typed tool arguments

fn dedupe(items: impl Iterator<Item = String>) -> String {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    if out.is_empty() {
        "any".into()
    } else {
        out.join(" | ")
    }
}

fn ts_type(schema: &Value, depth: usize) -> String {
    let Some(s) = schema.as_object().filter(|_| depth <= 4) else { return "any".into() };
    if let Some(choices) = s.get("enum").and_then(Value::as_array) {
        let out = choices.iter().map(dumps).collect::<Vec<_>>().join(" | ");
        return if out.is_empty() { "any".into() } else { out };
    }
    for k in ["anyOf", "oneOf"] {
        if let Some(rows) = s.get(k).and_then(Value::as_array) {
            return dedupe(rows.iter().map(|r| ts_type(r, depth + 1)));
        }
    }
    match s.get("type") {
        Some(Value::Array(kinds)) => dedupe(kinds.iter().map(|k| {
            let mut one = s.clone();
            one.insert("type".into(), k.clone());
            ts_type(&Value::Object(one), depth)
        })),
        Some(k) if k == "string" => "string".into(),
        Some(k) if k == "number" || k == "integer" => "number".into(),
        Some(k) if k == "boolean" => "boolean".into(),
        Some(k) if k == "null" => "null".into(),
        Some(k) if k == "array" => format!("Array<{}>", ts_type(s.get("items").unwrap_or(&Value::Null), depth + 1)),
        kind if kind.is_some_and(|k| k == "object") || s.contains_key("properties") => ts_object(schema, depth + 1),
        _ => "any".into(),
    }
}

fn ts_object(schema: &Value, depth: usize) -> String {
    let Some(props) = schema.get("properties").and_then(Value::as_object).filter(|p| !p.is_empty()) else { return "Record<string, any>".into() };
    let required: Vec<&Value> = schema.get("required").and_then(Value::as_array).into_iter().flatten().collect();
    let rows: Vec<String> = props
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "spend" | "confirm_spend" | "pretty"))
        .map(|(name, prop)| {
            let k = if BARE_KEY.is_match(name) { name.clone() } else { crate::store::pyjson::dumps_ascii(&json!(name)) };
            format!("{k}{}: {}", if required.iter().any(|r| *r == name) { "" } else { "?" }, ts_type(prop, depth))
        })
        .collect();
    if rows.is_empty() {
        "Record<string, any>".into()
    } else {
        format!("{{ {} }}", rows.join("; "))
    }
}

/// The named tools, at most 40, each once.
fn wanted_tools(names: &[String]) -> Vec<String> {
    let mut wanted: Vec<String> = Vec::new();
    for n in names.iter().map(|n| n.trim()).filter(|n| !n.is_empty()).take(40) {
        if !wanted.iter().any(|w| w == n) {
            wanted.push(n.to_string());
        }
    }
    wanted
}

/// `tools_dts`: `declare module "ducky" { export interface ToolArgs { ... } }` for the named
/// MCP tools: what `ducky.tool(name, args)` takes for each. A built-in tool's contract first,
/// else its row in `others` (a Store plugin's or a connected server's: `inputSchema`).
pub fn tools_dts(names: &[String], others: &HashMap<String, Value>) -> String {
    let wanted = wanted_tools(names);
    if wanted.is_empty() {
        return String::new();
    }
    let mut rows = Vec::new();
    for name in wanted {
        let (tool, params) = match crate::tools::CONTRACT.get(&name) {
            Some(tool) => (tool, &tool["input"]),
            None => match others.get(&name) {
                Some(row) => (row, &row["inputSchema"]),
                None => {
                    rows.push(format!("    // {name}: no such tool here"));
                    continue;
                }
            },
        };
        let doc: String = text(tool.get("description")).split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
        if !doc.is_empty() {
            rows.push(format!("    /** {} */", doc.replace("*/", "* /")));
        }
        let shape = if params.is_object() { ts_object(params, 1) } else { "Record<string, any>".into() };
        rows.push(format!("    {}: {shape};", crate::store::pyjson::dumps_ascii(&json!(name))));
    }
    format!("declare module \"ducky\" {{\n  export interface ToolArgs {{\n{}\n  }}\n}}\n", rows.join("\n"))
}

/// The rows of the named tools that are not built in: the Store plugins' (their hosts' lists,
/// the last one while a host loads) and the connected servers' (their kept lists). Nothing
/// here asks UEFN.
async fn other_tools(api: &crate::api::Api, names: &[String]) -> HashMap<String, Value> {
    let missing: Vec<String> = wanted_tools(names).into_iter().filter(|n| !crate::tools::CONTRACT.contains_key(n)).collect();
    if missing.is_empty() {
        return HashMap::new();
    }
    let mut rows: Vec<Value> = match crate::plugins::pool() {
        Some(pool) => pool.list_tools().await,
        None => Vec::new(),
    };
    rows.extend(crate::mcp::plugin_gate::tools_list(api).await["tools"].as_array().cloned().unwrap_or_default());
    others_by_name(rows, &missing)
}

/// The first row of each wanted name.
fn others_by_name(rows: Vec<Value>, wanted: &[String]) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    for row in rows {
        let name = text(row.get("name"));
        if wanted.contains(&name) && !out.contains_key(&name) {
            out.insert(name, row);
        }
    }
    out
}

/// `workflow_code_api` (and the Code tab): the ducky API, the blank node, the declaration
/// schema, examples and, for `tools`, each tool's arguments.
pub async fn workflow_code_api(api: std::sync::Arc<crate::api::Api>, args: Fields) -> Result<Value, String> {
    let tools: Vec<String> = args.get("tools").and_then(Value::as_array).into_iter().flatten().map(pystr).collect();
    let others = other_tools(&api, &tools).await;
    let manifest: Vec<Value> = MANIFEST.iter().map(|(name, ts, doc, is_async)| json!({"name": name, "ts": ts, "doc": doc, "async": is_async})).collect();
    let examples: Vec<Value> = EXAMPLES.iter().map(|(title, code)| json!({"title": title, "code": code})).collect();
    Ok(json!({
        "ok": true, "dts": dts(), "manifest": manifest, "blank": BLANK_CODE, "declaration_schema": declaration_schema(),
        "examples": examples, "tools_dts": tools_dts(&tools, &others),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs() -> Fields {
        json!({
            "text.template": {"label": "Template", "description": "Fills a template.", "inputs": [], "outputs": [{"id": "text", "type": "text"}], "exec": false},
            "image.resize": {"label": "Resize", "paid": false, "inputs": [{"id": "image", "type": "image"}], "outputs": [{"id": "image", "type": "image"}]},
            "tool.call": {"label": "Call tool", "inputs": [], "outputs": [{"id": "result", "type": "json"}]},
        })
        .as_object()
        .cloned()
        .unwrap_or_default()
    }

    #[test]
    fn literals_like_python() {
        assert_eq!(js(&json!({"a b": [1, 2.5], "ok": {}}), 0), "{\n  \"a b\": [\n    1,\n    2.5,\n  ],\n  ok: {},\n}");
        assert_eq!(inline(&json!({"id": "x", "n": [true, null]})), "{ id: \"x\", n: [true, null] }");
        assert_eq!(comment(&["a\nb".into(), String::new()]), "// a\n// b\n//");
    }

    #[test]
    fn generates_each_kind() {
        let specs = specs();
        let flow = generate(&json!({"type": "logic.if", "config": {"expression": "x > 1"}}), &specs);
        assert_eq!(flow["kind"], "flow");
        assert!(text(flow.get("code")).contains("// result = (x > 1)"));
        let real = generate(&json!({"type": "text.template", "label": "Greet", "config": {"template": "Hi {{a}}"}}), &specs);
        assert_eq!(real["kind"], "real");
        assert!(text(real.get("code")).contains("const TEMPLATE = \"Hi {{a}}\";") && text(real.get("code")).contains("function pyJson"));
        let host = generate(&json!({"type": "image.resize", "config": {"width": 512, "spend": true}}), &specs);
        assert_eq!(host["kind"], "host");
        assert!(text(host.get("code")).contains("width: 512,") && !text(host.get("code")).contains("spend"));
        let tool = generate(&json!({"type": "tool.call", "config": {}}), &specs);
        assert_eq!((tool["kind"].clone(), tool["convertible"].clone()), (json!("host"), json!(false)));
        let called = generate(&json!({"type": "tool.call", "config": {"name": "ping", "arguments": {"a": "{{x}}"}}}), &specs);
        assert!(text(called.get("code")).contains("tools: [\"ping\"]"));
        assert_eq!(generate(&json!({"type": "gone.node"}), &specs)["convertible"], false);
    }

    #[test]
    fn typescript_for_schemas() {
        let schema = json!({"properties": {"a": {"type": "string"}, "b": {"type": ["integer", "null"]}, "spend": {"type": "boolean"}, "c": {"enum": ["x", "y"]}}, "required": ["a"]});
        assert_eq!(ts_object(&schema, 1), "{ a: string; b?: number | null; c?: \"x\" | \"y\" }");
        assert!(dts().contains("tool<K extends keyof ToolArgs>"));
        assert_eq!(tools_dts(&[], &HashMap::new()), "");
    }

    #[test]
    fn code_generation_knows_a_plugin_tools_arguments() {
        let rows = vec![
            json!({"name": "paint_make", "plugin": "paint", "description": "Paints  a picture.", "inputSchema": {"type": "object", "properties": {"prompt": {"type": "string"}, "size": {"type": "integer"}}, "required": ["prompt"]}}),
            json!({"name": "paint_make", "description": "A later copy is not used."}),
            json!({"name": "other_tool"}),
        ];
        let others = others_by_name(rows, &["paint_make".to_string(), "srv__lookup".to_string()]);
        assert_eq!(others.len(), 1);
        let dts = tools_dts(&["paint_make".into(), "srv__lookup".into()], &others);
        assert!(dts.contains("    /** Paints a picture. */\n    \"paint_make\": { prompt: string; size?: number };"), "{dts}");
        assert!(dts.contains("    // srv__lookup: no such tool here"), "{dts}");
    }
}
