//! `code_detect_project`, `code_list_errors` and `code_open_file`
//! (`tools/core/code_diagnostics.py` + `code_diagnostics_lib.py`): CLI diagnostics for
//! TypeScript/JavaScript, Rust, PHP and C/C++ projects, no language servers.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::{arg_bool, arg_int, arg_str, text, tool_json, Access};
use crate::store::pyjson::{int, pystr, truthy};
use crate::terminals::shells::which;

static TSC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?P<path>.+?)\((?P<line>\d+),(?P<col>\d+)\):\s+(?P<sev>error|warning)\s+(?P<code>TS\d+):\s+(?P<msg>.+)$").expect("tsc"));
static ESLINT_UNIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?P<path>.+?):(?P<line>\d+):(?P<col>\d+):\s+(?P<msg>.+?)\s+\[(?P<sev>Error|Warning)/(?P<code>[^\]]+)\]\s*$").expect("eslint"));
static PHP_L: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:Parse|Fatal) error:\s*(?P<msg>.+?)\s+in\s+(?P<path>.+?)\s+on line\s+(?P<line>\d+)").expect("php"));
static CLANG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?P<path>.+?):(?P<line>\d+):(?P<col>\d+):\s+(?P<sev>error|warning|note):\s+(?P<msg>.+)$").expect("clang"));

const C_SUFFIXES: [&str; 7] = ["c", "h", "cpp", "cxx", "cc", "hpp", "hh"];

fn diag(path: &str, line: i64, column: i64, message: &str, severity: &str, source: &str) -> Value {
    json!({"path": path.replace('\\', "/"), "line": line, "column": column, "message": message.trim(), "severity": severity.to_lowercase(), "source": source})
}

fn num(caps: &regex::Captures, name: &str) -> i64 {
    caps[name].parse().unwrap_or(1)
}

/// Python's `str.splitlines()` for diagnostics: \n, \r\n and \r.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\n', '\r']).filter(|l| !l.is_empty())
}

pub fn parse_tsc(stdout: &str, stderr: &str) -> Vec<Value> {
    let all = format!("{stdout}\n{stderr}");
    lines(&all)
        .filter_map(|l| TSC.captures(l.trim()).map(|m| diag(&m["path"], num(&m, "line"), num(&m, "col"), &format!("{}: {}", &m["code"], &m["msg"]), &m["sev"], "tsc")))
        .collect()
}

pub fn parse_eslint_json(text: &str) -> Vec<Value> {
    let Ok(Value::Array(files)) = serde_json::from_str::<Value>(if text.trim().is_empty() { "[]" } else { text }) else { return Vec::new() };
    let mut out = Vec::new();
    for file in files.iter().filter(|f| f.is_object()) {
        let path = arg_str(file, "filePath");
        for msg in file["messages"].as_array().into_iter().flatten().filter(|m| m.is_object()) {
            let sev = if int(&msg["severity"]) >= 2 { "error" } else { "warning" };
            let rule = Some(arg_str(msg, "ruleId")).filter(|r| !r.is_empty()).unwrap_or_else(|| "eslint".into());
            let at = |name: &str| Some(int(&msg[name])).filter(|n| *n != 0).unwrap_or(1);
            out.push(diag(&path, at("line"), at("column"), &format!("{rule}: {}", arg_str(msg, "message")), sev, "eslint"));
        }
    }
    out
}

pub fn parse_eslint_unix(text: &str) -> Vec<Value> {
    lines(text)
        .filter_map(|l| ESLINT_UNIX.captures(l.trim()).map(|m| diag(&m["path"], num(&m, "line"), num(&m, "col"), &format!("{}: {}", &m["code"], &m["msg"]), &m["sev"], "eslint")))
        .collect()
}

pub fn parse_cargo_json(stdout: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for line in lines(stdout).map(str::trim).filter(|l| l.starts_with('{')) {
        let Ok(msg) = serde_json::from_str::<Value>(line) else { continue };
        if msg["reason"] != "compiler-message" || !msg["message"].is_object() {
            continue;
        }
        let inner = &msg["message"];
        let level = Some(arg_str(inner, "level")).filter(|l| !l.is_empty()).unwrap_or_else(|| "error".into());
        if level != "error" && level != "warning" {
            continue;
        }
        let spans: Vec<&Value> = inner["spans"].as_array().into_iter().flatten().collect();
        let primary = spans.iter().find(|s| s.is_object() && truthy(&s["is_primary"])).or_else(|| spans.first().filter(|s| s.is_object())).copied().cloned().unwrap_or(json!({}));
        let at = |name: &str| Some(int(&primary[name])).filter(|n| *n != 0).unwrap_or(1);
        out.push(diag(&arg_str(&primary, "file_name"), at("line_start"), at("column_start"), &arg_str(inner, "message"), &level, "cargo"));
    }
    out
}

pub fn parse_php_l(text: &str, fallback_path: &str) -> Vec<Value> {
    lines(text)
        .filter_map(|l| PHP_L.captures(l.trim()).map(|m| diag(if m["path"].is_empty() { fallback_path } else { &m["path"] }, num(&m, "line"), 1, &m["msg"], "error", "php")))
        .collect()
}

pub fn parse_clang(text: &str) -> Vec<Value> {
    lines(text)
        .filter_map(|l| CLANG.captures(l.trim()))
        .filter(|m| &m["sev"] != "note")
        .map(|m| diag(&m["path"], num(&m, "line"), num(&m, "col"), &m["msg"], &m["sev"], "clang"))
        .collect()
}

fn has(name: &str) -> bool {
    which(name).is_some()
}

fn shown(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `_resolve_path`: the project when no path, else the path in a project, else the path
/// itself when it is there.
fn resolve(access: &Access, path: &str) -> Option<PathBuf> {
    let raw = path.trim();
    if raw.is_empty() {
        return Some(access.root().to_path_buf()).filter(|r| !r.as_os_str().is_empty());
    }
    access.resolve(raw).ok().or_else(|| Some(PathBuf::from(raw)).filter(|p| p.exists()))
}

/// `_find_marker`: the nearest folder (up to 24 up) holding one of `names`.
fn find_marker(start: &Path, names: &[&str]) -> Option<PathBuf> {
    let mut cur = if start.is_dir() { start.to_path_buf() } else { start.parent()?.to_path_buf() };
    for _ in 0..24 {
        if names.iter().any(|name| cur.join(name).is_file()) {
            return Some(cur);
        }
        cur = cur.parent()?.to_path_buf();
    }
    None
}

#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn detect(access: &Access, target: Option<&Path>) -> Value {
    let base = match target {
        Some(t) if t.is_dir() => Some(t.to_path_buf()),
        Some(t) => t.parent().map(Path::to_path_buf),
        None => Some(access.root().to_path_buf()).filter(|r| !r.as_os_str().is_empty()),
    };
    let (mut kinds, mut markers) = (Vec::<&str>::new(), Map::new());
    fn mark(markers: &mut Map<String, Value>, dir: &Path, names: &[&str]) {
        for name in names {
            let p = dir.join(name);
            if p.is_file() {
                markers.insert((*name).into(), json!(shown(&p)));
            }
        }
    }
    if let Some(base) = &base {
        if let Some(node) = find_marker(base, &["package.json", "tsconfig.json"]) {
            kinds.push("node");
            mark(&mut markers, &node, &["package.json", "tsconfig.json", "eslint.config.js", "eslint.config.mjs", ".eslintrc.js", ".eslintrc.cjs", ".eslintrc.json"]);
        }
        if let Some(rust) = find_marker(base, &["Cargo.toml"]) {
            kinds.push("rust");
            markers.insert("Cargo.toml".into(), json!(shown(&rust.join("Cargo.toml"))));
        }
        if let Some(php) = find_marker(base, &["composer.json"]) {
            kinds.push("php");
            markers.insert("composer.json".into(), json!(shown(&php.join("composer.json"))));
        }
        if let Some(cpp) = find_marker(base, &["CMakeLists.txt", "compile_commands.json"]) {
            kinds.push("cpp");
            mark(&mut markers, &cpp, &["CMakeLists.txt", "compile_commands.json"]);
        }
    }
    let toolchains: Map<String, Value> = ["node", "npm", "npx", "tsc", "cargo", "rustc", "php", "clang++", "clang", "g++"].iter().map(|n| ((*n).to_string(), json!(has(n)))).collect();
    json!({"ok": true, "path": base.as_deref().map(shown), "kinds": kinds, "markers": markers, "toolchains": toolchains})
}

enum Failed {
    Timeout,
    NotFound,
    /// A sandbox folder with no walls: the fix.
    Refused(String),
}

/// `subprocess.run(argv, cwd=cwd, capture_output=True, timeout=timeout)`: (stdout, stderr).
/// In a sandbox folder the compiler runs inside the walls (it reads the sandbox's config).
fn run(argv: &[String], cwd: &Path, timeout_s: u64) -> Result<(String, String), Failed> {
    let mut command = crate::sandbox::walls::wrapper::tokio_command(&argv[0], &argv[1..], cwd).map_err(Failed::Refused)?;
    command.stdin(std::process::Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let ran = tokio::runtime::Handle::current().block_on(tokio::time::timeout(Duration::from_secs(timeout_s), command.output()));
    match ran {
        Err(_) => Err(Failed::Timeout),
        Ok(Err(_)) => Err(Failed::NotFound),
        Ok(Ok(out)) => Ok((String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())),
    }
}

/// `rglob(pattern)` for `*.<suffix>`, at most `cap` files.
#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn rglob(root: &Path, suffix: &str, cap: usize) -> Vec<PathBuf> {
    let (mut out, mut dirs) = (Vec::new(), vec![root.to_path_buf()]);
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e.to_string_lossy() == suffix) {
                out.push(path);
                if out.len() >= cap {
                    return out;
                }
            }
        }
    }
    out
}

fn suffix(path: &Path) -> String {
    path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn which_text(name: &str) -> Option<String> {
    which(name).map(|p| shown(&p))
}

#[derive(Default)]
struct Ran {
    errors: Vec<Value>,
    ran: Vec<String>,
    missing: Vec<String>,
}

fn run_typescript(root: &Path, file: Option<&Path>, out: &mut Ran) {
    let (npx, tsc) = (which_text("npx"), which_text("tsc"));
    if root.join("tsconfig.json").is_file() || file.is_some_and(|f| ["ts", "tsx"].contains(&suffix(f).as_str())) {
        let argv: Option<Vec<String>> = match (&tsc, &npx) {
            (Some(tsc), _) => Some(vec![tsc.clone(), "--noEmit".into(), "--pretty".into(), "false".into()]),
            (None, Some(npx)) => Some([npx.as_str(), "--yes", "typescript", "tsc", "--noEmit", "--pretty", "false"].map(String::from).to_vec()),
            _ => {
                out.missing.push("tsc/npx (not on PATH)".into());
                None
            }
        };
        if let Some(argv) = argv {
            out.ran.push("tsc --noEmit".into());
            match run(&argv, root, 120) {
                Ok((stdout, stderr)) => out.errors.extend(parse_tsc(&stdout, &stderr)),
                Err(Failed::Timeout) => out.missing.push("tsc timed out".into()),
                Err(Failed::NotFound) => out.missing.push("tsc/npx (not on PATH)".into()),
                Err(Failed::Refused(why)) => out.missing.push(why),
            }
        }
    }
    let configs = ["eslint.config.js", "eslint.config.mjs", "eslint.config.cjs", ".eslintrc.js", ".eslintrc.cjs", ".eslintrc.json", ".eslintrc.yml", ".eslintrc.yaml"];
    if !configs.iter().any(|name| root.join(name).is_file()) {
        return;
    }
    let argv = match (which_text("eslint"), &npx) {
        (Some(eslint), _) => vec![eslint, "-f".into(), "json".into(), ".".into()],
        (None, Some(npx)) => [npx.as_str(), "--yes", "eslint", "-f", "json", "."].map(String::from).to_vec(),
        (None, None) => return out.missing.push("eslint/npx (not on PATH)".into()),
    };
    out.ran.push("eslint".into());
    match run(&argv, root, 120) {
        Ok((stdout, stderr)) => {
            let parsed = parse_eslint_json(&stdout);
            out.errors.extend(if parsed.is_empty() { parse_eslint_unix(&format!("{stdout}\n{stderr}")) } else { parsed });
        }
        Err(Failed::Timeout) => out.missing.push("eslint timed out".into()),
        Err(Failed::NotFound) => out.missing.push("eslint/npx (not on PATH)".into()),
        Err(Failed::Refused(why)) => out.missing.push(why),
    }
}

fn run_php(target: &Path, out: &mut Ran) {
    let Some(php) = which_text("php") else { return out.missing.push("php (not on PATH)".into()) };
    // ponytail: cap scan at 40 files; use phpstan later
    let files = if target.is_file() && suffix(target) == "php" {
        vec![target.to_path_buf()]
    } else if target.is_dir() {
        rglob(target, "php", 40)
    } else {
        let root = find_marker(target, &["composer.json"]).or_else(|| target.parent().map(Path::to_path_buf)).unwrap_or_default();
        rglob(&root, "php", 40)
    };
    if files.is_empty() {
        return out.missing.push("no .php files found".into());
    }
    for file in &files {
        let cwd = file.parent().unwrap_or(file);
        match run(&[php.clone(), "-l".into(), shown(file)], cwd, 30) {
            Ok((stdout, stderr)) => out.errors.extend(parse_php_l(&format!("{stdout}\n{stderr}"), &shown(file))),
            Err(_) => {
                out.missing.push(format!("php -l failed for {}", shown(file)));
                break;
            }
        }
    }
    out.ran.push("php -l".into());
}

fn run_cpp(target: &Path, out: &mut Ran) {
    let Some(compiler) = which_text("clang++").or_else(|| which_text("clang")).or_else(|| which_text("g++")) else {
        return out.missing.push("clang++/clang/g++ (not on PATH)".into());
    };
    let files = if target.is_file() && C_SUFFIXES.contains(&suffix(target).as_str()) {
        vec![target.to_path_buf()]
    } else {
        let root = find_marker(target, &["CMakeLists.txt", "compile_commands.json"]).unwrap_or_else(|| if target.is_dir() { target.to_path_buf() } else { target.parent().map(Path::to_path_buf).unwrap_or_default() });
        ["cpp", "cc", "cxx", "c"].iter().map(|s| rglob(&root, s, 10)).find(|found| !found.is_empty()).unwrap_or_default()
    };
    if files.is_empty() {
        return out.missing.push("no C/C++ source files found".into());
    }
    let label = format!("{} -fsyntax-only", Path::new(&compiler).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    for file in files.iter().take(8) {
        if !out.ran.contains(&label) {
            out.ran.push(label.clone());
        }
        match run(&[compiler.clone(), "-fsyntax-only".into(), "-Wall".into(), shown(file)], file.parent().unwrap_or(file), 60) {
            Ok((stdout, stderr)) => out.errors.extend(parse_clang(&format!("{stderr}\n{stdout}"))),
            Err(Failed::Timeout) => {
                out.missing.push("clang timed out".into());
                break;
            }
            Err(Failed::Refused(why)) => {
                out.missing.push(why);
                break;
            }
            Err(Failed::NotFound) => {
                out.missing.push("clang++/clang/g++ (not on PATH)".into());
                break;
            }
        }
    }
}

fn language_of(path: &Path) -> Option<&'static str> {
    Some(match suffix(path).as_str() {
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "rs" => "rust",
        "php" => "php",
        "c" | "h" => "c",
        "cpp" | "cxx" | "cc" | "hpp" | "hh" => "cpp",
        _ => return None,
    })
}

#[allow(clippy::disallowed_methods)] // only ever called inside spawn_blocking
fn list_errors(access: &Access, path: &str, language: &str) -> Value {
    let Some(target) = resolve(access, path) else { return json!({"ok": false, "error": "No workspace root or path. Set the project or pass path=."}) };
    let mut lang = Some(language.trim().to_lowercase()).filter(|l| !l.is_empty());
    if lang.is_none() && target.is_file() {
        lang = language_of(&target).map(String::from);
    }
    let info = detect(access, Some(&target));
    let mut kinds: Vec<String> = info["kinds"].as_array().into_iter().flatten().map(pystr).collect();
    match lang.as_deref() {
        Some("typescript" | "javascript" | "ts" | "js") => kinds = vec!["node".into()],
        Some("rust") => kinds = vec!["rust".into()],
        Some("php") => kinds = vec!["php".into()],
        Some("cpp" | "c" | "c++") => kinds = vec!["cpp".into()],
        _ => {}
    }
    if kinds.is_empty() && lang.is_none() {
        if target.is_file() && suffix(&target) == "php" {
            kinds = vec!["php".into()];
        } else if target.is_file() && C_SUFFIXES.contains(&suffix(&target).as_str()) {
            kinds = vec!["cpp".into()];
        } else {
            return json!({"ok": false, "error": "Could not detect project kind. Pass language=typescript|rust|php|cpp or open a folder with package.json / Cargo.toml / composer.json / CMakeLists.txt.", "detect": info});
        }
    }
    let kind = |name: &str| kinds.iter().any(|k| k == name);
    let mut out = Ran::default();
    if kind("node") {
        let root = find_marker(&target, &["package.json", "tsconfig.json"]).unwrap_or_else(|| if target.is_dir() { target.clone() } else { target.parent().map(Path::to_path_buf).unwrap_or_default() });
        run_typescript(&root, Some(&target).filter(|t| t.is_file()).map(PathBuf::as_path), &mut out);
    }
    if kind("rust") {
        match find_marker(&target, &["Cargo.toml"]) {
            None => out.missing.push("Cargo.toml".into()),
            Some(_) if !has("cargo") => out.missing.push("cargo (not on PATH)".into()),
            Some(root) => {
                out.ran.push("cargo check".into());
                match run(&["cargo".into(), "check".into(), "--message-format=json".into()], &root, 180) {
                    Ok((stdout, _)) => out.errors.extend(parse_cargo_json(&stdout)),
                    Err(Failed::Timeout) => return json!({"ok": false, "error": "cargo check timed out", "ran": out.ran}),
                    Err(Failed::NotFound) => out.missing.push("cargo (not on PATH)".into()),
                    Err(Failed::Refused(why)) => out.missing.push(why),
                }
            }
        }
    }
    if kind("php") {
        run_php(&target, &mut out);
    }
    if kind("cpp") {
        run_cpp(&target, &mut out);
    }
    if out.ran.is_empty() && !out.missing.is_empty() {
        return json!({"ok": false, "error": format!("Toolchain missing: {}", out.missing.join(", ")), "missing": out.missing, "detect": info, "errors": []});
    }
    json!({"ok": true, "count": out.errors.len(), "errors": out.errors, "ran": out.ran, "missing": out.missing, "detect": info})
}

/// The editor batch `open_file` pushes: open, scroll to, flash, clear.
fn open_batch(rel: &str, line: i64, column: i64) -> Value {
    let range = json!({"startLine": line, "startCol": column, "endLine": line, "endCol": column});
    json!({
        "actions": [
            {"type": "open_file", "path": rel, "activate": false},
            {"type": "scroll_to", "path": rel, "range": range, "durationMs": 200},
            {"type": "highlight", "path": rel, "range": range, "style": "agent_cursor", "durationMs": 600},
            {"type": "clear_decorations", "path": rel},
        ],
        "conv_id": "",
    })
}

fn open_file(access: &Access, args: &Value) -> Value {
    let rel = arg_str(args, "path").trim().replace('\\', "/");
    if rel.is_empty() {
        return json!({"ok": false, "error": "path is required"});
    }
    let at = |name: &str| match args.get(name) {
        None | Some(Value::Null) => Ok(1),
        _ => arg_int(args, name),
    };
    let (line, column) = match (at("line"), at("column")) {
        (Ok(line), Ok(column)) => (line.max(1), column.max(1)),
        // Checked in code_open_file first: pydantic refuses the call before the body runs.
        _ => (1, 1),
    };
    let absolute = match access.resolve(&rel) {
        Ok(full) => shown(&full),
        Err(err) => return json!({"ok": false, "error": err}),
    };
    if !access.settings.get("verse_editor_enabled").is_none_or(truthy) {
        return json!({"ok": false, "error": "Editor is disabled", "path": rel, "absolute": absolute});
    }
    let Some(api) = crate::bridge::island_host::app() else {
        return json!({"ok": false, "error": "open failed: the Ducky app is not running", "path": rel, "absolute": absolute});
    };
    api.publish(vec![json!({"type": "editor_batch", "editor_batch": open_batch(&rel, line, column)})]);
    json!({"ok": true, "path": rel, "absolute": absolute, "line": line, "column": column})
}

async fn with_access(identity: &Value, work: impl FnOnce(&Access) -> Value + Send + 'static) -> Result<Value, String> {
    let access = Access::of(identity).await?;
    tokio::task::spawn_blocking(move || work(&access)).await.map_err(|e| e.to_string())
}

fn answered(tool: &str, args: &Value, out: Result<Value, String>) -> Value {
    match out {
        Ok(value) => text(tool_json(&value, arg_bool(args, "pretty"))),
        Err(err) => super::error(tool, err),
    }
}

pub async fn code_detect_project(args: Value, identity: Value) -> Value {
    let path = arg_str(&args, "path");
    let out = with_access(&identity, move |access| detect(access, resolve(access, &path).as_deref())).await;
    answered("code_detect_project", &args, out)
}

pub async fn code_list_errors(args: Value, identity: Value) -> Value {
    let (path, language) = (arg_str(&args, "path"), arg_str(&args, "language"));
    let out = with_access(&identity, move |access| list_errors(access, &path, &language)).await;
    answered("code_list_errors", &args, out)
}

pub async fn code_open_file(args: Value, identity: Value) -> Value {
    for name in ["line", "column"] {
        if !args.get(name).is_none_or(Value::is_null) {
            if let Err(err) = arg_int(&args, name) {
                return super::error("code_open_file", err);
            }
        }
    }
    let call = args.clone();
    let out = with_access(&identity, move |access| open_file(access, &call)).await;
    answered("code_open_file", &args, out)
}

/// `code_open_file` pushes to the app's windows: it runs where the app runs.
pub fn runs_here(name: &str) -> bool {
    name != "code_open_file" || crate::bridge::island_host::app().is_some()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn each_tool_output_parses_as_python_parses_it() {
        let tsc = parse_tsc("src/a.ts(3,7): error TS2322: Type 'x' is not assignable.\nnoise", "");
        assert_eq!(tsc, vec![json!({"path": "src/a.ts", "line": 3, "column": 7, "message": "TS2322: Type 'x' is not assignable.", "severity": "error", "source": "tsc"})]);
        let eslint = parse_eslint_json(r#"[{"filePath":"C:\\p\\a.js","messages":[{"severity":2,"ruleId":"no-undef","message":"x is not defined","line":4,"column":2},{"severity":1,"message":"m"}]}]"#);
        assert_eq!(eslint[0]["path"], "C:/p/a.js");
        assert_eq!(eslint[0]["message"], "no-undef: x is not defined");
        assert_eq!((eslint[1]["severity"].clone(), eslint[1]["line"].clone(), eslint[1]["message"].clone()), (json!("warning"), json!(1), json!("eslint: m")));
        assert!(parse_eslint_json("not json").is_empty());
        let unix = parse_eslint_unix("a.js:1:2: Missing semicolon. [Error/semi]");
        assert_eq!((unix[0]["message"].clone(), unix[0]["severity"].clone()), (json!("semi: Missing semicolon."), json!("error")));
        let cargo = parse_cargo_json(concat!(
            r#"{"reason":"compiler-message","message":{"level":"error","message":"mismatched types","spans":[{"file_name":"src/x.rs","line_start":1,"column_start":1,"is_primary":false},{"file_name":"src/main.rs","line_start":9,"column_start":5,"is_primary":true}]}}"#,
            "\n",
            r#"{"reason":"compiler-message","message":{"level":"note","message":"n","spans":[]}}"#,
            "\n{\"reason\":\"build-finished\"}"
        ));
        assert_eq!(cargo, vec![json!({"path": "src/main.rs", "line": 9, "column": 5, "message": "mismatched types", "severity": "error", "source": "cargo"})]);
        let php = parse_php_l("PHP Parse error: x\nParse error: syntax error, unexpected '}' in /w/a.php on line 12", "/w/a.php");
        assert_eq!(php, vec![json!({"path": "/w/a.php", "line": 12, "column": 1, "message": "syntax error, unexpected '}'", "severity": "error", "source": "php"})]);
        let clang = parse_clang("a.cpp:2:3: error: expected ';'\na.cpp:1:1: note: here\nb.c:5:1: warning: unused");
        assert_eq!(clang.len(), 2);
        assert_eq!((clang[1]["path"].clone(), clang[1]["severity"].clone()), (json!("b.c"), json!("warning")));
    }

    #[test]
    fn languages_come_from_the_suffix() {
        assert_eq!(language_of(Path::new("a/b.TSX")), Some("typescript"));
        assert_eq!(language_of(Path::new("x.hh")), Some("cpp"));
        assert_eq!(language_of(Path::new("x.verse")), None);
    }

    #[test]
    fn a_marker_is_found_in_a_folder_above() {
        let dir = std::env::temp_dir().join(format!("ducky-code-marker-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]").unwrap();
        std::fs::write(dir.join("src/deep/a.php"), "<?php").unwrap();
        assert_eq!(find_marker(&dir.join("src/deep"), &["Cargo.toml"]), Some(dir.clone()));
        assert_eq!(find_marker(&dir.join("src/deep/a.php"), &["Cargo.toml"]), Some(dir.clone()));
        assert_eq!(rglob(&dir, "php", 40), vec![dir.join("src/deep/a.php")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_open_batch_is_the_python_batch() {
        let batch = open_batch("Verse/a.verse", 4, 2);
        assert_eq!(batch["actions"].as_array().unwrap().len(), 4);
        assert_eq!(batch["actions"][1], json!({"type": "scroll_to", "path": "Verse/a.verse", "range": {"startLine": 4, "startCol": 2, "endLine": 4, "endCol": 2}, "durationMs": 200}));
    }
}
