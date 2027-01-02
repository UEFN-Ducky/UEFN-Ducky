use super::*;

#[test]
fn a_traced_run_puts_the_walls_environment_last() {
    let body = body_of("async fn traced_run(");
    let agent = body.find("walled.envs(env.iter()").expect("the agent's environment");
    let walls = body.find("walled.envs(walls_env.iter()").expect("the walls' environment");
    assert!(agent < walls, "{body}");
}

#[test]
fn a_chats_ninth_running_background_run_waits() {
    let conv = "chat-background-cap";
    let run = |done: bool| Background { conv_id: conv.into(), started: Instant::now(), result: done.then(|| json!({"ok": true})), output_full: String::new(), container: None };
    {
        let mut runs = locked(&BACKGROUND);
        for n in 0..MAX_RUNNING_PER_CHAT {
            runs.push((format!("cap-{n}"), run(false)));
        }
        runs.push(("cap-done".into(), run(true)));
    }
    assert!(background_full(conv).contains("already has 8 background sandbox runs"), "a finished run takes no slot");
    assert!(!background_full("another-chat").contains("This chat"), "another chat has its own slots");
    if let Some((_, first)) = locked(&BACKGROUND).iter_mut().find(|(id, _)| id == "cap-0") {
        first.result = Some(json!({"ok": true}));
    }
    assert!(!background_full(conv).contains("This chat"), "one that finished frees its slot");
    locked(&BACKGROUND).retain(|(id, _)| !id.starts_with("cap-"));
}

#[tokio::test]
async fn a_wait_on_a_run_needs_no_shell() {
    let conv = format!("chat-wait-{}", crate::api::uuid4());
    let id = format!("{conv}-run");
    locked(&BACKGROUND).push((id.clone(), Background { conv_id: conv.clone(), started: Instant::now(), result: None, output_full: "Server ready on 5173\n".into(), container: None }));
    let ready = output_when(&conv, &id, 0, "line:ready on", 5.0).await;
    assert_eq!((&ready["met"], &ready["running"]), (&json!(true), &json!(true)), "{ready}");
    let late = output_when(&conv, &id, 0, "end", 1.0).await;
    assert_eq!((&late["ok"], &late["met"]), (&json!(true), &json!(false)), "{late}");
    let end = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        keep_result(&id, "Server ready on 5173\nbye\n".into(), json!({"ok": true, "exit_code": 4}));
    };
    let (ended, ()) = tokio::join!(output_when(&conv, &id, 0, "end", 20.0), end);
    assert_eq!((&ended["met"], &ended["exit_code"]), (&json!(true), &json!(4)), "{ended}");
    let never = output_when(&conv, &id, 0, "line:no such line", 20.0).await;
    assert_eq!((&never["met"], &never["why"]), (&json!(false), &json!("The run ended without that line.")));
    // Another chat's run, a file outside the sandbox and an unknown word are refused at once.
    assert_eq!(output_when("chat-other", &id, 0, "end", 20.0).await["ok"], false);
    assert_eq!(output_when(&conv, "", 0, "end", 20.0).await["ok"], false);
    assert_eq!(output_when(&conv, "", 0, "file:../../../../secret.txt", 20.0).await["ok"], false);
    assert_eq!(output_when(&conv, "", 0, "soon", 20.0).await["ok"], false);
    locked(&BACKGROUND).retain(|(run, _)| *run != id);
}

#[test]
fn a_simple_command_starts_without_powershell_inside_windows_walls_only() {
    let run = body_of("async fn run_command(");
    assert!(run.contains("if native_windows { without_shell(command, &work, &changed).await } else { None }"), "{run}");
    let direct = run.find("without_shell(").unwrap();
    assert!(run.find("policy::refusal(command)").unwrap() < direct && run.find("hold_letter(").unwrap() < direct, "refused and leased first");
    // It opens a terminal like a shell's, so it is listed, watched, capped and closed like one.
    let spawn = include_str!("../../terminals/manager.rs");
    let body = &spawn[spawn.find("pub async fn spawn_program(").unwrap()..];
    let body = &body[..body.find("\n    }\n").unwrap()];
    assert!(body.find("guard_refusal(").unwrap() < body.find("walled_launch(").unwrap() && body.find("walled_launch(").unwrap() < body.find("Session::spawn_own(").unwrap(), "{body}");
}

#[test]
fn a_start_that_waited_says_what_it_became() {
    let app = after_waiting("Garage", "4 m 10 s", &json!({"ok": true, "pid": 77, "ports": {"PORT": 5123}}));
    assert_eq!(app, "`Garage` started after waiting 4 m 10 s: pid 77, ports {\"PORT\":5123}. sandbox_look(pid=77) shows it.");
    let run = after_waiting("npm test", "8 s", &json!({"ok": true, "session_id": "ab12"}));
    assert!(run.contains("sandbox_output(session_id=\"ab12\")"), "{run}");
    let never = after_waiting("Garage", "30 m 0 s", &fail("It waited 30 minutes for memory and never started."));
    assert_eq!(never, "`Garage` waited 30 m 0 s and did not start: It waited 30 minutes for memory and never started.");
}

#[test]
fn what_a_waiting_start_became_is_read_like_a_run() {
    let (conv, id) = ("chat-waited", "wait-test-1");
    locked(&BACKGROUND).push((id.into(), Background { conv_id: conv.into(), started: Instant::now(), result: None, output_full: String::new(), container: None }));
    assert_eq!(output(conv, id, 0)["running"], true);
    keep_result(id, String::new(), json!({"ok": true, "output_tail": "it started", "started": {"ok": true, "pid": 9}}));
    let out = output(conv, id, 0);
    assert_eq!((&out["running"], &out["started"]["pid"], &out["output"]), (&json!(false), &json!(9), &json!("it started")));
    assert!(!stop_wait(id), "not in the line: nothing to take out");
    locked(&BACKGROUND).retain(|(run, _)| run != id);
    // A clear and a stop of everything take the waiting ones along.
    assert!(body_of("async fn clear(").contains("stop_waits(Some(conv_id))"));
    assert!(body_of("async fn stop_background_images(").contains("stop_waits(only)"));
}

#[test]
fn launch_files_stay_out_of_what_ducky_trusts() {
    let sbx = std::env::temp_dir().join("ducky-launch-files").join("chat-1");
    for ok in ["work/app/.env", "downloads/x.txt", "home/.config/a", "appdata/Local/a", "temp/x"] {
        assert!(launch_file_allowed(&sbx, &sbx.join(ok)), "{ok}");
    }
    for bad in ["manifest.json", "worktrees.json", ".last_used", "logs/1.log.pid", "work", "work/../manifest.json", "appdata/x"] {
        assert!(!launch_file_allowed(&sbx, &sbx.join(bad)), "{bad}");
    }
}

#[test]
fn the_tabs_stop_serves_a_lone_container_row() {
    let row = |kind: &str, detail: Value| inventory::Row { id: "c1".into(), kind: kind.into(), name: "ducky-a-uiweb-1".into(), owner_chat: "a".into(), state: "running".into(), detail: detail.to_string() };
    // What `rows::parse_ps` makes of the tab's own `sandbox_container_create`.
    assert!(stoppable_here(&row("service", json!({"project": "", "pod": "", "cluster": "", "box": false, "infra": false}))));
    assert!(stoppable_here(&row("container", json!({}))));
    for part in [json!({"project": "shop"}), json!({"pod": "blog"}), json!({"cluster": "dev"}), json!({"box": true}), json!({"infra": true})] {
        assert!(!stoppable_here(&row("service", part.clone())), "{part}");
    }
    assert!(!stoppable_here(&row("cluster", json!({}))));
    // An image run's row: stopped and removed, never restarted (one-shot by design).
    let fake = vm::FakeEngine::ready();
    let stopped = stop_image_run(Some(&fake), "chat-a", "ducky-chat-a-run-3", false);
    assert_eq!((&stopped["ok"], &stopped["removed"], &stopped["note"]), (&json!(true), &json!(true), &json!(IMAGE_RUN_ONE_SHOT)), "{stopped}");
    assert!(fake.executions() >= 1, "removed through run_image::stop");
    assert_eq!(stop_image_run(Some(&fake), "chat-a", "ducky-chat-a-run-3", true)["code"], "unsupported");
    assert_eq!(stop_image_run(None, "chat-a", "ducky-chat-a-run-3", false)["code"], "disconnected");
    assert!(vm::run_image::is_run_name("ducky-chat-a-run-3"));
    for not_run in ["ducky-chat-a-web", "ducky-chat-a-run-", "ducky-chat-a-run-x1", "web-run-3"] {
        assert!(!vm::run_image::is_run_name(not_run), "{not_run}");
    }
    assert!(body_of("fn stop_container_row(").contains("stop_image_run(ctx.engine, &owner_chat, &name, restart)"));
    // A stack's container: its project and service, for that service's own compose job.
    assert_eq!(stack_service(&row("service", json!({"project": "ducky-a-shop", "service": "web"}))), Some(("ducky-a-shop".into(), "web".into())));
    for not_stack in [row("service", json!({"project": "", "service": "web"})), row("service", json!({"project": "shop", "service": "web", "pod": "blog"})), row("container", json!({"project": "shop", "service": "web"}))] {
        assert_eq!(stack_service(&not_stack), None, "{}", not_stack.detail);
    }
    let body = SOURCE;
    let at = body.find("if !stoppable_here(&row)").expect("the stop arm asks stoppable_here");
    assert!(body[at..].find("stop_container_row(&row, restart)").is_some_and(|i| i < 900), "the stop arm stops the saved container");
}

#[test]
fn a_look_at_an_ended_program_says_how_it_ended() {
    let events = vec![
        json!({"kind": "launch", "pid": 7}),
        json!({"kind": "exited", "pid": 7, "name": "c11", "exit_code": 1, "said": "old run"}),
        json!({"kind": "exited", "pid": 8, "name": "other", "exit_code": 0}),
        json!({"kind": "exited", "pid": 7, "name": "c11", "exit_code": 3_221_225_480_i64, "said": "sandbox walls: the walled program ended"}),
    ];
    let why = ended_note(&events, 7).expect("pid 7 has an exited record");
    assert!(why.starts_with("c11 exited 0xC0000008"), "{why}");
    assert!(why.contains("the walled program ended"), "{why}");
    assert_eq!(ended_note(&events, 8).as_deref(), Some("other exited 0 and wrote nothing"));
    assert_eq!(ended_note(&events, 9), None, "no record: the old answer stays");
    let unnamed = ended_note(&[json!({"kind": "exited", "pid": 5, "exit_code": null})], 5).unwrap();
    assert_eq!(unnamed, "It ended with no exit code and wrote nothing");
}

#[test]
fn a_panel_relaunch_starts_the_app_as_the_agent_launch_does() {
    // One start for both: the panel's relaunch replays the record through `launch`, which
    // starts through `programs::start` with no console window (CREATE_NO_WINDOW).
    assert!(body_of("async fn relaunch(").contains("launch(conv_id, &program, args,"));
    assert!(body_of("async fn launch(").contains("programs::start("));
    let programs = include_str!("../programs.rs");
    let start = &programs[programs.find("fn start_with(").unwrap()..];
    let spawn = start.find("command.spawn()").unwrap();
    assert!(start[..spawn].contains("command.creation_flags(0x0800_0000"), "no console window for any app");
    // Piped output: the walls helper starts the app windowless too (its pipe mode).
    let command_for = &programs[programs.find("fn command_for(").unwrap()..];
    assert!(command_for[..command_for.find("\n}\n").unwrap()].contains(".stdout(Stdio::piped()).stderr(Stdio::piped())"));
    // And the image runs it pulled show up: the run tells the listings.
    assert!(body_of("fn image_run_now(").contains("inventory::image_ran_by(&text(args, \"image\"), conv_id)"));
}

#[test]
fn every_level_puts_walls_on_the_status_answer() {
    use walls::level::Level;
    let on = |level: &Level| with_walls(json!({"ok": true}), level);
    let native = on(&Level::Native("processcontainer"));
    assert_eq!((&native["walls"], &native["walls_backend"]), (&json!("native"), &json!("processcontainer")));
    assert_eq!(on(&Level::Vm)["walls"], "vm");
    assert_eq!(on(&Level::Off)["walls"], "off");
    let none = on(&Level::Missing("Turn on WSL".into()));
    assert_eq!((&none["walls"], &none["walls_why"]), (&json!(false), &json!("Turn on WSL")));
    // The Windows native badge is the one with the 'Allow local servers' switch.
    assert_eq!(walls_tag(&Level::Native("processcontainer")), "native");
    assert_eq!(walls_tag(&Level::Missing(String::new())), "none");
    // Both answers the badge reads carry it; status never starts the box for it.
    for head in ["async fn open_sandbox(", "async fn status("] {
        let src = SOURCE;
        let body = &src[src.find(head).unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("with_walls("), "{head} sets walls");
    }
}

#[test]
fn a_bash_command_inside_windows_walls_is_refused_never_run_in_powershell() {
    let fell_back = json!({"ok": true, "session_id": "s1", "shell": "powershell"});
    for asked in ["bash", "", "sh"] {
        let refusal = wrong_shell(asked, &fell_back, true).unwrap_or_else(|| panic!("{asked:?} ran in PowerShell"));
        assert!(refusal.starts_with(NO_WALLED_SH), "{refusal}");
        for part in ["Nothing was run", "shell=\"powershell\""] {
            assert!(refusal.contains(part), "{part}: {refusal}");
        }
        assert!(!refusal.contains("download"), "nothing is downloaded: {refusal}");
    }
    assert!(wrong_shell("bash", &json!({"shell": "powershell", "reused": true}), true).is_some());
    // Asked for in PowerShell, or no native Windows walls: runs as before.
    assert_eq!(wrong_shell("powershell", &fell_back, true), None);
    assert_eq!(wrong_shell("bash", &json!({"shell": "sh"}), true), None);
    assert_eq!(wrong_shell("bash", &json!({"shell": "bash"}), true), None);
    assert_eq!(wrong_shell("bash", &fell_back, false), None);
    // Asked before any terminal or traced start, so background and traced runs are covered too.
    let run = body_of("async fn run_command(");
    let asked = run.find("no_sh(shell, native_windows").expect("the early refusal");
    assert!(asked < run.find("traced_run(").unwrap() && asked < run.find("start_background(").unwrap() && asked < run.find("MANAGER.spawn(").unwrap(), "{run}");
    // Refused before the command is typed into the terminal, on both paths; the terminal closes.
    for body in [body_of("async fn run_command("), body_of("async fn start_background(")] {
        let (refuse, run) = (body.find("wrong_shell(").expect("the refusal"), body.find("run_agent_command(").expect("the run"));
        assert!(refuse < run && body[refuse..run].contains("MANAGER.kill("), "{body}");
    }
}

#[test]
fn a_run_without_a_shell_name_is_powershell_only_inside_windows_walls() {
    for none in ["", "  "] {
        assert_eq!(run_shell(none, true), "powershell");
        assert_eq!(run_shell(none, false), "bash");
    }
    // Asked for by name: that one, and bash there keeps its refusal.
    for (named, native) in [("bash", true), ("bash", false), ("powershell", true), ("zsh", false)] {
        assert_eq!(run_shell(named, native), named);
    }
    assert!(no_sh(run_shell("bash", true), true).is_some() && no_sh(run_shell("", true), true).is_none());
    let run = body_of("async fn run_command(");
    assert!(run.find("run_shell(shell, native_windows)").unwrap() < run.find("no_sh(shell, native_windows").unwrap(), "{run}");
}

#[test]
fn two_bash_runs_inside_windows_walls_answer_the_same_refusal_and_start_nothing() {
    let first = no_sh("bash", true).expect("refused");
    let second = no_sh("", true).expect("refused again");
    assert_eq!(first, second, "the same words on every try");
    assert!(first.starts_with(NO_WALLED_SH) && first.contains("Nothing was run"), "{first}");
    // In PowerShell, or outside Windows' native walls: no refusal.
    assert_eq!(no_sh("powershell", true), None);
    assert_eq!(no_sh("bash", false), None);
    // Ducky downloads no shell for it: the run path never sets one up.
    let run = body_of("async fn run_command(");
    assert!(!run.contains("walled_sh") && !body_of("async fn traced_run(").contains("walled_sh"), "{run}");
}

#[test]
fn a_launch_that_exits_at_once_says_its_code_and_last_words() {
    let why = exited_at_once("leak-relay", Some(-1_073_741_502), "sandbox walls: backend_error: C:\\Users\\kim\\app failed\n");
    assert_eq!(why, "It exited right away (leak-relay exited 0xC0000142; it wrote: sandbox walls: backend_error: ~\\app failed). Its output is above.");
    assert_eq!(exited_at_once("web", Some(3), ""), "It exited right away (web exited 3 and wrote nothing). Its output is above.");
    assert!(body_of("async fn launch(").contains("exited_at_once(&prog.name, code"), "the launch answer uses it");
    // A terminal run whose command the watchdog stopped says why, under the terminal row's name.
    assert!(body_of("async fn run_command(").contains("add_watchdog_reason(conv_id, &session, &mut out)"));
    assert!(include_str!("../resource_control.rs").contains(r#"name: format!("{chat}/terminal-{session}")"#), "terminal rows are named <chat>/terminal-<session>");
    // A program the watchdog stopped in its first second: the answer gives Ducky's reason,
    // read under the row name the watchdog watches apps by.
    assert!(body_of("async fn launch(").contains(r#"watchdog::reason(&format!("{conv_id}/{}", prog.name))"#));
    assert!(include_str!("../watchdog.rs").contains(r#"name: format!("{}/{}", p.conv_id, p.name)"#), "app rows are named <chat>/<name>");
}

#[test]
fn a_run_names_the_shell_that_ran_it() {
    assert_eq!(ran_shell(&json!({"shell": "powershell"})), "powershell");
    assert_eq!(ran_shell(&json!({"shell": "bash"})), "bash");
    assert_eq!(ran_shell(&json!({"shell": "zsh"})), "zsh");
    let run = body_of("async fn run_command(");
    assert!(run.contains("out.insert(\"shell\".into(), json!(ran))"), "{run}");
    assert!(body_of("async fn start_background(").contains("\"shell\": ran"));
    assert!(body_of("async fn traced_run(").contains("answer[\"shell\"]"));
}

#[test]
fn a_trace_answers_denied_or_says_it_cannot_tell() {
    // Where the walls can't tell: the not-available line, through the denials code.
    let run = body_of("async fn run_command(");
    let cannot = run.find("walls::denials::add_to_answer(fields, None)").expect("the not-available answer");
    assert!(run[..cannot].contains("if let (true, Value::Object(fields)) = (trace, &mut out)"), "only when trace was asked: {run}");
    let mut answer = Map::new();
    walls::denials::add_to_answer(&mut answer, None);
    assert_eq!(answer["denied_note"], walls::denials::NOT_AVAILABLE);
    // Windows' native walls: its own traced start, before any terminal opens; never in the background.
    let traced = run.find("traced_run(").expect("the traced run");
    assert!(run[..traced].contains("if trace && native_windows") && traced < run.find("MANAGER.spawn(").unwrap(), "{run}");
    assert!(run[..traced].contains("fail(TRACE_WAITS)"));
    let body = body_of("async fn traced_run(");
    assert!(body.contains("trace: true") && body.contains("rules::DENIALS_ENV") && body.contains("walls::denials::add_to_answer(fields, Some(&found))"), "{body}");
    assert!(body.contains("NO_REPORT"), "no report is said, never an empty list alone");
    // A time-out says the trace may be what ran out of time, and stays a time-out.
    assert!(body.contains("Err(_) => traced_timeout()"), "{body}");
    let late = traced_timeout();
    assert_eq!(late["error"], "command timed out");
    assert!(late["hint"].as_str().unwrap().contains("reading of its trace") && late["hint"].as_str().unwrap().contains("timeout_s"), "{late}");
    // The report MXC stamped with its run id is the one read; other runs' reports are not.
    let dir = std::env::temp_dir().join(format!("ducky-trace-{}-{}", std::process::id(), paths::now() as u64));
    let logs = dir.join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let report = walls::denials::report_in(&dir, 1234);
    assert_eq!(stamped_report(&report), None);
    std::fs::write(logs.join("denials-9999.abc.json"), r#"{"denials": ["C:\\other"]}"#).unwrap();
    std::fs::write(logs.join("denials-1234.txt"), "x").unwrap();
    std::fs::write(logs.join("denials-12345.run-1.json"), "{}").unwrap();
    std::fs::write(logs.join("denials-1234.run-7.verbose.json"), "{}").unwrap();
    assert_eq!(stamped_report(&report), None, "another run's report");
    let stamped = logs.join("denials-1234.run-7.json");
    std::fs::write(&stamped, r#"{"denials": ["C:\\Users\\p\\secret.txt"]}"#).unwrap();
    assert_eq!(stamped_report(&report), Some(stamped.clone()));
    let mut answer = Map::new();
    walls::denials::add_to_answer(&mut answer, Some(&stamped));
    assert_eq!(answer["denied"], json!([r"C:\Users\p\secret.txt"]));
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(tail_of("abcdef", 3), "def");
    assert_eq!(tail_of("ab", 3), "ab");
}

#[test]
fn a_background_run_notice_names_the_run_and_its_last_lines() {
    let out = (1..=30).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
    let body = background_notice("npm ci", "s1", "sandbox run finished, exit ?, 21 s (shell ended)", &out);
    assert!(body.starts_with("[Background] sandbox run `npm ci` ended: sandbox run finished, exit ?"), "{body}");
    assert!(body.contains("sandbox_output(session_id=\"s1\")"), "{body}");
    assert!(body.contains("line 11") && body.contains("line 30") && !body.contains("line 10\n"), "{body}");
}

#[test]
fn attachment_links_are_signed() {
    let url = attachment_url_with(4199, "c1", r"C:\box\shot.png", Some("s3cret"));
    let sig = crate::sources::known::media_signature("s3cret", "chat-attachments/c1/shot.png");
    assert_eq!(sig.len(), 32);
    assert_eq!(url, format!("http://127.0.0.1:4199/chat-attachments/~{sig}/c1/shot.png"));
    assert_eq!(url.trim_start_matches("http://127.0.0.1:4199"), crate::sources::known::signed_path_with(Some("s3cret"), "chat-attachments", "c1/shot.png", "c1/shot.png"));
    // The link names only the file, whichever OS wrote the path and whichever runs this.
    for picture in ["/home/p/box/shot.png", "shot.png", r"C:\box/mixed\shot.png", "/home/p/box/shot.png/"] {
        assert_eq!(attachment_url_with(4199, "c1", picture, Some("s3cret")), url, "{picture}");
    }
    // Never a link that climbs out of the chat's folder.
    for picture in ["..", r"C:\box\..", "/home/p/.", ""] {
        assert_eq!(attachment_url_with(4199, "c1", picture, Some("s3cret")), attachment_url_with(4199, "c1", "", Some("s3cret")), "{picture}");
    }
}

#[test]
fn the_relay_enters_the_namespace_of_the_chats_process_that_listens() {
    let listening = BTreeMap::from([(10, vec![3000]), (11, vec![5173, 8080]), (99, vec![5173])]);
    assert_eq!(listener_in(&[10, 11], &listening, 5173), Some(11));
    assert_eq!(listener_in(&[10, 11], &listening, 4000), None, "no process of the chat listens");
    assert_eq!(listener_in(&[10], &listening, 5173), None, "another chat's process is never used");
}

#[test]
fn the_rules_and_the_relay_get_the_same_flag() {
    for open in [false, true] {
        let (rules, relay_walls) = native_walls_for(open);
        assert_eq!(rules, open);
        assert_eq!(relay_walls, relay::Walls::Native { loopback_open: rules });
    }
    // Allowed: the relay reaches the port directly; not allowed on Windows: refused with the fix.
    assert_eq!(relay::way(native_walls_for(true).1, true), Ok(relay::Way::Direct));
    assert_eq!(relay::way(native_walls_for(false).1, true), Err(relay::NO_NATIVE_RELAY.to_string()));
}

#[test]
fn status_shows_the_allow_and_the_weaker_walls_reason() {
    let open = with_local_servers(json!({"ok": true}), true);
    assert_eq!((&open["local_servers"], &open["walls_why"]), (&json!(true), &json!(local_servers::WHY_OPEN)));
    let shut = with_local_servers(json!({"ok": true}), false);
    assert_eq!(shut["local_servers"], false);
    assert!(shut.get("walls_why").is_none());
}

// ponytail: uses the real `sandbox-local-servers.json` (app_data_dir has no test redirect on
// Windows) with a throwaway chat id it removes again; a lost entry only turns an Allow off.
#[tokio::test]
async fn a_cleared_sandbox_forgets_its_allow() {
    let conv = format!("chat-allow-{}", crate::api::uuid4());
    let base = std::env::temp_dir().join(format!("ducky-box-allow-{conv}"));
    let api = Api::new(Arc::new(crate::store::http::Repos::new(base.join("data"))), HashMap::new());
    local_servers::set(&conv, true).unwrap();
    assert!(local_servers::allowed(&conv));
    let _ = clear(&api, &conv).await;
    assert!(!local_servers::allowed(&conv), "clearing the sandbox drops its Allow");
    let _ = std::fs::remove_dir_all(base);
}

// A walled Windows sandbox with loopback closed, as `local_servers::hint` decides it.
fn closed_walls(conv_id: &str, output: &str) -> Option<&'static str> {
    (conv_id == "c-walled" && output.contains("failed to start")).then_some(local_servers::NEEDS_LOCAL_PORTS)
}

fn allowed_sandbox(_: &str, _: &str) -> Option<&'static str> {
    None
}

#[test]
fn a_walled_cargo_failure_in_sandbox_run_gets_the_loopback_hint() {
    let mut answer = json!({"ok": true, "exit_code": 101, "output": "error: failed to download\nCaused by: thread failed to start"});
    loopback_hint_with("c-walled", &mut answer, closed_walls);
    assert_eq!(answer["hint"], local_servers::NEEDS_LOCAL_PORTS);
    assert_eq!(answer["exit_code"], 101, "the answer itself is unchanged");
    // The error field counts too (a run that failed before any output).
    let mut answer = json!({"ok": false, "error": "curl: thread failed to start"});
    loopback_hint_with("c-walled", &mut answer, closed_walls);
    assert_eq!(answer["hint"], local_servers::NEEDS_LOCAL_PORTS);
}

#[test]
fn a_walled_certificate_failure_on_a_mac_gets_the_trust_hint() {
    let failed = || json!({"ok": false, "exit_code": 60, "output": "curl: (60) SSL certificate problem: unable to get local issuer certificate"});
    let mut answer = failed();
    add_trust_hint_on(true, &mut answer);
    assert_eq!(answer["hint"], walls::macos::TRUST_HINT);
    // A terminal run's answer carries its output as `output_tail` (pip's walled failure).
    let mut ran = json!({"ok": false, "exit_code": 1, "output_tail": "Could not fetch URL https://pypi.org/simple/pip/: There was a problem confirming the ssl certificate: ('OSStatus -26276',) - skipping"});
    add_trust_hint_on(true, &mut ran);
    assert_eq!(ran["hint"], walls::macos::TRUST_HINT, "{ran}");
    // Chromium's refused Mach registration names the limit and the way around it.
    let chromium = "[1215/181421.058459:FATAL:base/apple/mach_port_rendezvous_mac.cc:159] Check failed: kr == KERN_SUCCESS. bootstrap_check_in org.chromium.Chromium.MachPortRendezvousServer.56837: Permission denied (1100)";
    let mut browser = json!({"ok": false, "exit_code": 1, "output_tail": chromium});
    add_trust_hint_on(true, &mut browser);
    assert_eq!(browser["hint"], walls::macos::CHROMIUM_HINT, "{browser}");
    let mut browser_elsewhere = json!({"ok": false, "output_tail": chromium});
    add_trust_hint_on(false, &mut browser_elsewhere);
    assert!(browser_elsewhere.get("hint").is_none());
    assert_eq!(answer["exit_code"], 60, "the answer itself is unchanged");
    let mut elsewhere = failed();
    add_trust_hint_on(false, &mut elsewhere);
    assert!(elsewhere.get("hint").is_none(), "Windows and Linux keep their answers");
    let mut fine = json!({"ok": true, "exit_code": 0, "output": "200"});
    add_trust_hint_on(true, &mut fine);
    assert!(fine.get("hint").is_none());
    let run = body_of("async fn run_command(");
    assert_eq!(run.matches("add_trust_hint(&mut out)").count(), 2, "the traced run and the plain one");
}

#[test]
fn a_failed_walled_browser_run_is_told_what_to_use_instead() {
    let hint = walls::windows::BROWSER_HINT;
    // Edge hung: the run timed out, and only what was stopped names it.
    let mut hung = json!({"ok": false, "error": "command timed out", "stopped": "python.exe, msedge.exe", "hint": "It timed out."});
    add_browser_hint(true, "python draw.py", &mut hung);
    assert_eq!(hung["hint"], format!("It timed out. {hint}"));
    let mut named = json!({"ok": false, "exit_code": 66});
    add_browser_hint(true, "msedge.exe --headless=new", &mut named);
    assert_eq!(named["hint"], hint);
    let mut fine = json!({"ok": true, "exit_code": 0, "output_tail": "msedge.exe"});
    add_browser_hint(true, "msedge.exe", &mut fine);
    let mut elsewhere = json!({"ok": false, "exit_code": 66});
    add_browser_hint(false, "msedge.exe", &mut elsewhere);
    assert!(fine.get("hint").is_none() && elsewhere.get("hint").is_none(), "{fine} {elsewhere}");
    assert_eq!(body_of("async fn run_command(").matches("add_browser_hint(native_windows, command").count(), 2, "the traced run and the plain one");
    assert!(body_of("async fn launch(").contains("add_browser_hint(native, &launched"));
}

#[test]
fn a_failed_walled_run_that_says_access_denied_is_told_to_trace_it() {
    let failed = || json!({"ok": false, "exit_code": 1, "output_tail": "Get-Content : Access is denied."});
    let mut answer = failed();
    add_denied_hint(true, false, &mut answer);
    assert_eq!(answer["hint"], walls::denials::HINT);
    add_denied_hint(true, false, &mut answer);
    assert_eq!(answer["hint"], walls::denials::HINT, "once");
    // The error field counts too, and a hint already there stays first.
    let mut both = json!({"ok": false, "error": "bash: ./x: Permission denied", "hint": "first"});
    add_denied_hint(true, false, &mut both);
    assert_eq!(both["hint"], format!("first {}", walls::denials::HINT));
    // Other words, no walls, a traced run, or a run that worked: no hint.
    for (walled, trace, mut quiet) in [
        (true, false, json!({"ok": false, "exit_code": 1, "output_tail": "file not found"})),
        (false, false, failed()),
        (true, true, failed()),
        (true, false, json!({"ok": true, "output_tail": "Access is denied"})),
    ] {
        add_denied_hint(walled, trace, &mut quiet);
        assert!(quiet.get("hint").is_none(), "{quiet}");
    }
    // sandbox_run's plain run adds it, after the other hints.
    let run = body_of("async fn run_command(");
    let (loopback, denied) = (run.rfind("loopback_hint(conv_id, &mut out);").unwrap(), run.find("add_denied_hint(native_windows, trace, &mut out);").expect("the plain run adds the hint"));
    assert!(loopback < denied, "{run}");
}

#[test]
fn an_allowed_sandbox_gets_no_loopback_hint() {
    let mut answer = json!({"ok": true, "exit_code": 101, "output": "thread failed to start"});
    loopback_hint_with("c-allowed", &mut answer, allowed_sandbox);
    assert!(answer.get("hint").is_none(), "{answer}");
}

#[test]
fn the_callers_own_variable_wins_over_a_fix() {
    let mut given = Map::from_iter([("Cargo_Http_Multiplexing".to_string(), json!("true"))]);
    add_env_fixes(&mut given, &[("CARGO_HTTP_MULTIPLEXING", "false"), ("CARGO_NET_GIT_FETCH_WITH_CLI", "true")]);
    assert_eq!(given["Cargo_Http_Multiplexing"], "true", "the caller's own value stays");
    assert!(!given.contains_key("CARGO_HTTP_MULTIPLEXING"), "no second copy in other case");
    assert_eq!(given["CARGO_NET_GIT_FETCH_WITH_CLI"], "true");
    let mut none = Map::new();
    add_env_fixes(&mut none, &[]);
    assert!(none.is_empty(), "an empty list changes nothing");
}

#[test]
fn two_hints_are_both_kept() {
    let mut answer = json!({"ok": true, "hint": "Sign in first: gh auth login.", "output": "thread failed to start"});
    loopback_hint_with("c-walled", &mut answer, closed_walls);
    let hint = answer["hint"].as_str().unwrap();
    assert!(hint.starts_with("Sign in first: gh auth login."), "the login hint stays first: {hint}");
    assert!(hint.ends_with(local_servers::NEEDS_LOCAL_PORTS), "{hint}");
    add_hint(&mut answer, local_servers::NEEDS_LOCAL_PORTS);
    assert_eq!(answer["hint"].as_str().unwrap().matches(local_servers::NEEDS_LOCAL_PORTS).count(), 1, "never twice");
}

/// The body of the first `fn` in this file whose line starts with `head`.
fn body_of(head: &str) -> &'static str {
    let source = SOURCE;
    let start = source.find(head).unwrap_or_else(|| panic!("{head} not found"));
    &source[start..start + source[start..].find("\n}\n").expect("end of the fn")]
}

#[test]
fn the_dashboard_methods_are_in_the_method_table() {
    let table = methods();
    for name in panel::names() {
        assert!(table.contains_key(name), "{name} has no handler");
    }
    for ours in ["sandbox_status", "sandbox_call", "walls_allow_local"] {
        assert!(table.contains_key(ours), "{ours} was dropped");
    }
    // A name in both keeps ours: it is added after the dashboard's.
    let body = body_of("pub fn methods()");
    // (rfind: the comment above `panel::methods()` names it too.)
    assert!(body.find("panel::methods()").unwrap() < body.rfind("walls_allow_local").unwrap(), "{body}");
}

#[test]
fn a_run_with_an_image_goes_to_the_image_runner() {
    let route = include_str!("../dispatch.rs");
    let run = &route[route.find("fn run<'a>").unwrap()..];
    let run = &run[..run.find("\n}\n").unwrap()];
    assert!(run.find("super::image_run(").unwrap() < run.find("run_now(").unwrap(), "an image never reaches a host shell: {run}");
    let image = body_of("async fn image_run(");
    assert!(image.find("policy::refusal(").unwrap() < image.find("blocking(").unwrap(), "refused first: {image}");
    assert!(image.contains("BACKGROUND"), "background keeps the BACKGROUND list");
    assert!(body_of("fn image_run_now(").contains("containers::run_named(conv_id, &work, args, caps, vm::production_for(conv_id).as_deref(), registry::shared(), container)"));
    for head in ["async fn open_sandbox(", "async fn status("] {
        assert!(body_of(head).contains("with_images("), "{head} says whether images run");
    }
}

#[tokio::test]
async fn stop_background_rejects_unknown_and_accepts_finished_image_run() {
    let api = Arc::new(Api::new(Arc::new(crate::store::http::Repos::new(std::env::temp_dir().join("ducky-stop-bg-test"))), std::collections::HashMap::new()));
    let missing = stop_background(&api, "chat-stop-bg", "image-missing").await;
    assert_eq!(missing["ok"], false);
    {
        let mut runs = locked(&BACKGROUND);
        runs.push((
            "image-done-test".into(),
            Background {
                conv_id: "chat-stop-bg".into(),
                started: Instant::now(),
                result: Some(json!({"ok": true, "exit_code": 0})),
                output_full: String::new(),
                container: Some("ducky-run-test".into()),
            },
        ));
    }
    let done = stop_background(&api, "chat-stop-bg", "image-done-test").await;
    assert_eq!(done["ok"], true);
    assert_eq!(done["already_finished"], true);
    locked(&BACKGROUND).retain(|(id, _)| id != "image-done-test");
}

#[test]
fn connect_hooks_connects_the_comparison() {
    assert!(body_of("fn connect_hooks(").contains("panel::connect_changes(resource_control::change_hooks())"));
}

#[test]
fn a_background_run_keeps_its_letter_until_it_ends() {
    let run = body_of("async fn run_command(");
    let held = run.find("hold_letter(conv_id, &sandbox).await").expect("sandbox_run leases the letter");
    assert!(held < run.find("start_background(").unwrap() && held < run.find("MANAGER.spawn(").unwrap(), "leased before anything starts");
    assert!(run.contains("Err(error) => return Ok(fail(error))"), "NO_LETTER goes back as it is");
    assert!(run.find("drop(letter)").unwrap() > run.find("run_agent_command(").unwrap(), "a foreground run holds it to the end");
    let background = body_of("async fn start_background(");
    let task = &background[background.find("tokio::spawn(async move").expect("the run's task")..];
    assert!(task.find("drop(letter)").expect("the task holds the letter") > task.find("run_agent_command(").unwrap(), "held until the run ends");
    assert!(body_of("async fn hold_letter(").contains("walls::drives::for_run(&dir)"), "with the start's other letters, or none");
}

#[test]
fn shut_down_releases_the_letters() {
    assert!(body_of("pub fn shut_down()").contains("walls::shutdown()"));
    let shutdown = body_of("pub async fn shutdown() -> usize {");
    assert!(shutdown.find("teardown::shutdown().await").unwrap() < shutdown.find("blocking(shut_down)").unwrap(), "the letters go after the work on them");
}

#[test]
fn start_up_calls_no_lease_before_the_stale_letters_are_gone() {
    // drives.rs has no list of an earlier run's letters to unmap, so start-up leases none
    // at all: the first lease comes with the first walled run.
    for head in ["pub fn start_up(", "fn connect_hooks(", "pub async fn apply_saved_budgets("] {
        let body = body_of(head);
        assert!(!body.contains("drives::lease") && !body.contains("hold_letter"), "{head} leases a letter");
    }
}

/// A test's [`Defer`]: the work runs now, on the caller's thread.
fn inline(_: String, work: Box<dyn FnOnce() -> Value + Send>) -> Value {
    work()
}

#[test]
fn a_start_after_a_stop_is_a_new_job_and_the_rows_carry_their_generation() {
    let (inv, probe, _) = crate::sandbox::inventory::tests::setup(vm::EngineState::Ready, 1);
    let _watch = inv.watch();
    inv.tick();
    let page = rows::rows(&inv, "", 0, "");
    let generation = page["generation"].as_u64().expect("the rows answer their generation");
    assert!(generation > 0 && generation == rows::generation(Some(&inv)), "{page}");
    // A double click with nothing changed between: one key, so one run.
    let first = tab_op("sandbox_action", "start", "svc-000", &inv);
    assert_eq!(first, tab_op("sandbox_action", "start", "svc-000", &inv));
    // Listing again and finding the same rows (a read's refresh, the timer's) moves nothing.
    relist(&inv);
    relist(&inv);
    assert_eq!(rows::generation(Some(&inv)), generation, "the same rows keep their generation");
    // The stop changed the row: the next Start is its own job, never the first one replayed.
    probe.rows.lock().unwrap()[0].state = "exited".into();
    relist(&inv);
    assert_ne!(first, tab_op("sandbox_action", "start", "svc-000", &inv));
    assert!(rows::generation(Some(&inv)) > generation, "the stop guard sees the rows changed");
    // Every action arm relists when its work ends, and the stop guard compares the rows' own generation.
    let actions = body_of("fn row_actions_with(");
    assert_eq!(actions.matches("relist_shared();").count() + actions.matches("relist(&inv);").count() + actions.matches("relist(inv);").count(), 3, "stop/restart, start, delete");
    assert!(actions.contains("let current = rows::generation(Some(inv));") && actions.contains("seen != current"));
}

#[test]
fn an_image_runs_start_and_restart_are_refused_at_once() {
    for action in ["start", "restart"] {
        let no = one_shot(action, "ducky-chat-a-run-3").expect("refused");
        assert_eq!((&no["ok"], &no["code"], &no["error"]), (&json!(false), &json!("unsupported"), &json!(IMAGE_RUN_ONE_SHOT)), "{action}");
    }
    assert!(one_shot("stop", "ducky-chat-a-run-3").is_none() && one_shot("delete", "ducky-chat-a-run-3").is_none());
    assert!(one_shot("restart", "shop-web-1").is_none(), "only image runs");
    // Answered before any job is deferred: the click itself says no.
    let body = body_of("fn row_actions_with(");
    assert!(body.find("one_shot(&action, &row.name)").unwrap() < body.find("stop_container_row(&row, restart)").unwrap());
}

#[test]
fn a_stop_picked_after_reads_runs_and_a_slow_one_answers_a_job() {
    let (inv, _, _) = crate::sandbox::inventory::tests::setup(vm::EngineState::Ready, 1);
    let _watch = inv.watch();
    inv.tick();
    let picked = rows::generation(Some(&inv));
    // Two reads later (each lists the kinds again), the Stop given that generation still runs.
    relist(&inv);
    relist(&inv);
    let engine = vm::FakeEngine::sleeping();
    let stop = Fields::from_iter([("action".to_string(), json!("stop")), ("row_id".to_string(), json!("svc-000")), ("generation".to_string(), json!(picked))]);
    let answer = row_actions_with("sandbox_action", &stop, Some(&inv), Some(&engine as &dyn vm::Engine), &inline);
    assert_ne!(answer["code"], "stale_generation", "{answer}");
    // A stop that takes long answers its job at once; the job ends done.
    let key = format!("tab-test-slow-{}", std::process::id());
    let started = Instant::now();
    let answer = tab_job(key.clone(), Box::new(|| {
        std::thread::sleep(std::time::Duration::from_millis(400));
        json!({"ok": true, "stopped": true})
    }));
    assert!(started.elapsed() < std::time::Duration::from_secs(1), "answered at once");
    assert_eq!((answer["job"]["id"].clone(), answer["job"]["state"].clone()), (json!(key), json!("running")), "{answer}");
    // A second click while it runs is the same job, never a second run.
    assert_eq!(tab_job(key.clone(), Box::new(|| panic!("ran twice")))["job"]["state"], "running");
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    while tab_job_status(&key).is_some_and(|job| job["state"] == "running") && Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let job = tab_job_status(&key).expect("kept");
    assert_eq!((job["state"].clone(), job["result"]["stopped"].clone()), (json!("done"), json!(true)), "{job}");
    // A failed one says why.
    let failed = format!("{key}-failed");
    tab_job(failed.clone(), Box::new(|| json!({"ok": false, "error": "no such container"})));
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    while tab_job_status(&failed).is_some_and(|job| job["state"] == "running") && Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(tab_job_status(&failed).unwrap()["error"], "no such container");
    // The tab's actions hand their slow work to the job; the panel's job read finds it.
    assert!(body_of("fn row_actions(").contains("&tab_job"));
}

#[test]
fn an_image_runs_delete_is_its_stop_and_ends_the_run() {
    let (inv, probe, _) = crate::sandbox::inventory::tests::setup(vm::EngineState::Ready, 0);
    let chat = format!("chat-run-delete-{}", std::process::id());
    let ps = json!([{"Id": "run-1", "Names": [format!("ducky-{chat}-run-1")], "Image": "busybox", "State": "running", "Labels": {"ducky.chat": chat}}]);
    *probe.rows.lock().unwrap() = rows::parse_ps(&ps.to_string()).unwrap();
    inv.refresh("service");
    let engine = vm::FakeEngine::ready();
    let ran = std::sync::Mutex::new(None);
    let now = |_key: String, work: Box<dyn FnOnce() -> Value + Send>| -> Value {
        *ran.lock().unwrap() = Some(work());
        json!({"ok": true})
    };
    let delete = Fields::from_iter([("action".to_string(), json!("delete")), ("row_id".to_string(), json!("run-1"))]);
    row_actions_with("sandbox_action", &delete, Some(&inv), Some(&engine as &dyn vm::Engine), &now);
    let out = ran.lock().unwrap().take().expect("the delete ran as a job");
    // `stop_container_row`'s path: `stop_image_run`'s answer (removed, the run ended) where
    // this PC has Ducky's VM, `containers::with_live`'s refusal where it has none; never
    // `remove_container`'s (`"kept": "named volumes"`), which left the run's record behind.
    let run_path = out["note"] == json!(IMAGE_RUN_ONE_SHOT) && out["removed"] == true;
    assert!(run_path || out["error"] == json!(containers::NO_ENGINE), "{out}");
    assert!(out.get("kept").is_none(), "{out}");
}

#[test]
fn a_deleted_stacks_and_an_ended_runs_rows_go_before_the_engine_is_asked_again() {
    let (inv, probe, _) = crate::sandbox::inventory::tests::setup(vm::EngineState::Ready, 0);
    let part = |id: &str, chat: &str, project: &str| json!({"Id": id, "Names": [id], "State": "running", "Labels": {"ducky.chat": chat, "com.docker.compose.project": project, "com.docker.compose.service": id}});
    let ps = json!([part("web", "a", "shop"), part("db", "a", "shop"), part("blog", "a", "blog"), part("theirs", "b", "shop"), part("lone", "a", "")]);
    *probe.rows.lock().unwrap() = rows::parse_ps(&ps.to_string()).unwrap();
    inv.refresh("service");
    inv.gone("service", |r| of_stack(r, "a", "shop"));
    let left: Vec<String> = inv.snapshot("service").unwrap().rows.into_iter().map(|r| r.id).collect();
    assert_eq!(left, ["blog", "theirs", "lone"], "that chat's project only");
    // Only after a delete that ended well, and before the relist that may take long.
    for (head, when) in [("fn row_actions_with(", "if out[\"removed\"] == true {"), ("fn stack_project_action(", "if out[\"ok\"] == true && matches!(action.as_str(), \"delete\" | \"remove\") {")] {
        let body = body_of(head);
        let at = body.find(when).unwrap_or_else(|| panic!("{head} drops the rows"));
        let after = &body[at..];
        assert!(after.find("services_gone(").unwrap() < after.find("relist_shared();").unwrap(), "{head}");
    }
}

#[test]
fn a_rows_delete_answers_a_job_at_once() {
    let (inv, _, _) = crate::sandbox::inventory::tests::setup(vm::EngineState::Ready, 1);
    let _watch = inv.watch();
    inv.tick();
    let engine = vm::FakeEngine::sleeping();
    let deferred = std::sync::Mutex::new(Vec::new());
    let held = |key: String, _work: Box<dyn FnOnce() -> Value + Send>| -> Value {
        deferred.lock().unwrap().push(key.clone());
        json!({"ok": true, "job": {"id": key, "state": "running"}})
    };
    let delete = Fields::from_iter([("action".to_string(), json!("delete")), ("row_id".to_string(), json!("svc-000"))]);
    let answer = row_actions_with("sandbox_action", &delete, Some(&inv), Some(&engine as &dyn vm::Engine), &held);
    assert_eq!(answer["job"]["state"], "running", "the remove runs as the tab's job, never on the 30 s call: {answer}");
    assert_eq!(deferred.lock().unwrap().as_slice(), [tab_op("sandbox_action", "delete", "svc-000", &inv).0]);
}

#[test]
fn stop_on_a_container_row_runs_the_containers_stop() {
    let actions = body_of("fn row_actions_with(");
    let stop = actions.find("stop_container_row(&row, restart)").expect("stop and restart arm");
    assert!(actions.find("inv.snapshots().into_iter().flat_map(|s| s.rows).find(|r| r.id == target)").unwrap() < stop, "the row comes from the inventory by row_id");
    assert!(actions[..stop].contains("!stoppable_here(&row)"), "only a lone container row");
    assert!(actions[..stop].contains("stale_generation"));
    let body = body_of("fn stop_container_row(");
    assert!(body.contains("containers::with_live(&row.owner_chat") && body.contains("containers::stop(ctx, &saved)"), "{body}");
    // Without a VM there is no row to click: the arm sits after the disconnected check.
    let start = Fields::from_iter([("action".to_string(), json!("stop")), ("row_id".to_string(), json!("ctr-web"))]);
    assert_eq!(row_actions_with("sandbox_action", &start, None, None, &inline)["code"], "disconnected");
}

#[test]
fn restart_does_not_start_after_a_failed_stop() {
    assert!(body_of("fn stop_container_row(").contains("containers::restart(ctx, &saved)"));
    let source = include_str!("../containers.rs");
    let at = source.find("pub fn restart(ctx: &Ctx, name: &str)").expect("containers::restart");
    let restart = &source[at..at + source[at..].find("\n}\n").unwrap()];
    let (stop, start) = (restart.find("stop(ctx, name)?;").expect("a failed stop returns first"), restart.find("start(ctx, name)").unwrap());
    assert!(stop < start, "{restart}");
}

#[test]
fn a_stopped_image_run_ends_now_and_gives_its_share_back() {
    let (conv, id) = ("chat-ended-by-stop", "image-ended-by-stop");
    let held = |id: &str| locked(&BACKGROUND).iter().any(|(run_id, run)| run_id == id && run.result.is_none() && run.container.is_some());
    locked(&BACKGROUND).push((id.into(), Background { conv_id: conv.into(), started: Instant::now(), result: None, output_full: "busy\n".into(), container: Some("ducky-run-1".into()) }));
    assert_eq!(output(conv, id, 0)["running"], true);
    assert!(held(id), "a running image run holds a share");
    // The container is gone: the run has ended, though its `podman run` has not answered.
    ended_by_stop(id);
    let out = output(conv, id, 0);
    assert_eq!((out["running"].clone(), out["exit_code"].clone()), (json!(false), json!(137)), "{out}");
    assert_eq!(out["output"], "busy\n", "what it printed stays readable");
    assert!(!held(id), "its budget share is free");
    // The run's own answer, when it comes, still replaces this one; a second stop changes nothing.
    keep_result(id, "busy\ndone\n".into(), json!({"ok": false, "exit_code": 137, "error": vm::run_image::STOPPED_BY_YOU, "output": "done"}));
    ended_by_stop(id);
    assert_eq!(output(conv, id, 0)["output"], "busy\ndone\n");
    // The budget counts only runs that hold a share, and a stop marks the run only once its
    // container is gone (a failed rm leaves the share held).
    assert!(body_of("async fn image_run(").contains("let active = active_container_runs();"));
    let stop = body_of("pub(crate) async fn stop_background(");
    assert!(stop.contains("if gone {\n            ended_by_stop(session_id);"), "{stop}");
    locked(&BACKGROUND).retain(|(run_id, _)| run_id != id);
}

#[test]
fn stop_with_the_vm_asleep_wakes_nothing() {
    let sleeping = vm::FakeEngine::sleeping();
    assert!(vm_asleep(Some(&sleeping)));
    assert!(vm_asleep(None));
    assert_eq!(sleeping.starts(), 0, "reading the state woke the VM");
    // containers::stop checks the state before any job and never calls ensure_ready.
    let source = include_str!("../containers.rs");
    let at = source.find("pub fn stop(ctx: &Ctx, name: &str)").expect("containers::stop");
    let stop = &source[at..at + source[at..].find("\n}\n").unwrap()];
    assert!(!stop.contains("ensure_ready"), "{stop}");
    assert!(stop.find("return Ok(Status::Stopped)").unwrap() < stop.find("job(ctx, \"stop\"").unwrap());
    assert!(body_of("fn stop_container_row(").contains("out[\"note\"] = json!(ASLEEP_STOPPED)"));
}

#[test]
fn setup_for_a_sandbox_set_to_linux_installs_in_its_box() {
    assert_eq!(setup_at(&walls::level::Level::Vm), SetupAt::Box);
    let setup = body_of("async fn setup(conv_id: &str, runtime: &str)");
    let in_box = setup.find("vm::setup_in_box(&cid, &dir, &name)").expect("installs in the box");
    let download = setup.find("runtimes::setup_in(Some(&sandbox_dir), runtime)").unwrap();
    assert!(setup.find("walls::level::level_for(&cid)").unwrap() < in_box && in_box < download, "the box path returns before any download");
    assert!(setup.contains("Err(error) => return Ok(fail(error))"), "the box's refusal is the person's sentence, not a tool failure");
    assert!(setup.contains("json!({\"runtime\": name, \"in_box\": true})"));
}

#[test]
fn setup_for_a_sandbox_with_no_choice_downloads_as_before() {
    assert_eq!(setup_at(&walls::level::Level::Native("processcontainer")), SetupAt::Pc);
    assert_eq!(setup_at(&walls::level::Level::Off), SetupAt::Pc);
}

#[test]
fn setup_for_a_linux_sandbox_without_a_vm_answers_the_fix() {
    let missing = walls::level::Level::Missing("Turn on virtualization.".into());
    assert_eq!(setup_at(&missing), SetupAt::Refused("Turn on virtualization.".into()));
    assert!(body_of("async fn setup(conv_id: &str, runtime: &str)").contains("SetupAt::Refused(fix) => return Ok(fail(fix))"));
}

#[test]
fn opening_a_sandbox_set_to_linux_starts_its_box() {
    assert_eq!(box_at_open(&walls::level::Level::Vm, "ubuntu"), BoxAtOpen::Start);
    // A PC that can't run the box: the fix, and nothing starts.
    let missing = walls::level::Level::Missing("Turn on virtualization.".into());
    assert_eq!(box_at_open(&missing, "ubuntu"), BoxAtOpen::Refused("Turn on virtualization.".into()));
    let open = body_of("async fn open_sandbox(");
    assert!(open.contains("walls::level::level_for(&cid)") && !open.contains("blocking(walls::level::level)"), "{open}");
    // Every level read for one chat is the chat's own.
    assert!(body_of("pub async fn call(").contains("walls::level::level_for(&cid)"));
    assert!(body_of("async fn hold_letter(").contains("walls::level::level_for(&cid)"));
}

#[test]
fn opening_a_sandbox_with_no_choice_starts_no_box_on_a_pc_with_native_walls() {
    assert_eq!(box_at_open(&walls::level::Level::Native("processcontainer"), ""), BoxAtOpen::Nothing);
    // No choice and no walls: `call` already answers the fix; open starts nothing.
    assert_eq!(box_at_open(&walls::level::Level::Missing("fix".into()), ""), BoxAtOpen::Nothing);
    assert_eq!(box_at_open(&walls::level::Level::Off, ""), BoxAtOpen::Nothing);
}

#[test]
fn the_open_answer_names_the_os() {
    let open = body_of("async fn open_sandbox(");
    assert!(open.contains("walls::level::chosen_os(&cid)") && open.contains("out[\"os\"] = json!(os)"), "{open}");
    assert!(open.find("out[\"os\"]").unwrap() < open.find("box_at_open(").unwrap(), "every open names it, box or not");
}

#[test]
fn connect_hooks_connects_the_row_actions() {
    assert!(body_of("fn connect_hooks(").contains("panel::connect_row_actions(row_actions)"));
}

#[test]
fn connect_hooks_connects_the_container_shells() {
    assert!(body_of("fn connect_hooks(").contains("crate::terminals::manager::connect_containers(container_link())"));
    let link = container_link();
    // The rows come from the one inventory, and no started VM is NO_VM, never a start.
    assert!(body_of("fn container_link(").contains("rows::container_rows(&inv)"));
    if vm::engine::started().is_none() {
        assert_eq!((link.podman)("c").unwrap_err(), crate::terminals::manager::NO_VM);
        assert_eq!((link.shell_of)("c").unwrap_err(), crate::terminals::manager::NO_VM);
        assert!((link.hold)("c").is_none());
    }
}

#[test]
fn a_stack_row_s_project_id_finds_its_action_and_clear_takes_the_chats_containers() {
    // rows -> the tab's id `stack:<chat>/<project>` -> the project's action (L3 sent `stack:/…`).
    let ps = json!([{"Id": "c1", "Names": ["ducky-acc2d4d4-shop-web-1"], "State": "running", "Labels": {"com.docker.compose.project": "ducky-acc2d4d4-shop"}}]).to_string();
    let owners = [("ducky-acc2d4d4-shop".to_string(), "acc2d4d4-l3".to_string())];
    let row = rows::with_stack_owners(rows::parse_ps(&ps).unwrap(), &owners).remove(0);
    let detail: Value = serde_json::from_str(&row.detail).unwrap();
    let id = format!("{}/{}", row.owner_chat, detail["project"].as_str().unwrap());
    assert_eq!(id, "acc2d4d4-l3/ducky-acc2d4d4-shop");
    let owns = |chat: &str, project: &str| owners.iter().any(|(p, c)| c == chat && p == project);
    let record: Defer = &|key: String, _work: Box<dyn FnOnce() -> Value + Send>| json!({"ok": true, "job": {"id": key}});
    let args = Fields::from_iter([("chat_id".to_string(), json!("acc2d4d4-l3"))]);
    let out = stack_project_action(&args, &id, "stop", "", "k".into(), record, &owns);
    assert_ne!(out["code"], "not_found", "{out}");
    // The agent's clear takes the chat's stacks and Kubernetes-file pods before the rest.
    let clear = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
    assert!(clear.find("clear_containers(&cid)").unwrap() < clear.find("teardown::chat(").unwrap());
    let containers = body_of("fn clear_containers(");
    assert!(containers.contains("vm::stacks::clear_live(conv_id") && containers.contains("vm::kube_play::clear("), "the stack and kube code's own clears");
}

#[test]
fn a_pod_row_acts_on_its_chats_own_pod_and_a_clear_waits_for_its_containers() {
    let keys = Mutex::new(Vec::<String>::new());
    let record: Defer = &|key: String, _work: Box<dyn FnOnce() -> Value + Send>| {
        keys.lock().unwrap().push(key.clone());
        json!({"ok": true, "job": {"id": key, "state": "running"}})
    };
    let owners = [("ducky-ab-web-pod".to_string(), "chat-a".to_string())];
    let args = |asker: &str| Fields::from_iter([("chat_id".to_string(), json!(asker))]);
    let out = pod_action(&args("chat-a"), "chat-a/ducky-ab-web-pod", "stop", "k1".into(), record, &owners);
    assert_eq!(out["ok"], true, "{out}");
    // Another chat asking, a pod no file of the chat made, another chat's id, a malformed id.
    for (asker, id) in [("chat-b", "chat-a/ducky-ab-web-pod"), ("chat-a", "chat-a/other-pod"), ("chat-b", "chat-b/ducky-ab-web-pod"), ("chat-a", "chat-a")] {
        assert_eq!(pod_action(&args(asker), id, "stop", "k".into(), record, &owners)["code"], "not_found", "{asker} {id}");
    }
    assert_eq!(pod_action(&args("chat-a"), "chat-a/ducky-ab-web-pod", "remove", "k".into(), record, &owners)["code"], "unsupported");
    assert_eq!(keys.lock().unwrap().len(), 1, "one job, only for the chat's own pod");
    assert_eq!(pod_args("restart", "p"), ["pod", "restart", "p"]);
    let action = body_of("fn pod_action(");
    assert!(action.find("pod_start_refusal(").unwrap() < action.find("pod_args(&action, &pod)").unwrap(), "the rule is asked before the start");
    // A pod's container row is the pod's: owned and not the infra one.
    let row = |owner: &str, detail: Value| inventory::Row { id: "x".into(), kind: "service".into(), name: "n".into(), owner_chat: owner.into(), state: "running".into(), detail: detail.to_string() };
    assert_eq!(pod_of(&row("chat-a", json!({"pod": "p"}))), Some("p".to_string()));
    assert_eq!(pod_of(&row("", json!({"pod": "p"}))), None, "nobody's pod is no one's to act on");
    assert_eq!(pod_of(&row("chat-a", json!({"pod": "p", "infra": true}))), None);
    assert!(body_of("fn row_actions_with(").contains("target.strip_prefix(POD_ROW)"));
    // A clear waits for the chat's stack and pod containers, never another chat's or a lone one.
    let rows = [row("chat-a", json!({"project": "shop"})), row("chat-a", json!({"pod": "p", "infra": true})), row("chat-a", json!({})), row("chat-b", json!({"project": "x"}))];
    assert_eq!(cleared_left(&rows, "chat-a").len(), 2);
    let clear = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
    assert!(clear.find("clear_containers(&cid)").unwrap() < clear.find("settle_cleared(&cid)").unwrap());
}

/// Podman with one pod, whose infra container is on `mode`.
struct PodVm(&'static str, Mutex<usize>);
impl vm::Commands for PodVm {
    fn run(&self, _: &vm::OperationKey, _: &vm::OwnerKey, job: &vm::JobSpec) -> vm::VmResult<vm::JobResult> {
        *self.1.lock().unwrap() += 1;
        let said = if job.args[0] == "pod" { "0123abcd\n" } else { self.0 };
        Ok(vm::JobResult { exit_code: if said.is_empty() { 125 } else { 0 }, stdout: said.as_bytes().to_vec(), stderr: Vec::new() })
    }
}
impl vm::Health for PodVm {
    fn state(&self) -> vm::EngineState {
        vm::EngineState::Ready
    }
}
impl vm::Storage for PodVm {}
impl vm::Capacity for PodVm {}
impl vm::Services for PodVm {}
impl vm::Recovery for PodVm {}
impl vm::Installer for PodVm {}

#[test]
fn a_pod_starts_only_on_an_open_rule_and_the_closed_home_network() {
    use net_rules::BuildNetwork;
    let ask = |mode: &'static str, network: BuildNetwork| {
        let engine = PodVm(mode, Mutex::new(0));
        let said = pod_start_refusal(&engine, "chat-a", "web-pod", || network);
        let asked = *engine.1.lock().unwrap();
        (said, asked)
    };
    assert_eq!(ask("bridge", BuildNetwork::Open).0, None);
    let (ruled, asked) = ask("bridge", BuildNetwork::None);
    assert!(ruled.unwrap().contains("allows no network"));
    assert_eq!(asked, 0, "a rule refuses before the VM is asked");
    assert!(ask("slirp4netns:port_handler=x", BuildNetwork::Open).0.unwrap().contains("closed the home network"));
    assert!(ask("", BuildNetwork::Open).0.unwrap().contains("could not be read"), "an unread network is no yes");
}

#[test]
fn a_project_row_action_is_one_tab_job_and_another_chats_project_is_not_found() {
    let keys = Mutex::new(Vec::<String>::new());
    let record: Defer = &|key: String, _work: Box<dyn FnOnce() -> Value + Send>| {
        keys.lock().unwrap().push(key.clone());
        json!({"ok": true, "job": {"id": key, "state": "running"}})
    };
    let owns = |chat: &str, project: &str| chat == "chat-a" && project == "ducky-1234abcd-shop";
    let args = |chat: &str| Fields::from_iter([("chat_id".to_string(), json!(chat))]);
    let linux = vm::refusal_here(vm::Later::Stacks);
    for action in ["start", "stop", "restart", "remove"] {
        let out = stack_project_action(&args("chat-a"), "chat-a/ducky-1234abcd-shop", action, "", format!("k-{action}"), record, &owns);
        match linux {
            Some(why) => assert_eq!((&out["code"], &out["error"]), (&json!("unsupported"), &json!(why)), "{out}"),
            None => assert_eq!(out["job"]["id"], format!("k-{action}"), "{out}"),
        }
    }
    let made = keys.lock().unwrap().len();
    assert_eq!(made, if linux.is_some() { 0 } else { 4 }, "one job per click");
    // Another chat asking, a project the chat doesn't own, or a malformed id: not found, no job.
    for (asker, id) in [("chat-b", "chat-a/ducky-1234abcd-shop"), ("chat-a", "chat-a/someone-elses"), ("chat-a", "chat-a"), ("chat-a", "/x")] {
        let out = stack_project_action(&args(asker), id, "stop", "", "k".into(), record, &owns);
        assert_eq!(out["code"], "not_found", "{asker} {id}: {out}");
    }
    assert_eq!(keys.lock().unwrap().len(), made);
    // `sandbox_action` sends a `stack:` id here (after the VM check, like a row) and serves remove.
    let body = body_of("fn row_actions_with(");
    assert!(body.contains("target.strip_prefix(STACK_ROW)") && body.contains("stack_project_action(args, id, &action, \"\", op.0.clone(), defer, &owns_stack)"));
    // A stack's service row: its own start, stop and restart, before the lone-container stop.
    let routed = body.find("stack_service(&row)").expect("service rows of a stack are routed");
    assert!(routed < body.find("if !stoppable_here(&row)").unwrap() && body.contains("stack_project_action(args, &id, &action, &service, op.0.clone(), defer, &owns_stack)"));
    let service = stack_project_action(&args("chat-a"), "chat-a/ducky-1234abcd-shop", "stop", "web", "k-web".into(), record, &owns);
    if linux.is_none() {
        assert_eq!(service["job"]["id"], "k-web", "{service}");
    }
    assert!(body.contains("\"start\" | \"delete\" | \"remove\" | \"stop\" | \"restart\""));
    assert!(body_of("fn stack_project_action(").contains("vm::stacks::stack_action(ctx, &project, &action, &service)"), "the stack code's own path");
}

#[test]
fn an_unknown_row_action_is_unsupported() {
    let pause = Fields::from_iter([("action".to_string(), json!("pause")), ("row_id".to_string(), json!("svc-1"))]);
    let answer = row_actions_with("sandbox_action", &pause, None, None, &inline);
    assert_eq!(answer["code"], "unsupported");
    assert!(answer["error"].as_str().unwrap().contains("pause"), "{answer}");
    assert_eq!(row_actions_with("sandbox_frobnicate", &Fields::new(), None, None, &inline)["code"], "unsupported");
}

#[test]
fn a_row_action_without_a_vm_is_disconnected() {
    let start = Fields::from_iter([("action".to_string(), json!("start")), ("row_id".to_string(), json!("svc-1"))]);
    let image = Fields::from_iter([("id".to_string(), json!("sha256:abc"))]);
    for (name, args) in [("sandbox_action", &start), ("sandbox_image_remove", &image), ("sandbox_vm_stop", &Fields::new())] {
        let answer = row_actions_with(name, args, None, None, &inline);
        assert_eq!(answer["code"], "disconnected", "{name}: {answer}");
        assert_eq!(answer["ok"], false);
    }
    // The owner is read from the row, never from the caller.
    let body = body_of("fn row_actions_with(");
    assert!(body.contains("OwnerKey::new(row.owner_chat.clone(), row.owner_chat.clone())") && !body.contains("text(args, \"conv_id\")"));
}

#[test]
fn a_walled_git_login_failure_in_sandbox_run_gets_the_hint() {
    let mut answer = json!({"ok": true, "exit_code": 128, "output": "fatal: could not read Username for 'https://github.com': terminal prompts disabled"});
    add_login_hint(&mut answer);
    assert_eq!(answer["hint"], policy::LOGIN_HINT);
    let mut fine = json!({"ok": true, "exit_code": 0, "output": "Everything up-to-date"});
    add_login_hint(&mut fine);
    assert!(fine.get("hint").is_none());
    let run = body_of("async fn run_command(");
    assert!(run.find("add_login_hint(&mut out)").unwrap() < run.find("loopback_hint(conv_id, &mut out)").unwrap(), "the login hint comes first");
    assert!(body_of("async fn start_background(").contains("policy::login_hint("), "background runs get it too");
}

#[test]
fn with_no_walls_only_status_setup_clear_and_open_answer() {
    let missing = walls::level::Level::Missing("Turn on the walls.".into());
    for name in CALLS {
        let refused = refused_without_walls(name, &missing);
        if OPEN_WITHOUT_WALLS.contains(&name) {
            assert!(refused.is_none(), "{name} still answers");
        } else {
            let refused = refused.unwrap_or_else(|| panic!("{name} ran with no walls"));
            assert_eq!(refused["error"], "Turn on the walls.");
            assert_eq!(refused["refused_by"], "walls");
        }
    }
    for level in [walls::level::Level::Native("processcontainer"), walls::level::Level::Vm] {
        assert!(CALLS.iter().all(|name| refused_without_walls(name, &level).is_none()));
    }
    let call = body_of("pub async fn call(");
    assert!(call.find("refused_without_walls(").unwrap() < call.find("dispatch::route(").unwrap());
}

#[test]
fn open_on_vm_walls_starts_the_box_and_says_so() {
    let open = body_of("async fn open_sandbox(");
    assert!(open.contains("vm::start_box(&cid, &dir)") && open.contains("out[\"walls\"] = json!(\"vm\")"), "{open}");
    assert!(!body_of("async fn status(").contains("start_box"), "status never wakes the VM");
    assert!(body_of("fn connect_hooks(").contains("walls::level::connect_vm(vm_req)"));
    // One reading of the engine's state: a VM that doesn't answer is no PC without virtualization.
    assert!(body_of("fn vm_req(").contains("vm::req_from("));
}

/// Every `pub fn connect_*` hook under sandbox/ is called outside tests, unless it waits for
/// an owner named here.
#[test]
fn every_connect_hook_has_a_caller() {
    // ponytail: hooks whose production argument doesn't exist on main yet.
    const WAITING: [&str; 2] = [
        "connect_sources", // DEFAULT_SOURCES serve until an owner has live rows
        "connect_login",   // Registry's method for the panel's Images service
    ];
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.ends_with("tests") {
                continue;
            }
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                let code = text.split("#[cfg(test)]\nmod tests").next().unwrap_or_default().to_string();
                out.push((path, code));
            }
        }
    }
    let mut files = Vec::new();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
    let sandbox = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("sandbox");
    let mut hooks = Vec::new();
    for (path, code) in files.iter().filter(|(path, _)| path.starts_with(&sandbox)) {
        for rest in code.split("pub fn connect_").skip(1) {
            let name = format!("connect_{}", rest.split('(').next().unwrap_or_default());
            hooks.push((path.clone(), name));
        }
    }
    assert!(hooks.len() > 10, "found {hooks:?}");
    let missing: Vec<_> = hooks
        .iter()
        .filter(|(_, name)| !WAITING.contains(&name.as_str()))
        .filter(|(_, name)| {
            let calls: usize = files.iter().map(|(_, code)| code.matches(&format!("{name}(")).count() - code.matches(&format!("fn {name}(")).count()).sum();
            calls == 0
        })
        .collect();
    assert!(missing.is_empty(), "hooks nobody calls: {missing:?}");
}

#[test]
fn start_up_runs_each_hook_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static ONCE: std::sync::Once = std::sync::Once::new();
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    fn hooks(_: &Arc<Api>) {
        RUNS.fetch_add(1, Ordering::SeqCst);
    }
    let base = std::env::temp_dir().join(format!("ducky-box-startup-{}", crate::api::uuid4()));
    let api = Api::new(Arc::new(crate::store::http::Repos::new(base)), HashMap::new());
    start_up_with(&ONCE, &api, hooks);
    start_up_with(&ONCE, &api, hooks);
    assert_eq!(RUNS.load(Ordering::SeqCst), 1, "two start-ups connect the hooks once");
    assert!(body_of("pub fn start_up(api: &Arc<Api>) {").contains("start_up_with(&START_UP, api, connect_hooks)"));
}

#[test]
fn start_up_goes_on_with_what_was_left_on_and_waits_for_none_of_it() {
    assert!(body_of("fn connect_hooks(api: &Arc<Api>) {").contains("rt.spawn(start_what_was_left_on(Arc::clone(api)));"), "on its own task");
    let body = body_of("async fn start_what_was_left_on(api: Arc<Api>) {");
    for start in ["blocking(vm::snapshot::settle_at_start)", "notices::watch_containers();", "publish::follow_containers();", "cli::listen(&api);", "cleanup_schedule::start();", "backup_schedule::start();", "autostart::start();", "stack_jobs::start_clock();", "blocking(file_sync::resume)", "models::resume().await;", "engine_door::at_start().await;", "ssh_door::at_start().await;"] {
        assert!(body.contains(start), "start_up must call {start}");
    }
}

#[test]
fn start_up_names_the_walls_and_the_monitor() {
    let body = body_of("fn connect_hooks(api: &Arc<Api>) {");
    for hook in ["walls::connect();", "resource_control::connect_monitor(Arc::clone(api));", "check::connect_production();", "vm::idle::check_left_running_soon();"] {
        assert!(body.contains(hook), "start_up must call {hook}");
    }
    // The check's own process connects the same three, with no app and no Api.
    let check = body_of("pub(crate) fn connect_for_check() {");
    for hook in ["walls::connect();", "check::connect_production();", "walls::level::connect_vm(vm_req);"] {
        assert!(check.contains(hook), "connect_for_check must call {hook}");
    }
    // Starts nothing that measures or blocks.
    assert!(!body.contains("level::level()") && !body.contains("level_async"), "{body}");
}

// ponytail: a source check, not a live run: `project_services::operations()` opens the real
// job journal in app data (no test redirect on Windows) and would rewrite the person's.
#[test]
fn apply_saved_budgets_connects_the_agent_tools_runner() {
    let body = body_of("pub async fn apply_saved_budgets(api: &Arc<Api>) {");
    assert!(body.contains("project_services::operations();"));
    // A PC that never had the machine: the first run an agent asks for sets it up.
    assert!(body.contains("        vm::vm();\n"), "{body}");
    assert!(body_of("fn connect_hooks(api: &Arc<Api>) {").contains("apply_saved_budgets(&api).await"), "start_up runs it");
    // operations() is what connects the agent tools (`agent_actions::operations()` is Some after it).
    let services = include_str!("../project_services.rs");
    assert!(services.contains("agent_actions::connect_operations(Arc::clone(&ops));"));
}

#[test]
fn the_budgets_are_set_before_the_runner() {
    let body = body_of("pub async fn apply_saved_budgets(api: &Arc<Api>) {");
    // `take_effect` sets the heavy-job slots, the box and cluster rows and the idle time
    // (its own test in settings.rs names each).
    let saved = body.find("settings::take_effect_since(&saved, since)").expect("start-up puts the saved settings to work");
    let counted = body.find("let since = vm::idle::applied();").expect("start-up counts the idle applies");
    assert!(counted < body.find("settings::load(api)").unwrap(), "counted before the read, so an apply during it wins");
    let runner = body.find("project_services::operations();").expect("the runner is opened");
    assert!(saved < runner, "the runner opens with the saved budgets");
    assert!(!body.contains("settings::load(api).await?"), "a failed settings read still connects the runner");
}

#[test]
fn shutdown_goes_through_teardown() {
    let body = body_of("pub async fn shutdown() -> usize {");
    assert!(body.contains("teardown::shutdown().await"), "{body}");
}

#[test]
fn a_clear_ends_the_chats_work_before_removing_the_folder() {
    let body = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
    let ended = body.find("teardown::chat(Some(api), conv_id, teardown::Why::Clear)").expect("clear calls teardown::chat");
    let removed = body.find("paths::remove_tree(").expect("clear removes the folder");
    assert!(ended < removed, "the chat's work ends before its folder goes");
    // teardown::chat answers a Value, never an Err: no `?` there can skip the removal.
    assert!(!body.contains("teardown::Why::Clear).await?"), "a teardown part never stops the removal");
    assert!(body.contains("let mut answer = teardown::chat"), "teardown's counts are the clear's answer");
}

/// An inventory that listed chat-a's stack service and cluster and chat-b's container.
fn two_chats_rows() -> (Arc<inventory::Inventory>, Arc<inventory::tests::FakeProbe>) {
    let row = |id: &str, kind: &str, chat: &str| inventory::Row { id: id.into(), kind: kind.into(), name: id.into(), owner_chat: chat.into(), state: "running".into(), ..Default::default() };
    let probe = inventory::tests::FakeProbe::listing(vec![row("shop-web", "service", "chat-a"), row("k1", "cluster", "chat-a"), row("blog", "service", "chat-b")]);
    let inv = inventory::Inventory::new(probe.clone(), inventory::KINDS, inventory::tests::fake_clock().0);
    inv.set_pace(None);
    for kind in inv.kinds() {
        inv.refresh(&kind);
    }
    (inv, probe)
}

#[test]
fn a_clear_drops_the_chats_rows_of_each_kind() {
    let (inv, probe) = two_chats_rows();
    let before = Listed { apps: vec!["app:chat-a/vite".into()], ..listed_rows(Some(&inv), "chat-a") };
    assert_eq!(before.engine.len(), 2, "only chat-a's: {:?}", before.engine);
    probe.rows.lock().unwrap().retain(|r| r.owner_chat != "chat-a");
    let mut gone = rows_gone(Some(&inv), &before, &[], false);
    gone.sort();
    assert_eq!(gone, ["app:chat-a/vite", "k1", "shop-web"]);
    let left: Vec<String> = inv.snapshots().into_iter().flat_map(|s| s.rows).map(|r| r.id).collect();
    assert_eq!(left, ["blog"], "the service and the cluster list both dropped them, with no wait for the next tick");
    // What the engine still lists, and an app still running, are not called gone.
    let kept = Listed { engine: vec![("service".into(), "blog".into())], apps: vec!["app:chat-b/api".into()] };
    assert!(rows_gone(Some(&inv), &kept, &["app:chat-b/api".to_string()], false).is_empty());
    // The clear lists what was there before it removes anything, and relists after the teardown.
    let body = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
    assert!(body.find("listed_rows(").unwrap() < body.find("clear_containers(&cid)").unwrap());
    assert!(body.find("teardown::chat(").unwrap() < body.find("rows_gone(").unwrap());
    assert!(body.contains("forget_size(conv_id)") && body.contains("answer[\"gone\"]"));
}

#[test]
fn a_clear_names_the_lone_containers_it_keeps() {
    let (inv, probe) = two_chats_rows();
    {
        let mut rows = probe.rows.lock().unwrap();
        rows.iter_mut().find(|r| r.id == "shop-web").unwrap().detail = json!({"project": "shop"}).to_string();
        let box_row = inventory::Row { id: "box".into(), kind: "service".into(), name: "box".into(), owner_chat: "chat-a".into(), detail: json!({"box": true}).to_string(), ..Default::default() };
        let mine = inventory::Row { id: "mine".into(), kind: "service".into(), name: "mine".into(), owner_chat: "chat-a".into(), state: "running".into(), ..Default::default() };
        rows.extend([box_row, mine]);
    }
    // A sleeping VM is not asked, so the container made since the last listing is not known.
    let calls = probe.calls();
    assert!(!containers_kept(Some(&inv), "chat-a", true).iter().any(|name| name.starts_with("mine")));
    assert_eq!(probe.calls(), calls);
    // Never the stack's, the box's, the cluster's or another chat's.
    assert_eq!(containers_kept(Some(&inv), "chat-a", false), ["mine (running)"]);
    assert!(containers_kept(None, "chat-a", false).is_empty());
    let clear = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
    assert!(clear.find("teardown::chat(").unwrap() < clear.find("containers_kept(").unwrap(), "asked once everything else ended");
}

#[test]
fn a_clear_with_the_vm_asleep_never_wakes_it() {
    let (inv, probe) = two_chats_rows();
    let before = Listed { apps: vec!["app:chat-a/vite".into()], ..listed_rows(Some(&inv), "chat-a") };
    let calls = probe.calls();
    *probe.engine.lock().unwrap() = vm::EngineState::Sleeping;
    assert_eq!(rows_gone(Some(&inv), &before, &[], true), ["app:chat-a/vite"], "the VM's rows stay saved until it is up");
    assert_eq!(probe.calls(), calls, "a sleeping VM was asked for its rows");
    assert!(inv.snapshot("service").unwrap().stale, "and they are listed again then");
    let body = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
    assert!(body.find("vm_asleep(").unwrap() < body.find("rows_gone(").unwrap(), "the VM's state is read first");
    // No VM on this PC at all: the apps alone.
    assert_eq!(rows_gone(None, &before, &[], true), ["app:chat-a/vite"]);
}

#[test]
fn clearing_a_never_opened_sandbox_asks_the_vm_nothing() {
    let body = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
    let plain = body.find("if !blocking(move || folder.is_dir()).await? && programs::of(conv_id).is_empty() {").expect("clear checks the sandbox exists");
    let ended = body.find("teardown::chat(").unwrap();
    assert!(plain < ended, "the no-sandbox answer comes before teardown (which asks the VM for the box)");
    let answer = &body[plain..ended];
    assert!(answer.contains(r#"json!({"ok": true, "worktrees_removed": [], "could_not_remove": []})"#), "Python's three fields");
    assert!(!answer.contains("box_error") && !answer.contains("vm::"));
}

#[test]
fn an_attachment_link_without_a_chat_is_unchanged() {
    assert_eq!(attachment_url_with(4199, "", "shot.png", Some("s3cret")), "http://127.0.0.1:4199/chat-attachments//shot.png");
}

#[test]
fn without_a_secret_the_link_is_plain() {
    assert_eq!(attachment_url_with(4199, "c1", "shot.png", None), "http://127.0.0.1:4199/chat-attachments/c1/shot.png");
}

#[test]
fn every_method_here_is_in_the_contract() {
    for name in methods().keys() {
        assert!(crate::api::router::in_contract(name), "{name} is not in api_contract.json");
    }
}

#[test]
fn a_reused_shell_goes_back_to_work_first() {
    assert_eq!(from_work("powershell", r"C:\it's\work", "npm ci"), r"Set-Location -LiteralPath 'C:\it''s\work'; npm ci");
    assert_eq!(from_work("bash", r"C:\box\work", "npm ci"), "cd -- C:/box/work && npm ci");
    // A reused Linux box shell goes back by the box's path, never the host's.
    let host = r"C:\ProgramData\UEFN-Ducky-S-1\sandboxes\c1\work";
    assert_eq!(start_line(true, true, "bash", host, "echo hi"), vm::shell::from_work_in_box("echo hi"));
    assert!(!start_line(true, true, "bash", host, "echo hi").contains("C:"));
    assert_eq!(start_line(true, false, "bash", host, "ls"), from_work("bash", host, "ls"));
    assert_eq!(start_line(false, true, "bash", host, "ls"), "ls", "a new shell starts in work/ already");
}

#[test]
fn a_port_a_program_tree_listens_on_is_its_own_and_no_other() {
    let listening = BTreeMap::from([(7, vec![4300, 4301]), (99, vec![5000])]);
    assert_eq!(ports_owned(vec![4301], &[5, 7], &listening), vec![4301, 4300], "given first, then the rest it binds");
    assert_eq!(ports_owned(vec![4302], &[5, 7], &listening), vec![4300, 4301], "a handed-out port nothing bound is not its");
    assert_eq!(ports_owned(vec![5000], &[7], &listening), vec![4300, 4301], "another tree's port is not its");
    assert_eq!(ports_owned(vec![], &[], &listening), Vec::<i64>::new());
}

#[test]
fn a_vm_start_says_what_it_stopped() {
    let told = json!({"started_again": ["shop-web"], "still_stopped": [], "note": "Started again: shop-web."});
    assert_eq!(with_told(json!({"ok": true}), Some(told)), json!({"ok": true, "started_again": ["shop-web"], "still_stopped": [], "note": "Started again: shop-web."}));
    assert_eq!(with_told(json!({"ok": true}), None), json!({"ok": true}), "nothing stopped, nothing said");
}

#[test]
fn a_clusters_opened_port_is_served() {
    assert_eq!(cluster_ports(&[json!({"local": 8080}), json!({"local": null}), json!({"local": 70_000})]), [8080]);
}

#[test]
fn a_start_gets_the_saved_variables_and_its_own_win() {
    let git = vec![("GIT_AUTHOR_NAME".to_string(), "Ada".to_string()), ("MODE".to_string(), "saved".to_string())];
    let mut given = Map::from_iter([("MODE".to_string(), json!("mine"))]);
    assert!(add_saved(&format!("no-keys-{}", crate::api::uuid4()), &mut given, git).is_empty());
    assert_eq!((&given["MODE"], &given["GIT_AUTHOR_NAME"]), (&json!("mine"), &json!("Ada")));
    // A key must never stand in an argument: those are recorded and shown.
    let body = body_of("async fn launch(");
    assert!(body.find("fill(arg, &given)").unwrap() < body.find("add_saved(").unwrap());
}

#[test]
fn an_opened_port_is_served() {
    let opened = |chat: &str| if chat == "c1" { vec![61544, 18080] } else { Vec::new() };
    assert_eq!(served("c1", vec![4300], vec![18080], opened), [4300, 18080, 61544], "each once");
    assert!(body_of("async fn served_ports(").contains("publish::open_ports(chat)"), "the list the relay asks too");
}

#[test]
fn a_closed_port_is_not() {
    let open = std::cell::RefCell::new(vec![61544]);
    let ask = || served("c1", vec![4300], Vec::new(), |_| open.borrow().clone());
    assert_eq!(ask(), [4300, 61544]);
    open.borrow_mut().clear();
    assert_eq!(ask(), [4300], "gone with the next question");
}

#[test]
fn another_chats_port_is_not() {
    let opened = |chat: &str| if chat == "c2" { vec![61544] } else { Vec::new() };
    assert!(served("c1", Vec::new(), Vec::new(), opened).is_empty());
    assert_eq!(served("c2", Vec::new(), Vec::new(), opened), [61544]);
}

#[test]
fn ports_fill_arguments() {
    let values = Map::from_iter([("PORT".to_string(), json!("8123"))]);
    assert_eq!(fill("--port=%PORT%", &values), "--port=8123");
}

#[tokio::test]
async fn a_shell_sitting_in_a_sandbox_goes_before_its_folder_and_no_other_shell_does() {
    let base = std::env::temp_dir().join(format!("ducky-box-shells-{}", crate::api::uuid4()));
    let (sandbox, other) = (base.join("box"), base.join("other"));
    std::fs::create_dir_all(sandbox.join("work")).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let api = Api::new(Arc::new(crate::store::http::Repos::new(base.join("data"))), HashMap::new());
    let (work, elsewhere) = (sandbox.join("work").to_string_lossy().into_owned(), other.to_string_lossy().into_owned());
    let inside = MANAGER.spawn(&api, "bash", &work, "sandbox", false, "chat-box-shells", false, false, true, &[]).await;
    let outside = MANAGER.spawn(&api, "bash", &elsewhere, "sandbox", false, "chat-box-shells", false, false, true, &[]).await;
    let (inside, outside) = (inside["session_id"].as_str().unwrap().to_string(), outside["session_id"].as_str().unwrap().to_string());
    // Its prompt is out: a process opens its current folder as it starts, a moment after
    // the spawn returns, and only then does Windows hold the folder.
    for _ in 0..100 {
        if MANAGER.get(&inside).is_some_and(|shell| !shell.tail(200).is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(MANAGER.get(&inside).is_some_and(|shell| shell.is_alive()), "the shell in the sandbox runs");
    if cfg!(windows) {
        // The bug (Dec 12 2026): Windows keeps a folder that is a live shell's current folder.
        assert!(!paths::remove_tree(&sandbox).is_empty(), "work stays while its shell runs");
    }
    // teardown's own rule for a chat's terminals (Dec 12 2026: `sandbox_clear` answered
    // could_not_remove [work] until that terminal was closed by hand).
    let (closer, folder) = (Arc::clone(&api), sandbox.clone());
    let shells = blocking(move || MANAGER.close_where(&closer, |cwd| teardown::is_chats(cwd, &folder))).await.unwrap();
    for _ in 0..50 {
        if shells.iter().all(|shell| !shell.is_alive()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(paths::remove_tree(&sandbox), Vec::<String>::new());
    assert!(MANAGER.get(&inside).is_none(), "the shell in the sandbox is closed");
    assert!(MANAGER.get(&outside).is_some_and(|shell| shell.is_alive()), "a shell elsewhere keeps running");
    MANAGER.kill(&api, &outside, false);
    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn the_latest_launch_of_each_name_wins_in_first_seen_order() {
    let events = [json!({"kind": "launch", "name": "a", "at": 1}), json!({"kind": "launch", "name": "b", "at": 2}), json!({"kind": "launch", "name": "a", "at": 3})];
    let got: Vec<(String, i64)> = launches(&events).into_iter().map(|(name, e)| (name, e["at"].as_i64().unwrap())).collect();
    assert_eq!(got, vec![("a".into(), 3), ("b".into(), 2)]);
}
