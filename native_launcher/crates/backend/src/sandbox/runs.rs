//! Running a command in the chat's box: in the foreground, in the background, and its output.

use super::*;

/// The start of [`no_sh_refusal`]. Git Bash dies inside the Windows walls, and Ducky ships no
/// POSIX shell of its own there: an unsigned one is what antivirus calls a trojan.
pub const NO_WALLED_SH: &str = "Inside the sandbox walls on Windows commands run in PowerShell only";
/// A traced run is waited for: its report is read when it ends.
pub const TRACE_WAITS: &str = "trace=true needs a run that is waited for: leave background off.";
/// A traced run whose walls wrote no report.
pub const NO_REPORT: &str = "The walls wrote no denial report for this run.";
/// A traced run that hit its time limit: the limit also covers reading the recording.
pub const TRACE_SLOW: &str = "The time limit covers the command and the reading of its trace. Windows records the whole PC while the command runs, and reading that takes seconds, up to a minute on a busy PC: run it again with a longer timeout_s, or without trace.";

/// A traced run that did not end in time: the plain time-out, saying the trace may be why.
pub(super) fn traced_timeout() -> Value {
    json!({"ok": false, "error": "command timed out", "output_tail": "", "hint": TRACE_SLOW})
}

/// A command asked for in bash whose terminal came up as PowerShell inside Windows' native
/// walls: the refusal. It is never run in the other shell.
pub(super) fn wrong_shell(asked: &str, opened: &Value, native_windows: bool) -> Option<String> {
    if !native_windows || crate::terminals::shells::shell_label(asked) != "bash" || opened["shell"] != "powershell" {
        return None;
    }
    Some(no_sh_refusal())
}

/// The refusal for a bash command inside Windows' native walls.
pub(super) fn no_sh_refusal() -> String {
    format!("{NO_WALLED_SH}: there is no bash or sh there. Nothing was run; send it again with shell=\"powershell\".")
}

/// A bash command inside Windows' native walls: the refusal, before any terminal starts, so
/// every run answers the same and nothing is started.
pub(super) fn no_sh(asked: &str, native_windows: bool) -> Option<String> {
    (native_windows && crate::terminals::shells::shell_label(asked) == "bash").then(no_sh_refusal)
}

/// The shell a run uses: the one asked for by name; with none, PowerShell inside Windows'
/// native walls (`sandbox_run(command="npm ci")` was refused there), else bash.
pub(super) fn run_shell(asked: &str, native_windows: bool) -> &str {
    match asked.trim() {
        "" if native_windows => "powershell",
        "" => "bash",
        named => named,
    }
}

/// The shell a run's terminal really is.
pub(super) fn ran_shell(opened: &Value) -> String {
    opened["shell"].as_str().unwrap_or_default().into()
}

/// The report MXC wrote for `report`. It stamps a run id into the name
/// (`denials-<ms>.<id>.json`) and writes a longer `….verbose.json` beside it, which is not the report.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub(super) fn stamped_report(report: &Path) -> Option<PathBuf> {
    let stem = format!("{}.", report.file_stem()?.to_string_lossy());
    let mut found: Vec<PathBuf> = std::fs::read_dir(report.parent()?).ok()?.flatten().map(|entry| entry.path()).collect();
    found.retain(|path| {
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        name.starts_with(&stem) && name.ends_with(".json") && !name.ends_with(".verbose.json")
    });
    found.sort();
    found.pop()
}

/// The last `max` characters of a run's output.
pub(super) fn tail_of(text: &str, max: usize) -> String {
    let skip = text.chars().count().saturating_sub(max);
    text.chars().skip(skip).collect()
}

/// S3.9, Windows' native walls: `command` once in its own walled start with the walls
/// recording what they block (still blocking), waited for, then the report read into `denied`.
/// Its own start, not the chat's terminal: the walls write the report when their process ends.
pub(super) async fn traced_run(conv_id: &str, sandbox: &Path, command: &str, shell: &str, timeout: f64, env: &[(String, String)]) -> Value {
    let label = crate::terminals::shells::shell_label(shell);
    let (cid, dir, cmd, env, powershell) = (conv_id.to_string(), sandbox.to_path_buf(), command.to_string(), env.to_vec(), label == "powershell");
    let prepared = blocking(move || {
        if !powershell {
            return Err(no_sh_refusal());
        }
        let quiet = format!("{} {cmd}", crate::terminals::session::PS_QUIET);
        let argv: Vec<String> = ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", quiet.as_str()].map(String::from).to_vec();
        let report = walls::denials::report_in(&dir, (paths::now() * 1000.0) as u64);
        std::fs::create_dir_all(dir.join("logs")).map_err(|error| error.to_string())?;
        let work = dir.join("work");
        let inherit = walls::Inherit { env_keep: env.iter().map(|(name, _)| name.clone()).collect(), pidfile: None, trace: true };
        let wrap = walls::launch(&cid, &argv, &work, &Map::new(), &inherit)?;
        let walls_env = wrap.env.clone();
        let mut walled = walls::wrapper::command_from(Path::new(&argv[0]), &argv[1..], &work, Some(wrap));
        // The agent's environment first, the walls' last (`programs::command_for`'s order): a
        // command's own DUCKY_WALLS_POLICY or DUCKY_WALLS_CWD never replaces the walls'.
        walled.envs(env.iter().map(|(name, value)| (name, value)));
        walled.envs(walls_env.iter().map(|(name, value)| (name, value))).env(rules::DENIALS_ENV, &report);
        walled.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        Ok::<_, String>((walled, report))
    })
    .await;
    let (walled, report) = match prepared {
        Ok(Ok(ready)) => ready,
        Ok(Err(why)) | Err(why) => return fail(why),
    };
    // `walled` holds the sandbox's letters until the run has ended.
    let mut walled = walled.map(tokio::process::Command::from);
    walled.kill_on_drop(true);
    #[cfg(windows)]
    walled.creation_flags(0x0800_0000); // no console window
    let child = match walled.spawn() {
        Ok(child) => child,
        Err(error) => return fail(format!("The traced run did not start: {error}")),
    };
    let ended = tokio::time::timeout(Duration::from_secs_f64(timeout), child.wait_with_output()).await;
    drop(walled);
    let mut answer = match ended {
        Err(_) => traced_timeout(),
        Ok(Err(error)) => fail(format!("The traced run could not be waited for: {error}")),
        Ok(Ok(out)) => {
            let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            let mut answer = json!({"ok": out.status.success(), "exit_code": out.status.code(), "output_tail": tail_of(text.trim_end(), 20_000)});
            if !out.status.success() {
                answer["fail"] = json!("exit_nonzero");
                answer["error"] = json!(format!("Command failed (exit code {}).", out.status.code().map_or("?".to_string(), |code| code.to_string())));
            }
            answer
        }
    };
    answer["shell"] = json!("powershell");
    // The walls write the report as their process ends: a moment for it to land.
    let mut found = None;
    for _ in 0..25 {
        let at = report.clone();
        found = blocking(move || stamped_report(&at)).await.ok().flatten();
        if found.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if let Value::Object(fields) = &mut answer {
        match found {
            Some(found) => walls::denials::add_to_answer(fields, Some(&found)),
            None => {
                fields.insert("denied".into(), json!([]));
                fields.insert("denied_note".into(), json!(NO_REPORT));
            }
        }
    }
    answer
}

/// Run `command` in the chat's sandbox terminal (shown in the header's terminal list).
/// `trace` (S3.9): the answer also says what the walls denied, where the walls can tell.
pub(super) async fn run_command(api: &Arc<Api>, conv_id: &str, command: &str, shell: &str, timeout_s: f64, background: bool, trace: bool) -> Result<Value, String> {
    let why = policy::refusal(command);
    if !why.is_empty() {
        return Ok(fail(why));
    }
    let (cid, cmd, git) = (conv_id.to_string(), command.to_string(), git_vars(conv_id).await);
    let (sandbox, changed, notes) = blocking(move || {
        let sandbox = paths::sandbox_dir(&cid, true)?;
        let mut fixes = Map::new();
        env_fixes_for(&cid, &mut fixes);
        let notes = add_saved(&cid, &mut fixes, git);
        let env = paths::sandbox_env(&sandbox, &fixes);
        let changed: Vec<(String, String)> = env.into_iter().filter(|(key, value)| std::env::var(key).ok().as_deref() != Some(value.as_str())).collect();
        paths::record(&sandbox, "run", json!({"command": cmd}));
        Ok::<_, String>((sandbox, changed, notes))
    })
    .await??;
    let work = sandbox.join("work").to_string_lossy().into_owned();
    let timeout = timeout_s.clamp(5.0, 3600.0);
    // The sandbox's drive letter stays leased until the command ends (S1.18p). `NO_LETTER`
    // goes back as it is: nothing runs without the letter.
    let letter = match hold_letter(conv_id, &sandbox).await {
        Ok(letter) => letter,
        Err(error) => return Ok(fail(error)),
    };
    // Windows' native walls: the one place a trace can tell, and PowerShell only.
    let native_windows = letter.is_some();
    let shell = run_shell(shell, native_windows);
    if let Some(refusal) = no_sh(shell, native_windows) {
        return Ok(fail(refusal));
    }
    if trace && native_windows {
        if background {
            return Ok(fail(TRACE_WAITS));
        }
        // The lease is held until the traced run has ended.
        let held = letter;
        let mut out = traced_run(conv_id, &sandbox, command, shell, timeout, &changed).await;
        drop(held);
        add_login_hint(&mut out);
        add_trust_hint(&mut out);
        add_browser_hint(native_windows, command, &mut out);
        loopback_hint(conv_id, &mut out);
        for hint in notes.into_iter().chain(work_hints(conv_id).await) {
            add_hint(&mut out, &hint);
        }
        let cid = conv_id.to_string();
        let _ = blocking(move || {
            paths::touch(&sandbox);
            forget_size(&cid);
        })
        .await;
        return Ok(out);
    }
    // One program with plain arguments needs no PowerShell around it.
    let mut direct = if native_windows { without_shell(command, &work, &changed).await } else { None };
    let mut out = if background {
        let full = background_full(conv_id);
        if !full.is_empty() {
            return Ok(fail(full));
        }
        start_background(api, &sandbox, conv_id, command, shell, timeout, &changed, letter, direct).await
    } else {
        let (mut session, mut result, mut ran) = (String::new(), Value::Null, String::new());
        for reuse in [true, false] {
            let own = direct.take();
            let started = own.is_some();
            let opened = match own {
                Some(argv) => MANAGER.spawn_program(api, argv, command, &work, "sandbox", conv_id, &changed).await,
                None => MANAGER.spawn(api, shell, &work, "sandbox", true, conv_id, reuse, false, true, &changed).await,
            };
            session = opened["session_id"].as_str().unwrap_or_default().to_string();
            if session.is_empty() {
                // Nothing ran: the shell tries it and says why.
                if started {
                    result = json!({"ok": false, "error": opened["error"]});
                    continue;
                }
                return Ok(fail(opened["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("The sandbox terminal did not open.")));
            }
            if let Some(refusal) = wrong_shell(shell, &opened, native_windows) {
                MANAGER.kill(api, &session, true);
                return Ok(fail(refusal));
            }
            ran = ran_shell(&opened);
            // Back to the folder the shell started in: walled on Windows that is `work` on the
            // sandbox's drive letter, and the real path would take the run off the letter.
            let started_in = opened["cwd"].as_str().filter(|cwd| !cwd.is_empty()).unwrap_or(&work);
            let run = start_line(opened["reused"] == true, crate::terminals::manager::in_vm_box(conv_id), shell, started_in, command);
            result = MANAGER.run_agent_command(api, &session, &run, "sandbox_run", conv_id, false, true, 120.0, timeout, true, 0.0).await;
            result = stop_leftovers(&session, result).await;
            // The idle cleanup can close a reused shell just as it is handed out: once more in a new one.
            if result["error"] != "session not found" {
                break;
            }
        }
        let mut out = Map::from_iter([("session_id".to_string(), json!(session))]);
        match result {
            Value::Object(fields) => out.extend(fields),
            _ => return Ok(fail("no result")),
        }
        out.insert("shell".into(), json!(ran));
        drop(letter);
        let mut out = Value::Object(out);
        count_walls(&out);
        add_watchdog_reason(conv_id, &session, &mut out);
        add_login_hint(&mut out);
        add_trust_hint(&mut out);
        add_browser_hint(native_windows, command, &mut out);
        loopback_hint(conv_id, &mut out);
        add_denied_hint(native_windows, trace, &mut out);
        for hint in work_hints(conv_id).await {
            add_hint(&mut out, &hint);
        }
        out
    };
    for note in &notes {
        add_hint(&mut out, note);
    }
    if let Some(hint) = crate::terminals::wait::hint(conv_id, "sandbox_output", command) {
        add_hint(&mut out, &hint);
    }
    // Asked for a trace where the walls can't tell (not Windows' native walls): said so.
    if let (true, Value::Object(fields)) = (trace, &mut out) {
        walls::denials::add_to_answer(fields, None);
    }
    let cid = conv_id.to_string();
    let _ = blocking(move || {
        paths::touch(&sandbox);
        forget_size(&cid);
    })
    .await;
    Ok(out)
}

/// The program and arguments of `command` when it needs no shell ([`crate::terminals::simple`]),
/// looked up on the sandbox's PATH (`changed`'s, else today's).
pub(super) async fn without_shell(command: &str, work: &str, changed: &[(String, String)]) -> Option<Vec<String>> {
    let (command, work, changed) = (command.to_string(), PathBuf::from(work), changed.to_vec());
    let found = blocking(move || {
        let path_in = |env: &[(String, String)]| env.iter().find(|(name, _)| name.eq_ignore_ascii_case("PATH")).map(|(_, value)| value.clone());
        let path = path_in(&changed).or_else(|| path_in(&crate::terminals::path_env::env_with_fresh_path(None))).unwrap_or_default();
        crate::terminals::simple::program(&command, &work, std::ffi::OsStr::new(&path))
    });
    found.await.ok().flatten()
}

/// On Windows native walls, the sandbox's drive-letter lease: the same letter its terminal is
/// walled on, held so no other sandbox is handed it mid-run. `None` elsewhere.
// ponytail: the terminal's own `Wrap` drops its leases once the shell starts (terminals keep a
// letterless Wrap); this lease covers sandbox_run until that one is kept for the session.
pub(super) async fn hold_letter(conv_id: &str, sandbox: &Path) -> Result<Option<walls::drives::Lease>, String> {
    if !cfg!(windows) {
        return Ok(None);
    }
    let (cid, dir) = (conv_id.to_string(), sandbox.to_path_buf());
    // A sandbox set to a Linux box runs in the VM: no letter.
    blocking(move || match walls::level::level_for(&cid) {
        walls::level::Level::Native(_) => walls::drives::for_run(&dir).map(Some),
        _ => Ok(None),
    })
    .await?
}

/// A new sandbox terminal runs `command` on its own task; the answer comes at once. `letter`
/// is held by that task until the run has ended.
#[allow(clippy::too_many_arguments)]
pub(super) async fn start_background(api: &Arc<Api>, sandbox: &Path, conv_id: &str, command: &str, shell: &str, timeout: f64, changed: &[(String, String)], letter: Option<walls::drives::Lease>, direct: Option<Vec<String>>) -> Value {
    let work = sandbox.join("work").to_string_lossy().into_owned();
    let mut opened = Value::Null;
    if let Some(argv) = direct {
        opened = MANAGER.spawn_program(api, argv, command, &work, "sandbox", conv_id, changed).await;
    }
    // A program that did not start: the shell tries it and says why.
    if opened["ok"] != true {
        opened = MANAGER.spawn(api, shell, &work, "sandbox", true, conv_id, false, false, true, changed).await;
    }
    let session = opened["session_id"].as_str().unwrap_or_default().to_string();
    if session.is_empty() {
        return fail(opened["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("The sandbox terminal did not open."));
    }
    if let Some(refusal) = wrong_shell(shell, &opened, letter.is_some()) {
        MANAGER.kill(api, &session, true);
        return fail(refusal);
    }
    let ran = ran_shell(&opened);
    {
        let mut runs = locked(&BACKGROUND);
        runs.push((session.clone(), Background { conv_id: conv_id.into(), started: Instant::now(), result: None, output_full: String::new(), container: None }));
        while runs.len() > MAX_BACKGROUND_RUNS {
            let Some(at) = runs.iter().position(|(_, run)| run.result.is_some()) else { break };
            runs.remove(at);
        }
    }
    let (api, sid, conv, cmd, sandbox) = (Arc::clone(api), session.clone(), conv_id.to_string(), command.to_string(), sandbox.to_path_buf());
    let cmd_for_notice = cmd.clone();
    let started = Instant::now();
    tokio::spawn(async move {
        let result = MANAGER.run_agent_command(&api, &sid, &cmd, "sandbox_run", &conv, false, true, 120.0, timeout, true, 0.0).await;
        let mut result = if result.is_object() { stop_leftovers(&sid, result).await } else { fail("no result") };
        count_walls(&result);
        // One line in the terminal and the sandbox's record, then the terminal closes: its
        // output is kept here.
        let code = result["exit_code"].clone();
        let mut line = format!("sandbox run finished, exit {}, {}", if code.is_null() { "?".to_string() } else { code.to_string() }, took(started.elapsed().as_secs_f64()));
        if code.is_null() && crate::store::pyjson::truthy(&result["error"]) {
            line += &format!(" ({})", crate::store::pyjson::pystr(&result["error"]));
        }
        if let Some(session) = MANAGER.get(&sid) {
            session.note(&line);
        }
        let _ = blocking(move || paths::record(&sandbox, "run_done", json!({"command": cmd, "exit_code": code}))).await;
        let kept = live_output(&sid);
        MANAGER.kill(&api, &sid, true);
        let mut body = background_notice(&cmd_for_notice, &sid, &line, &kept);
        let login = policy::login_hint(&format!("{kept}\n{}", crate::store::pyjson::pystr(&result["error"])));
        if !login.is_empty() {
            add_hint(&mut result, login);
            body.push_str(&format!("\nHint: {login}"));
        }
        if let Some(hint) = local_servers::hint(&conv, &format!("{kept}\n{}", crate::store::pyjson::pystr(&result["error"]))) {
            add_hint(&mut result, hint);
            body.push_str(&format!("\nHint: {hint}"));
        }
        for hint in work_hints(&conv).await {
            add_hint(&mut result, &hint);
            body.push_str(&format!("\nHint: {hint}"));
        }
        // The run and its terminal have ended: the letter goes back.
        drop(letter);
        keep_result(&sid, kept, result);
        wake_chat(&api, &conv, &sid, &body).await;
    });
    json!({"ok": true, "session_id": session, "running": true, "shell": ran, "read_with": format!("sandbox_output(session_id=\"{session}\")")})
}

/// What [`when_room`] starts once there is room.
pub(super) type Start = Box<dyn FnOnce() -> Started + Send>;
pub(super) type Started = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send>>;

/// Start `what` now, or, while the memory budget is nearly used up, answer at once that it
/// waits ([`waiting`]): it then starts by itself and its chat is told. Only an agent's
/// `sandbox_launch` and background `sandbox_run` come here. `key`: `<chat>/<name>`.
pub(super) async fn when_room(api: &Arc<Api>, conv_id: &str, key: String, what: String, start: Start) -> Result<Value, String> {
    let Some(place) = blocking(move || waiting::enter(&key)).await? else { return start().await };
    let id = place.id;
    let answer = json!({"ok": true, "waiting": true, "session_id": id, "note": format!("{} You get a message when it does; sandbox_stop(session_id=\"{id}\") takes it out of the line.", place.said), "read_with": format!("sandbox_output(session_id=\"{id}\")")});
    if !place.new {
        return Ok(answer);
    }
    let full = background_full(conv_id);
    if !full.is_empty() {
        waiting::leave(&id);
        return Ok(fail(full));
    }
    let began = Instant::now();
    locked(&BACKGROUND).push((id.clone(), Background { conv_id: conv_id.into(), started: began, result: None, output_full: String::new(), container: None }));
    let (api, conv) = (Arc::clone(api), conv_id.to_string());
    tokio::spawn(async move {
        let started = loop {
            tokio::time::sleep(waiting::LOOK).await;
            let mine = id.clone();
            match blocking(move || waiting::turn(&mine)).await {
                Ok(waiting::Turn::Wait) => {}
                Ok(waiting::Turn::Go) => break start().await.unwrap_or_else(fail),
                Ok(waiting::Turn::GaveUp(why)) => break fail(why),
                // Stopped: `stop_wait` wrote its end.
                Ok(waiting::Turn::Gone) => return,
                Err(error) => {
                    waiting::leave(&id);
                    break fail(error);
                }
            }
        };
        let said = after_waiting(&what, &took(began.elapsed().as_secs_f64()), &started);
        let mut result = json!({"ok": started["ok"], "output_tail": said, "started": started});
        if crate::store::pyjson::truthy(&started["error"]) {
            result["error"] = started["error"].clone();
        }
        keep_result(&id, String::new(), result);
        wake_chat(&api, &conv, &id, &format!("[Background] {said}")).await;
    });
    Ok(answer)
}

/// What a chat hears when its waiting start began, or never did.
pub(super) fn after_waiting(what: &str, waited: &str, started: &Value) -> String {
    let what: String = what.chars().take(200).collect();
    if started["ok"] != true {
        return format!("`{what}` waited {waited} and did not start: {}", crate::store::pyjson::pystr(&started["error"]));
    }
    match (started["pid"].as_i64(), started["session_id"].as_str()) {
        (Some(pid), _) => format!("`{what}` started after waiting {waited}: pid {pid}, ports {}. sandbox_look(pid={pid}) shows it.", started["ports"]),
        (None, Some(session)) => format!("`{what}` started after waiting {waited}. Read it with sandbox_output(session_id=\"{session}\"); you get a message when it ends."),
        _ => format!("`{what}` started after waiting {waited}."),
    }
}

/// Take a waiting start out of the line; false when `id` doesn't wait.
pub(super) fn stop_wait(id: &str) -> bool {
    let gone = waiting::leave(id);
    if gone {
        keep_result(id, String::new(), fail("It was stopped while it waited for memory: it never started."));
    }
    gone
}

/// Every waiting start of `only` (None: of every chat) out of the line; which.
pub(super) fn stop_waits(only: Option<&str>) -> Vec<String> {
    let ids: Vec<String> = locked(&BACKGROUND).iter().filter(|(_, run)| run.result.is_none() && only.is_none_or(|conv| run.conv_id == conv)).map(|(id, _)| id.clone()).collect();
    ids.into_iter().filter(|id| stop_wait(id)).collect()
}

/// A background run's end, kept for `sandbox_output`.
pub(super) fn keep_result(id: &str, kept: String, result: Value) {
    let mut runs = locked(&BACKGROUND);
    if let Some((_, run)) = runs.iter_mut().find(|(run_id, _)| run_id == id) {
        run.output_full = kept;
        run.result = Some(result);
    }
}

/// Wake the chat: an agent that ended its turn on a background run (as told) slept until the
/// person typed (Dec 13 2026). The same notice ducky_terminal_run's background jobs send.
pub(super) async fn wake_chat(api: &Arc<Api>, conv: &str, id: &str, body: &str) {
    if !conv.is_empty() {
        if let Ok(mail) = crate::agent::teams::broker::shared(api).await {
            let _ = mail.notice(&format!("terminal:{id}"), conv, body, crate::terminals::session::now()).await;
        }
    }
}

/// `images` and `images_why` on an open or status answer. Reads state only: never wakes the VM.
pub(super) fn with_images(conv_id: &str, mut out: Value) -> Value {
    containers::add_images(&mut out, vm::production_for(conv_id).as_deref());
    // What this version leaves out, each with its one sentence: said, never a failure.
    out["not_in_this_version"] = vm::ALL_LATER.into_iter().filter_map(vm::not_in_this_version).collect();
    out
}

/// `sandbox_run` with `image` (S7.1): the same refusal as a host command, then the image runner
/// on a blocking thread. `background` keeps it in `BACKGROUND`, read with `sandbox_output`.
pub(super) async fn image_run(api: &Arc<Api>, conv_id: &str, args: &Fields) -> Result<Value, String> {
    let command = text(args, "command");
    let why = policy::refusal(&command);
    if !why.is_empty() {
        return Ok(fail(why));
    }
    let room = resource_control::budgets().containers;
    let active = active_container_runs();
    if room.memory_mb > 0 && (active + 1).saturating_mul(containers::DEFAULT_RUN_RESERVE_MB) > room.memory_mb {
        return Ok(fail(format!(
            "Containers budget is full ({} MB limit; {} active container run(s)). Stop a run with sandbox_stop or raise the containers budget in Settings (sandbox_set_budget).",
            room.memory_mb, active
        )));
    }
    let (cid, given) = (conv_id.to_string(), args.clone());
    if !crate::store::pyjson::truthy(args.get("background").unwrap_or(&Value::Null)) {
        return blocking(move || image_run_now(&cid, &given, None)).await?;
    }
    let full = background_full(conv_id);
    if !full.is_empty() {
        return Ok(fail(full));
    }
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = format!("image-{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let container = vm::run_image::next_container_name(&vm::OwnerKey::new(&cid, &cid));
    {
        let mut runs = locked(&BACKGROUND);
        runs.push((id.clone(), Background { conv_id: cid.clone(), started: Instant::now(), result: None, output_full: String::new(), container: Some(container.clone()) }));
        while runs.len() > MAX_BACKGROUND_RUNS {
            let Some(at) = runs.iter().position(|(_, run)| run.result.is_some()) else { break };
            runs.remove(at);
        }
    }
    let (api, sid) = (Arc::clone(api), id.clone());
    let started = Instant::now();
    tokio::spawn(async move {
        let conv = cid.clone();
        let result = blocking(move || image_run_now(&cid, &given, Some(container))).await.and_then(|run| run).unwrap_or_else(fail);
        let code = result["exit_code"].clone();
        let mut line = format!("sandbox run finished, exit {}, {}", if code.is_null() { "?".to_string() } else { code.to_string() }, took(started.elapsed().as_secs_f64()));
        if code.is_null() && crate::store::pyjson::truthy(&result["error"]) {
            line += &format!(" ({})", crate::store::pyjson::pystr(&result["error"]));
        }
        let kept = crate::store::pyjson::pystr(&result["output"]);
        let body = background_notice(&command, &sid, &line, &kept);
        if result["exit_code"].as_i64() == Some(137) && crate::store::pyjson::truthy(&result["error"]) {
            let reason = crate::store::pyjson::pystr(&result["error"]);
            if let Ok(dir) = paths::sandbox_dir(&conv, false) {
                paths::record(&dir, "stopped", json!({"name": sid, "session_id": sid, "exit_code": 137, "reason": reason}));
            }
        }
        // A limit event only for a run the engine reported OOM-killed, never for a stop asked for.
        if result["error"] == vm::run_image::MEMORY_CAP {
            let reason = vm::run_image::MEMORY_CAP;
            events::store().append(
                &conv,
                &conv,
                events::Draft {
                    kind: events::Kind::Limit,
                    service: sid.clone(),
                    action: "stopped".into(),
                    detail: json!({"session_id": sid, "exit_code": 137, "reason": reason}),
                    ..Default::default()
                },
            );
        }
        keep_result(&sid, kept, result);
        wake_chat(&api, &conv, &sid, &body).await;
    });
    Ok(json!({"ok": true, "session_id": id, "running": true, "read_with": format!("sandbox_output(session_id=\"{id}\")")}))
}

/// One image run, blocking: the chat's own work folder, capped by the containers budget.
pub(super) fn image_run_now(conv_id: &str, args: &Fields, container: Option<String>) -> Result<Value, String> {
    let work = paths::sandbox_dir(conv_id, true)?.join("work");
    let room = resource_control::budgets().containers;
    let caps = vm::run_image::Caps { level: vm::caps_for_run(conv_id), memory_mb: room.memory_mb.min(containers::DEFAULT_MEMORY_MB), cpus: f64::from(room.cpus) };
    let out = containers::run_named(conv_id, &work, args, caps, vm::production_for(conv_id).as_deref(), registry::shared(), container);
    // The run pulled its image (and made a container): the Images and rows lists look again.
    inventory::image_ran_by(&text(args, "image"), conv_id);
    Ok(out)
}

/// Stop one background run of `conv_id` by its `session_id` (`image-N` or terminal session).
pub(crate) async fn stop_background(api: &Arc<Api>, conv_id: &str, session_id: &str) -> Value {
    let (found, already_done, container) = {
        let runs = locked(&BACKGROUND);
        match runs.iter().find(|(id, run)| id == session_id && run.conv_id == conv_id) {
            None => (false, false, None),
            Some((_, run)) => (true, run.result.is_some(), run.container.clone()),
        }
    };
    if !found {
        return fail(format!("No background sandbox run {session_id} in this chat."));
    }
    if already_done {
        return json!({"ok": true, "session_id": session_id, "stopped": false, "already_finished": true});
    }
    if stop_wait(session_id) {
        return json!({"ok": true, "session_id": session_id, "stopped": true});
    }
    if let Some(container) = container {
        let owner = vm::OwnerKey::new(conv_id, conv_id);
        let name = container.clone();
        let gone = blocking(move || vm::production_for(&owner.chat).is_some_and(|engine| vm::run_image::stop(engine.as_ref(), &owner, &name))).await.unwrap_or(false);
        if gone {
            ended_by_stop(session_id);
        }
        return json!({"ok": true, "session_id": session_id, "stopped": true, "container": container});
    }
    MANAGER.kill(api, session_id, true);
    json!({"ok": true, "session_id": session_id, "stopped": true})
}

/// Background image runs still holding a share of the containers budget.
pub(super) fn active_container_runs() -> u64 {
    locked(&BACKGROUND).iter().filter(|(_, run)| run.result.is_none() && run.container.is_some()).count() as u64
}

/// A stopped image run whose container is gone has ended: `sandbox_output` says so and its
/// budget share is free now. Its blocking `podman run` may answer much later (S9.9: a job
/// sleeping 120 s held its share past the 60 s a freed start may take); that answer still
/// replaces this one when it comes.
pub(super) fn ended_by_stop(session_id: &str) {
    let mut runs = locked(&BACKGROUND);
    if let Some((_, run)) = runs.iter_mut().find(|(id, run)| id == session_id && run.result.is_none()) {
        run.result = Some(json!({"ok": false, "exit_code": 137, "error": vm::run_image::STOPPED_BY_YOU}));
    }
}

/// Stop every still-running background image run of `conv_id` (`sandbox_stop(pid=0)`, a clear).
pub(crate) async fn stop_all_background_images(conv_id: &str) -> Vec<String> {
    stop_background_images(Some(conv_id)).await
}

/// Stop still-running background image runs: one chat's, or every chat's (`None`: Ducky is
/// quitting). Their containers live in the VM, not under this process: left alone they kept
/// running after the backend ended, and `--remove-sandbox-vm` refused ("Sandbox work is running").
/// What still waits for memory goes with them.
pub(crate) async fn stop_background_images(only: Option<&str>) -> Vec<String> {
    let mut waits = stop_waits(only);
    let targets: Vec<(String, String, String)> = {
        let runs = locked(&BACKGROUND);
        runs.iter()
            .filter(|(_, run)| only.is_none_or(|conv| run.conv_id == conv) && run.result.is_none())
            .filter_map(|(id, run)| run.container.as_ref().map(|c| (id.clone(), run.conv_id.clone(), c.clone())))
            .collect()
    };
    if targets.is_empty() {
        return waits;
    }
    waits.extend(targets.iter().map(|(id, _, _)| id.clone()));
    let gone = blocking(move || {
        let removed = |conv: &str, name: &str| vm::production_for(conv).is_some_and(|engine| vm::run_image::remove(engine.as_ref(), &vm::OwnerKey::new(conv, conv), name));
        targets.into_iter().filter(|(_, conv, name)| removed(conv, name)).map(|(id, _, _)| id).collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    for id in gone {
        ended_by_stop(&id);
    }
    waits
}

/// The note that wakes the chat when its background run ends: what ran, how, its last 20 lines.
pub(super) fn background_notice(command: &str, session_id: &str, ended: &str, output: &str) -> String {
    let cmd: String = command.chars().take(200).collect();
    let mut body = format!("[Background] sandbox run `{cmd}` ended: {ended}. Read it with sandbox_output(session_id=\"{session_id}\"), then go on with the work it was for.");
    let lines: Vec<&str> = output.trim().lines().collect();
    let last = &lines[lines.len().saturating_sub(20)..];
    if !last.is_empty() {
        body.push_str("\nLast output:\n");
        body.push_str(&last.join("\n"));
    }
    body
}

/// A background run's output from `offset` on, and whether it still runs (this chat's own only).
pub(super) fn output(conv_id: &str, session_id: &str, offset: i64) -> Value {
    let (result, kept, seconds) = {
        let runs = locked(&BACKGROUND);
        let Some((_, run)) = runs.iter().find(|(id, run)| id == session_id && run.conv_id == conv_id) else {
            return fail(format!("No background sandbox run {session_id} in this chat."));
        };
        (run.result.clone(), run.output_full.clone(), (run.started.elapsed().as_secs_f64() * 10.0).round() / 10.0)
    };
    let waits = if result.is_none() { waiting::says(session_id) } else { None };
    let mut text = live_output(session_id);
    if text.is_empty() {
        text = waits.clone().unwrap_or(kept);
    }
    if text.is_empty() {
        if let Some(result) = &result {
            text = result["output_tail"].as_str().unwrap_or_default().to_string();
        }
    }
    let chars: Vec<char> = text.chars().collect();
    let mut start = usize::try_from(offset.max(0)).unwrap_or(0);
    if start > chars.len() {
        start = 0; // the kept output was cut at its front meanwhile
    }
    let end = (start + OUTPUT_PAGE).min(chars.len());
    let mut out = json!({
        "ok": true, "session_id": session_id, "running": result.is_none(), "output": chars[start..end].iter().collect::<String>(),
        "next_offset": end, "more": end < chars.len(), "seconds": seconds,
    });
    if waits.is_some() {
        out["waiting"] = json!(true);
    }
    if let Some(result) = result {
        // A start that waited for memory: what it answered when it began.
        if let Some(started) = result.get("started") {
            out["started"] = started.clone();
        }
        out["exit_code"] = result["exit_code"].clone();
        out["succeeded"] = json!(crate::store::pyjson::truthy(&result["ok"]));
        if crate::store::pyjson::truthy(&result["error"]) {
            out["error"] = json!(crate::store::pyjson::pystr(&result["error"]));
        }
    }
    out
}

/// [`output`] once `wait_for` came ([`crate::terminals::wait`]), or when the time is up: no shell
/// is open meanwhile. A file is one of this chat's sandbox (relative: from `work`), a port or a
/// pid one of its programs.
pub(super) async fn output_when(conv_id: &str, session_id: &str, offset: i64, wait_for: &str, timeout_s: f64) -> Value {
    use crate::terminals::wait::{self, For, Look};
    if wait_for.trim().is_empty() {
        return output(conv_id, session_id, offset);
    }
    let what = match wait::parse(wait_for) {
        Ok(what) => what,
        Err(why) => return fail(why),
    };
    let known = if session_id.is_empty() { json!({"ok": true}) } else { output(conv_id, session_id, 0) };
    if known["ok"] != true {
        return known;
    }
    if session_id.is_empty() && matches!(what, For::End | For::Line(_)) {
        return fail("end and line: need the session_id of the run they wait on.");
    }
    let waited = match what {
        For::File(ref path) | For::Changed(ref path) => {
            let (cid, path) = (conv_id.to_string(), PathBuf::from(path));
            let found = blocking(move || {
                let path = paths::sandbox_dir(&cid, false)?.join("work").join(path);
                Ok::<_, String>(paths::is_sandbox_path(&path, &cid).then_some(path))
            });
            match found.await.and_then(|found| found) {
                Ok(Some(path)) => wait::for_file(conv_id, timeout_s, &path, matches!(what, For::Changed(_))).await,
                Ok(None) => return fail("A file to wait for must be in this chat's sandbox: give its path from the work folder."),
                Err(error) => return fail(error),
            }
        }
        For::Port(port) => {
            // Every 3 s: each look reads the process table.
            wait::until(conv_id, timeout_s, wait::EVERY * 3, || async { if served_ports(conv_id).await.contains(&i64::from(port)) { Look::Met } else { Look::NotYet } }).await
        }
        For::Pid(pid) => {
            wait::until(conv_id, timeout_s, wait::EVERY, || async { if programs::of(conv_id).iter().any(|prog| prog.pid == pid && prog.alive()) { Look::NotYet } else { Look::Met } }).await
        }
        For::End => wait::until(conv_id, timeout_s, wait::EVERY, || async { if run_ended(conv_id, session_id) { Look::Met } else { Look::NotYet } }).await,
        For::Line(line) => {
            let line = &line;
            let look = || async move {
                // Asked first: what it printed last is in the text read after it.
                let ended = run_ended(conv_id, session_id);
                match wait::has_line(&whole_output(session_id), line) {
                    true => Look::Met,
                    false if ended => Look::Never("The run ended without that line."),
                    false => Look::NotYet,
                }
            };
            wait::until(conv_id, timeout_s, wait::EVERY, look).await
        }
    };
    let mut out = if session_id.is_empty() { json!({"ok": true}) } else { output(conv_id, session_id, offset) };
    waited.add_to(&mut out);
    out
}

/// The background run has ended (or is no longer known).
pub(super) fn run_ended(conv_id: &str, session_id: &str) -> bool {
    locked(&BACKGROUND).iter().find(|(id, run)| id == session_id && run.conv_id == conv_id).is_none_or(|(_, run)| run.result.is_some())
}

/// All a background run printed so far, or in the end.
pub(super) fn whole_output(session_id: &str) -> String {
    let live = live_output(session_id);
    if !live.is_empty() {
        return live;
    }
    let runs = locked(&BACKGROUND);
    let Some((_, run)) = runs.iter().find(|(id, _)| id == session_id) else { return String::new() };
    if run.output_full.is_empty() { run.result.as_ref().and_then(|result| result["output_tail"].as_str()).unwrap_or_default().to_string() } else { run.output_full.clone() }
}

/// `%NAME%` in an argument becomes that variable's value: no shell starts the program.
pub(super) fn fill(arg: &str, values: &Map<String, Value>) -> String {
    values.iter().fold(arg.to_string(), |arg, (key, value)| arg.replace(&format!("%{key}%"), &value.as_str().map_or_else(|| value.to_string(), str::to_string)))
}
