//! Talk to an MCP server a sandbox runs (`backend/sandbox/mcp_client.py`): start one (a stdio
//! command inside the sandbox) or reach one on a port the sandbox owns, then call tools in
//! one session. Pictures a tool sends back are saved in the chat.
//!
//! ponytail: a bare JSON-RPC client (initialize, tools/list, tools/call); requests the server
//! sends back (sampling, roots) go unanswered. Add them when a sandbox server needs them.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use reqwest::Url;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::task::JoinHandle;

use super::vm::mcp_session;
use super::{capture, paths, watchdog};
use crate::api::Api;

const TEXT_MAX: usize = 30_000;
const TOOL_LIST_MAX: usize = 400;
const MAX_CALLS: usize = 40;
const PROTOCOL: &str = "2025-06-18";

enum Link {
    /// `stderr` drains a walled server's stderr (unwalled servers keep it closed).
    /// `_held` = the walled start's drive-letter leases: they go when the session does, after
    /// [`Session::close`] has ended the server.
    Stdio { child: Child, stdin: ChildStdin, lines: Lines<BufReader<ChildStdout>>, stderr: Option<JoinHandle<String>>, _held: crate::sandbox::walls::Leases },
    /// `url` may be a relay's forward; `host` is the app's own `127.0.0.1:<port>`, sent with
    /// every request so a server that checks it still answers.
    Http { client: reqwest::Client, url: String, host: String, session: Option<String> },
}

struct Session {
    link: Link,
    next_id: i64,
    answered: bool,
}

impl Session {
    async fn send(&mut self, message: &Value) -> Result<Option<String>, String> {
        match &mut self.link {
            Link::Stdio { stdin, .. } => {
                let mut line = message.to_string();
                line.push('\n');
                stdin.write_all(line.as_bytes()).await.map_err(|error| format!("BrokenPipeError: {error}"))?;
                stdin.flush().await.map_err(|error| format!("BrokenPipeError: {error}"))?;
                Ok(None)
            }
            Link::Http { client, url, host, session } => {
                let mut request = client.post(url.as_str()).header("Host", host.as_str()).header("Content-Type", "application/json").header("Accept", "application/json, text/event-stream");
                if let Some(id) = session {
                    request = request.header("Mcp-Session-Id", id.as_str()).header("MCP-Protocol-Version", PROTOCOL);
                }
                let response = request.body(message.to_string()).send().await.map_err(|error| format!("ConnectError: {error}"))?;
                if let Some(id) = response.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
                    *session = Some(id.to_string());
                }
                let status = response.status().as_u16();
                if status >= 400 {
                    return Err(format!("HTTPStatusError: HTTP {status}"));
                }
                let ctype = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
                let body = response.text().await.map_err(|error| format!("ReadError: the server answered HTTP {status}, but {}", crate::mcp::unreadable(&error)))?;
                Ok(Some(if ctype.contains("event-stream") { sse_data(&body).join("\n") } else { body }))
            }
        }
    }

    /// One request and its answer's `result` (an error answer is the error's message).
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let body = self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await?;
        let answer = self.answer(body, id).await;
        self.answered |= answer.is_ok();
        answer
    }

    async fn answer(&mut self, body: Option<String>, id: i64) -> Result<Value, String> {
        match body {
            Some(body) => body.lines().chain(std::iter::once(body.as_str())).find_map(|line| answer_to(line, id)).unwrap_or_else(|| Err("McpError: no answer".into())),
            None => {
                let Link::Stdio { lines, .. } = &mut self.link else { unreachable!() };
                loop {
                    match lines.next_line().await {
                        Ok(Some(line)) => {
                            if let Some(answer) = answer_to(&line, id) {
                                return answer;
                            }
                        }
                        Ok(None) | Err(_) => return Err(self.closed().await),
                    }
                }
            }
        }
    }

    /// Why the server's output ended: the walls helper's own reason when it exited 125 before
    /// the first answer.
    async fn closed(&mut self) -> String {
        let closed = "McpError: Connection closed".to_string();
        let Link::Stdio { child, stderr, .. } = &mut self.link else { return closed };
        if self.answered || stderr.is_none() {
            return closed;
        }
        let wait = Duration::from_secs(2);
        let code = tokio::time::timeout(wait, child.wait()).await.ok().and_then(Result::ok).and_then(|status| status.code());
        if code != Some(mcp_session::HELPER_FAILED) {
            return closed;
        }
        let said = match stderr.take() {
            Some(drain) => tokio::time::timeout(wait, drain).await.ok().and_then(Result::ok).unwrap_or_default(),
            None => String::new(),
        };
        mcp_session::walls_failed(code, &said).unwrap_or(closed)
    }

    /// Ends a stdio server and waits (up to 5 s) until it has exited, so its letter is never
    /// given away under a running server.
    async fn close(&mut self) {
        if let Link::Stdio { child, .. } = &mut self.link {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
        }
    }

    async fn notify(&mut self, method: &str) -> Result<(), String> {
        self.send(&json!({"jsonrpc": "2.0", "method": method})).await.map(drop)
    }
}

/// The `data:` payloads of a text/event-stream body.
fn sse_data(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in body.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if !current.is_empty() {
                out.push(current.join("\n"));
                current.clear();
            }
        } else if let Some(data) = line.strip_prefix("data:") {
            current.push(data.strip_prefix(' ').unwrap_or(data));
        }
    }
    out
}

/// The answer to request `id` when `line` is one.
fn answer_to(line: &str, id: i64) -> Option<Result<Value, String>> {
    let message: Value = serde_json::from_str(line.trim()).ok()?;
    if message["id"].as_i64() != Some(id) || message.get("method").is_some() {
        return None;
    }
    if let Some(error) = message.get("error") {
        return Some(Err(format!("McpError: {}", error["message"].as_str().map_or_else(|| error.to_string(), str::to_string))));
    }
    Some(Ok(message.get("result").cloned().unwrap_or(Value::Null)))
}

/// A tools/call result as the agent reads it; `save` keeps a picture and gives its path.
fn content(result: &Value, mut save: impl FnMut(&[u8]) -> Option<String>) -> Map<String, Value> {
    let (mut texts, mut pictures) = (Vec::new(), Vec::new());
    for block in result["content"].as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => texts.push(crate::store::pyjson::pystr(&block["text"])),
            Some("image") => {
                let raw = base64::engine::general_purpose::STANDARD.decode(block["data"].as_str().unwrap_or_default()).ok();
                if let Some(path) = raw.and_then(|raw| save(&raw)) {
                    pictures.push(path);
                }
            }
            _ => {}
        }
    }
    let text = texts.join("\n");
    let mut parsed: Option<Value> = serde_json::from_str(&text).ok();
    if let Some(Value::String(inner)) = parsed.as_ref().and_then(|p| p.get("result")).cloned() {
        parsed = serde_json::from_str(&inner).ok();
    }
    let mut out = Map::from_iter([("is_error".to_string(), json!(crate::store::pyjson::truthy(&result["isError"])))]);
    match parsed {
        Some(parsed) if !parsed.is_null() => out.insert("json".into(), parsed),
        _ => out.insert("text".into(), json!(text.chars().take(TEXT_MAX).collect::<String>())),
    };
    if !pictures.is_empty() {
        out.insert("pictures".into(), json!(pictures));
    }
    out
}

async fn run_session(api: &Arc<Api>, conv_id: &str, session: &mut Session, calls: &[Map<String, Value>], list_tools: bool, timeout: Duration) -> Result<Value, String> {
    let init = json!({"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "ducky-sandbox", "version": "1"}});
    tokio::time::timeout(timeout, session.request("initialize", init)).await.map_err(|_| "TimeoutError: initialize".to_string())??;
    session.notify("notifications/initialized").await?;
    let mut out = json!({"ok": true, "results": []});
    if list_tools {
        let listed = tokio::time::timeout(timeout, session.request("tools/list", json!({}))).await.map_err(|_| "TimeoutError: tools/list".to_string())??;
        let names: Vec<String> = listed["tools"].as_array().into_iter().flatten().map(|tool| crate::store::pyjson::pystr(&tool["name"])).collect();
        out["tool_count"] = json!(names.len());
        out["tools"] = json!(names.into_iter().take(TOOL_LIST_MAX).collect::<Vec<_>>());
    }
    let mut results = Vec::new();
    for call in calls {
        let name = [call.get("tool"), call.get("name")].into_iter().flatten().find(|v| crate::store::pyjson::truthy(v)).map(crate::store::pyjson::pystr).unwrap_or_default();
        let arguments = call.get("arguments").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
        let answered = tokio::time::timeout(timeout, session.request("tools/call", json!({"name": name, "arguments": arguments}))).await;
        let mut row = Map::from_iter([("tool".to_string(), json!(name))]);
        match answered {
            Ok(Ok(result)) => {
                let mut saved = Vec::new();
                let mut parts = content(&result, |raw| {
                    saved.push(raw.to_vec());
                    Some(String::new())
                });
                // Pictures are written after the parse: saving is async.
                let mut paths_saved = Vec::new();
                for raw in saved {
                    let got = capture::save_png(api, conv_id, "sandbox_mcp", raw).await;
                    if got["ok"] == true {
                        paths_saved.push(got["path"].clone());
                    }
                }
                parts.remove("pictures");
                if !paths_saved.is_empty() {
                    parts.insert("pictures".into(), Value::Array(paths_saved));
                }
                row.extend(parts);
            }
            Ok(Err(error)) => {
                row.insert("is_error".into(), json!(true));
                row.insert("error".into(), json!(error));
            }
            Err(_) => {
                row.insert("is_error".into(), json!(true));
                row.insert("error".into(), json!("TimeoutError: "));
            }
        }
        results.push(Value::Object(row));
    }
    out["results"] = Value::Array(results);
    Ok(out)
}

/// The tool's answer for a session that ended with `ran` (`None` = out of time); `stopped` =
/// the watchdog's sentence when it ended the server, which is then the answer.
fn finish(ran: Option<Result<Value, String>>, stopped: Option<String>) -> Value {
    match (ran, stopped) {
        (Some(Ok(out)), None) => out,
        (_, Some(said)) => json!({"ok": false, "error": said}),
        (None, None) => json!({"ok": false, "error": "The MCP server didn't finish in time."}),
        (Some(Err(error)), None) => json!({"ok": false, "error": format!("MCP session failed: {error}")}),
    }
}

/// Whether a server with no VM box may start on this PC at the sandbox's level
/// (`level_for(chat)`; with no OS chosen, the PC's own): a VM level with no box answers that
/// the box isn't ready, a missing one its fix. Native and off go on to the walls as before.
fn on_the_pc(level: &crate::sandbox::walls::level::Level) -> Result<(), String> {
    use crate::sandbox::walls::{level::Level, wrapper::IN_THE_VM};
    match level {
        Level::Vm => Err(mcp_session::box_not_ready_or(IN_THE_VM.to_string())),
        Level::Missing(fix) => Err(fix.clone()),
        _ => Ok(()),
    }
}

/// `exe` lies in `sandbox`: judged by the folder that holds it (that folder's links resolved),
/// never by what `exe` itself points at. A venv's `bin/python` on macOS and Linux is a link to
/// the interpreter outside the sandbox, and it is the walls that decide what a started program
/// reaches. A folder link that leads out of the sandbox is still outside.
fn lies_in(exe: &Path, sandbox: &Path) -> bool {
    let (Some(folder), Some(name)) = (exe.parent(), exe.file_name()) else { return false };
    paths::norm(folder).join(name).starts_with(paths::norm(sandbox))
}

/// A bare name (`node`, `uvx`) that is no file of the work folder: the runtime `sandbox_launch`
/// starts for the same name, looked up on the sandbox's own PATH.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn on_the_path(sandbox: &Path, command: &str, path: &str) -> Option<PathBuf> {
    let bare = !command.contains(['/', '\\', ':']) && !sandbox.join("work").join(command).is_file();
    bare.then(|| crate::terminals::shells::which_in(command, std::ffi::OsStr::new(path))).flatten()
}

/// Where a stdio server may start, or why it may not. `path`: the sandbox's own PATH.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn stdio_target(sandbox: &Path, conv_id: &str, command: &str, cwd: &str, path: &str) -> Result<(PathBuf, PathBuf), String> {
    if let Some(exe) = on_the_path(sandbox, command, path) {
        let workdir = if cwd.is_empty() { sandbox.join("work") } else { PathBuf::from(cwd) };
        if !paths::is_sandbox_path(&workdir, conv_id) {
            return Err("cwd must be inside this chat's sandbox.".into());
        }
        return Ok((exe, workdir));
    }
    let mut exe = PathBuf::from(command);
    if !exe.is_absolute() {
        exe = sandbox.join("work").join(exe);
    }
    // A path that is not there says so: "must be inside the sandbox" sent agents hunting for
    // a refusal (Dec 11 2026: a Windows build has its bridge only in host\).
    if !exe.is_file() {
        return Err(format!("No program at {}.", exe.to_string_lossy()));
    }
    if !lies_in(&exe, sandbox) {
        return Err(format!("command must be a program inside this chat's sandbox: {}", exe.to_string_lossy()));
    }
    let workdir = if cwd.is_empty() { exe.parent().map(Path::to_path_buf).unwrap_or_default() } else { PathBuf::from(cwd) };
    if !paths::is_sandbox_path(&workdir, conv_id) {
        return Err("cwd must be inside this chat's sandbox.".into());
    }
    Ok((exe, workdir))
}

/// An MCP session over HTTP to what [`super::http::reach_url`] answered: the open port and the
/// app's `Host`, or the walls' fix (allow local servers, or a VM sandbox) when nothing reaches it.
fn http_session(reached: Result<(String, String), String>, timeout: Duration) -> Result<Session, String> {
    let (url, host) = reached?;
    let client = reqwest::Client::builder().no_proxy().timeout(timeout).build().map_err(|_| "no HTTP client".to_string())?;
    Ok(Session { link: Link::Http { client, url, host, session: None }, next_id: 0, answered: false })
}

/// `mcp_client.call`. `owned` = the ports this chat's sandbox programs use.
#[allow(clippy::too_many_arguments)]
pub async fn call(api: &Arc<Api>, conv_id: &str, command: &str, args: Vec<String>, url: &str, calls: Vec<Value>, list_tools: bool, env: Map<String, Value>, cwd: &str, timeout_s: f64, owned: &[i64]) -> Value {
    let fail = |error: &str| json!({"ok": false, "error": error});
    let cid = conv_id.to_string();
    let sandbox = match tokio::task::spawn_blocking(move || paths::sandbox_dir(&cid, true)).await {
        Ok(Ok(dir)) => dir,
        Ok(Err(error)) => return fail(&error),
        Err(error) => return fail(&error.to_string()),
    };
    let timeout = Duration::from_secs_f64(timeout_s.max(5.0));
    let (mut session, after) = if !url.is_empty() {
        let parsed = Url::parse(url).ok();
        let host_ok = parsed.as_ref().and_then(Url::host_str).is_some_and(|host| host == "127.0.0.1" || host == "localhost");
        let port = parsed.as_ref().and_then(Url::port_or_known_default).map_or(0, i64::from);
        if !host_ok || !owned.contains(&port) {
            return fail("url must be an MCP server on a port this chat's sandbox programs use.");
        }
        // Inside walls whose loopback is closed only a forward reaches the port.
        match http_session(super::http::reach_url(conv_id, url).await, timeout) {
            Ok(session) => (session, None),
            Err(why) => return fail(&why),
        }
    } else {
        if command.is_empty() {
            return fail("Pass command (a program in the sandbox) or url.");
        }
        let (box_dir, cid, cmd, dir) = (sandbox.clone(), conv_id.to_string(), command.to_string(), cwd.to_string());
        let (walls, vm) = (mcp_session::walls(), mcp_session::vm_for());
        let tag = crate::api::uuid4();
        let target = tokio::task::spawn_blocking(move || -> Result<_, String> {
            // The helper keeps the variables the caller passed; the rest stays out.
            let env_keep: Vec<String> = env.keys().cloned().collect();
            let run_env = paths::sandbox_env(&box_dir, &env);
            let (exe, workdir) = stdio_target(&box_dir, &cid, &cmd, &dir, run_env.get("PATH").map_or("", String::as_str))?;
            if let Some(vm) = vm(&box_dir) {
                // In the VM box only the caller's variables travel: host paths mean nothing there.
                let pass: Vec<(String, String)> = env_keep.iter().filter_map(|name| run_env.get(name).map(|value| (name.clone(), value.clone()))).collect();
                let (launch, cleanup) = mcp_session::plan_vm(&vm, &exe, &args, &workdir, &pass, &tag)?;
                return Ok((launch, false, workdir, None, Some(cleanup)));
            }
            // The sandbox's own OS choice (a Linux box) never starts on the PC's walls.
            on_the_pc(&crate::sandbox::walls::level::level_for(&cid))?;
            let (launch, walled) = mcp_session::plan(walls, &workdir, &exe, &args, &env_keep)?;
            Ok((launch, walled, workdir, Some(run_env), None))
        })
        .await;
        let (launch, walled, workdir, run_env, cleanup) = match target {
            Ok(Ok(found)) => found,
            Ok(Err(error)) => return fail(&error),
            Err(error) => return fail(&error.to_string()),
        };
        // A VM server runs in the box (its caps are the box's); a PC one is a watched row.
        let watched = cleanup.is_none().then(|| mcp_session::watched_name(Path::new(command)));
        let mut start = tokio::process::Command::new(&launch.program);
        let stderr = if walled { Stdio::piped() } else { Stdio::null() };
        start.args(&launch.args).current_dir(launch.cwd.as_deref().unwrap_or(workdir.as_path())).env_clear().envs(run_env.unwrap_or_default()).envs(launch.env.iter().cloned()).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(stderr).kill_on_drop(true);
        #[cfg(windows)]
        start.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = match start.spawn() {
            Ok(child) => child,
            Err(error) => return fail(&format!("MCP session failed: OSError: {error}")),
        };
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else { return fail("MCP session failed: no pipes") };
        let stderr = child.stderr.take().map(mcp_session::keep_stderr);
        // Walled: the helper's pid; the watchdog joins the walled child's tree below it.
        let guard = watched.as_ref().zip(child.id()).map(|(name, pid)| watchdog::watch_pid(conv_id, name, i64::from(pid)));
        let held = launch.held;
        (Session { link: Link::Stdio { child, stdin, lines: BufReader::new(stdout).lines(), stderr, _held: held }, next_id: 0, answered: false }, cleanup.map(Ok).or(guard.map(Err)))
    };
    // `Ok` = the VM box's cleanup; `Err` = the watchdog row, held for the session's life.
    let (cleanup, guard) = match after {
        Some(Ok(cleanup)) => (Some(cleanup), None),
        Some(Err(guard)) => (None, Some(guard)),
        None => (None, None),
    };
    // A server in the box is no container: the idle stop doesn't see it.
    let _awake = cleanup.as_ref().and_then(|_| super::vm::idle::awake_for(conv_id));
    let calls: Vec<Map<String, Value>> = calls.into_iter().filter_map(|c| c.as_object().cloned()).take(MAX_CALLS).collect();
    let whole = Duration::from_secs_f64((timeout_s * (calls.len() as f64 + 2.0)).max(10.0));
    let ran = tokio::time::timeout(whole, run_session(api, conv_id, &mut session, &calls, list_tools, timeout)).await;
    // The server has exited before its letter leases go (with the session).
    session.close().await;
    drop(session);
    // The session is dropped (podman exec killed); now kill what the server left in the box.
    if let Some(cleanup) = cleanup {
        mcp_session::run_cleanup(cleanup).await;
    }
    // The row goes with the session; the watchdog's sentence, when it ended the server, is read once.
    let stopped = guard.and_then(|guard| {
        drop(guard);
        watchdog::reason(&format!("{conv_id}/{}", mcp_session::watched_name(Path::new(command))))
    });
    let out = finish(ran.ok(), stopped);
    let tools: Vec<Value> = calls.iter().map(|c| c.get("tool").cloned().unwrap_or(Value::Null)).collect();
    let fields = json!({"target": if url.is_empty() { command } else { url }, "tools": tools, "ok": out["ok"]});
    let _ = tokio::task::spawn_blocking(move || paths::record(&sandbox, "mcp", fields)).await;
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_matched_by_id_and_errors_named() {
        assert_eq!(answer_to(r#"{"jsonrpc":"2.0","id":2,"result":{"x":1}}"#, 2), Some(Ok(json!({"x": 1}))));
        assert_eq!(answer_to(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#, 2), None);
        assert_eq!(answer_to(r#"{"jsonrpc":"2.0","method":"notifications/x"}"#, 2), None);
        assert_eq!(answer_to(r#"{"id":2,"error":{"code":-1,"message":"nope"}}"#, 2), Some(Err("McpError: nope".into())));
    }

    #[test]
    fn a_missing_program_is_named_missing() {
        let sandbox = paths::root().join("chat-mcp-1");
        let missing = sandbox.join("work").join("dist").join("UEFN-Ducky-Bridge.exe");
        let said = stdio_target(&sandbox, "chat-mcp-1", &missing.to_string_lossy(), "", "").unwrap_err();
        assert_eq!(said, format!("No program at {}.", missing.to_string_lossy()));
        assert_eq!(stdio_target(&sandbox, "chat-mcp-1", "dist/x.exe", "", "").unwrap_err(), format!("No program at {}.", sandbox.join("work").join("dist/x.exe").to_string_lossy()));
    }

    #[test]
    fn a_runtime_is_found_by_its_bare_name_as_a_launch_finds_it() {
        let base = std::env::temp_dir().join(format!("ducky-mcp-path-{}", crate::api::uuid4()));
        let (sandbox, tools) = (base.join("box"), base.join("tools"));
        std::fs::create_dir_all(sandbox.join("work")).unwrap();
        std::fs::create_dir_all(&tools).unwrap();
        let file = |name: &str| if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
        let node = tools.join(file("node"));
        std::fs::write(&node, "").unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&node, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let path = tools.to_string_lossy().into_owned();
        assert_eq!(on_the_path(&sandbox, "node", &path).map(|p| paths::norm(&p)), Some(paths::norm(&node)));
        // Never for a path, and the sandbox's own program of that name wins.
        assert_eq!(on_the_path(&sandbox, "tools/node", &path), None);
        std::fs::write(sandbox.join("work").join("node"), "").unwrap();
        assert_eq!(on_the_path(&sandbox, "node", &path), None);
        assert_eq!(on_the_path(&sandbox, "nowhere", &path), None);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_program_is_judged_by_where_it_lies_not_by_what_it_links_to() {
        let base = std::env::temp_dir().join(format!("ducky-mcp-lies-{}", crate::api::uuid4()));
        let (sandbox, outside) = (base.join("box"), base.join("outside"));
        std::fs::create_dir_all(sandbox.join("work").join("bin")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("python"), "").unwrap();
        std::fs::write(sandbox.join("work").join("bin").join("own"), "").unwrap();
        assert!(lies_in(&sandbox.join("work").join("bin").join("own"), &sandbox));
        assert!(!lies_in(&outside.join("python"), &sandbox));
        // The sandbox spelled through a link (macOS: `/var` for `/private/var`) is the same sandbox.
        let alias = base.join("alias");
        paths::tests::link_folder(&sandbox, &alias);
        assert!(lies_in(&alias.join("work").join("bin").join("own"), &sandbox));
        assert!(lies_in(&sandbox.join("work").join("bin").join("own"), &alias));
        // A folder link out of the sandbox: what lies there is outside.
        paths::tests::link_folder(&outside, &sandbox.join("work").join("out"));
        assert!(!lies_in(&sandbox.join("work").join("out").join("python"), &sandbox));
        assert!(!lies_in(&sandbox.join("work").join("bin").join("..").join("..").join("..").join("outside").join("python"), &sandbox));
        // A venv's interpreter: the link lies in the sandbox, its target does not.
        #[cfg(unix)]
        {
            let venv = sandbox.join("work").join("bin").join("python");
            std::os::unix::fs::symlink(outside.join("python"), &venv).unwrap();
            assert!(lies_in(&venv, &sandbox));
            assert!(!paths::is_inside(&venv, &sandbox), "its target is outside, which is why the folder is asked");
        }
        let _ = std::fs::remove_dir(sandbox.join("work").join("out"));
        let _ = std::fs::remove_file(sandbox.join("work").join("out"));
        let _ = std::fs::remove_dir(&alias);
        let _ = std::fs::remove_file(&alias);
        let _ = std::fs::remove_dir_all(&base);
    }

    fn exe() -> PathBuf {
        paths::root().join("chat-mcp-2").join("work").join("server.exe")
    }

    fn helper(workdir: &Path, launch: mcp_session::Launch, env_keep: &[String]) -> Option<Result<mcp_session::Launch, String>> {
        let mut args = vec![format!("--keep={}", env_keep.join(",")), "--".into(), launch.program.to_string_lossy().into_owned()];
        args.extend(launch.args);
        Some(Ok(mcp_session::Launch { program: "walls-helper".into(), args, env: vec![("DUCKY_WALLS_RULES".into(), workdir.to_string_lossy().into_owned())], ..Default::default() }))
    }

    #[test]
    fn a_stdio_server_starts_through_the_helper() {
        let (dir, server) = (exe().parent().unwrap().to_path_buf(), exe());
        let (launch, walled) = mcp_session::plan(helper, &dir, &server, &["--stdio".into()], &["API_KEY".into(), "PORT".into()]).unwrap();
        assert!(walled);
        assert_eq!(launch.program, PathBuf::from("walls-helper"));
        assert_eq!(launch.args, vec!["--keep=API_KEY,PORT".to_string(), "--".into(), server.to_string_lossy().into_owned(), "--stdio".into()]);
        assert_eq!(launch.env, vec![("DUCKY_WALLS_RULES".to_string(), dir.to_string_lossy().into_owned())]);
    }

    #[test]
    fn with_walls_off_it_starts_as_before() {
        let server = exe();
        let before = mcp_session::Launch { program: server.clone(), args: vec!["a".into()], ..Default::default() };
        assert_eq!(mcp_session::plan(mcp_session::walls_off, Path::new("w"), &server, &["a".into()], &[]), Ok((before.clone(), false)));
        // The default walls (the wrapper) never wrap a path outside every sandbox. A whole
        // path: a relative one is in a sandbox when these tests run in one.
        assert_eq!(mcp_session::plan(mcp_session::walls(), &std::env::temp_dir(), &server, &["a".into()], &[]), Ok((before, false)));
    }

    #[test]
    fn with_no_walls_the_answer_is_the_fix() {
        fn missing(_: &Path, _: mcp_session::Launch, _: &[String]) -> Option<Result<mcp_session::Launch, String>> {
            Some(Err("Sandbox walls are missing: turn on virtualization in the BIOS.".into()))
        }
        assert_eq!(mcp_session::plan(missing, Path::new("w"), &exe(), &[], &[]), Err("Sandbox walls are missing: turn on virtualization in the BIOS.".into()));
    }

    #[test]
    fn a_walls_error_is_named_in_the_answer() {
        let said = mcp_session::walls_failed(Some(125), "AppContainer profile refused\r\n").unwrap();
        assert_eq!(format!("MCP session failed: {said}"), "MCP session failed: the sandbox walls did not start: AppContainer profile refused");
        assert_eq!(mcp_session::walls_failed(Some(1), "x"), None);
        assert_eq!(mcp_session::walls_failed(None, "x"), None);
    }

    #[test]
    fn the_default_walls_come_from_the_wrapper() {
        assert!(std::ptr::fn_addr_eq(mcp_session::walls(), mcp_session::from_wrapper as mcp_session::Walls));
        let wrap = crate::sandbox::walls::Wrap { program: "ducky.exe".into(), args: vec!["sandbox-exec".into(), "--".into(), "server.exe".into()], env: vec![("DUCKY_WALLS_POLICY".into(), "{}".into())], ..Default::default() };
        let launch = mcp_session::Launch { program: wrap.program.clone(), args: wrap.args.clone(), env: wrap.env.clone(), ..Default::default() };
        assert_eq!(mcp_session::as_launch(Some(Ok(wrap))), Some(Ok(launch)));
        assert_eq!(mcp_session::as_launch(None), None);
    }

    #[test]
    fn a_wrapper_error_is_the_answer_not_an_unwalled_start() {
        use crate::sandbox::walls::{level::Level, wrapper};
        let rules = |_: &str| -> Result<crate::sandbox::walls::Policy, String> { Err(wrapper::NO_RULES.into()) };
        for (level, fix) in [(Level::Missing("Turn on virtualization.".into()), "Turn on virtualization."), (Level::Vm, wrapper::IN_THE_VM)] {
            let got = mcp_session::as_launch(wrapper::wrapped_for(Path::new("ducky.exe"), &["server.exe".into()], "chat-1", &level, rules).transpose());
            assert_eq!(got, Some(Err(fix.to_string())));
        }
        fn refused(_: &Path, _: mcp_session::Launch, _: &[String]) -> Option<Result<mcp_session::Launch, String>> {
            Some(Err(wrapper::NO_RULES.into()))
        }
        assert_eq!(mcp_session::plan(refused, Path::new("w"), &exe(), &[], &[]), Err(wrapper::NO_RULES.to_string()));
    }

    /// A walled Windows start in `chat`'s sandbox on the fake PC's letters (S1.18o).
    fn walled_on(drives: &std::sync::Arc<crate::sandbox::walls::drives::Drives>, chat: &str) -> Result<crate::sandbox::walls::Wrap, String> {
        use crate::sandbox::walls::{fixtures, hold_with, wrapper_on, Os};
        let sandbox = fixtures::letter_sandbox(chat);
        let held = hold_with(Os::Windows, &sandbox, |p, shared| drives.lease(p, None, shared))?;
        let wrapper = wrapper_on(&sandbox, fixtures::policy(), held, "/ducky".into(), &sandbox.join("work"), &serde_json::Map::new());
        Ok(wrapper.wrap(&["node".to_string(), "server.js".into()], &[], None, false))
    }

    #[test]
    fn a_running_mcp_server_keeps_its_letter() {
        let drives = crate::sandbox::walls::fixtures::fake_drives(&[], &['S', 'T']);
        let session = mcp_session::Launch { env: vec![("API_KEY".into(), "k".into())], ..Default::default() };
        let launch = mcp_session::wrapped_launch(session, walled_on(&drives, "mcp-letter-a").unwrap());
        assert_eq!(launch.held.letters().map(|l| l.sandbox), Some('S'));
        let cwd = launch.cwd.clone().expect("the folder is on the letter").to_string_lossy().to_uppercase();
        assert!(cwd.starts_with("S:") && cwd.ends_with("WORK"), "{cwd}");
        assert_eq!(launch.env[0], ("API_KEY".to_string(), "k".to_string()), "the session's variables come first");
        assert!(launch.env.iter().any(|(k, _)| k == crate::sandbox::walls::wrapper::CWD_ENV), "the Wrap's env is kept");
        assert!(walled_on(&drives, "mcp-letter-b").is_err(), "S: stays leased while the server runs");
    }

    #[test]
    fn stopping_the_server_frees_the_letter() {
        let drives = crate::sandbox::walls::fixtures::fake_drives(&[], &['S', 'T']);
        let launch = mcp_session::as_launch(Some(walled_on(&drives, "mcp-stop-a"))).unwrap().unwrap();
        // `call` moves the leases into the session; `close` ends the server, then they drop.
        let in_session = launch.held.clone();
        drop(launch);
        assert!(walled_on(&drives, "mcp-stop-b").is_err(), "held by the session until the server is stopped");
        drop(in_session);
        let next = walled_on(&drives, "mcp-stop-b").unwrap();
        assert_eq!(next.held.letters().map(|l| l.sandbox), Some('S'), "the stopped server's letter went back");
    }

    #[test]
    fn no_letter_starts_no_server() {
        use crate::sandbox::walls::drives::NO_LETTER;
        let drives = crate::sandbox::walls::fixtures::fake_drives(&['S'], &['S']);
        let refused = walled_on(&drives, "mcp-full").unwrap_err();
        assert!(refused.starts_with(NO_LETTER), "{refused}");
        assert_eq!(mcp_session::as_launch(Some(Err(refused.clone()))), Some(Err(refused.clone())));
        // Through `plan` (before any spawn) it reaches the caller as it is; only IN_THE_VM changes.
        fn full(_: &Path, _: mcp_session::Launch, _: &[String]) -> Option<Result<mcp_session::Launch, String>> {
            Some(Err(format!("{}: 1 sandboxes are running walled programs right now.", crate::sandbox::walls::drives::NO_LETTER)))
        }
        let said = mcp_session::plan(full, Path::new("w"), &exe(), &[], &[]).unwrap_err();
        assert!(said.starts_with(NO_LETTER), "{said}");
    }

    #[test]
    fn an_mcp_server_of_a_sandbox_set_to_linux_does_not_start_on_the_pc() {
        use crate::sandbox::{vm::apps::BOX_NOT_READY, walls::level::Level};
        // A Linux choice on a PC with native walls: `level_for` answers Vm (VM ready) or the fix.
        assert_eq!(on_the_pc(&Level::Vm), Err(BOX_NOT_READY.to_string()), "the VM path's answer, as a VM PC gets today");
        let fix = "This sandbox is set to run Linux in Ducky's Linux VM, which this PC can't start: no virtualization.";
        assert_eq!(on_the_pc(&Level::Missing(fix.into())), Err(fix.to_string()));
    }

    #[test]
    fn an_mcp_server_of_a_sandbox_with_no_choice_starts_as_before() {
        use crate::sandbox::walls::level::Level;
        // No choice: `level_for` is the PC's `level()`; native and off go on to the walls hook.
        for level in [Level::Native("processcontainer"), Level::Native("bubblewrap"), Level::Off] {
            assert_eq!(on_the_pc(&level), Ok(()), "{level:?}");
        }
    }

    #[test]
    fn an_mcp_server_on_a_box_that_is_not_ready_says_so() {
        use crate::sandbox::{vm::apps::BOX_NOT_READY, walls::wrapper::IN_THE_VM};
        // `plan` only answers; the spawn comes after it, so an Err means nothing started.
        fn in_the_vm(_: &Path, _: mcp_session::Launch, _: &[String]) -> Option<Result<mcp_session::Launch, String>> {
            Some(Err(IN_THE_VM.into()))
        }
        assert_eq!(mcp_session::plan(in_the_vm, Path::new("w"), &exe(), &[], &[]), Err(BOX_NOT_READY.to_string()));
        // Any other refusal is passed on as is.
        fn other(_: &Path, _: mcp_session::Launch, _: &[String]) -> Option<Result<mcp_session::Launch, String>> {
            Some(Err("Turn on virtualization.".into()))
        }
        assert_eq!(mcp_session::plan(other, Path::new("w"), &exe(), &[], &[]), Err("Turn on virtualization.".to_string()));
        assert_eq!(mcp_session::box_not_ready_or("x".into()), "x");
    }

    #[test]
    fn an_mcp_server_is_a_watched_row_for_its_session() {
        let name = mcp_session::watched_name(&exe());
        assert_eq!(name, "mcp server.exe");
        let row = |rows: Vec<watchdog::Watched>| rows.into_iter().any(|w| w.target.name == "chat-watch/mcp server.exe");
        let guard = watchdog::watch_pid("chat-watch", &name, 4242);
        assert!(row(watchdog::pid_rows()));
        drop(guard);
        assert!(!row(watchdog::pid_rows()), "a dead pid must not stay a row");
    }

    #[test]
    fn a_server_stopped_for_its_sockets_says_why() {
        let said = format!("{} Held by Ducky.", watchdog::socket_notice("mcp server.exe", 1600));
        let out = finish(Some(Err("McpError: Connection closed".into())), Some(said.clone()));
        assert_eq!(out, json!({"ok": false, "error": said}));
        assert!(out["error"].as_str().unwrap().starts_with("[Sandbox] Stopped `mcp server.exe`: its processes held 1600 network sockets"));
        assert_eq!(finish(None, None)["error"], "The MCP server didn't finish in time.");
        assert_eq!(finish(Some(Err("x".into())), None)["error"], "MCP session failed: x");
        assert_eq!(finish(Some(Ok(json!({"ok": true}))), None), json!({"ok": true}));
    }

    fn vm_box() -> mcp_session::VmBox {
        mcp_session::VmBox {
            podman: PathBuf::from("podman.exe"),
            podman_args: Vec::new(),
            podman_env: vec![("USERPROFILE".into(), "P".into())],
            container: "ducky-chat-1-box".into(),
            host_root: paths::root().join("chat-1"),
            box_root: "/sandbox".into(),
        }
    }

    #[test]
    fn a_vm_stdio_server_is_a_podman_exec_with_stdin() {
        let vm = vm_box();
        let dir = vm.host_root.join("work").join("node_modules").join(".bin");
        let (start, _) = mcp_session::plan_vm(&vm, &dir.join("mcp-server-everything"), &["stdio".into()], &dir, &[("API_KEY".into(), "k".into())], "t1").unwrap();
        assert_eq!(start.program, PathBuf::from("podman.exe"));
        assert_eq!(start.env, vec![("USERPROFILE".to_string(), "P".to_string())]);
        assert_eq!(start.args[..7], ["exec", "-i", "-w", "/sandbox/work/node_modules/.bin", "-e", "API_KEY=k", "ducky-chat-1-box"]);
        assert_eq!(start.args[7..9], ["sh", "-c"]);
        assert_eq!(start.args[11..], ["/tmp/ducky-mcp-t1.pgid", "/sandbox/work/node_modules/.bin/mcp-server-everything", "stdio"]);
        assert_eq!(mcp_session::box_path(&vm, &paths::root().join("chat-2").join("x")), None);
    }

    #[test]
    fn a_windows_program_in_a_vm_sandbox_gets_the_linux_hint() {
        let vm = vm_box();
        let work = vm.host_root.join("work");
        for name in ["server.exe", "node_modules/.bin/mcp.CMD", "run.bat"] {
            assert_eq!(mcp_session::plan_vm(&vm, &work.join(name), &[], &work, &[], "t").unwrap_err(), "This sandbox is a Linux VM: start the server with node or python.");
        }
        assert!(mcp_session::plan_vm(&vm, &work.join("server.py"), &[], &work, &[], "t").is_ok());
    }

    #[test]
    fn what_a_vm_server_left_running_is_killed() {
        let vm = vm_box();
        let work = vm.host_root.join("work");
        let (start, kill) = mcp_session::plan_vm(&vm, &work.join("server.js"), &[], &work, &[], "t2").unwrap();
        // The server leads its own process group and writes its id where the kill reads it.
        assert_eq!(start.args[4..7], ["ducky-chat-1-box", "sh", "-c"]);
        // args: … sh -c <script> <$0> <$1 = the pid file> <the server>.
        assert!(start.args[7].contains("exec setsid") && start.args[7].contains("echo $$ > \"$1\""), "{:?}", start.args);
        assert_eq!(start.args[9..], ["/tmp/ducky-mcp-t2.pgid", "/sandbox/work/server.js"]);
        assert_eq!(kill.program, PathBuf::from("podman.exe"));
        assert_eq!(kill.args[..4], ["exec", "ducky-chat-1-box", "sh", "-c"]);
        assert!(kill.args[4].contains("kill -KILL -- \"-$g\"") && kill.args[4].contains("-gt 1"));
        assert_eq!(kill.args[5], "/tmp/ducky-mcp-t2.pgid");
    }

    #[test]
    fn look_in_a_vm_sandbox_says_there_are_no_windows() {
        // ponytail: mod.rs `look`/`capture` answer with these in Vm mode (its owner wires them).
        assert_eq!(mcp_session::NO_WINDOWS, "A VM sandbox has no windows.");
        // Nothing connected the VM engine in this test run: sandboxes run natively.
        assert_eq!(mcp_session::vm_for()(&paths::root().join("chat-1")), None);
    }

    #[test]
    fn event_streams_give_their_data() {
        assert_eq!(sse_data("event: message\ndata: {\"a\":1}\n\ndata: x\ndata: y\n"), vec!["{\"a\":1}".to_string(), "x\ny".into()]);
    }

    #[test]
    fn tool_content_is_json_when_it_parses_and_text_otherwise() {
        let wrapped = json!({"content": [{"type": "text", "text": "{\"result\": \"{\\\"n\\\": 3}\"}"}]});
        assert_eq!(Value::Object(content(&wrapped, |_| None)), json!({"is_error": false, "json": {"n": 3}}));
        let plain = json!({"isError": true, "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}, {"type": "image", "data": "AAAA"}]});
        assert_eq!(Value::Object(content(&plain, |_| Some("p.png".into()))), json!({"is_error": true, "text": "a\nb", "pictures": ["p.png"]}));
    }

    /// A sandbox MCP server over HTTP: answers every request with the `Host` it was sent.
    async fn host_echo_mcp() -> u16 {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]).to_string();
                    let host = head.lines().find_map(|l| l.strip_prefix("host: ").or_else(|| l.strip_prefix("Host: "))).unwrap_or("").to_string();
                    let body = json!({"jsonrpc": "2.0", "id": 1, "result": {"host": host}}).to_string();
                    let reply = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        port
    }

    #[tokio::test]
    async fn a_walled_servers_url_goes_through_its_forward_with_the_apps_host() {
        use super::super::relay;
        let app = host_echo_mcp().await;
        let relays = relay::Relays::new(relay::IDLE);
        let open = relays.open("chat", app, &[i64::from(app)], relay::tests::straight()).await.unwrap();
        assert_ne!(open, app);
        let url = format!("http://127.0.0.1:{app}/mcp");
        let reached = super::super::http::reach_url_by(&url, |port| async move { if port == app { Ok(open) } else { Err("wrong port".to_string()) } }).await;
        let mut session = http_session(reached, Duration::from_secs(5)).unwrap();
        let answer = session.request("initialize", json!({})).await.unwrap();
        assert_eq!(answer["host"], format!("127.0.0.1:{app}"), "sent to the forward, naming the app's own port");
    }

    #[test]
    fn a_walled_server_nothing_reaches_answers_the_fix() {
        let refused = http_session(Err(super::super::relay::NO_NATIVE_RELAY.to_string()), Duration::from_secs(5));
        let why = refused.err().expect("refused");
        assert!(why.contains("Allow local servers for this sandbox"), "{why}");
    }

    #[test]
    fn call_reaches_a_url_through_the_relay() {
        let source = include_str!("mcp.rs");
        let code = &source[source.find("pub async fn call(").unwrap()..source.find("\n#[cfg(test)]\nmod tests").unwrap()];
        assert!(code.contains("http_session(super::http::reach_url(conv_id, url).await, timeout)"), "a url is posted to straight, not through the relay");
    }
}
