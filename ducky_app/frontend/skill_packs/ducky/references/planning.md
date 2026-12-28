---
description: "How to write a plan an agent can build from: the step format, team plan shape, what to schedule first, the plan tools' traps, and the planning mistakes that cost whole test rounds"
metadata:
  order: 3
  label: "Planning: write plans that work the first time"
  default_enabled: false
  load_condition: "Before ducky_create_plan for work of more than a few steps, before leading a team plan, when adding fix steps after a failed test, or when a plan keeps needing more rounds"
---

## What a good plan looks like

A plan is a tree: sections (sub plans) holding steps. Every step is ONE outcome that one
agent finishes in 15 to 30 minutes. A step that says "all", "every" or "end to end" is several
steps. The step's title is plain words under 80 characters; everything else is in its
`body_markdown`, written so the agent that builds it never has to ask anyone.

Read the code before you write the plan. Name real files, real functions and line numbers.
A step written from memory sends its agent searching, or to the wrong place.

## The step format

Use these parts, in this order. Leave a part out only when it truly has nothing to say.

```markdown
**This step compiles.**            (or: "Does not compile here: macOS code, CI proves it.")

**Why:** the problem in one or two sentences, with the evidence: the test name, file:line
and the exact message, and where the full result is (an absolute path to the notes or log).

**Files:** exact paths and the functions to change. Say what the step owns.

**Do:**
1. Numbered, concrete actions. Say which side is wrong (product or test) when you know;
   when you don't, say "decide which side is wrong, then fix that side" and how to tell.
2. ...

**Watch out:** only for a real trap (a constant other tests quote, a rule that must not
be loosened, another seat changing the same folder).

**Tests:** the tests to write, and the exact command to run them.

**Done when:** a check the step's own agent can run with its own tools: a command that
exits 0 on a commit pushed to main, and what the notes must hold (SHA, cause, counts).

**Example:** one concrete result, e.g. `threads 72 after warm-up, 74 at the end`.
```

Rules for the parts:

- **Done when** is never something only the person can do (look at a live panel, their own
  files). That is a person check: ask it with `ducky_ask_user`, or note it and tick.
- **Why** carries the evidence, not a summary of it. "30 cases fail" is useless; the case
  name, `tools.rs:822` and the message let the agent start in the right file.
- Safety rules go in the step that could break them: "an isolation check is never loosened
  to make a case pass", "never touch the person's own data".
- Keep a body under about 2,400 characters. Longer evidence stays in the notes file and
  the step links it.

## A fix step after a failed test

A failed test result is not a to-do for "someone". For each cause in the result:

1. Find the existing fix (a commit already on main, or an open step). Write that down.
2. No fix exists: add one step, in the section of the seat that owns those files, in the
   format above. Check the code first so **Why** names the real cause, not the symptom.
3. Add the new step's id to the `after` of the step that builds the next candidate.
4. Park the tester's step (`status="pending"`, `after=[the next candidate step]`) so it
   does not rerun on a revision that cannot pass.

Say plainly what is "fixed on main but unproven" versus "proven": a fix that has not run
on the machine that failed is unproven.

## Team plan shape

- ONE main plan, in the lead's chat. One section per member, assigned to it, with **Files**
  (what it owns), **Done when**, **Not yours**, and **Hands over**.
- Every file has exactly one owner section. A change needed in another seat's files is a
  separate "Hand-off:" step in the owner's section, with `after`.
- Say per section whether the seat can compile and run what it writes. A seat writing code
  for an OS it cannot build on must say in each step what only CI proves.
- Build steps write code and its tests, commit and push. Test steps run suites. Fix steps
  come back from test results. The candidate step (build check, then pin and push) waits
  for every fix step through `after`.

## Schedule these first, not last

These are the mistakes that cost whole rounds. Plan for them at the start.

1. **Run the real thing early.** Unit tests on fixtures pass while the real path fails.
   For every feature with a live check (a real VM, a real OS wall, a real installer), the
   first week has ONE thin live case that runs end to end, before the other cases are
   written on top of its harness. "Test last" is for unit suites, not for the first proof
   that the harness and the product meet.
2. **Compile on every target from day one.** If the plan has code for an OS the seats
   cannot build on, the first section adds a cheap compile-only CI job for that OS and
   runs it after every push.
3. **Find out what the machines support before designing for them.** A step that records
   what each CI runner or target machine has (OS build, virtualization, WSL, time limit,
   cold build time) comes before the features that depend on it.
4. **Never download a third-party file once per test.** Tests share one cache; any binary
   the product pins has our own mirror first. A site that blocks the PC stops every test.
5. **Two parts, one rule: write the contract test when the rule is written.** If one part
   refuses what another part sends (a job rule, a permission, a schema), a test that runs
   the sender's real request through the receiver's real rule exists the same day.
6. **Test harnesses start the app the way the app starts.** A harness that skips the
   app's start-up tests nothing: walls not connected, timers not started, prompts with no
   one to answer. The harness's first case proves the start-up ran.
7. **Budget the PC.** Compiling seats share one disk and one memory. Cap how many compile
   at once, give each a private target folder it deletes when done, and stop adding seats
   when the disk is over 90% full. Heavy programs (Blender, a compiler, many browsers, a
   local AI model: 2 GB and more each): at most two at once on a PC with 64 GB, one on
   less. Seat only as many members as that feeds; ten that wait cost memory and do nothing.
   Example: 12 parts to render means two or three seats with four to six parts each, and
   the person hears "two Blenders at a time" before the start.
8. **Budget the usage.** Many seats on the largest model hit the weekly limit together and
   the whole plan stops. Decide the model per section up front and stagger heavy steps.
9. **A discovery round is named as one.** When a test round is expected to find defects,
   say so, pin its revision, and plan the next round; do not call it final testing.

## Outside sites and downloads: never get the PC blocked

A site that sees the same file fetched dozens of times from one address blocks that
address. Then every test that needs the file stops, the person's own browser is blocked
too, and nobody on the team can fix it. It happened: about 50 downloads of one small
binary, one per test case with a fresh data folder, and the site answered 403 for days.

Before the plan has any step that downloads, the plan has these:

1. **List every outside download** the product or its tests make: the URL, the size, who
   hosts it (a company's CDN, a project's release page, one person's website), and how
   often a full test round would fetch it. Put the list in the plan's description.
2. **One download per machine, ever.** Tests share ONE cache folder outside the per-test
   data folders. A case copies from the cache; only a miss downloads, and the download is
   logged (one line per download) so a round can assert "at most 1".
3. **Our own mirror first for anything we pin.** A third-party binary the product pins by
   hash is hosted on our own storage, tried first, with the original site as the fallback.
   The pinned hash decides either way. Small personal or project sites are never the only
   source. Uploading the copy is the person's decision: ask once, early, with the licence
   named (some licences need a notice or the source offered beside the copy).
4. **Count before you run.** A step that runs N cases says how many requests each outside
   host will get. More than a handful to one host in an hour: fix the test first.
5. **Parallel seats share the budget.** Five seats each "downloading once" are five
   downloads from one address. One seat fetches; the others read the cache.
6. **CI is not a loophole.** CI machines share addresses with thousands of other users
   and are blocked or rate-limited sooner. Cache downloads in CI too (the CI cache, or an
   artifact from one job).
7. **Rate limits on APIs count the same way.** Package registries, GitHub's API, model
   providers and image hosts all limit per address or per token. Plan retries with a wait
   that grows, never a tight loop, and never a retry storm from many seats at once.
8. **A refused download fails in one clear line** that names the site, the status, and
   where a person can put a copy by hand. It never falls back to a different, unpinned
   source.

When a block has already happened:

- Stop every step that would hit the site again; more requests extend the block.
- Never route around it (a proxy, a VPN, another agent's address, a spoofed client).
  That is evading the site's decision and can get the person's address banned for good.
- Tell the person plainly, once: which site, which files, and the two ways forward: wait
  for the block to lift, or they fetch the files on another connection and hand them over.
- Verify any hand-delivered file against the pinned hash before it is used anywhere.
- Add the missing cache and mirror as fix steps so it cannot happen a second time.

## Fewer reruns

A rerun of a full test round costs hours and every tester's tokens. Plan so a round runs
once per candidate, and only on a candidate that can pass.

1. **A gate ladder, cheapest first.** A candidate climbs: compiles on every target →
   unit tests → ONE thin live case per feature → the full round. A full round never starts
   on a revision that failed a cheaper gate. Write the ladder into the candidate step.
2. **Fix seats prove their own fix.** A fix step for a live failure lets its seat run the
   ONE named case that failed, alone, on throwaway data. A fix that is "unproven until the
   next round" is how a round gets repeated.
3. **Batch fixes into candidates.** Testers are parked (`after` = the candidate step)
   while fixes land. Never rerun a round for one fix.
4. **Rerun what failed, not everything.** Tests run one case per invocation and write a
   result file with case names. The next round runs the failed cases plus the cases the
   fixes touched; the full set runs once, on the release candidate.
5. **A tester names the cause, not the symptom.** A result line is the case, file:line,
   the exact message, and the owner. "30 cases failed" produces a guess, and a guess
   produces a second round.
6. **One cause, one step.** Thirty failures with one cause are one fix step. Group the
   failures by first error before adding steps.
7. **Cache what every run rebuilds.** A cold build paid in every CI job (30 to 60 minutes)
   is planned away in the first week: a build cache, or one build job whose output the
   test jobs download.

## Fewer tokens

Every turn resends the whole chat. Tokens are spent by long-lived chats, rediscovery and
big replies, not by the number of seats.

1. **Short-lived seats.** A section is 4 to 8 steps of one kind of work. When it is done
   the seat is done. New work of another kind gets a new seat with an empty context, not
   a tenth step for a seat that has run for a day.
2. **Steps that need no searching.** Every file path, function, message and notes path the
   seat needs is in the step. A seat that must find its own starting point spends more
   than the lead would have spent writing it down once.
3. **Results in a fixed first line.** `RESULT: PASS|FAIL · <passed>/<ran> · <SHA> · causes:
   <n> (<n> without a fix)`. The lead reads that line and opens the rest only on FAIL.
   Evidence stays in files; notes link it.
4. **The right model per section.** Running prewritten cases, mechanical edits and
   workflow files go to a smaller model. Diagnosing an unknown cause, isolation rules and
   design go to the largest. Write `Model:` in each section.
5. **The lead's turns stay small.** Batch plan calls, read one section never the tree,
   answer a completed step with one line when nothing changes, and start a fresh session
   with a handoff at each checkpoint.
6. **Nothing waits awake.** A seat with nothing to start is not seated yet. A tester whose
   candidate is not built is parked with `after`, not polling.

## Many seats at once, nested

The number of seats that can work in parallel is set by how the FILES split, not by how
many agents you can start.

1. **Split by files first.** List the files the work touches and cut them into groups
   that never overlap; each group is a seat. A file many steps need gets a first "Split:"
   step that breaks it into modules, each with its own owner.
2. **Publish the contracts in wave 0.** Types, tool names, file formats and test fixtures
   that seats share are written and pushed first by one seat. Then every other seat builds
   against the committed contract and nobody waits for a teammate's code.
3. **Nest when one lead has more than about 7 seats.** The top lead owns areas (for
   example Windows, Mac and Linux, VM, test harness, CI). Each area is a group with its
   own lead and 3 to 5 seats. The top lead hears from area leads only; an area lead maps
   its own test failures to its own fix steps. Create nested groups with
   `ducky_group_create(name, parent_folder_id=...)`; `ducky_swarm_create` builds the tree.
4. **Waves.** Seat only work that can start now. A section whose `after` is not met is
   seated when it is, so no seat idles with a growing context.
5. **Separate thinking seats from compiling seats.** Many seats can read and write at
   once; only 2 or 3 can compile on one PC. Give compile-heavy checks to CI, or to one
   "build" seat that runs them for the others in order.
6. **One live runner per machine.** Live checks on a single PC are serial. One seat owns
   that PC's live queue; fix seats hand it a case name instead of all running live cases
   at once.
7. **Balance.** A seat with more than twice the median work is split; a seat that would
   only wait is merged into its neighbour.

## The tools, in the order you use them

**Before you write anything (read first)**

| Tool | Use it for |
|---|---|
| `project_memory_list` then `project_memory_get(name)` | Lessons and decisions this project already has. Pull the entries whose description fits before planning. |
| `skill_search("<what you need>")` | The skill section or tool for a kind of work you are about to plan. |
| `workspace_search` (`output_mode="files"` first), `workspace_file_outline`, `workspace_read_file` | The code a step will change: real file paths, function names, line numbers for **Files** and **Why**. |
| `workspace_git` (`log`, `show`, `grep`, `blame`) | What already changed, and the code at a given commit (`show <ref>:<path>`) when your checkout is behind. |
| `ducky_list_plans`, `ducky_get_plan` | A plan this chat or project already has: extend it, never start a second one. |
| `ducky_list_plan_templates`, `ducky_instantiate_plan_template(template_id)` | A saved shape that fits (try `verify-loop`). `template_id` takes the template's id or its exact title. |
| `ducky_list_duckies` | Which profiles exist, before you name a **Ducky:** per section. A team never creates a profile. |
| `ducky_ask_user` | The person's own decisions, all in ONE card (up to 8 questions), before the plan depends on them. |

**Writing the plan**

| Tool | Use it for |
|---|---|
| `ducky_create_plan(title, overview, body_markdown, nodes)` | The plan. `overview` = 1 to 3 plain sentences; `body_markdown` = the description; `nodes` = a real JSON array `[{id, content, body_markdown, children}]`, never text pasted into `overview`. Set `after` and `assignee` afterwards with `ducky_plan_update_node` and read them back. Its reply lists `plan_review`: steps too big or too thin. Fix those before work starts. |
| `ducky_plan_add_node(content, parent_id, kind, body_markdown, after, assignee, index)` | One more step or section (`kind="step"` or `"subplan"`; `index=0` puts it first). Adding needs no pause. |
| `ducky_plan_update_node(node_id, ...)` | Any field of one step: `status`, `content`, `body_markdown`, `after`, `assignee`, `planned_assignee`. |
| `ducky_plan_move_node(node_id, parent_id, index)` | Reorder, or move a step to another section. |
| `ducky_plan_delete_node(node_id)` | Remove a step and its children. Prefer `status="cancelled"` with the reason when the step was real work that is no longer needed. |
| `ducky_update_plan` | The plan's own title, overview or body; `status="finished"` with `reason` closes it. Use the node tools for steps. |
| `ducky_move_plan(to_chat_id, from_chat_id, keep_source)` | The plan is in the wrong chat: move it as it is (statuses, notes, owners). The target must have no open plan; `keep_source=true` copies. |
| `ducky_delete_plan(chat_id)` | Remove a wrong or dead plan for good (another chat's asks the person). To keep it listed, close it with `ducky_update_plan(status="finished")` instead. |
| `ducky_create_plan_template` | Save a shape worth reusing, only when the person asks. |
| `ducky_delete_plan_template(template_id)` | An old template the person no longer wants (id or title; asks the person). |

**Seating a team**

| Tool | Use it for |
|---|---|
| `ducky_swarm_create(from_plan=true)` | Seat the whole plan in one call: one seat per section. The profile comes from the section's `**Ducky:**` line, the model from its `Model:` line, its thinking level from `Thinking:` (none = off). The preview lists **Files** overlaps between sections; fix them, then `confirm=true`. Never hand-chain group and spawn tools. |
| `ducky_group_invite(group_id, ducky, name, model)` then `ducky_plan_update_node(section, assignee=<member chat id>)` | One more seat later. Add the section and its steps first, WITHOUT an assignee; assigning it is what starts the member. |
| `ducky_group_members(group_id)` | Who is seated, and their chat ids. |
| `ducky_recycle_member(conv_id)` | A member whose context is bloated: same chat, fresh session. |
| `ducky_answer_question` | Answer a member's question card for the person, only after the person allowed it (`ducky_ask_user` id `answer_for_team`) and only what the plan or their words settle. |
| `ducky_finish_team` | When the plan is done: shows each seat's commits and leftovers, then archives the members. |

**Working the plan**

| Tool | Use it for |
|---|---|
| `ducky_plan_update_node(node_id, status="in_progress")` | Before a step's first call. Tools that change things are refused until a step is in progress. |
| `ducky_plan_update_node(node_id, status="completed", body_markdown=<original notes + result>)` | When Done when is met. The result goes in the notes: the command, the SHA, the counts, what is unproven. |
| `ducky_plan_update_node(node_id, status="pending", after=[...])` | Park a step behind another (a test behind the next candidate, a blocked step behind its fix). |
| `ducky_get_plan(section="<id, number or title>")` | Read one section and its notes. `outline=true` gives titles and status only. |
| `workspace_read_file(".ducky/plans/<plan id>/notes/<step id>.md")` | A step's full notes when the plan reply cuts them short. |
| `ducky_terminal_open` + `ducky_terminal_run` | The step's commands (tests, builds, git). Long runs: `background=true`. |
| `sandbox_worktree(repo_path, commit)` | A clean checkout of main for your own changes; commit there, `git pull --rebase origin main`, `git push origin HEAD:main`. |
| `project_memory_save` | A durable lesson the moment you learn it, so the next plan starts with it. |

## Leading the plan: tool traps

- `body_markdown` REPLACES the notes. To add a result, send the original text plus yours.
- `after` REPLACES the list. To add one id, resend the whole list.
- Setting only `status`, `after` or `assignee` is safe on any step. Do not rewrite the body
  of a step someone else is working on.
- Adding a step to a finished section reopens it and wakes its seat.
- Each plan call's reply is large: batch independent calls in one turn, and read a big
  plan with `ducky_get_plan(section=...)`, never the whole tree.
- Results live in `.ducky/plans/<plan id>/notes/<step id>.md`. Read the result there; give
  seats the absolute path to another step's notes.
- The lead plans and reviews; members build. Every change goes in the plan. Only a member
  that must change course now gets a message: `ducky_agent_send(to=…, urgent=true)`
  (skill `ducky/groups_and_lanes`). End a waiting turn with one line: `WAITING: <what>`.
- When a member reports BLOCKED: decide once. A point for whoever can give it (with
  `after`), or `ducky_ask_user` when only the person can. Never ask the person the same
  thing twice.

## Reporting to the person

Lead with the outcome. Short sections, plain words. For every claim say whether it is
proven, and on which machine and revision. Name what is still blocked on them in one line.
