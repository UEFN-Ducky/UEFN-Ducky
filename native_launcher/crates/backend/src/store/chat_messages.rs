//! Saving, loading and searching a chat's messages (`conv_save`, `upsert_run_message`
//! and the readers of `backend/store/repos/chats.py`).
//!
//! The delta-save contract. Writers say what changed; the database guards against
//! other writers.
//!
//! - Rows are serialised, hashed, compacted and sealed before the write lock; the
//!   transaction only reads the stored hashes, applies the rules below and writes.
//! - `conversations.msg_rev` is bumped by SQLite triggers on every change to
//!   `messages` (any connection, any process), never by this code.
//! - Delta: `dirty_from` given and `expect_rev` is the stored rev. Writes
//!   `messages[dirty_from..]` by hash and deletes rows past the end; rows below
//!   `dirty_from` are not read, but for the listed `dirty_rows`.
//! - Merge: `dirty_from > 0` with a stale rev (another writer touched the chat).
//!   Writes only `messages[dirty_from..]`, starting no later than the stored end, and
//!   never deletes, so another writer's older rows and newer tail survive.
//! - Full: `dirty_from` absent or 0 with a stale rev, or a new chat. Every message is
//!   hashed and compared with its stored row; rows past the end are deleted.
//! - Meta: no messages given; the transcript and its rev are untouched.
//! - `base_hashes`: each row's hash when this copy last read or saved it. A row whose
//!   hash is still its base but whose stored hash differs is another writer's newer
//!   edit and is never written over (`theirs`); a row both changed goes to this copy.

use std::collections::HashSet;
use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use super::chats::{msg_rev, owned, row_count, text, was_deleted, Chats, COLUMNS};
use super::duckies::Who;
use super::messages::{self, dirty_span, encode_rows, opened, prep_row, prep_running, seal_new_parts, sealed, write_row, Chat, Encoded, PartReader, Prep};
use super::pyjson::{dumps, float, int, pystr, truthy};
use super::tokens::{blind_query, split, strip, words, Key};
use super::{now, seal, Error, Result};

const STATE_EXCLUDED: [&str; 3] = ["id", "messages", "skill_snapshot"];
const PREVIEW_WORDS: usize = 12;
/// Newest replies kept in memory at once.
const KEPT_REPLIES: usize = 512;
/// What a heal's run id starts with (`heal-<chat>`, `panel_chats::saves`): one id for
/// every heal of a chat.
pub const HEAL_RUN: &str = "heal-";

/// One `conv_save`: the chat document and, with `messages`, the transcript to sync.
pub struct Save {
    pub project_id: String,
    pub doc: Map<String, Value>,
    pub messages: Option<Vec<Value>>,
    pub dirty_from: Option<i64>,
    pub expect_rev: Option<i64>,
    pub base_hashes: Option<Vec<String>>,
    pub dirty_rows: Vec<i64>,
}

/// The chat row's sealed title and state against what was stored then (`seen`), and the
/// snapshot hash; the transaction seals again only if `seen` moved.
struct Meta {
    title: String,
    state_text: String,
    snapshot: String,
    seen: (String, String),
    sealed: (String, String),
}

/// `text` sealed, reusing the stored value when it already holds `text`.
fn sealed_as(stored: &str, text: &str, who: &Who) -> Result<String> {
    if seal::is_sealed(stored) && seal::open_text(stored, &who.entropy).is_ok_and(|open| open == text) {
        return Ok(stored.to_string());
    }
    sealed(text, who)
}

/// A document field as text: `str(value or default)`.
fn field(doc: &Map<String, Value>, name: &str, default: &str) -> String {
    doc.get(name).filter(|value| truthy(value)).map_or(default.to_string(), pystr)
}

fn prepare_meta(conn: &Connection, doc: &Map<String, Value>, conv_id: &str, who: &Who) -> rusqlite::Result<Meta> {
    let in_state = |name: &str| !COLUMNS.contains(&name) && !STATE_EXCLUDED.contains(&name);
    let state: Map<String, Value> = doc.iter().filter(|(name, _)| in_state(name)).map(|(name, value)| (name.clone(), value.clone())).collect();
    let (title, state_text) = (field(doc, "title", ""), dumps(&Value::Object(state)));
    let seen = conn
        .query_row("SELECT title, state FROM conversations WHERE id=?1", [conv_id], |r| Ok((text(r, "title")?, text(r, "state")?)))
        .optional()?
        .unwrap_or_default();
    let sealed = (sealed_as(&seen.0, &title, who)?, sealed_as(&seen.1, &state_text, who)?);
    Ok(Meta { title, state_text, snapshot: field(doc, "skill_snapshot", ""), seen, sealed })
}

fn snapshot_put(conn: &Connection, kind: &str, text: &str) -> rusqlite::Result<String> {
    if text.is_empty() {
        return Ok(String::new());
    }
    let hash = messages::hash(text);
    conn.execute("INSERT OR IGNORE INTO snapshots(hash, kind, text, created) VALUES (?1, ?2, ?3, ?4)", params![hash, kind, text, now()])?;
    Ok(hash)
}

const UPSERT: &str = "INSERT INTO conversations(id, account_id, project_id, folder_id, title, created, updated, sort_order, \
    provider, model, coding_agent, profile_id, file_path, parent_conv_id, leader_conv_id, is_group, \
    tool_call_count, file_count, message_count, skill_snapshot_hash, state) \
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, \
    coalesce((SELECT message_count FROM conversations WHERE id=?1), 0), ?19, ?20) \
    ON CONFLICT(id) DO UPDATE SET project_id=excluded.project_id, folder_id=excluded.folder_id, \
    title=excluded.title, created=excluded.created, updated=excluded.updated, sort_order=excluded.sort_order, \
    provider=excluded.provider, model=excluded.model, coding_agent=excluded.coding_agent, \
    profile_id=excluded.profile_id, file_path=excluded.file_path, parent_conv_id=excluded.parent_conv_id, \
    leader_conv_id=excluded.leader_conv_id, is_group=excluded.is_group, tool_call_count=excluded.tool_call_count, \
    file_count=excluded.file_count, skill_snapshot_hash=excluded.skill_snapshot_hash, state=excluded.state";

fn fts_query(query: &str) -> String {
    let terms: Vec<String> = split(query).map(|term| term.replace('"', "\"\"")).collect();
    let all = terms.iter().map(|term| format!("\"{term}\"")).collect::<Vec<_>>().join(" ");
    if terms.len() > 1 {
        return format!("({all}) OR \"{}\"", terms.join("_"));
    }
    all
}

/// About a dozen words around the first one the query matched.
fn preview(text: &str, query: &str) -> String {
    let wanted: HashSet<String> = words(query).into_iter().collect();
    let chunks: Vec<&str> = split(text).collect();
    let at = chunks.iter().position(|chunk| words(chunk).iter().any(|word| wanted.contains(word))).unwrap_or(0);
    let start = (at + 1).saturating_sub(PREVIEW_WORDS / 2);
    let shown = &chunks[start..(start + PREVIEW_WORDS).min(chunks.len())];
    let (before, after) = (if start > 0 { "…" } else { "" }, if start + PREVIEW_WORDS < chunks.len() { "…" } else { "" });
    format!("{before}{}{after}", shown.join(" "))
}

impl Chats {
    /// Upsert the row; when messages are given, sync rows by content hash (the contract
    /// above). Returns the counts (`inserted`, `updated`, `deleted`, `bytes`), `path`,
    /// `msg_rev`, and with messages `hashes`, `hashes_from`, `dirty_hashes`, `theirs`.
    /// A chat of another account, or a deleted one, is never written (`skipped`).
    pub async fn conv_save(&self, who: Who, save: Save) -> Result<Map<String, Value>> {
        let Some(conv_id) = save.doc.get("id").map(pystr) else { return Err(Error("a chat needs an id".into())) };
        let key = self.chat_key(&who).await?;
        let save = Arc::new(save);
        let (meta, enc) = {
            let (who, key, save, conv_id) = (who.clone(), key.clone(), Arc::clone(&save), conv_id.clone());
            self.store
                .readers
                .read(move |conn| {
                    let enc = match &save.messages {
                        Some(messages) => {
                            let (rows, tail) = dirty_span(messages.len(), save.dirty_from, &save.dirty_rows);
                            let chat = Chat { conv_id: &conv_id, who: &who, key: &key, base: save.base_hashes.as_deref() };
                            encode_rows(conn, &chat, messages, &rows, tail)?
                        }
                        None => Encoded::default(),
                    };
                    Ok((prepare_meta(conn, &save.doc, &conv_id, &who)?, enc))
                })
                .await?
        };
        self.store
            .writer
            .write("chats::conv_save", move |conn| {
                let doc = &save.doc;
                let mut stats = json!({"inserted": 0, "updated": 0, "deleted": 0, "bytes": 0}).as_object().cloned().unwrap_or_default();
                let owner = conn
                    .query_row("SELECT account_id, title, state, msg_rev FROM conversations WHERE id=?1", [&conv_id], |r| {
                        Ok((text(r, "account_id")?, text(r, "title")?, text(r, "state")?, r.get::<_, i64>(3)?))
                    })
                    .optional()?;
                // Another account's chat, or one a turn, team message or other window still
                // holding it saved after it was deleted: never written, never brought back.
                if owner.as_ref().is_some_and(|owner| owner.0 != who.id) || was_deleted(conn, &conv_id)? {
                    stats.insert("skipped".into(), json!(1));
                    return Ok(stats);
                }
                let stored = owner.as_ref().map(|owner| (owner.1.clone(), owner.2.clone())).unwrap_or_default();
                let (title, state) = if stored == meta.seen {
                    meta.sealed.clone()
                } else {
                    // Another writer changed them since they were sealed.
                    (sealed_as(&stored.0, &meta.title, &who)?, sealed_as(&stored.1, &meta.state_text, &who)?)
                };
                let snap_hash = snapshot_put(conn, "skill_index", &meta.snapshot)?;
                let number = |name: &str| doc.get(name).and_then(float).unwrap_or(0.0);
                let count = |name: &str| doc.get(name).map_or(0, int);
                conn.execute(
                    UPSERT,
                    params![
                        conv_id,
                        who.id,
                        save.project_id,
                        field(doc, "folder_id", ""),
                        title,
                        number("created"),
                        number("updated"),
                        number("sort_order"),
                        field(doc, "provider", ""),
                        field(doc, "model", ""),
                        field(doc, "coding_agent", "ducky"),
                        field(doc, "profile_id", ""),
                        field(doc, "file_path", ""),
                        field(doc, "parent_conv_id", ""),
                        field(doc, "leader_conv_id", ""),
                        doc.get("is_group").is_some_and(truthy) as i64,
                        count("tool_call_count"),
                        count("file_count"),
                        snap_hash,
                        state
                    ],
                )?;
                stats.insert("path".into(), json!("meta"));
                if let Some(messages) = &save.messages {
                    let len = messages.len() as i64;
                    // The rev was read in this write transaction: no other writer can slip in.
                    let current = owner.as_ref().is_some_and(|owner| Some(owner.3) == save.expect_rev);
                    let (path, start) = match save.dirty_from {
                        Some(from) if current => ("delta", from.clamp(0, len)),
                        // A stale copy: rows below dirty_from are the store's, and it never
                        // truncates. Starting no later than the stored end leaves no gap.
                        Some(from) if from != 0 && owner.is_some() => ("merge", from.min(len).min(row_count(conn, &conv_id)?).max(0)),
                        _ => ("full", 0), // an explicit reassign: this copy is the transcript
                    };
                    let (mut listed, _) = dirty_span(messages.len(), save.dirty_from, &save.dirty_rows);
                    listed.retain(|seq| path != "full" && *seq < start);
                    let chat = Chat { conv_id: &conv_id, who: &who, key: &key, base: save.base_hashes.as_deref() };
                    stats.extend(messages::sync(conn, &chat, messages, start, path != "merge", &listed, &enc)?);
                    stats.insert("path".into(), json!(path));
                    stats.insert("hashes_from".into(), json!(start));
                    let count = if path == "merge" { row_count(conn, &conv_id)? } else { len };
                    conn.execute("UPDATE conversations SET message_count=?1 WHERE id=?2", params![count, conv_id])?;
                }
                let rev: i64 = conn.query_row("SELECT msg_rev FROM conversations WHERE id=?1", [&conv_id], |r| r.get(0))?;
                stats.insert("msg_rev".into(), json!(rev));
                Ok(stats)
            })
            .await
    }

    /// Write a turn's in-flight assistant as ONE row: the run's last assistant after the
    /// last user row is replaced, else the message is appended. Every turn of a run shares
    /// the run's id, so a row above the last user row is an earlier turn's and stays (Dec 10
    /// 2026: looking past it made a run's second turn overwrite its first reply). A stopped
    /// run's last save comes before the person's next message: the chat stays busy until
    /// the run has ended (`panel_chats::send`). Returns `{"seq", "count"}` (`skipped` when
    /// the chat is gone or not this account's). `stats` sets `tool_call_count` /
    /// `file_count` when given.
    pub async fn upsert_run_message(
        &self,
        who: Who,
        conv_id: String,
        run_id: String,
        message: Value,
        updated: f64,
        stats: Option<Map<String, Value>>,
    ) -> Result<Value> {
        self.upsert(who, conv_id, run_id, message, updated, stats, prep_row).await
    }

    /// [`Chats::upsert_run_message`] for a turn that goes on: search finds the reply once
    /// the turn's last row is saved ([`prep_running`]).
    pub async fn upsert_running_reply(&self, who: Who, conv_id: String, run_id: String, message: Value) -> Result<Value> {
        self.upsert(who, conv_id, run_id, message, now(), None, prep_running).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn upsert(
        &self,
        who: Who,
        conv_id: String,
        run_id: String,
        message: Value,
        updated: f64,
        stats: Option<Map<String, Value>>,
        prepare: fn(&Value, &str, String, &Who, &Key) -> Result<Prep>,
    ) -> Result<Value> {
        let key = self.chat_key(&who).await?;
        // Everything but SQL runs before the lock: encode, hash, seal, compress parts.
        let (prep, parts) = {
            let who = who.clone();
            self.store
                .readers
                .read(move |conn| {
                    let body = dumps(&message);
                    let prep = prepare(&message, &body, messages::hash(&body), &who, &key)?;
                    let parts = seal_new_parts(conn, &prep.parts, &who)?;
                    Ok((prep, parts))
                })
                .await?
        };
        self.store
            .writer
            .write("chats::upsert_run_message", move |conn| {
                if !owned(conn, &conv_id, &who.id)? || was_deleted(conn, &conv_id)? {
                    return Ok(json!({"skipped": 1}));
                }
                let hit: Option<(i64, (String, i64))> = if run_id.is_empty() {
                    None
                } else {
                    let after: i64 = conn.query_row("SELECT coalesce(max(seq), -1) FROM messages WHERE conv_id=?1 AND role='user'", [&conv_id], |r| r.get(0))?;
                    conn.query_row(
                        "SELECT seq, hash, id FROM messages WHERE conv_id=?1 AND seq>?2 AND role='assistant' AND run_id=?3 \
                         ORDER BY seq DESC LIMIT 1",
                        params![conv_id, after, run_id],
                        |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))),
                    )
                    .optional()?
                };
                let mut count: i64 = conn.query_row("SELECT count(*) FROM messages WHERE conv_id=?1", [&conv_id], |r| r.get(0))?;
                let (seq, row) = match hit {
                    Some((seq, row)) => (seq, Some(row)),
                    None => {
                        count += 1;
                        (count - 1, None)
                    }
                };
                if row.as_ref().is_none_or(|(have, _)| *have != prep.hash) {
                    write_row(conn, &conv_id, seq, row.as_ref(), &prep, &who, &parts)?;
                }
                conn.execute("UPDATE conversations SET updated=?1, message_count=?2 WHERE id=?3", params![updated, count, conv_id])?;
                if let Some(stats) = stats.filter(|stats| !stats.is_empty()) {
                    let counter = |name: &str| stats.get(name).map_or(0, int);
                    conn.execute(
                        "UPDATE conversations SET tool_call_count=?1, file_count=?2 WHERE id=?3",
                        params![counter("tool_call_count"), counter("file_count"), conv_id],
                    )?;
                }
                Ok(json!({"seq": seq, "count": count}))
            })
            .await
    }

    pub async fn messages_get(&self, who: Who, conv_id: String) -> Result<Vec<Value>> {
        Ok(self.messages_get_rev(who, conv_id).await?.0)
    }

    /// The transcript, its `msg_rev` and each row's hash (a copy's base) from one read
    /// snapshot, so the caller can save by delta at once. No rev: not this account's.
    pub async fn messages_get_rev(&self, who: Who, conv_id: String) -> Result<(Vec<Value>, Option<i64>, Vec<String>)> {
        let (messages, rev, _, hashes) = self.messages_since(who, conv_id, 0).await?;
        Ok((messages, rev, hashes))
    }

    /// `([(seq, message), ...], row count)` for seqs `start` to `stop` from one snapshot,
    /// decoding only those rows. `([], 0)` when the chat isn't this account's.
    pub async fn messages_range(&self, who: Who, conv_id: String, start: i64, stop: Option<i64>) -> Result<(Vec<(i64, Value)>, i64)> {
        self.store
            .readers
            .read(move |conn| {
                let _snapshot = conn.unchecked_transaction()?;
                if msg_rev(conn, &conv_id, &who.id)?.is_none() {
                    return Ok((Vec::new(), 0));
                }
                let rows = messages::messages(conn, &conv_id, &who, start.max(0), stop)?;
                Ok((rows.into_iter().map(|(seq, _, message)| (seq, message)).collect(), row_count(conn, &conv_id)?))
            })
            .await
    }

    /// What `pick` takes from each message of the chat, oldest first, from one snapshot
    /// ([`messages::each_said`]: big tool results are never opened, and one message is held
    /// at a time). Empty when the chat isn't this account's.
    pub async fn messages_pick<T, F>(&self, who: Who, conv_id: String, pick: F) -> Result<Vec<T>>
    where
        T: Send + 'static,
        F: Fn(i64, Value) -> Vec<T> + Send + 'static,
    {
        self.store
            .readers
            .read(move |conn| {
                let _snapshot = conn.unchecked_transaction()?;
                let mut out = Vec::new();
                if msg_rev(conn, &conv_id, &who.id)?.is_some() {
                    messages::each_said(conn, &conv_id, &who, |seq, message| out.extend(pick(seq, message)))?;
                }
                Ok(out)
            })
            .await
    }

    /// A page for the chat view (`repos/chat_display.py`): `(seq, last seq, message)`,
    /// newest first, at most `limit` from `before_seq` (or the end) back, from one
    /// snapshot. Empty when the chat isn't this account's.
    ///
    /// ponytail: every field of the page's rows is opened here; Python opens a stored
    /// field only when the view renders it. Open on demand if a trace shows a page of
    /// big tool results being slow.
    pub async fn display_messages(&self, who: Who, conv_id: String, before_seq: Option<i64>, limit: i64) -> Result<Vec<(i64, i64, Value)>> {
        self.store
            .readers
            .read(move |conn| {
                let _snapshot = conn.unchecked_transaction()?;
                if msg_rev(conn, &conv_id, &who.id)?.is_none() {
                    return Ok(Vec::new());
                }
                let last: Option<i64> = conn.query_row("SELECT max(seq) FROM messages WHERE conv_id=?1", [&conv_id], |r| r.get(0))?;
                let Some(last) = last else { return Ok(Vec::new()) };
                let end = before_seq.map_or(last, |before| before.min(last));
                let rows = messages::messages(conn, &conv_id, &who, (end + 1 - limit).max(0), Some(end + 1))?;
                Ok(rows.into_iter().rev().map(|(seq, _, message)| (seq, last, message)).collect())
            })
            .await
    }

    /// The messages from `seq` on, the chat's `msg_rev`, its row count and the rows'
    /// hashes, from one read snapshot: a copy refreshes its tail without loading the
    /// whole chat. `([], None, 0, [])` when the chat isn't this account's.
    pub async fn messages_since(&self, who: Who, conv_id: String, seq: i64) -> Result<(Vec<Value>, Option<i64>, i64, Vec<String>)> {
        self.store
            .readers
            .read(move |conn| {
                let _snapshot = conn.unchecked_transaction()?;
                let Some(rev) = msg_rev(conn, &conv_id, &who.id)? else { return Ok((Vec::new(), None, 0, Vec::new())) };
                let (mut out, mut hashes) = (Vec::new(), Vec::new());
                for (_, hash, message) in messages::messages(conn, &conv_id, &who, seq.max(0), None)? {
                    out.push(message);
                    hashes.push(hash);
                }
                Ok((out, Some(rev), row_count(conn, &conv_id)?, hashes))
            })
            .await
    }

    /// The run's last assistant message, or None: the one row is opened, never the chat.
    pub async fn run_reply(&self, who: Who, conv_id: String, run_id: String) -> Result<Option<Value>> {
        self.store
            .readers
            .read(move |conn| {
                let _snapshot = conn.unchecked_transaction()?;
                if msg_rev(conn, &conv_id, &who.id)?.is_none() {
                    return Ok(None);
                }
                let row: Option<(i64, String, i64)> = conn
                    .query_row(
                        "SELECT id, body, fmt FROM messages WHERE conv_id=?1 AND role='assistant' AND run_id=?2 ORDER BY seq DESC LIMIT 1",
                        params![conv_id, run_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                let Some((id, body, fmt)) = row else { return Ok(None) };
                messages::message(&body, fmt, &who, &mut PartReader::of_message(conn, &who, id))
            })
            .await
    }

    /// How many messages the person wrote in the chat; no row is opened. 0 when the chat isn't
    /// this account's.
    pub async fn person_count(&self, who: Who, conv_id: String) -> Result<usize> {
        self.store
            .readers
            .read(move |conn| {
                let _snapshot = conn.unchecked_transaction()?;
                if msg_rev(conn, &conv_id, &who.id)?.is_none() {
                    return Ok(0);
                }
                let count: i64 = conn.query_row("SELECT count(*) FROM messages WHERE conv_id=?1 AND role='user'", [&conv_id], |r| r.get(0))?;
                Ok(usize::try_from(count).unwrap_or(0))
            })
            .await
    }

    /// Whether `wanted` holds for a message of the person: newest first, one row open at a time,
    /// and none after the first that fits.
    pub async fn person_wrote(&self, who: Who, conv_id: String, wanted: impl Fn(&Value) -> bool + Send + 'static) -> Result<bool> {
        self.store
            .readers
            .read(move |conn| {
                let _snapshot = conn.unchecked_transaction()?;
                if msg_rev(conn, &conv_id, &who.id)?.is_none() {
                    return Ok(false);
                }
                let mut stmt = conn.prepare("SELECT id, body, fmt FROM messages WHERE conv_id=?1 AND role='user' ORDER BY seq DESC")?;
                let mut rows = stmt.query([&conv_id])?;
                while let Some(r) = rows.next()? {
                    let (id, body, fmt): (i64, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
                    if messages::message(&body, fmt, &who, &mut PartReader::of_message(conn, &who, id))?.is_some_and(|message| wanted(&message)) {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .await
    }

    /// (the newest non-empty assistant `content`, stripped; how many assistant rows),
    /// opening only the rows from the end back to that reply, and only when the chat changed
    /// since the last ask (Dec 24 2026: the team keeper asks for every member each minute and
    /// after each plan save; for a team of 80 that was 150 MB read and opened each time).
    pub async fn last_reply(&self, who: Who, conv_id: String) -> Result<(String, i64)> {
        let replies = Arc::clone(&self.replies);
        self.store
            .readers
            .read(move |conn| {
                // One snapshot, so a reply is kept under the rev it was read at.
                let _snapshot = conn.unchecked_transaction()?;
                let rev = msg_rev(conn, &conv_id, &who.id)?;
                let key = (who.id.clone(), conv_id.clone());
                let kept = || replies.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(rev) = rev else {
                    kept().remove(&key);
                    return Ok((String::new(), 0));
                };
                if let Some((_, reply)) = kept().get(&key).filter(|(at, _)| *at == rev) {
                    return Ok(reply.clone());
                }
                let keep = |reply: (String, i64)| {
                    let mut kept = kept();
                    if kept.len() >= KEPT_REPLIES {
                        kept.clear();
                    }
                    kept.insert(key.clone(), (rev, reply.clone()));
                    reply
                };
                let count: i64 =
                    conn.query_row("SELECT count(*) FROM messages WHERE conv_id=?1 AND role='assistant'", [&conv_id], |r| r.get(0))?;
                let mut stmt = conn.prepare("SELECT id, body, fmt FROM messages WHERE conv_id=?1 AND role='assistant' ORDER BY seq DESC")?;
                let mut rows = stmt.query([&conv_id])?;
                while let Some(r) = rows.next()? {
                    let (id, body, fmt): (i64, String, i64) = (r.get(0)?, r.get(1)?, r.get(2)?);
                    let message = messages::message(&body, fmt, &who, &mut PartReader::of_message(conn, &who, id))?;
                    let content = message.as_ref().and_then(|message| message.get("content")).and_then(Value::as_str).map(strip);
                    if let Some(content) = content.filter(|content| !content.is_empty()) {
                        return Ok(keep((content.to_string(), count)));
                    }
                }
                Ok(keep((String::new(), count)))
            })
            .await
    }

    /// Body search over every message of the account in a project via FTS5 (bm25
    /// ranked). Rows hold keyed word tokens; the plain query still finds rows an older
    /// build saved until they are sealed. Previews are made from the opened message.
    pub async fn search_messages(&self, who: Who, project_id: String, query: String, limit: i64) -> Result<Vec<Value>> {
        let (blind, plain) = (blind_query(&query, &self.chat_key(&who).await?), fts_query(&query));
        let matching = match (blind.is_empty(), plain.is_empty()) {
            (true, true) => return Ok(Vec::new()),
            (false, false) => format!("({blind}) OR ({plain})"),
            _ => format!("{blind}{plain}"),
        };
        self.store
            .readers
            .read(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT c.id AS conv_id, c.title, c.folder_id, m.seq, m.id AS message_id, m.body, m.fmt \
                     FROM message_fts JOIN messages m ON m.id = message_fts.rowid \
                     JOIN conversations c ON c.id = m.conv_id \
                     WHERE message_fts MATCH ?1 AND c.account_id=?2 AND c.project_id=?3 ORDER BY bm25(message_fts) LIMIT ?4",
                )?;
                let mut rows = stmt.query(params![matching, who.id, project_id, limit])?;
                let mut out = Vec::new();
                while let Some(r) = rows.next()? {
                    let (id, body, fmt): (i64, String, i64) = (r.get("message_id")?, r.get("body")?, r.get("fmt")?);
                    let message = messages::message(&body, fmt, &who, &mut PartReader::of_message(conn, &who, id))?;
                    let shown = match &message {
                        Some(Value::Object(message)) => preview(&messages::search_text(message), &query),
                        Some(_) => preview("", &query),
                        None => String::new(),
                    };
                    out.push(json!({
                        "conv_id": text(r, "conv_id")?,
                        "title": opened(&text(r, "title")?, &who)?,
                        "folder_id": text(r, "folder_id")?,
                        "seq": r.get::<_, i64>("seq")?,
                        "preview": shown,
                    }));
                }
                Ok(out)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_runs_reply_is_its_last_row_and_another_accounts_is_none() {
        let dir = std::env::temp_dir().join(format!("ducky-run-reply-{}", crate::api::uuid4()));
        let repos = crate::store::http::Repos::new(dir.clone());
        let (who, chats) = (repos.who().await.unwrap(), repos.chats().await.unwrap());
        let said = |role: &str, run: &str, mode: &str| json!({"role": role, "content": mode, "run_id": run, "requested_mode": mode, "ts": 1.0});
        let rows = vec![said("assistant", "r1", "ask"), said("user", "r2", "x"), said("assistant", "r1", "plan"), said("assistant", "r3", "agent")];
        let doc = json!({"id": "c", "title": "c", "folder_id": "", "created": 1.0, "updated": 1.0});
        let save = Save { project_id: "p".into(), doc: doc.as_object().cloned().unwrap(), messages: Some(rows), dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
        chats.conv_save(who.clone(), save).await.unwrap();
        let mode = |run: &str, who: Who| {
            let (chats, run) = (&chats, run.to_string());
            async move { chats.run_reply(who, "c".into(), run).await.unwrap().map(|m| m["requested_mode"].clone()) }
        };
        assert_eq!(mode("r1", who.clone()).await, Some(json!("plan")), "the last of its rows");
        assert_eq!(mode("r2", who.clone()).await, None, "only the person wrote in it");
        assert_eq!(mode("r9", who.clone()).await, None);
        assert_eq!(mode("r1", Who { id: "someone-else".into(), entropy: b"x".to_vec() }).await, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn search_finds_a_reply_once_its_turn_ended_stopped_or_was_healed() {
        let dir = std::env::temp_dir().join(format!("ducky-running-reply-{}", crate::api::uuid4()));
        let repos = crate::store::http::Repos::new(dir.clone());
        let (who, chats) = (repos.who().await.unwrap(), repos.chats().await.unwrap());
        let doc = json!({"id": "c", "title": "c", "folder_id": "", "created": 1.0, "updated": 1.0});
        let asked = vec![json!({"role": "user", "content": "go", "ts": 1.0})];
        let save = Save { project_id: "p".into(), doc: doc.as_object().cloned().unwrap(), messages: Some(asked), dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
        chats.conv_save(who.clone(), save).await.unwrap();
        let found = || async { chats.search_messages(who.clone(), "p".into(), "pelican".into(), 9).await.unwrap().len() };
        let running = |run: &str| json!({"role": "assistant", "content": "a pelican", "run_id": run, "ts": 2.0, "incomplete": true});

        // Done: the last row has no mark.
        for _ in 0..2 {
            chats.upsert_running_reply(who.clone(), "c".into(), "r1".into(), running("r1")).await.unwrap();
            assert_eq!(found().await, 0, "still running");
        }
        let kept = chats.run_reply(who.clone(), "c".into(), "r1".into()).await.unwrap();
        assert_eq!(kept, Some(running("r1")), "the chat itself shows it");
        let mut done = running("r1");
        done.as_object_mut().unwrap().remove("incomplete");
        chats.upsert_run_message(who.clone(), "c".into(), "r1".into(), done, 3.0, None).await.unwrap();
        assert_eq!(found().await, 1);

        // Stopped: the last row is still marked incomplete.
        chats.upsert_running_reply(who.clone(), "c".into(), "r2".into(), running("r2")).await.unwrap();
        assert_eq!(found().await, 1);
        let mut stopped = running("r2");
        stopped["ts"] = json!(3.0);
        chats.upsert_run_message(who.clone(), "c".into(), "r2".into(), stopped, 3.0, None).await.unwrap();
        assert_eq!(found().await, 2);

        // The app died: the boot heal's row.
        chats.upsert_running_reply(who.clone(), "c".into(), "r3".into(), running("r3")).await.unwrap();
        assert_eq!(found().await, 2);
        let healed = crate::panel_chats::saves::heal_at_boot(chats, &who, 0.0, &|_| false).await.unwrap();
        assert_eq!((healed, found().await), (vec!["c".to_string()], 3));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What one save of a running reply costs, each with one more tool call than the last:
    /// prepared for search at every save, and as it is now. In an optimized build:
    /// `cargo test --profile backend -p backend --lib what_a_running_reply_costs -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "a benchmark: it prints numbers and checks none"]
    async fn what_a_running_reply_costs() {
        use crate::tools_web::pdf::limits::used;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        const SAVES: usize = 7;
        let words = |seed: usize, chars: usize| {
            let mut at = seed as u64 + 1;
            let mut out = String::with_capacity(chars + 16);
            while out.len() < chars {
                at = at.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                out.push_str(&format!("word{} ", (at >> 40) % 9000));
            }
            out
        };
        // 8 KB of arguments, which search indexes, and 16 KB of result, which it does not.
        let call = |n: usize| {
            json!({"type": "tool_call", "id": format!("t{n}"), "name": "write", "status": "success", "duration_ms": 5,
                "arguments": {"content": words(n, 8 * 1024)}, "result": {"ok": true, "data": words(n + 100_000, 16 * 1024), "hint": ""}})
        };
        for mb in [1, 6, 24] {
            for running in [false, true] {
                let dir = std::env::temp_dir().join(format!("ducky-reply-cost-{}", crate::api::uuid4()));
                let repos = crate::store::http::Repos::new(dir.clone());
                let (who, chats) = (repos.who().await.unwrap(), repos.chats().await.unwrap());
                let doc = json!({"id": "c", "title": "c", "folder_id": "", "created": 1.0, "updated": 1.0});
                let asked = vec![json!({"role": "user", "content": "go", "ts": 1.0})];
                let save = Save { project_id: "p".into(), doc: doc.as_object().cloned().unwrap(), messages: Some(asked), dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
                chats.conv_save(who.clone(), save).await.unwrap();
                let mut blocks: Vec<Value> = (0..mb * 1024 / 24).map(call).collect();
                let (base, peak, stop) = (used(), std::sync::Arc::new(AtomicUsize::new(0)), std::sync::Arc::new(AtomicBool::new(false)));
                let watch = std::thread::spawn({
                    let (peak, stop) = (peak.clone(), stop.clone());
                    move || {
                        while !stop.load(Ordering::Relaxed) {
                            peak.fetch_max(used(), Ordering::Relaxed);
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                    }
                });
                let mut took = Vec::new();
                for n in 0..SAVES {
                    blocks.push(call(1_000_000 + n));
                    let started = std::time::Instant::now();
                    // The checkpoint's own two copies: the row, and the one its writer takes.
                    let row = json!({"role": "assistant", "content": "", "text": "", "ts": n as f64, "run_id": "r", "incomplete": true, "blocks": blocks});
                    let message = row.clone();
                    if running {
                        chats.upsert_running_reply(who.clone(), "c".into(), "r".into(), message).await.unwrap();
                    } else {
                        chats.upsert_run_message(who.clone(), "c".into(), "r".into(), message, 2.0, None).await.unwrap();
                    }
                    took.push(started.elapsed().as_secs_f64() * 1000.0);
                }
                stop.store(true, Ordering::Relaxed);
                watch.join().unwrap();
                let first = took.remove(0);
                took.sort_by(f64::total_cmp);
                println!(
                    "running reply: {mb} MB, {}: first save {first:.0} ms, then {:.0} ms (median), {:.0} ms (worst), {} MB at its peak",
                    if running { "as it is now" } else { "indexed at every save" },
                    took[took.len() / 2], took[took.len() - 1], peak.load(Ordering::Relaxed).saturating_sub(base) >> 20,
                );
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[tokio::test]
    async fn the_newest_reply_is_opened_again_only_after_its_chat_changed() {
        let dir = std::env::temp_dir().join(format!("ducky-last-reply-{}", crate::api::uuid4()));
        let repos = crate::store::http::Repos::new(dir.clone());
        let (who, chats) = (repos.who().await.unwrap(), repos.chats().await.unwrap());
        let said = |text: &str| json!({"role": "assistant", "content": text, "ts": 1.0});
        let doc = json!({"id": "c", "title": "c", "folder_id": "", "created": 1.0, "updated": 1.0});
        let save = Save { project_id: "p".into(), doc: doc.as_object().cloned().unwrap(), messages: Some(vec![said("first")]), dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
        chats.conv_save(who.clone(), save).await.unwrap();
        assert_eq!(chats.last_reply(who.clone(), "c".into()).await.unwrap(), ("first".into(), 1));

        // Nothing was written since: the kept reply answers, no row is read.
        for (_, reply) in chats.replies.lock().unwrap().values_mut() {
            reply.0 = "kept".into();
        }
        assert_eq!(chats.last_reply(who.clone(), "c".into()).await.unwrap(), ("kept".into(), 1));

        // A new message moves the chat's rev: read again.
        chats.upsert_run_message(who.clone(), "c".into(), "run-2".into(), said("second"), 2.0, None).await.unwrap();
        assert_eq!(chats.last_reply(who.clone(), "c".into()).await.unwrap(), ("second".into(), 2));
        // A chat that isn't there has no reply, and none is kept for it.
        assert_eq!(chats.last_reply(who, "gone".into()).await.unwrap(), (String::new(), 0));
        assert_eq!(chats.replies.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
