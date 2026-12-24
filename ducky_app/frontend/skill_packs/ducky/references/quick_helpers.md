---
description: "Quick helpers: small read-only agents a Claude Code chat sends to look something up; when to send one, how to ask, what comes back"
metadata:
  order: 8
  label: "Quick helpers"
  default_enabled: false
  load_condition: "Sending a quick-helper, or deciding whether a look-up, a chat or a team fits"
---

# Quick helpers

A `quick-helper` is a small agent inside your own turn. It reads files, git history, skills,
docs and web pages, and hands you a few lines. Everything it read stays out of your chat, which
is sent again with every step you make: that is the whole point.

Only Claude Code chats have it, and only when the start rules say "Quick helpers". Without that
line there is none: look things up yourself.

## Which one fits

| You need | Use |
|---|---|
| One file, or a search you can read in one go | your own `workspace_*` tools |
| An answer spread over many files, commits or pages | a `quick-helper` |
| Something changed, built, tested or placed in UEFN | yourself, or another agent: `ducky_spawn_chat`, a team with `ducky_swarm_create` |

## How to send one

Call the `Agent` tool with `subagent_type: "quick-helper"`, a short `description` (the person
reads it on the card) and a `prompt` that holds:

1. **One question.** Two questions are two helpers.
2. **Where to look**: the folder, the repo, the site. It starts with no idea of your chat.
3. **What the answer must hold**: names, `path:line`, dates, the exact words of an error.

Send separate questions in one message: they run side by side, three at once for a chat and six
in all of Ducky. A refused start says why; do that part yourself or wait for an answer.

You wait for the answer. If the person writes meanwhile, Ducky lets you read it at once and the
helpers go on; their answers then come one by one.

## What comes back

At most about 15 lines, the answer first, then the places that show it. It is another model's
reading, not a fact: **open the lines it names before you change them**. "PARTIAL" means it ran
out of steps (20): ask a narrower question. "Interrupted" means the person stopped it: go on
without it, don't send it again.

## Good and bad questions

Good:

- "In `C:/work/app/src`, where is a running job cancelled? Name each function with path:line and
  say which one the Stop button reaches."
- "Read the release notes of tokio 1.40 to 1.48 on github.com/tokio-rs/tokio. Which entries change
  `select!`? Version and one line each."

Bad:

- "Read line 40 of `manager.rs`." One file: open it yourself.
- "Find out why the build is broken and fix it." It can neither run the build nor change a file.
- "Look around the project and tell me about it." No question, so no answer you can use.
