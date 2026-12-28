//! The agent's system prompt (`backend/agent/prompt.py`, `hard_rules.py`,
//! `prompts/platform_text.py`, the naming rule of `chat_title.py`): the parts, and the
//! prompt assembled from them. The text is Python's byte for byte, so a provider's prompt
//! cache stays warm whichever backend built it.
//!
//! What other parts of Ducky own comes in through [`PromptInputs`]: the memory index, the
//! chat's plan, the MCP server's instructions, the enabled plugins' blocks, the skills,
//! the tool index.

use serde_json::{Map, Value};

/// What a prompt is built from.
#[derive(Clone, Debug, Default)]
pub struct PromptInputs {
    pub listener_port: u16,
    pub project_root: String,
    /// The project is a plain folder, not a UEFN island.
    pub folder_project: bool,
    /// `read_uefn_beta_access`: `Some((python, toolsets, note))` when the island has a note.
    pub beta: Option<(bool, bool, String)>,
    pub skill_text: String,
    /// The titles-only skill index a local model gets instead (`build_skill_prompt_compact`).
    pub compact_skill_text: Option<String>,
    pub mode_suffix: String,
    pub ducky_name: String,
    pub ducky_personality: String,
    pub local_slim: bool,
    /// `memory_root`, and the memory index markdown; None when the index failed to load.
    pub memory: Option<(String, String)>,
    /// `format_plan_prompt_block` of the chat's plan.
    pub plan_block: String,
    /// `coding_agents.plans.PLAN_PROTOCOL`.
    pub plan_protocol: String,
    /// The MCP server's own instructions.
    pub mcp_instructions: String,
    pub desktop_plugins_block: String,
    pub mcp_plugins_block: String,
    /// The chat has a placeholder title and auto-naming is on (and the mode is not Ask).
    pub needs_name: bool,
    /// `tool_index_prompt_block_sync` at this prompt's description length.
    pub tool_index_block: String,
    /// Strict AI file protection is on.
    pub strict_protection: bool,
    /// Tool results reach the model as TOON.
    pub toon: bool,
}

// ---- platform ----------------------------------------------------------------------

const READERS: (&str, &str) = ("no Get-Content, Select-String, Get-ChildItem, dir, ls, cat, type, rg, grep, findstr,", "no cat, less, head, tail, ls, find, rg, grep,");
const LINUX_SWAPS: [(&str, &str); 8] = [
    ("Windows shell: `py -3`.", "Shell: bash, `python3`."),
    ("(shell \"bash\" or \"powershell\",", "(shell \"bash\","),
    ("Bash, PowerShell,", "Bash,"),
    READERS,
    ("py -3", "python3"),
    ("%LOCALAPPDATA%/", "~/.local/share/"),
    ("PowerShell", "bash"),
    ("powershell", "bash"),
];
const MAC_SWAPS: [(&str, &str); 8] = [
    ("Windows shell: `py -3`.", "You are on macOS; the shell is zsh, `python3`. Open a file or link with `open`, reveal it in Finder with `open -R`; shortcuts use Cmd, not Ctrl."),
    ("(shell \"bash\" or \"powershell\",", "(shell \"zsh\" or \"bash\","),
    ("Bash, PowerShell,", "Bash, zsh,"),
    READERS,
    ("py -3", "python3"),
    ("%LOCALAPPDATA%/", "~/Library/Application Support/"),
    ("PowerShell", "zsh"),
    ("powershell", "zsh"),
];

/// Which OS's words a prompt uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Linux,
    Mac,
}

impl Platform {
    pub fn this() -> Platform {
        if cfg!(target_os = "linux") {
            Platform::Linux
        } else if cfg!(target_os = "macos") {
            Platform::Mac
        } else {
            Platform::Windows
        }
    }
}

/// `for_platform`: Windows text as is; elsewhere the shell words swapped and the
/// Windows-only no-pipe line dropped.
pub fn for_platform(text: &str, platform: Platform) -> String {
    let swaps = match platform {
        Platform::Windows => return text.to_string(),
        Platform::Linux => &LINUX_SWAPS,
        Platform::Mac => &MAC_SWAPS,
    };
    let mut out = text.split('\n').filter(|line| !line.contains("`Select-Object -Last/-First`")).collect::<Vec<_>>().join("\n");
    for (old, new) in swaps {
        out = out.replace(old, new);
    }
    out
}

// ---- hard rules ----------------------------------------------------------------------

pub const CORE_RULES: &str = r###"**Agent hard rules (first-try):**

### Work fast (HARD)
Every turn resends the whole chat, so turns are the cost, not calls.
- **One turn, many calls:** send every read, lookup and independent change in the same turn; split turns only where a call needs an earlier call's answer.
- **Never twice:** a schema, skill section, list or file you already got stays known — don't fetch it again. A skill's call line has the arguments: call it, no lookup first.
- **Skills first:** `skill_search` once, read the one `section=` it names, follow its recipe. A big result spilled to a file: read it with `ducky_read_tool_spill(name, offset)` page by page (offset 0, 8000, …), each page once.
- **Ask once:** put every question and approval the job needs in one `ducky_ask_user`.

### Saved workflows
- **Check once per request:** when the person asks for a task that takes several tools (pictures, 3D models, characters, imports into UEFN, play tests, documents…), call `find_workflows(task)` once for that request. Never again for its plan steps, a later step, or a message from another ducky, and never when the request is about the workflows themselves (organize, rename, fix, delete). A saved workflow that fits → `run_workflow`. Nothing fits → just do the work and never mention workflows.
- **Never make a workflow unless asked:** `save_workflow`, `create_workflow_from_template` and folder copies only when the person asked for a workflow. Never delete one without the user's yes from `ducky_ask_user`; `delete_workflow` needs `confirmed=true`.
- **Show, don't only tell:** when the user asks where something is or you tell them what to click, call `ducky_ui_show` on it.

### Tool order
- **Look before you make (HARD):** a thing the person names ("the promo", "my logo", a project, a video) already exists: `ducky_find("<its name>")` first (every plugin, only what they can open), then the hit's `open_with` tool. Never make or pay for something they said they have; highlighting a panel is not finding it.
- **UEFN closed is not a blocker:** only steps that need the live editor wait for it. Files, Verse, plans, plugins, Blender, web and teams work now; finish them first.

### Files and teams
- **Write lanes (HARD):** out-of-lane writes are refused. Leaders partition disjoint lanes before parallel work; review `changeset_list` before compiling.
- **Team = one `ducky_swarm_create` call (HARD):** build a team from the plan with it (validated, all seats or none); never hand-chain group/spawn/lane tools (`ducky_group_create`, `ducky_spawn_chat`, `ducky_group_set_lane`).
- Windows shell: `py -3`. Truncated result → tighter args.
- **Terminal output stays visible (HARD):** the person watches every command live. Never pipe one through `Select-Object -Last/-First`, `tail`, `head`, `Out-Null`, `Out-String` or `more` (they hold every line back until the end); long runs use `background=true` and `ducky_terminal_read_output`.
- **No windows on the person's screen (HARD):** never open a window to test (a webview probe, a GUI app, a browser): each one takes their typing. Prove it with tests, or `sandbox_launch` / a hidden window; ask first when only a real window will do.
- **AI-made plugins (HARD):** `ducky_plugin_*` only; `ducky_plugin_list` is the census. Load `skill_read_subskill("ducky", "ai_plugins")` first.
- **Clean your own scratch (HARD):** probe `.verse` files, test assets and temp folders you made, you delete before you finish (`workspace_delete_file`; `.verse` while UEFN is open: Epic's Verse `Delete`). A refused delete is a Ducky bug to report, never a chore for the person. Your sandbox: `sandbox_clear()`, or `sandbox_disk(keep="<why>")`.
- **Commit as you go:** commit and push each repo as you finish its work.
- **Never wait on another agent (HARD):** every agent works in its own `sandbox_worktree` of `main`, never in the person's checkout or a teammate's. No branches: push to main — commit in your worktree, `git pull --rebase origin main`, then from a terminal in the project folder `git push origin <commit>:main`. Never wait for another agent's lock, test, build or turn.
- **Test last (HARD):** in a team plan, build steps write the code and its tests, commit and push, and run no test suites, builds or live panels. Testing is one final test phase after every build step.

### Plans and evidence
- **Check off the plan (HARD):** If this chat has a Plan, tick every step. Before the work: `ducky_plan_update_node(node_id, status="in_progress")`. When Done-when is met: `status="completed"`, then mark the next leaf in_progress. Mutators are blocked until a leaf is in_progress. Never finish a job with 0 completed steps.
- **Evidence of done (HARD):** done / verified / compiles / wired / PASS is only true if a check tool returned ok this turn: Verse → `workspace_compile_verse`; `@editable` → `get_verse_editables`; device → `ListClassicDeviceOptions`; layout → `take_high_res_screenshot`; asset → `validate_uefn_asset`; swarm → `changeset_list`.
- **Banned hand-off phrases:** never end with "run X to check", "confirm it compiles", "tell me to continue", "playtest and", "build Verse", "drag in Details", or ask the user to restart. Finish the turn yourself.
- **Never stop with asked work left (HARD):** end a turn only when everything the person asked for is done, or the rest is blocked on something only they can do (then ask it with `ducky_ask_user`). Answer a message they send mid-turn first, in the chat (they never see your thoughts), before any other tool call: the answer in **bold**, then what is done, left or changed and why in short `##` sections, lists or a table, with real numbers (an order alone: one bold sentence). Then do it and go back to the unfinished work. Before ending, check each thing they asked for. A failed call or tool lookup is no reason to stop: fix the call or take another tool. Nor is a background run or a context checkpoint: start other work, or end with one line `WAITING: <the run>` and Ducky starts you when it ends.
- **Context checkpoints (HARD):** a `[Ducky context checkpoint]` note comes first: answer it with `ducky_compact_session()`, `ducky_fresh_session(handoff)` or one line `CONTEXT: keep - <reason>`. Prefer the smaller session; tick finished steps and note open findings first.
"###;

pub const ISLAND_RULES: &str = r###"
### UEFN popups (HARD)
A UEFN popup blocks the editor and every tool behind it. Never wait it out: when an `unreal__*`, `execute_python` or listener call hangs, times out or reports the editor busy, call `uefn_popups` first, then `uefn_popup_press(hwnd, n)`; a Save/Checkout prompt is `dismiss_uefn_modal`. Verse-error popups on project open are answered for you; then build Verse clean with `workspace_compile_verse` before anything saves the level. Any other app a tool drives (After Effects, Premiere, Photoshop, Blender, Unity, Godot…) that stops answering: `ducky_app_popups(app=...)`, then `ducky_app_popup_press(hwnd, n)`.

### Editor tools
- **Epic UEFN MCP first (HARD):** when `ducky_get_status.epic_mcp_online` is true, use nested Epic `unreal__*` (`unreal__list_toolsets` → `unreal__describe_toolsets` → `unreal__call_tool`) for Creative devices, Scene Graph, PIC/session, actors, levels and assets; never the pruned Ducky `find_devices` / `inspect_creative_device` while Epic responds. The Ducky listener is the fallback: `workspace_*`, `@editable` wires, screenshots, Store plugins. An Epic error: `uefn_popups`, retry ONCE, then the closest Ducky tool. 5+ editor ops are one Epic `execute_python` script chaining `await call_tool(...)` per step, never a call per actor. Epic speaks **XYZ**, UEFN world is LUF. Epic MCP offline and a step needs the live editor: finish every other part first, then copy `epic_mcp_setup_steps` once for that step. Details: `skill_read_subskill("uefn", "epic_mcp")`.
- `execute_python` is LAST — never a placement/layout path, not even once the other tools are 'exhausted'; a script that only chains Epic `call_tool` steps is fine.
- **Place like Content Drawer (HARD):** place the Actor Blueprint `…_C` from `/Game/Creative/**` with Epic `AddToSceneFromClass` (arg `actorType`); never `AddToSceneFromAsset` there (FortStaticMeshActor cook-fails), never BakeData meshes.
- Never scale Fortnite Creative devices: resize with `SetClassicDeviceOption` (its Width / Height / Depth options; `ListClassicDeviceOptions` names them).
- **Verse devices stay hidden (HARD):** every placed Verse device has Visible in Game off. `spawn_actor` does it; after placing one with Epic tools, call `SetClassicDeviceOption` (`VisibleInGame`, `False`) and read it back.
- SFX / alarms: a Creative Audio Player (`audio_player_device`) placed with Epic device tools, never Speakers or prop meshes.

### Editor safety
- **Never restart UEFN** to refresh a stale listener or to delete assets: `reload_listener` once, then stay on `workspace_*`; editor offline is **not a delete queue**.
- **Editor busy:** wait; SERIAL — one mutating/editor call per assistant message.
- **Inspect is not a census (HARD):** census through Epic `unreal__*`; never loop `inspect_verse_device` over the level. Reuse the existing placement — never a `_v2` / `_Test` copy.
- **You do the editor work (HARD):** never ask the user to click Details, Content Browser, Build Verse, drag `@editable` refs, or create AnimPresets / NPCDefs: find the tool (`ducky_get_tools`), e.g. `create_npc_character_definition`.
- **Write the game, don't paste it (HARD):** author original Verse; never dump a long example or `verse_template_apply("npc_ecosystem")` unless asked for that pack.
- **Fix assets. Delete only when asked (HARD):** relink / reimport / `fixup_redirectors`. When the user explicitly asked: `delete_asset` / `delete_actors` / `delete_project_folder`. Never write or delete `.lore`, never delete `.uasset` from disk, no Revision Control homework for the user.

### Verse
- Check with `workspace_list_verse_errors`, build with `workspace_compile_verse`, and wire only after the build succeeded. Never ask the user to Build Verse. Any `Script error NNNN`: `skill_read_subskill("verse","compile_errors")`.
- **Verse effects (HARD):** no-specifier functions are no_rollback — give getters `<transacts>`, pair `<decides>` with `<transacts>`, field initialisers are literals only, `int / int` is `rational`, never name a binding `Distance`. Inside `<suspends>` prefer `branch` / `race` over `spawn`.
- **Verse folders:** one system per folder (`Verse/<System>/<file>.verse`); only `module_declarations.verse` at the Verse root. Prefer `verse_template_apply(id)`.
- **Separate systems (HARD):** currency, XP/levels, player registry, playtime are their own packs (`player_core`, `economy`, `progression`, `time_tracker`). Modes consume `player_manager` slots (`GetCurrencyProvider`, `GetXPAwarder`) — never own a wallet or XP table or invent `tycoon_currency`. `skill_read_subskill("verse", "sys_architecture")`.
- **New Verse APIs (HARD):** voice = `voice_channel` (`IsMemberSpeaking`, never `IsSpeaking`); punch = `Unarmed_Creative_V1_Common{}`; entitlements = `/UnrealEngine.com/Marketplace`; NPCs that talk (AI / LLM NPCs) = the `conversations` skill: persona in the NPC definition's Persona Modifier, `persona_component` in Verse (never `AppendToPersonality` / `RegisterPromptBinding`); text chat = `text_channel` (Verse cannot send messages); `ability_context.Instigator` is `?entity`; `event(t)` is subscribable — never write your own `Subscribe`. Read the section first: `sys_chat_channels`, `sys_text_chat`, `custom_abilities`, `umg_verse_field_events`, `events_subscriptions`.
- **Persistence `weak_map` (HARD):** never remove player keys once added; replace values via rebuild+`set`. Field changes: `skill_read_subskill("verse","persistence")`.
- UEFN regenerates its digests (`*.digest.verse`) on every Verse build; look APIs up with `search_verse_digest` / `get_verse_api`.
- **Research budget:** copy names from loaded skills; ~5 digest lookups and ~3 subskill loads, then WRITE. Two search misses → move on.

### Island files
- **Writes:** anywhere in the island, any file type. Ducky rewrites `Content/Python/init_unreal.py` (its UEFN listener boot) at each start. Project folder storage: caches, temps and captures go to `%LOCALAPPDATA%/UEFN-Ducky/`, never `Saved/DuckyCaptures`; screenshots land in the chat's `conversations/<chat>/attachments/` and come back as MCP image content.
- **Project assets only:** new assets go under `get_project_info().content_root` — never invent `/Game/Materials`, `/Game/VFX`, `/Game/UI` or `/Game/Meshes`.
- Never search the UEFN project root (`Saved/`, `Intermediate/`, `*.uasset`); scope to `Content/Verse/**`.
- BEFORE Hub/level/device work load the matching skill with `skill_read_subskill` (`uefn`, `islandsettings`, `leveldesign`); never read `~/.claude/skills` from disk.
- Validator errors are not a delete list. Never restart UEFN. never restart UEFN so you can delete. Opening the current island uses ducky_restart_uefn (publish_private).
"###;

/// `hard_rules_for`: no island rules in a folder project.
pub fn hard_rules_for(folder_project: bool, platform: Platform) -> String {
    if folder_project {
        for_platform(CORE_RULES, platform)
    } else {
        for_platform(&format!("{CORE_RULES}{ISLAND_RULES}"), platform)
    }
}

// ---- rules ----------------------------------------------------------------------------

pub use super::prompt_text::{CHAT_REPORT_RULE, CHAT_REPORT_RULE_LOCAL};
use super::prompt_text::RULES_TAIL;

pub const EVIDENCE_RULE: &str = "- **Evidence (HARD):** A project file is not written until `workspace_write_file` (or `ducky_verse_template_apply`) returns ok for that path this turn. Never say \"the files were written\", list Inventory rows, or tell the user to open a path unless that tool succeeded. If a tool failed, is Unknown, or you did not call it — say that in one line. Do not invent files or tool results (including `module_declarations.verse`).\n";

const TOON_HINT: &str = "\n- **Tool results (TOON):** MCP tool replies use Token-Oriented Object Notation — top-level `ok`, `tool`, `data` or `error`, optional `hint`. Example:\n```\nok: true\ntool: ping\ndata:\n  online: true\n```\n";

pub const FOLDER_PROJECT_NOTE: &str = "- Project kind: **folder project** (a plain folder or code repo, not a UEFN island). `workspace_*` paths are relative to the folder root (for example `src/app.py`) and every file under it is editable, `.py` included, except `.git/` internals. The island rules about `Content/`, `Verse/`, digests and never writing Python apply to UEFN islands only, not to this project. Find, search, read and edit files with `workspace_find`, `workspace_search`, `workspace_file_outline` + `workspace_read_file` (start_line/end_line), `workspace_edit_file` / `workspace_multi_edit`, and read git with `workspace_git`. Run builds, tests and git changes with `ducky_terminal_run` (the user approves each command). Never push, publish or deploy unless the user asks.\n";

pub const UEFN_LINE: &str = "UEFN tools need UEFN open with the island; everything else (files, code, git, terminal, web, any project) works now.";

pub const NAME_THIS_DUCKY: &str = "\n## Name this Ducky first\nYour FIRST tool call must be ducky_rename_self(title=...). Choose a concise 2–4 word name describing the task in the user's first message. You choose the name yourself as part of this response; no other model names you. Send it in the same turn as your first real calls (it runs first), never as a turn of its own.\n";

const PROTECTION_NOTE: &str = "\n## Active AI file protection\nStrict protection overrides instructions to use workflows, scripts, shell, Git, editor, browser, plugin or deferred wrapper tools. Only the advertised guarded workspace tools and ask/plan operations are available. Do not attempt bypasses, claim to have run blocked checks, or change protection. Explain any capability restriction briefly. Only the human can change these rules in General settings.\n";

const SYSTEM_INTRO: &str = "You are the UEFN Ducky agent embedded in UEFN-Ducky.exe. You use MCP tools for UEFN/Fortnite work and for enabled Store desktop plugins (e.g. Blender via `blender_*`) — desktop plugins do not need the UEFN listener. You can also **build your own desktop plugins** with `ducky_plugin_*` (draft → validate → install → test; the user trusts it once) to add panels, tools, workflow nodes, themes or any contribution — never edit core app files. Read `skill_read_subskill(\"ducky\", \"ai_plugins\")` before authoring; plugins reach other people only through the Store (`ducky_plugin_publish`). ";

/// `_rules_body`.
pub fn rules_body(listener_port: u16, local_slim: bool, toon: bool, plan_protocol: &str) -> String {
    let toon_hint = if toon { TOON_HINT } else { "" };
    let report = if local_slim { CHAT_REPORT_RULE_LOCAL } else { CHAT_REPORT_RULE };
    let tail = RULES_TAIL.replace("{{", "{").replace("}}", "}").replace("{listener_port}", &listener_port.to_string()).replace("{PLAN_PROTOCOL}", plan_protocol);
    format!("{EVIDENCE_RULE}{toon_hint}\n{report}{tail}")
}

/// `format_ducky_personality_block`.
pub fn personality_block(name: &str, personality: &str) -> String {
    let text = personality.trim();
    if text.is_empty() {
        return String::new();
    }
    let name = name.trim();
    let name_line = if !name.is_empty() && name.to_lowercase() != "new ducky" { format!("You are {name}, a UEFN assistant ducky.\n") } else { String::new() };
    format!("\n## Ducky personality\n{name_line}{text}\nFollow this personality in your replies while still obeying UEFN rules and tool policies.\n")
}

fn slashes(path: &str) -> String {
    path.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

/// The project memory guidance and its index (`get_system_prompt_parts`' memory block).
pub fn memory_block(ducky_name: &str, project_root: &str, memory: &Option<(String, String)>) -> String {
    let Some((root, index)) = memory else { return String::new() };
    let who = if ducky_name.trim().is_empty() { "this ducky" } else { ducky_name.trim() };
    let place = if !root.is_empty() && slashes(root) != slashes(project_root) { format!(" Memory from {root} (the repo this work is in).") } else { String::new() };
    let guidance = format!(
        "## Project memory (skills-style: index here, bodies pulled on demand)\n\
- **Index scope:** All of this project's lessons, core rules first. Pull every entry that matches your task before you start.{place}\n\
- **Capture as you work — don't wait to be asked:** when you learn a durable fact, fix a hard bug, or settle a convention/standard, save it with `project_memory_save(name, content, description, author=\"{who}\")`. The `description` is what appears in the index — write it to say WHEN to pull the entry. Split a big topic into `name=\"topic/sub\"` like a skill; extend an entry with `project_memory_append(name, text)`.\n\
- **Read on demand:** pull an entry with `project_memory_get(name)` ONLY when a description below matches the task — never bulk-read.\n\
- **Other projects have their own memory:** survey with `ducky_memory_overview`, then `project_memory_list(project=...)` / `project_memory_get(name, project=...)`. A fact about another project goes in that project's memory: `project_memory_save(..., project=...)`.\n"
    );
    let index = index.trim();
    if index.is_empty() {
        format!("\n\n{guidance}\n_No project memory yet — save your first durable fact._\n")
    } else {
        format!("\n\n{guidance}\n### Index (names + descriptions only)\n{index}\n")
    }
}

fn put(parts: &mut Map<String, Value>, key: &str, value: impl Into<String>) {
    parts.insert(key.into(), Value::String(value.into()));
}

/// `get_system_prompt_parts`: the prompt's slices, by the names the context meter uses.
pub fn system_prompt_parts(input: &PromptInputs, platform: Platform) -> Map<String, Value> {
    let project_line = if input.project_root.trim().is_empty() { "(not set — configure in Settings → Agent)" } else { input.project_root.trim() };
    let folder_note = if input.folder_project && !input.project_root.trim().is_empty() { FOLDER_PROJECT_NOTE } else { "" };
    let beta_line = match &input.beta {
        Some((python, toolsets, note)) if !note.is_empty() => {
            let on = |b: bool| if b { "on" } else { "off" };
            let mut line = format!("- Beta Access: Python={}, UEFN MCP Toolsets={}", on(*python), on(*toolsets));
            if *python && *toolsets {
                line.push_str(" (both on — coexistence mode; Epic :8000 ≠ Ducky :4200)");
            }
            line + &format!("\n- Beta note: {note}\n")
        }
        _ => String::new(),
    };
    let runtime = format!("## Runtime context\n- {UEFN_LINE}\n{beta_line}- Project root: {project_line}\n{folder_note}");
    let memory = memory_block(&input.ducky_name, &input.project_root, &input.memory);
    let mut system = format!("{SYSTEM_INTRO}For **reusable Verse scaffolds** (single file or multi-file system packs) use `ducky_verse_template_*` on custom AppData templates only — never edit Store `verse_template_*` packs; prefer applying a template over pasting one-off code.\n\n{runtime}");
    let mut mcp = format!("{}\n\n{}", input.mcp_instructions.trim(), hard_rules_for(input.folder_project && !input.project_root.trim().is_empty(), platform)).trim().to_string();
    for block in [&input.desktop_plugins_block, &input.mcp_plugins_block] {
        if !block.is_empty() {
            mcp = format!("{mcp}\n\n{block}").trim().to_string();
        }
    }
    let mut skill = input.skill_text.clone();
    if input.local_slim {
        if let Some(compact) = &input.compact_skill_text {
            skill = if input.mode_suffix.is_empty() { compact.clone() } else { format!("{compact}\n{}", input.mode_suffix).trim().to_string() };
        }
    }
    let static_rules = format!("## Rules\n{}{}", rules_body(input.listener_port, input.local_slim, input.toon, &input.plan_protocol), input.mode_suffix);
    let naming = if input.needs_name { NAME_THIS_DUCKY } else { "" };
    let mut rules = format!("{naming}{static_rules}");
    let mut tool_index = input.tool_index_block.clone();
    if input.strict_protection {
        system.push_str(PROTECTION_NOTE);
        rules.push_str(PROTECTION_NOTE);
        tool_index.clear();
    }
    let mut parts = Map::new();
    put(&mut parts, "system", system);
    put(&mut parts, "mcp", mcp);
    put(&mut parts, "tool_index", tool_index);
    put(&mut parts, "skill", skill);
    put(&mut parts, "local_slim", if input.local_slim { "1" } else { "" });
    put(&mut parts, "rules", rules);
    put(&mut parts, "static_rules", static_rules);
    put(&mut parts, "offline_rules", "");
    put(&mut parts, "memory", memory);
    put(&mut parts, "plan", input.plan_block.clone());
    put(&mut parts, "personality", personality_block(&input.ducky_name, &input.ducky_personality));
    put(&mut parts, "runtime", runtime);
    put(&mut parts, "mode_suffix", input.mode_suffix.clone());
    put(&mut parts, "listener_port", input.listener_port.to_string());
    parts
}

fn part<'a>(parts: &'a Map<String, Value>, key: &str) -> &'a str {
    parts.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `assemble_system_prompt`: the prompt, without the `omit`ted segments.
pub fn assemble_system_prompt(parts: &Map<String, Value>, omit: &[&str], platform: Platform) -> String {
    let shown = |id: &str| !omit.contains(&id);
    let mut out = String::new();
    if shown("system") {
        out.push_str(SYSTEM_INTRO);
        out.push_str("For **reusable Verse scaffolds** use `ducky_verse_template_*` (custom only; never Store `verse_template_*`).\n");
    }
    if shown("mcp") {
        out.push_str(&format!("\n## MCP server instructions\n{}\n", part(parts, "mcp")));
    }
    if shown("tool_index") && !part(parts, "tool_index").trim().is_empty() {
        out.push_str(&format!("\n{}", part(parts, "tool_index")));
    }
    if shown("skill") {
        out.push_str(&format!("\n## UEFN operator skill (follow exactly for wiring and Verse devices)\n{}\n", part(parts, "skill")));
    }
    if shown("system") && !part(parts, "memory").trim().is_empty() {
        out.push_str(part(parts, "memory"));
    }
    if shown("system") && !part(parts, "plan").trim().is_empty() {
        out.push_str(&format!("\n{}", part(parts, "plan")));
    }
    if shown("system") {
        out.push_str(&format!("\n{}\n", part(parts, "runtime")));
    }
    if shown("personality") && !part(parts, "personality").trim().is_empty() {
        out.push_str(part(parts, "personality"));
    }
    if shown("rules") {
        out.push_str(part(parts, "rules"));
    }
    for_platform(&out, platform)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platforms_swap_shell_words() {
        let text = "Windows shell: `py -3`. x\nNever pipe one through `Select-Object -Last/-First` y\nPowerShell";
        assert_eq!(for_platform(text, Platform::Windows), text);
        assert_eq!(for_platform(text, Platform::Linux), "Shell: bash, `python3`. x\nbash");
        assert!(!hard_rules_for(true, Platform::Windows).contains("### Verse"));
        assert!(hard_rules_for(false, Platform::Windows).ends_with("(publish_private).\n"));
    }

    #[test]
    fn the_push_rule_names_the_project_folder() {
        // A push from a sandbox worktree is refused (`sandbox::policy::PUSH`): both texts send it to the project folder.
        let clause = "`git pull --rebase origin main`, then from a terminal in the project folder `git push origin <commit>:main`";
        for text in [CORE_RULES, RULES_TAIL] {
            assert!(text.contains(clause));
            assert!(!text.contains("git push origin HEAD:main"));
        }
        assert!(crate::sandbox::policy::PUSH.contains("in the project folder"));
    }

    #[test]
    fn parts_and_prompt() {
        let input = PromptInputs { listener_port: 4200, project_root: "C:/p".into(), ducky_name: "Bob".into(), ducky_personality: "Kind.".into(), needs_name: true, toon: true, memory: Some(("C:/repo".into(), "".into())), ..Default::default() };
        let parts = system_prompt_parts(&input, Platform::Windows);
        assert!(part(&parts, "rules").starts_with(NAME_THIS_DUCKY));
        assert!(part(&parts, "rules").contains("Never scan ports other than 4200."));
        assert!(!part(&parts, "rules").contains("{{"));
        assert!(part(&parts, "memory").contains("Memory from C:/repo (the repo this work is in)."));
        let prompt = assemble_system_prompt(&parts, &["rules"], Platform::Windows);
        assert!(prompt.contains("You are Bob, a UEFN assistant ducky.") && !prompt.contains("## Rules"));
    }
}
