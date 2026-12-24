# The store: `ducky.db`

Reference for the state migration decided in [ADR 0003](../adr/0003-one-local-sqlite-database.md).
The long-form plan with the full inventory and measurements is the artifact
"ducky.db" (https://claude.ai/code/artifact/13205207-7e06-47b3-839d-91ea5d712c03);
this file is the version that lives with the code.

## Layout

```
backend/store/
  db.py            open(), per-thread connections, pragmas, migrate(),
                   integrity_check(), snapshot(), write_txn()
  migrations/      0001_init.sql … NNNN_*.sql, forward-only
  repos/           settings.py, chats.py, ledger.py, history.py, plans.py,
                   memory.py, usage.py, events.py, caches.py, plugins.py
  importers/       one per legacy store: read files → rows → verify
  export.py        JSON projections for contracts that stay
                   (ducky.changeset/1, file_history_entry, config.json)
  test_fitness.py  no sqlite3 outside store/, no AppData JSON writers

%LOCALAPPDATA%/UEFN-Ducky/
  ducky.db  ducky.db-wal  ducky.db-shm
  snapshots/ducky-YYYYMMDD-HHMMSS.db     (VACUUM INTO; daily when the data changed, weekly at least; keep 3)
  legacy/<store>/                        (renamed originals, deleted after 3 clean boots)
```

## Connection contract

| | |
|---|---|
| Open | one `sqlite3.Connection` per thread via `threading.local`, `isolation_level=None` |
| Pragmas | `journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5000`, `foreign_keys=ON`, `temp_store=MEMORY`, `cache_size=-32768` |
| Writes | `BEGIN IMMEDIATE` … `COMMIT`; never across an HTTP, LLM or listener call, never while holding another subsystem's lock |
| Reads | plain `SELECT`; WAL readers never block writers |
| Processes | every Ducky Python process opens the file directly |
| Caches | in-memory snapshots revalidate with `PRAGMA data_version` |
| Blobs | text under 1 MB in `blobs`; larger text and all binary stays on disk with an index row |
| Refusals | UNC path, `user_version` newer than the app, failed integrity check without a snapshot |

## Schema (target)

| table | key columns | replaces |
|---|---|---|
| `projects` | id (slug), path, name, last_opened, kind (`uefn` island / `folder`, 0011; older rows default to `uefn`) | recent_projects.json, five slug helpers |
| `settings` | key PK, value JSON, updated | panel_settings.json (one row per field; absence = default) |
| `secrets` | name PK, dpapi_blob | credentials.dat |
| `conversations` | id, project_id, folder_id, title, sort_order, updated, profile_id, model, coding_agent, is_group, leader_conv_id, parent_conv_id, file_path, tool_call_count, file_count, state JSON | conversation.json minus messages |
| `messages` | id, conv_id, seq, role, ts, run_id, text, blocks JSON, incomplete, error | conversation.json → messages[] |
| `message_parts`, `message_part_refs` | hash PK, zlib data, size; (message_id, hash) | message fields of 8 KB or more (tool results, long replies), stored once; rows with `fmt` 1 point at them (0015) |
| `message_fts` | FTS5(text, content=messages) | the title-only chat search |
| `snapshots` | hash PK, kind, text | skill_snapshot, prompt_cache_snapshot, context_summary |
| `folders`, `group_members`, `attachments` | | folders.json, roster, attachments/ |
| `usage_calls` | ts, conv_id, provider, model, agent, ducky, tokens, cost | provider_usage.jsonl + per-chat token_usage.calls |
| `runs`, `run_entries`, `run_seen` | run_id; (run_id, seq); (run_id, path) | changesets runs/*.json, index.json, catalog.json |
| `blobs` | hash PK, bytes, size | changesets blobs/*.txt + file_history content |
| `file_versions` | project_id, path, saved_at, hash → blobs, attribution | file_history/** |
| `watch_index` | (project_id, path), hash, mtime_ns, size | human_index.json |
| `plans`, `plan_nodes` | plan_id; (plan_id, node_id), parent_id, ordinal, status | .ducky/plans, plan_templates/ |
| `tasks`, `task_phases`, `task_artifacts` | | .ducky/tasks |
| `memory_entries`, `memory_fts` | (project_id, name), parent, description, author, body | memory/projects/**/*.md |
| `events` | ts, kind, source, level, message, payload | errors, activity, crashes, plugin load errors, verse error stats |
| `perf_events`, `perf_reports` | | perf/*.jsonl, latest-report.json |
| `verse_diagnostics` | (project_id, path), mtime_ns, size, items JSON | .ducky_verse_scan.json |
| `plugins`, `skill_manifest_cache`, `model_cache`, `cache_docs`, `plugin_kv`, `verse_templates`, `workspace_state`, `captures` | | the remaining small stores |
| workflows: `plugin_data` rows, plugin id `ducky.automations`, key = workflow id | (account, `personal` = Local or space id) | the shared `automations` table (0007/0008); its rows are claimed once into the first account's Local folder, sealed |
| `workflow_runtime` | (account_id, workflow_id), runs (sealed), last_run, run_here | per-PC run log and "Run on this PC" (0012; never synced) |
| `workflow_versions` | sequence, id, workflow_id, snapshot (sealed for the account that saved it) | saved copies per PC (0010) |
| `space_meta` | (account_id, space_id), workflows_writable, web_slug | per-space facts the space provider last reported (0012, renamed 0019) |

Tri-state list fields (`null` = inherit, `[]` = explicitly none) stay JSON and
are never flattened to `NOT NULL DEFAULT '[]'`.

## Encryption

Anything secret is stored the way API keys are today: a DPAPI blob per row
(`CryptProtectData`, entropy `UEFN-Ducky-v1-credentials`, user scope), never
plaintext, never logged, never exported. That covers:

- provider API keys and the DuckyOS session (`secrets`);
- plugin secrets declared in `plugin.json` and resolved through `${SECRET:NAME}`
  (`secrets`, keyed `plugin:<id>:<name>`);
- plugin key/value data a plugin marks `sensitive` (`plugin_kv.encrypted = 1`,
  value is the DPAPI blob); everything else in `plugin_kv` is plain JSON;
- Discord bot tokens and similar connector credentials.

The database file itself is not encrypted: it lives in the user's own profile
with the same ACLs as `credentials.dat` today, and whole-file encryption would
make snapshots, support dumps and the bridge processes depend on a key service.
Rows that must be secret are encrypted at the column, which is the model the
app already uses.

## Migration shape (every store)

1. Add the table and repo behind the existing function signatures.
2. Import on first open; verify counts, per-record projection equality, blob
   hashes; idempotent and resumable.
3. Shadow: legacy writer and repo both run; a diff hook compares the DB
   projection to the file after every operation.
4. Cut over reads; rename legacy files into `legacy/<store>/`.
5. Delete the legacy tree after three verified boots; delete the JSON code.

`settings.store_backend.<store> = files` flips one store back during its
shadow release.

## Phases

All six phases are on `feature/sqlite-store`; every store still has the
`DUCKY_STORE_BACKEND[_<STORE>]=files` rollback switch (`backend/store/switch.py`).

| phase | scope | shipped as |
|---|---|---|
| 0 | `backend/store/db.py`, `0001_init.sql`, freeze guard for `_sqlite3`, AppData registration and protection, test isolation fixture, fitness test, ADR | d6f3376 |
| 1 | settings, secrets, recent projects, window bounds, dock, editor workspace, models cache, listener manifest, plugin kv; `config.json` becomes a projection | 44b06a2 |
| 2 | conversations, messages, folders, snapshots; FTS body search | e624da2 |
| 3 | runs, entries, seen, blobs, file versions, watch index; catalog derived; watcher index rows | c698b7c |
| 4 | plans, tasks, templates, memory (+FTS), usage ledger, rolling logs → `events` | 230a42b |
| 5 | perf → `events` kind `perf` + `cache_docs` report; UI crashes and plugin load errors → `events`; listener command manifest → `cache_docs`; captures index rows; Verse diagnostics rows; skill manifest cache (`cache_docs`, stat-fingerprinted); maintenance skips heavy trees and deletes `legacy/` after three clean boots; support dump reports schema + integrity; `UEFN-Ducky.exe db check|vacuum|snapshot|stats|export <table>` | this branch |
| 6 | Verse digest index (`digest_lines` + trigram FTS behind `search_verse_digest`, discovery memo), Quick Open index invalidated by `fingerprint_project_dirs`, `mcp.json` → `mcp_servers` rows (file kept as an export), DuckyOS store catalog cached stale-on-failure, paged `load_messages(conv_id, before_id, limit)` | this branch |

Deviations from the target table above: `perf_events`/`perf_reports`,
`skill_manifest_cache` and `model_cache` did not get their own tables — they are
`events` rows and `cache_docs` documents, which is enough for their read
patterns. `plugins`, `verse_templates`, `group_members`, `attachments` and
`plan_nodes`/`task_phases` stay inside the JSON `state`/doc columns of their
owners (queried by id, never by field).

### Upgrade path (files → rows)

The first boot after installing over a files-based release runs **every**
importer (`native_launcher/crates/backend/src/store/importers.rs`; in the Python
app `backend/store/importers/boot.py`). Opening the database imports the small
stores before anything reads them, a first read of the chats, the file history or
a project's plans imports its own, and the sweep at start runs the rest. A read is
never refused over old files, and rows saved since win over a file: settings, keys, recent projects, window and
dock state, models cache, plugin data, chats, ledger, file history, plan
templates, memory, usage, every log file, `mcp.json`, captures, and the
`.ducky/` folders of recent projects. Imported files are parked under
`legacy/<store>/`, empty parent folders are pruned, and `legacy/` is deleted
after three clean boots (or from Settings). After boot one the App Data root
holds only `ducky.db` (+ WAL/SHM), `legacy/`, `snapshots/`, `mcp.json` (an
export), `config.json` (the listener projection) and the folders that are
files by design (plugins, skill packs, captures, listener, browser profile).
`build/upgrade_proof/` generates a real legacy folder with the old code and
verifies all of this with the new code; `test_upgrade_boot.py` does the same
from checked-in samples.

### Settings → General → App Data → Database

`frontend/store_admin.py` behind three PanelApi methods (`store_overview`,
`store_table_preview`, `store_action`): health (size, WAL, schema, SQLite
version, last integrity result), every table with live row counts and a masked
row preview (DPAPI blobs, encrypted plugin rows and key-like settings never
leave the backend), snapshot now / restore (staged as
`ducky.db.restore-pending`, swapped in on the next boot) / delete, compact,
optimize, sweep blobs, clear cache-class tables, export any table as JSON
lines under `exports/`, the legacy folder with its clean-boot countdown and a
delete-now button, and the import log. Deleting a project from the Files view
also removes its rows. `UEFN-Ducky.exe db import` runs the first-boot import
pass by hand.

### Test isolation

`pytest.ini` pins rootdir to the repo, so `conftest.py` (per-test
`LOCALAPPDATA`, store memo reset, real-AppData guard) loads whichever directory
pytest is started from. Independently, `db.connect()` refuses to open
`%USERPROFILE%/AppData/Local/UEFN-Ducky/ducky.db` while `PYTEST_CURRENT_TEST`
is set unless `DUCKY_TESTS_REAL_APPDATA=1` — a test that escapes the redirect
fails instead of importing into, pruning or migrating the live database.

## What never goes in the database

Attachments and screenshots, audio, skill pack markdown, plugin trees, the
listener source, `verse-lsp/`, `browser_logins/`, `browser_extensions/`,
installer caches. Also the advisory bootstrap files that run before the DB opens: `ship_stamp.json`,
`listener/.deploy_stamp`, `panel.pid`.

## Hot paths this removes (ranked)

1. Message append: read ×2, backup copy, serialise ×3, write, fsync, two backup-dir scans → one row.
2. Sidebar list parses every conversation with messages → one indexed query.
3. Typing writes `config.json` every 500 ms via `apply_workspace_env` → nothing.
4. Watcher reads every Verse file every 2 s → stat-gated.
5. One ledger write rewrites run, catalog, index; every read rewrites the run → one transaction.
6. `end_run` → `prune()` parses every run and lists every blob → maintenance query.
7. 203 settings parses → one per process, revalidated by `data_version`.
8. Memory index parses every `.md` per turn → one query.
9. Plan loaded and normalised before and after every mutating tool → two columns.
10. Revert and watcher dedupe parse every run doc → one query.
11. Provider usage read-all/rewrite-all per LLM call with a shared temp name → insert.
12. File history full-content per version, full read to compare a hash → blob refs.
13. Every process walks all of AppData twice at boot → queries.
14. Lane check reads two whole conversations on a cache miss → one query.
