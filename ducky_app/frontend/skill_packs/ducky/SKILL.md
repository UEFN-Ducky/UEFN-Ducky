---
name: ducky
description: "UEFN-Ducky control panel — setup, IDE hookup, Skills studio, chats"
license: Ducky Source-Available License v1.0
metadata:
  label: UEFN Ducky
  version: 48
  managed_by: uefn-ducky
  author: UEFN-Ducky
  copyright: Copyright 2026 UEFN-Ducky
  allow_redistribute: true
---

# UEFN-Ducky — the app

UEFN-Ducky is a control panel for Windows and Linux (x86_64 and arm64) that bundles an MCP server. The panel
manages IDE hookup, chats, skills, and Verse files; the MCP server bridges AI
agents to a listener running inside the UEFN editor (port 4200).

This skill covers **using the app** — where things live, setup, and recovery.

Save/Yes popup locking MCP: Ducky presses Save on it automatically while a tool
waits; if the editor still reports busy, call `dismiss_uefn_modal` (Ducky host).

## Where things live

- **Skill packs:** `%LOCALAPPDATA%/UEFN-Ducky/skill_packs/<pack>/SKILL.md` +
  `references/` (standard Agent Skills folders). On Apply they deploy to
  `~/.claude/skills/`, `~/.cursor/skills/`, and each IDE's `<config dir>/skills/`.
- **Panel settings:** `%LOCALAPPDATA%/UEFN-Ducky/panel_settings.json`.
- No Ducky side-files go in the UEFN project except `.ducky/**` (tests, tasks)
  and Ducky's managed `Content/Python/init_unreal.py` (listener boot — auto
  written on project open). **Never delete that init.** Do not add any other
  `.py`. `execute_python` is in-memory only. Scratch / captures / memory →
  `%LOCALAPPDATA%/UEFN-Ducky/`.

## Loading skill references (hard rule)

When the UEFN MCP server is available, load pack detail with
`skill_read_subskill("<pack_id>", "<id>")` only.

Not sure which pack or file covers the task? `skill_search("<what you need>")` searches
every pack (UEFN Ducky's own, yours, Store and plugin packs) down to single `##`
sections and returns the exact `skill_read_subskill(..., section="...")` call to read
just that part. `skill_search(..., kind="tools")` does the same for tools.

**Never** use the IDE Read/open-file tool on `~/.claude/skills/**`,
`~/.cursor/skills/**`, or `references/*.md` under those trees — Cursor treats
them as outside the workspace, permission prompts fail, and the same content
is already served by MCP. After a Read error on those paths, do **not** retry
Read; call `skill_read_subskill` instead.

## Setup & IDE hookup

- **Listener:** open the UEFN project; the panel should read "Listener online"
  (port 4200). If the panel is closed, launch `UEFN-Ducky.exe`.
- **IDE hookup:** Settings → MCP → Apply merges the `uefn` MCP server into the
  IDE config (Cursor, Claude Desktop, Antigravity) and deploys every skill pack
  as a standard skill folder.
- **Skills studio, MCP plugins, per-chat toggles:** see the `panel_guide`
  reference.
- **Build your own desktop plugins:** see **Plugins** below.
- **Custom Verse templates** (single file or multi-file system packs in AppData):
  `skill_read_subskill("ducky", "verse_templates")` then `ducky_verse_template_*`.
  Never edit Store `verse_template_*` packs.
- **Open/close UEFN, private version, memory calculation:**
  `skill_read_subskill("ducky", "publish_private")`. Reopen the current island
  with `ducky_restart_uefn` (`-ValkyrieProject=`, then wait until connected).
  Private version is Project → **Upload to Private Version...**. Memory
  calculation is Project → **Launch Memory Calculation**, and only after the
  Launch Session menu is **Launch on this PC**. Copy the code, send it, then
  press **OK** on `Private version has been created!`.

## After an EXE update / reinstall / UEFN reopen

**Automatic** — no Settings → Apply needed:

1. **Launch the new EXE (or any IDE MCP reconnect)** → `ship_newest_everywhere` copies the listener to AppData, upgrades shipped skill packs into Cursor / Claude / Antigravity **and** AppData (used by the in-panel UEFN-Ducky agent), and rewrites each IDE's `uefn` MCP entry to this EXE. Old chats pick up new rules, skills, and tools on the next send.
2. **UEFN comes online while the panel is open** → same ship runs again (offline→online).

If UEFN was already open with an old in-memory listener, call `reload_listener` once so it loads the AppData copy just shipped. If still stuck, stay on `workspace_*` / `ducky_get_status`. Do not restart the editor to refresh a stale listener. Reopening the current island is `ducky_restart_uefn` (see `publish_private`).

### What auto-updates vs what is preserved

| Updates | Never overwritten |
|---------|-------------------|
| Shipped skill packs (`uefn`, `ducky`, …) when bundled version is newer | Custom / Skills-studio packs you created |
| IDE skill folders tagged `managed_by: uefn-ducky` | Your own skill folders (no managed tag) |
| `mcpServers.uefn` bridge command/args | Other MCP servers (`im-hungry`, etc.) |
| In-editor listener source in AppData | `panel_settings.json`, credentials, chats, custom duckies, personalities |

User skill edits that **bump the pack version above** the bundled version are kept.

## Quick helpers

A Claude Code chat can send a `quick-helper` (its `Agent` tool): a small agent that only reads and
answers in a few lines, so what it read stays out of the chat. For a question that means searching
many files or pages, at most three at once; never for edits, commands, builds or UEFN. The person
sees each one in the chat and the sidebar and can stop it. When and how, with examples:
`skill_read_subskill("ducky", "quick_helpers")`.

## Other duckies, lanes and messages

Delegating, group swarms, write lanes, changesets and
agent-to-agent messages: load `skill_read_subskill("ducky", "groups_and_lanes")`.
In short: reuse a seated member (`ducky_group_members` → `ducky_send_chat_message`)
before adding one (`ducky_spawn_chat(…, group_id=…)`), recycle a bloated member with
`ducky_recycle_member`, split parallel writes into lanes first, and never re-spawn
after a timeout: the reply arrives as a `[ducky:agent-message]` turn.

## Ask the user (inline questionnaire)

**HARD:** path forks / "Your call" / A–B–C / wait-vs-proceed → call
`ducky_ask_user(questions=[{id, prompt, options:[{id,label,description}]}])`.
Never dump those choices as plain chat text — a questionnaire docks above the
composer until answered. Floor tool (always in tools[]). Batch up to 8 questions
per call.

## Plans (outline tree)

Multi-step work uses `ducky_create_plan` — never a prose Fix plan. Field roles:
`overview` = short summary; `body_markdown` = description; `nodes` = JSON array.
Follow the app `PLAN_PROTOCOL` (Diagnose → Fix → Verify; tick
`ducky_plan_update_node`). Templates: `ducky_list_plan_templates` /
`ducky_instantiate_plan_template` (try `verify-loop`). Settings → Plans has
Templates | Project Plans. Plan mode: outline only. Agent mode: follow and
check off.

Before a plan of more than a few steps, a team plan, or fix steps after a failed
test: load `skill_read_subskill("ducky", "planning")`. It has the step format
(Why, Files, Do, Watch out, Tests, Done when, Example), what to schedule first
(a thin live run, a compile check on every target, what the machines support),
how to keep outside sites from blocking the PC (one shared download cache, our
own mirror for pinned files),
and the plan tools' traps (`body_markdown` and `after` replace).

### Team plans

Team members use Ducky's tools only. They edit every file, in any of the
person's Ducky projects, with Ducky's `workspace_*` edit tools, and never by
running a script or command that rewrites them. Builds, tests and git changes
run in a Ducky terminal (`ducky_terminal_open`, then `ducky_terminal_run`), where
the person can watch and stop them.

A team works like a main agent with sub-agents. The lead seats members from the
existing ducky profiles (`ducky_list_duckies`; a team never creates or duplicates
a profile) and writes ONE main plan with one sub plan per member: a section
assigned to that member's chat (or group) id, its points inside. Assigning a sub plan starts its member: Ducky sends it the
whole sub plan as one task, and starts it again when its turn ends with points
left (twice, then it waits for the plan to move). Members work alone, on the
code, and send no messages (Ducky refuses them). A member that must change course
now hears it from its lead: `ducky_agent_send(to=…, urgent=true)`; every other
change goes in the plan. Never wait on another agent:
each member works in its own `sandbox_worktree` of `main`. No branches: push to
main (commit in your worktree, `git pull --rebase origin main`, then from a
terminal in the project folder `git push origin <commit>:main`). Build
points run no test suites, builds or live panels; one final test phase, whose
`after` lists every build step, runs everything once. A team that renders or
builds plans at most two heavy programs at once on a PC with 64 GB, one on less,
and seats fewer members instead of letting ten wait. A build point is done when
its change and its tests are written, committed and pushed; checks the member's tools can't do (change-ledger
read-backs, live panel captures, the person's own files) go in the point's notes
and the point is ticked anyway. Only when the code itself can't go on does a
member end its turn with one line `BLOCKED: <what it needs>`; the lead is told
once, decides once (a point for whoever can give it, or `ducky_ask_user` when only
the person can), and is not told again until the plan changes. A member blocked
again without finishing a point is put to the person. Every point ends finished:
tick `completed` when Done-when is met, or cross out `cancelled` with the reason. Set the notes (`body_markdown`)
and status in one `ducky_plan_update_node` call, preserving the original notes;
members need no chat_id, the edit lands in the team's plan. A sub plan completes
itself when its last point does, and that is when the lead hears about it, with
the notes. `after` = ids of steps or sub plans that must finish first. Adding a
step needs no pause; content, moving and deleting steps require pausing the plan.
The lead never dispatches, resumes or chases members by message (Ducky refuses a
lead's message to a member with plan work); a bug the person reports becomes one
point in the right sub plan. When nothing in its plan can move on its own for
two idle minutes, the keeper wakes the lead; three wakes that change nothing park
it until a step moves or a member works.

## Show the user (Show me)

When the user asks where something is or how to find or open it (a setting, a
plugin, a button, a workflow node), or you tell them what to click: show it with
`ducky_ui_show` (it takes them there, highlights it with a popup, and the chat
keeps a Show me button); several things in order go in one call's `steps` (Back /
Next in one popup). Load `skill_read_subskill("ducky", "guided_ui")` for the
routes and target ids (Settings tabs, Store plugins, Workflows, chat box).

## Change Ducky's look (Appearance)

Do it yourself; never send the person to Settings → Appearance. `ducky_appearance_get` returns
the current look plus every theme, effect, skin and sound you can pick. `ducky_appearance_set`
changes any part (the five base colors, any CSS variable such as radius, fonts and sizes,
status colors, the effect, the skin, sounds); "" puts a value back. `ducky_appearance_profile`
lists, activates, saves (`save_as`), renames and deletes themes. A new theme with its own
effect or skin is a plugin (`appearance.profiles` / `.effects` / `.skin`, see `plugin_look`
§ 6): build it, then activate it. Refused only while the person has Change Ducky Settings off.

## Videos and the code behind them

A YouTube link: `web_video(url)` reads its transcript, chapters and description;
`overview=12` and `frames=[seconds]` save frames you open with `view_image`. Never ask
the person to paste a transcript. Names, repos and PR numbers seen on screen lead to
the real code with `web_github` (search, repo, pr, read). Load
`skill_read_subskill("ducky", "web_research")` for the full recipe; it also says how to
research a question and write a report with a link beside each claim.

## Sandbox: try, build, run, verify

Every chat has a sandbox (`sandbox_open`): its own work folder and profile folders where you
download, install, build, run and study programs without touching the project or the person's
profile. All scratch work goes there; a file you only read, write or look at needs no sandbox, the
`workspace_*` tools do that. Look at `sandbox_stats` before a program that needs more than 2 GB
(Blender, a compiler, many browsers, a local AI model) and stop it when you won't need it for a while. "Done" means the tests that cover the change passed. Build
and run a copy in the sandbox only when no test can show it works (`sandbox_look`, `browser_open` +
`browser_capture`, `sandbox_mcp`); a full Ducky EXE build only for window, startup or packaging
changes. Then commit and push from the project. Never deploy. Load
`skill_read_subskill("ducky", "sandbox")` for the recipes (a Ducky test build included).

## Ducky feels slow

When the person says Ducky, the PC or UEFN is slow or laggy: `ducky_health()` first, explain its
findings in plain words (say when it is not Ducky), then `ducky_self_care(action=...)` for what
Ducky can fix. `skill_read_subskill("ducky", "self_care")`.

## Workflows

Building, changing, explaining, running or organizing a workflow: load
`skill_read_subskill("ducky", "workflows")` first. It covers the editor, the
graph shape, every workflow tool, locks (never change a locked node or group
without the user's OK) and how to show the user on the canvas as you work
(`save_workflow` frames what changed; `show_workflow` points at parts with a
caption).
Image, 3D and character pipelines (prompt to picture to 3D to rig to animations
to UEFN) are workflow nodes too; their paid steps need the user's OK first.

## Plugins (extend the app yourself)

Any new tab, panel, dock, tool, workflow node, theme or other app feature is a
desktop plugin built with `ducky_plugin_*` only. **Always load
`skill_read_subskill("ducky", "ai_plugins")` first**: it has the path, the hard
rules and a complete plugin, and says which of these to load next:

| Reference | When |
|---|---|
| `plugin_look` | Any panel, dock, editor or theme: the UI kit, the app's layout (floating side panels, pill tabs, icon choice rows), every Appearance variable, panel states |
| `plugin_data` | The plugin stores anything; Local or one shared space; `sensitive` |
| `plugin_publishing` | Sharing through the Store, licenses, what compiles |
| `plugin_platforms` | Code that runs on Windows and Linux, a build for each platform, Linux build fixes |
| `plugin_testing` | Trying each change, the test at the end, reading errors |
| `plugin_known_problems` | Before you say it's done |
| `plugin_examples_ui` | Dashboard tab, dock, file editor, theme |
| `plugin_examples_tools` | Tools only, workflow nodes and templates, settings and secrets, connection checks, shared data |
| `plugin_examples_uefn` | Verse templates, UEFN listener tools, Blender and Meshy pipelines |
| `plugin_examples_app` | Image generators, AI providers, sounds and hooks, walkthroughs |

**General storage** (Ducky Account → Storage, under Workflows) holds anything the person
wants kept: files, notes, JSON, by name and folder, synced with Your team. "Save it to General
storage" → `ducky_storage_put`; read with `ducky_storage_list` / `ducky_storage_get`. Plugins
use `api.storage` (`plugin_data` § General storage).

**HARD:** `ai_plugins` starts with the fast loop: every change is one `ducky_plugin_apply`
(many files, installed and tried at once), every new function one `@api.action`. Load only
the references the work touches (a new plugin: `plugin_data`, `plugin_look`,
`plugin_known_problems`), once, and for a new plugin
**always ask the person Team or Local only** (`ducky_ask_user`, never your own guess).
A team plugin is multiplayer and source-control ready the moment you finish it:
`ai_plugins` rule 15 is the checklist.

The rules every plugin follows: `ducky_plugin_list` first and never glob or shell
AppData; search `ducky_find_tools` and reuse tools with `api.call_tool`; an
`@api.action` for every user action (tool, panel call and workflow node in one); the UI kit
and Appearance variables only (never color literals); data only through `api.data`; test
and read errors before you say it's done; share only through the Store (the publishing
tools come with the Ducky Account plugin; `plugin_publishing`). Never git-clone a Store plugin,
never edit the EXE, never `ducky_skills_create_pack` unless they asked for a skill
pack.

For driving UEFN itself (devices, Verse, wiring), follow the **UEFN MCP** skill —
this pack is only about the app.
