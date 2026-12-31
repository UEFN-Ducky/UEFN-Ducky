---
description: "Sandbox: a private workspace per chat to download, install, build, run and study programs, verify a change end to end (a Ducky test build included), and show sandbox web apps in the Browser tab"
metadata:
  order: 4
  label: "Sandbox: try, build, run, verify"
  default_enabled: false
  load_condition: "Trying a library, program or repo; reproducing a bug; building or running something; verifying a change before commit; testing a build of Ducky or a plugin; anything that needs a scratch folder"
---

## What a sandbox is

Every chat has its own sandbox: `sandbox_open()` shows it. It has a `work` folder (clones,
worktrees, builds), `downloads`, and its own profile folders: programs started in it get
their own `%USERPROFILE%`, `%APPDATA%`, `%LOCALAPPDATA%`, `%TEMP%` and pip/npm/uv caches, so
nothing lands in the person's real profile. Ducky's file tools read and write it without
approval cards; nothing in it shows as a project change.

Use it for ALL scratch work: never the project, never the OS temp folder. A file you only read,
write or look at needs no sandbox: `workspace_*` and `view_image` do that.

- **Packages and downloaded programs run only here**, never on the person's PC, also with Allow
  everything. A terminal outside the walls refuses `npm ci`, `pip install`, `npx -y`, `curl … | sh`
  or a saved `.exe` / `.zip`, and its package managers are offline: `ENOTCACHED` there means "do it
  in the sandbox", not "no internet". A project's packages: `sandbox_worktree`, then `sandbox_run("npm ci")`.
- **Heavy programs are shared and stopped, not one per agent.** Before a program that needs more
  than 2 GB (Blender 2 to 6 GB, a compiler, many browsers, a local AI model), look at
  `sandbox_stats()`: it shows your use and one number for all other sandboxes. Little memory
  left: wait, or make the job smaller. Not needed for a while: `sandbox_stop(pid)`; starting it
  again costs less than keeping it. In a team, the lead's plan says how many run at once.
- Commands and programs ask first (one card), unless the chat chose "Allow sandbox commands".
- Never runs in a sandbox: admin, system installers (msi, winget), registry/PATH changes,
  scheduled tasks, releases/publishes/deploys, git push. A sandbox ends at a report; commit
  and push happen in the project, deploys are the owner's.
- The person sees each sandbox in the Sandbox tab (Apps menu, Open Sandbox): logs, a terminal,
  start, stop, delete. Send them there instead of pasting logs: `ducky_ui_navigate("sandbox", item_id=<chat id>)`.
- A walled window app has no clipboard and can't send keys to other windows.
- The shared Rust build folder is only used by a sandbox that holds a worktree. Never run code you
  don't trust in such a sandbox: use `sandbox_run(image=…)`, or clone it in another chat.
- Stacks, networks, Kubernetes: `skill_read_subskill("ducky", "sandbox_projects")`. Memory and CPU: `"sandbox_limits"`.
  From a Docker command to Ducky's way: `"sandbox_from_docker"`.

## How your sandbox is walled

`sandbox_open()` answers `walls`, and the walls are real: read it before you run anything.

- `walls: native`: programs reach only the sandbox, read-only toolchains and the internet. The
  person's files, other projects, their profile and their saved logins are out of reach.
- `walls: vm`: you are in Linux, in a container in Ducky's Linux VM. Use bash and install tools
  with `apt-get`; there is no `.exe`, no PowerShell and no window capture.
- `walls: false`: commands are refused. Tell the person the reason in `walls_why` (it names the
  fix) and do not look for a way around it.

Report what the backend in use actually blocks and any exception it lists; never claim more.
Host credentials stay out: never copy a token, key or login into the sandbox, and never ask the
person for a registry token in chat.

- **Ports:** a server is reachable only on the ports `open_ports` names. A page reaches its API
  through relative URLs or the dev server's proxy, never a hard-coded `localhost:<other port>`.
- **Local servers on Windows:** inside native walls loopback is closed: a server you start is not
  reachable, and the answer says `NO_NATIVE_RELAY`: "This sandbox's servers can't be reached from
  outside its walls on Windows. Allow local servers for this sandbox in the Sandbox tab (weaker
  walls), or use a VM sandbox." Only the person can switch on 'Allow local servers', for one
  sandbox (Apps menu, or Sandbox tab > Walls). Never try to switch it on and never ask through an
  Allow card: tell them in one sentence where the switch is and that it weakens that sandbox's
  walls (amber badge). With it on, Ducky's own API still answers 401: never look for its secret.
- **Other local servers:** Linux walls close loopback too. On macOS loopback (and the LAN) stays
  open, so servers already running on this PC are reachable. That is a gap, not permission: don't use them.
- **The shell on Windows:** Git Bash can't start inside the walls. A walled terminal and
  `sandbox_run` answer with the shell they used (`powershell` unless the answer names `sh`):
  write the command for that shell. `ping` doesn't work inside the walls (ICMP is blocked):
  check a port over TCP instead.
- **Git:** clone code you don't trust (`sandbox_clone`) instead of making a worktree. In a
  worktree, commit only: fetch, push, deleting branches and `git gc` run in the project.
- **'Access is denied':** run it again as `sandbox_run(command, trace=true)`; the trace names
  the path or port the wall stopped. Playwright and Electron inside the walls need `--no-sandbox`
  (their own renderer sandbox can't nest); WebView2 needs nothing.
- **Socket cap:** a sandbox program (an app, a command or an MCP server) whose processes hold more than 1,500 network sockets at once is stopped: a connection loop runs Windows out of ports and takes the PC down. A connection inside the sandbox counts twice (both ends): keep a load test under 700 connections at once; through Ducky's relay one port takes 64.
- After "[Sandbox] Stopped … network sockets": find the loop (a client that reconnects without closing, a server that calls itself) before you launch it again.

## Containers and images

Never `docker`, `podman` or `kubectl` in a terminal: walled code never talks to a container
engine. Run in an image with `sandbox_run(command, image="<image>")` and build one with
`sandbox_image_build`. The first image run sets Podman up by itself; just wait for it.

## Tools

- `sandbox_setup(runtime)`: node, python (3.12 via uv), uv, git. Portable, pinned, checked; once per PC.
  `dotnet` on Windows first shows the person Microsoft's terms on a card; nobody else can agree to them.
- `sandbox_clone(repo, ref)`: a public repo into `work`. `sandbox_fetch(url, sha256)`: one file into `downloads`.
- `sandbox_worktree(repo_path, commit, copy=[...], copy_from=...)`: a clean checkout of one of
  the person's projects at a commit (no other chat's uncommitted files), plus listed ignored files.
- `sandbox_run(command)`: a command that finishes (install, build, test) in the sandbox terminal.
- `sandbox_launch(program, args, ports=[...], env={...}, files={...})`: something that keeps
  running (a server, an app, a test Ducky). `ports` names env vars that each get a free port;
  `%PORT%` in args becomes that port. `files` writes settings files first. Stopped with its whole tree by `sandbox_stop` or when Ducky closes.
- `sandbox_look(pid, capture=true)`: alive, memory, CPU, listening ports, output, windows, a picture of its window.
- `sandbox_http(port, method, path, body)`: its own local web API. `sandbox_mcp(command|url, calls=[...])`: its MCP tools.
- `browser_open("localhost:<port>")` shows a sandbox web app in Ducky's Browser tab, beside the chat;
  `browser_capture()` saves a picture of it (`width=375` for a phone), `browser_read()` its text,
  `browser_look` / `browser_type` / `browser_click` use it (sandbox pages only). They are Browser
  plugin tools: call them as `ducky_call_tool("browser_open", {"url": "localhost:<port>"})`.
- Files: `workspace_write_file` / `workspace_edit_file` with the sandbox's absolute path (the
  `work` folder from `sandbox_open`). No approval card, nothing in the Changes tab.
- A program that may not exit by itself (a headless browser, a watcher) runs as
  `sandbox_run("timeout 60 <command>")`. On a timeout the sandbox stops what it left running.
- `sandbox_stop(pid)`, `sandbox_clear()`: stop, or delete everything (worktrees removed too).

## Cleaning up, and keep notes

Clear your sandbox when its work is done (`sandbox_clear()`): committed work is in the repo,
so nothing is lost. Ducky also sweeps by itself every half hour:

- **6 hours unused:** the sandbox's build folders go (`temp/cargo-target` and every `target` folder
  marked as a cache). Its code stays.
- **2 days unused:** the whole sandbox goes.
- **Under 50 GB free on the disk:** 1 hour and 12 hours.
- **Shared Rust build folder over 40 GB:** emptied when no sandbox program runs and no build wrote
  to it for half an hour.
- **Never swept:** a sandbox with a live keep note, one a program or command runs in, one whose
  chat was used in that time, one whose chat has containers, a stack or a cluster, and one with code
  saved nowhere else (not committed, not pushed, on no branch): there only the build folders go.
- The sweep never touches containers, volumes, clusters or the person's saved variables.

A sandbox that must outlive your work (a guard or a release still running, a build the person
waits on) gets a keep note: `sandbox_disk(keep="the release guard runs from here until the deploy ends", hours=6)`.
24 hours when not given, 168 at most; `sandbox_disk(release=true)` takes it away.

`sandbox_disk()` lists every sandbox on the PC: size, chat title, hours unused, programs, keep
note and what the next sweep does to it, plus the shared build folder and the free space. Read it
before you delete another chat's sandbox, and to answer "what fills my disk?". A sandbox with a
keep note is that chat's: tell the person its reason instead of deleting it.

Open every picture with `view_image(path)` and describe what you see.

## Build a web page or app

Hold it to the bar a good designer would, then use it like a person before you call it done:

- Light and dark: colors as CSS variables, switched by `prefers-color-scheme`.
- Real content for its subject (names, prices, hours, one small true detail), drawn SVG icons,
  never emoji as icons. Links and buttons do what they say.
- Forms: a message under each field it rejects, a visible result on success, nothing really sent
  without a backend.
- Phone: one column at 375 px, no sideways scroll. Check with `browser_capture(width=375)`.
- Test: `browser_look` → `browser_type` each field → `browser_click` the button → `browser_look`,
  and once with the form empty. `browser_type` says when the text didn't arrive: then ask the
  person to bring the Browser tab forward and try once more.
- Report what you checked with the pictures, and anything you could not check.

## Verify a change before you push

"Done" means the tests that cover the change passed. In Ducky's own repo
`py -3 ducky_app/impacted_tests.py --list` names them for Python, the window and Rust (`--run` runs
them, Rust only with `--rust`). Run them first; only when no test can show
the change works (a web app or UI with no test, an API with no client test), check it live:

1. Commit nothing yet. `sandbox_worktree(repo_path=<project>, commit="HEAD")` if the change is
   committed locally, else build from the project itself only when it is the one thing changed.
2. Install and build in the sandbox: `sandbox_run("npm ci && npm run build")`, `sandbox_run("uv venv && uv pip install -e .")`.
3. Start it: `sandbox_launch("npm.cmd", ["run", "dev", "--", "--port", "%PORT%"], ports=["PORT"], cwd="<worktree>")`
   (most dev servers read `PORT`; check the project's docs).
4. Check it the way a person would: `browser_open("localhost:<port>")` + `browser_capture()` +
   `browser_read()` for web apps; `sandbox_look(pid, capture=true)` for desktop apps;
   `sandbox_http` / `sandbox_mcp` for APIs; the test suite with `sandbox_run`.
5. Report what you checked, each with its evidence (the picture, the output lines).
6. `sandbox_stop()`. Then commit (named files only) and push from the project. Never deploy.

## Ducky test build (UEFN Ducky itself)

Only for window, startup or packaging changes that tests can't cover: a build takes 15-30 min.
Run it in the background with a time limit and never poll it in a loop. To check such a change
in a real app, beside the person's running Ducky:

1. `sandbox_worktree(repo_path="<UEFN-Ducky checkout>", commit="HEAD", name="ducky-test",
   copy_from="<the release checkout, e.g. ducky-rel>", copy=["build/ffmpeg-bundle", "build/search-model",
   "ducky_app/backend/uefn_plugins/store_signing_key.json", "ducky_app/frontend/ui_web/web/public/draco",
   "ducky_app/frontend/ui_web/web/public/verse-workflow", "ducky_app/frontend/ui_web/web/src/verse-editor/lang"])`.
2. `sandbox_run("cd ducky-test/ducky_app/frontend/ui_web/web && npm ci --prefer-offline", timeout_s=900)`, then
   `sandbox_run("cd ducky-test && <the repo's .venv python> build/build_exes.py", timeout_s=3000)` (15-20 min; it bumps the
   version only inside the worktree).
3. Plugins under test: copy their folders into `appdata/Local/UEFN-Ducky/uefn_plugins/<id>/` (workspace tools).
4. `sandbox_launch("ducky-test/dist/UEFN-Ducky-<v>/UEFN-Ducky.exe", ports=["UEFN_DUCKY_PANEL_PORT", "UEFN_DUCKY_PORT"],
   env={"DUCKY_SKIP_LICENSE_GATE": "1"}, files={"appdata/Local/UEFN-Ducky/panel_settings.json":
   '{"enabled_uefn_plugins": [...], "trusted_local_uefn_plugins": [...], "web_access": "on", "first_run_setup": "done",
   "welcome_ducky_offered": true, "starter_llm_gateways_seeded": true}'})`. Its panel API is on
   UEFN_DUCKY_PANEL_PORT minus one; its window opens on the person's screen.
5. Make a chat: `sandbox_http(<panel port - 1>, "POST", "__panel_api/create_conversation", {"args": {"folder_id": ""}})`.
   Drive it like an IDE agent does: `sandbox_mcp(command="ducky-test/dist/UEFN-Ducky-<v>/host/UEFN-Ducky-Bridge.exe",
   args=["bridge", "--port", "<UEFN_DUCKY_PORT>"], env={"UEFN_DUCKY_PANEL_PORT": "<port>", "DUCKY_CONV_ID": "<chat id>"},
   calls=[{"tool": "ducky_rename_self", "arguments": {"title": "Test"}}, {"tool": "<the tool you changed>", ...}])`
   (a new chat must call ducky_rename_self first). A plugin changed: copy the new file in, then
   `sandbox_http(..., "__panel_api/reload_uefn_plugin", {"args": {"plugin_id": "<id>"}})`.
6. `sandbox_look(pid, capture=true)` for its window. Report with evidence.
7. Stop it ONLY with `sandbox_stop(pid)`: never its panel API `exit_all` (that closes every Ducky,
   the person's too). Then `sandbox_clear()`.

## Learn a program

`sandbox_setup` the runtime → `sandbox_clone` / `sandbox_fetch` → read its README with the
file tools → `sandbox_run` the install → `sandbox_run("<prog> --help")` → `sandbox_launch` it →
`sandbox_look` / `browser_open` + `browser_capture` / `sandbox_http` → write down what it does,
how it is configured, and what surprised you (`project_memory_append` when it matters later) →
`sandbox_stop` → `sandbox_clear` when the chat is done with it.
